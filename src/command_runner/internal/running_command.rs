// =============================================================================
//    Copyright (c) 2026 Haixing Hu.
//
//    SPDX-License-Identifier: Apache-2.0
//
//    Licensed under the Apache License, Version 2.0.
// =============================================================================
use std::process::ExitStatus;
use std::sync::Arc;
use std::time::Duration;

use qubit_clock::MonotonicInstant;
use qubit_clock::TimeError;
use qubit_clock::Timer;
use qubit_operation::OperationContext;

use super::command_io::CommandIo;
use super::command_io::PendingIoHelpers;
use super::finished_command::FinishedCommand;
use super::managed_child_process::ManagedChildProcess;
use super::process_terminator::ProcessTerminator;
use super::run_event::RunEvent;
use super::running_command_resources::RunningCommandResources;
use super::stop_reason::StopReason;
use super::total_output_budget::TotalOutputBudget;
use super::wait_policy::next_poll_interval;
use super::wait_policy::next_sleep;
use crate::CommandCancellation;
use crate::CommandCleanupFailure;
use crate::CommandError;
use crate::execution::backend::Reaper;
use crate::execution::backend::ReaperObserver;
use crate::execution::backend::ReaperOwner;
use crate::execution::backend::StartGate;
use crate::execution::contracts::ReservationLease;
use crate::session::contracts::SessionBridge;

/// Maximum delay before a cancellation-aware wait observes cancellation.
const CANCELLATION_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Running command state that owns process and I/O helper lifetimes.
#[must_use = "a running command must be waited on to collect its process and I/O"]
pub(in crate::command_runner) struct RunningCommand {
    /// Human-readable command text for diagnostics.
    command_text: String,
    /// Child process managed by the command runner.
    child_process: ManagedChildProcess,
    /// Output readers and optional stdin writer.
    io: CommandIo,
    /// Time when the child process started being monitored.
    started_at: MonotonicInstant,
    /// Timer sharing the same monotonic domain as the start instant.
    timer: Arc<dyn Timer>,
    /// Optional shared cancellation handle.
    cancellation_token: Option<CommandCancellation>,
    /// Operation-local stop signal independent of caller-owned cancellation.
    operation_cancellation_token: Option<CommandCancellation>,
    /// Managed gate updated when runtime cancellation is observed.
    start_gate: Option<Arc<StartGate>>,
    /// Optional byte budget shared by this command's stdout and stderr.
    total_budget: Option<Arc<TotalOutputBudget>>,
    /// Managed capacity reservation held until process and helpers are
    /// reclaimed.
    capacity_lease: Option<ReservationLease>,
    /// Observer for child ownership transferred to a reaper.
    reaper_observer: Option<ReaperObserver>,
    /// Bridge used to stop session streams during cleanup.
    session_bridge: Option<Arc<dyn SessionBridge>>,
    /// Operation context propagated to the managed process lifecycle.
    operation_context: Option<OperationContext>,
    /// Test hook for cancellation arriving between gate observation and the
    /// local stop-state check.
    #[cfg(test)]
    after_gate_observation: Option<Box<dyn Fn() + Send + Sync>>,
}

impl RunningCommand {
    /// Creates a running command state object.
    ///
    /// # Parameters
    ///
    /// * `command_text` - Human-readable command text for diagnostics.
    /// * `child_process` - Child process managed by the runner.
    /// * `io` - Output readers and optional stdin writer.
    /// * `started_at` - Monotonic instant sampled immediately after spawning.
    /// * `timer` - Timer in the same clock domain as `started_at`.
    /// * `cancellation_token` - Optional shared cancellation handle.
    /// * `total_budget` - Optional byte budget shared across this run's stdout
    ///   and stderr capture.
    ///
    /// # Returns
    ///
    /// Running command state that owns the process and its I/O helpers.
    #[inline]
    #[cfg(test)]
    pub(in crate::command_runner) fn new(
        command_text: String,
        child_process: ManagedChildProcess,
        io: CommandIo,
        started_at: MonotonicInstant,
        timer: Arc<dyn Timer>,
        cancellation_token: Option<CommandCancellation>,
        total_budget: Option<Arc<TotalOutputBudget>>,
    ) -> Self {
        Self::new_with_reaper(
            command_text,
            child_process,
            io,
            started_at,
            timer,
            RunningCommandResources {
                cancellation_token,
                operation_cancellation_token: None,
                start_gate: None,
                total_budget,
                capacity_lease: None,
                reaper_observer: None,
                session_bridge: None,
                operation_context: None,
            },
        )
    }

    /// Creates a running command that retains managed cleanup resources.
    ///
    /// # Parameters
    ///
    /// * `command_text` - Redacted command used in diagnostics.
    /// * `child_process` - Spawned process and its tree-management handle.
    /// * `io` - Started input and output helpers.
    /// * `started_at` - Monotonic instant used to measure elapsed time.
    /// * `timer` - Clock used for timeout and elapsed-time checks.
    /// * `resources` - Cancellation, budget, session, and recovery ownership.
    ///
    /// # Returns
    ///
    /// A running command with all managed ownership attached.
    pub(in crate::command_runner) fn new_with_reaper(
        command_text: String,
        child_process: ManagedChildProcess,
        io: CommandIo,
        started_at: MonotonicInstant,
        timer: Arc<dyn Timer>,
        resources: RunningCommandResources,
    ) -> Self {
        Self {
            command_text,
            child_process,
            io,
            started_at,
            timer,
            cancellation_token: resources.cancellation_token,
            operation_cancellation_token: resources.operation_cancellation_token,
            start_gate: resources.start_gate,
            total_budget: resources.total_budget,
            capacity_lease: resources.capacity_lease,
            reaper_observer: resources.reaper_observer,
            session_bridge: resources.session_bridge,
            operation_context: resources.operation_context,
            #[cfg(test)]
            after_gate_observation: None,
        }
    }

    /// Waits for the child process to complete, time out, be cancelled, or
    /// exceed its total output budget.
    ///
    /// This method blocks the current thread while polling the direct child
    /// and output-reader results. It monitors for process exit, timeout,
    /// cancellation, output-read failure, and budget exhaustion.
    ///
    /// # Parameters
    ///
    /// * `timeout` - Optional command timeout.
    ///
    /// # Returns
    ///
    /// Finished command output when the child exits normally.
    ///
    /// # Errors
    ///
    /// Returns [`CommandError`] if waiting, timeout handling, cancellation,
    /// output collection, or stdin writing fails.
    pub(in crate::command_runner) fn wait_for_completion(
        mut self,
        timeout: Option<Duration>,
    ) -> Result<FinishedCommand, CommandError> {
        let event = self.wait_for_event(timeout);
        self.resolve_event(event, timeout)
    }

    /// Waits until process monitoring produces one terminal event.
    ///
    /// This phase monitors the child, cancellation token, timer, and total
    /// output budget. It does not terminate the process, finalize helpers, or
    /// construct a [`CommandError`].
    /// # Parameters
    ///
    /// * `timeout` - Optional deadline measured from process start.
    fn wait_for_event(&mut self, timeout: Option<Duration>) -> RunEvent {
        let mut timeout_poll_count = 0;
        loop {
            if let Some((limit, observed)) = self.total_budget.as_ref().and_then(|budget| budget.exceeded()) {
                let status = self.child_process.try_wait().ok().flatten();
                return RunEvent::OutputLimitExceeded {
                    limit,
                    observed,
                    status,
                };
            }
            if let Some((limit, observed)) = self.session_budget_exceeded() {
                return RunEvent::OutputLimitExceeded {
                    limit,
                    observed: u128::from(observed),
                    status: self.child_process.try_wait().ok().flatten(),
                };
            }
            let maybe_status = match self.child_process.try_wait() {
                Ok(status) => status,
                Err(source) => return RunEvent::WaitFailed(source),
            };
            if let Some(status) = maybe_status {
                return RunEvent::Exited(status);
            }
            if let Err(event) = self.check_cancellation_and_wait(None, timeout, &mut timeout_poll_count) {
                return event;
            }
        }
    }

    /// Waits for I/O helpers after the direct child has exited.
    ///
    /// The original timeout continues to be measured from `started_at`, so
    /// inherited pipes cannot restart the command deadline after child exit.
    /// # Parameters
    ///
    /// * `status` - Direct-child exit status for the collected output.
    /// * `timeout` - Optional deadline measured from process start.
    fn wait_for_io_event(&mut self, status: ExitStatus, timeout: Option<Duration>) -> RunEvent {
        let mut timeout_poll_count = 0;
        while !self.io.is_finished() {
            if let Some((limit, observed)) = self.session_budget_exceeded() {
                return RunEvent::OutputLimitExceeded {
                    limit,
                    observed: u128::from(observed),
                    status: Some(status),
                };
            }
            if let Some((limit, observed)) = self.total_budget.as_ref().and_then(|budget| budget.exceeded()) {
                return RunEvent::OutputLimitExceeded {
                    limit,
                    observed,
                    status: Some(status),
                };
            }
            if let Err(event) = self.check_cancellation_and_wait(Some(status), timeout, &mut timeout_poll_count) {
                return event;
            }
        }
        if let Some((limit, observed)) = self.total_budget.as_ref().and_then(|budget| budget.exceeded()) {
            return RunEvent::OutputLimitExceeded {
                limit,
                observed,
                status: Some(status),
            };
        }
        if let Some((limit, observed)) = self.session_budget_exceeded() {
            return RunEvent::OutputLimitExceeded {
                limit,
                observed: u128::from(observed),
                status: Some(status),
            };
        }
        if let Some(stream) = self.io.poll_read_failure() {
            return RunEvent::OutputReadFailed {
                status: Some(status),
                stream,
            };
        }
        RunEvent::Exited(status)
    }

    /// Checks cancellation and the original deadline, then waits for the next
    /// poll.
    ///
    /// Returns `Ok(())` when monitoring should continue. Returns `Err(event)`
    /// when cancellation, a time error, or the timeout ends the current phase.
    /// The optional exit status is retained in any terminal event produced
    /// here.
    /// # Parameters
    ///
    /// * `status` - Direct-child exit status for the collected output.
    /// * `timeout` - Optional deadline measured from process start.
    /// * `timeout_poll_count` - Mutable count of timeout polls.
    fn check_cancellation_and_wait(
        &mut self,
        status: Option<ExitStatus>,
        timeout: Option<Duration>,
        timeout_poll_count: &mut usize,
    ) -> Result<(), RunEvent> {
        let managed_stop = self
            .start_gate
            .as_ref()
            .is_some_and(|gate| gate.observe_external_cancellation());
        #[cfg(test)]
        if let Some(hook) = &self.after_gate_observation {
            hook();
        }
        if let Some(context) = &self.operation_context
            && context.is_expired()
        {
            context.request_stop(qubit_operation::StopReason::Timeout);
            if let Some(gate) = &self.start_gate {
                gate.request_stop(qubit_operation::StopReason::Timeout);
            }
            return Err(RunEvent::Cancelled { status });
        }
        if let Some((limit, observed)) = self.session_budget_exceeded() {
            return Err(RunEvent::OutputLimitExceeded {
                limit,
                observed: u128::from(observed),
                status,
            });
        }
        if managed_stop
            || (self.start_gate.is_none()
                && (self
                    .cancellation_token
                    .as_ref()
                    .is_some_and(CommandCancellation::is_cancelled)
                    || self
                        .operation_cancellation_token
                        .as_ref()
                        .is_some_and(CommandCancellation::is_cancelled)))
        {
            return Err(RunEvent::Cancelled { status });
        }
        let sleep = match timeout {
            Some(timeout) => {
                let elapsed = self
                    .elapsed()
                    .map_err(|source| RunEvent::TimeFailed { source, status })?;
                if elapsed >= timeout {
                    return Err(RunEvent::TimedOut { timeout, status });
                }
                let sleep = next_sleep(timeout, elapsed, *timeout_poll_count);
                *timeout_poll_count = timeout_poll_count.saturating_add(1);
                sleep
            }
            None if self.cancellation_token.is_none()
                && self.operation_cancellation_token.is_none()
                && self.total_budget.is_none() =>
            {
                let sleep = next_poll_interval(*timeout_poll_count);
                *timeout_poll_count = timeout_poll_count.saturating_add(1);
                sleep
            }
            None => CANCELLATION_POLL_INTERVAL,
        };
        if let Some(stream) = self.io.poll_read_failure() {
            return Err(RunEvent::OutputReadFailed { status, stream });
        }
        if timeout.is_none()
            && self.cancellation_token.is_none()
            && self.operation_cancellation_token.is_none()
            && self.total_budget.is_none()
        {
            std::thread::sleep(sleep);
            Ok(())
        } else {
            qubit_clock::BlockingSleeper::new(Arc::clone(&self.timer))
                .sleep_for(sleep)
                .map_err(|source| RunEvent::TimeFailed { source, status })
        }
    }

    /// Returns the configured session output limit and observed byte count
    /// when the bridge has exceeded its shared budget.
    ///
    /// # Returns
    ///
    /// The `(limit, observed)` pair, or `None` when no session limit was
    /// exceeded.
    fn session_budget_exceeded(&self) -> Option<(u64, u64)> {
        let bridge = self.session_bridge.as_ref()?;
        bridge.output_budget_exceeded().then(|| {
            (
                bridge.output_budget_limit().unwrap_or(0),
                bridge.output_bytes_observed(),
            )
        })
    }

    /// Resolves one monitoring event through the single finalization pipeline.
    /// # Parameters
    ///
    /// * `event` - Terminal event from process monitoring.
    /// * `timeout` - Optional deadline measured from process start.
    fn resolve_event(mut self, event: RunEvent, timeout: Option<Duration>) -> Result<FinishedCommand, CommandError> {
        let event = match event.into_exit_status() {
            Ok(status) => self.wait_for_io_event(status, timeout),
            Err(reason) => return self.stop_and_finalize(reason),
        };
        match event.into_exit_status() {
            Ok(status) => self.complete(status),
            Err(reason) => self.stop_and_finalize(reason),
        }
    }

    /// Stops the managed process tree and finalizes all I/O helpers.
    ///
    /// # Parameters
    ///
    /// * `reason` - Primary reason that monitoring stopped the command.
    ///
    /// # Returns
    ///
    /// This method always returns an error after completing cleanup.
    fn stop_and_finalize(mut self, reason: StopReason) -> Result<FinishedCommand, CommandError> {
        let observed_status = reason.observed_status();
        let retains_output = reason.retains_termination_output();
        let output_limit = match &reason {
            StopReason::OutputLimitExceeded { limit, observed, .. } => Some((*limit, *observed)),
            _ => None,
        };
        let total_budget = self.total_budget.clone();
        self.io.stop_session_bridge();
        let outcome = match ProcessTerminator::new(&mut self.child_process).terminate(observed_status) {
            Ok(outcome) => outcome,
            Err(failure) => {
                let mut error = failure.into_command_error(reason, &self.command_text);
                if output_limit.is_some()
                    && let Some(budget) = total_budget.as_ref()
                {
                    error = error.with_captured_output(budget.captured_output());
                }
                return Err(self.handoff_uncertain_owner(error));
            }
        };
        let status = observed_status.unwrap_or(outcome.status);
        if !retains_output {
            let error = reason
                .into_primary_error(self.command_text.clone(), None)
                .with_cleanup_failures(outcome.cleanup_failures);
            return Err(self.finish_without_status(error));
        }
        let command_text = self.command_text.clone();
        let selected_read_stream = match &reason {
            StopReason::OutputReadFailed { stream, .. } => Some(*stream),
            _ => None,
        };
        let (finished, io_cleanup_failures) = self.complete_after_termination(status, selected_read_stream);
        let finished = match finished {
            Ok(finished) => finished,
            Err(mut error) => {
                if matches!(reason, StopReason::OutputReadFailed { .. }) {
                    return Err(error
                        .with_cleanup_failures(outcome.cleanup_failures)
                        .with_cleanup_failures(io_cleanup_failures));
                }
                if let StopReason::OutputLimitExceeded { limit, observed, .. } = reason {
                    let captured = match total_budget.as_ref() {
                        Some(budget) => Some(budget.captured_output_with_joined(error.take_captured_output())),
                        None => error.take_captured_output(),
                    };
                    let mut primary = CommandError::from_reason(
                        command_text,
                        crate::CommandErrorReason::OutputLimitExceeded { limit, observed },
                        None,
                    );
                    if let Some(captured) = captured {
                        primary = primary.with_captured_output(captured);
                    }
                    return Err(primary
                        .with_cleanup_failures(outcome.cleanup_failures)
                        .with_cleanup_failures(io_cleanup_failures)
                        .with_cleanup_failures(error.into_cleanup_failures()));
                }
                return Err(reason
                    .into_error_after_finalize(command_text, error)
                    .with_cleanup_failures(outcome.cleanup_failures)
                    .with_cleanup_failures(io_cleanup_failures));
            }
        };
        if let StopReason::OutputLimitExceeded { limit, observed, .. } = reason {
            let captured = finished.output.into_captured_output();
            return Err(CommandError::from_reason(
                finished.command_text,
                crate::CommandErrorReason::OutputLimitExceeded { limit, observed },
                None,
            )
            .with_captured_output(captured)
            .with_cleanup_failures(outcome.cleanup_failures)
            .with_cleanup_failures(io_cleanup_failures));
        }
        Err(reason
            .into_primary_error(finished.command_text, Some(Box::new(finished.output)))
            .with_cleanup_failures(outcome.cleanup_failures)
            .with_cleanup_failures(io_cleanup_failures))
    }

    /// Transfers uncertain process and helper ownership to the reaper.
    ///
    /// # Parameters
    ///
    /// * `error` - Primary failure to retain while cleanup continues.
    ///
    /// # Returns
    ///
    /// The primary error with any immediate cleanup failure attached.
    fn handoff_uncertain_owner(mut self, error: CommandError) -> CommandError {
        let command_text = self.command_text.clone();
        let mut child = self.child_process;
        let io = self.io;
        io.request_cancel();
        let lease = self.capacity_lease.take();
        let observer = self.reaper_observer.take();
        if let Some(observer) = &observer {
            observer.mark_pending();
        }
        let completion_observer = observer.clone();
        let owner = ReaperOwner::new(move || {
            loop {
                match ProcessTerminator::new(&mut child).terminate(None) {
                    Ok(outcome) => {
                        io.request_cancel();
                        while !io.is_finished() {
                            std::thread::sleep(Duration::from_millis(2));
                        }
                        let (_, _, pending_helpers) = io.cancel_and_collect(&command_text, outcome.status, || {
                            Ok::<Duration, TimeError>(Duration::ZERO)
                        });
                        pending_helpers.join(&command_text);
                        drop(lease);
                        if let Some(observer) = completion_observer {
                            observer.complete();
                        }
                        break;
                    }
                    Err(_) => {
                        io.request_cancel();
                        std::thread::sleep(Duration::from_millis(25));
                    }
                }
            }
        });
        let handoff = match observer.as_ref() {
            Some(observer) => observer.handoff_owner(owner),
            None => Reaper::global().handoff(owner),
        };
        handle_uncertain_handoff(observer, handoff);
        error
    }

    /// Enters the uncertain cleanup branch for a managed runner integration
    /// test.
    #[cfg(test)]
    pub(in crate::command_runner) fn force_uncertain_handoff_for_test(self) -> CommandError {
        let command_text = self.command_text.clone();
        self.handoff_uncertain_owner(CommandError::from_reason(
            command_text,
            crate::CommandErrorReason::ManagedOperationFailed {
                diagnostic: "injected runtime uncertainty".into(),
            },
            None,
        ))
    }

    /// Completes a known-exited command by joining all I/O helpers.
    ///
    /// # Parameters
    ///
    /// * `status` - Exit status reported by the child process.
    ///
    /// # Returns
    ///
    /// Finished command output with retained stdout and stderr bytes.
    ///
    /// # Errors
    ///
    /// Returns [`CommandError`] if output collection or stdin writing fails.
    fn complete(self, status: ExitStatus) -> Result<FinishedCommand, CommandError> {
        let Self {
            command_text,
            io,
            started_at,
            timer,
            ..
        } = self;
        let output = io.collect(&command_text, status, move || {
            timer.clock().now().duration_since(started_at)
        })?;
        Ok(FinishedCommand { command_text, output })
    }

    /// Completes a terminated command after cancelling and joining I/O helpers.
    ///
    /// # Parameters
    ///
    /// * `status` - Exit status reported by the child process.
    ///
    /// # Returns
    ///
    /// Finished command output after helpers have been cancelled and any
    /// unfinished helpers have been transferred to managed cleanup.
    ///
    /// # Errors
    ///
    /// Returns [`CommandError`] if a completed helper or elapsed-time sampling
    /// fails.
    fn complete_after_termination(
        self,
        status: ExitStatus,
        selected_read_stream: Option<crate::OutputStream>,
    ) -> (Result<FinishedCommand, CommandError>, Vec<CommandCleanupFailure>) {
        let Self {
            command_text,
            io,
            started_at,
            timer,
            capacity_lease,
            reaper_observer,
            ..
        } = self;
        let (output, cleanup_failures, pending_helpers) =
            io.cancel_and_collect_with_preferred_stream(&command_text, status, selected_read_stream, move || {
                timer.clock().now().duration_since(started_at)
            });
        handoff_detached_helpers(command_text.clone(), pending_helpers, capacity_lease, reaper_observer);
        (
            output.map(|output| FinishedCommand { command_text, output }),
            cleanup_failures,
        )
    }

    /// Returns elapsed time in the injected timer's clock domain.
    ///
    /// # Returns
    ///
    /// Duration since the child process was spawned.
    ///
    /// # Errors
    ///
    /// Returns [`TimeError`] if the timer violates the retained clock domain or
    /// monotonic ordering.
    fn elapsed(&self) -> Result<Duration, TimeError> {
        self.timer.clock().now().duration_since(self.started_at)
    }

    /// Completes without process output and preserves the primary error.
    ///
    /// This method cancels helpers, joins completed helpers, and transfers any
    /// unfinished helpers to managed cleanup before returning `primary`.
    /// # Parameters
    ///
    /// * `primary` - Primary command error to preserve.
    fn finish_without_status(self, primary: CommandError) -> CommandError {
        let Self {
            command_text,
            io,
            capacity_lease,
            reaper_observer,
            ..
        } = self;
        let (cleanup_failures, pending_helpers) = io.cancel_and_join_with_pending(&command_text);
        handoff_detached_helpers(command_text, pending_helpers, capacity_lease, reaper_observer);
        primary.with_cleanup_failures(cleanup_failures)
    }
}

/// Transfers helpers that outlived bounded cancellation confirmation to the
/// reaper.
///
/// A known-exited child is deliberately absent from this owner: cleanup must
/// join the helpers and release the lease without waiting on the child again.
fn handoff_detached_helpers(
    command_text: String,
    helpers: PendingIoHelpers,
    lease: Option<ReservationLease>,
    observer: Option<ReaperObserver>,
) {
    if helpers.is_empty() {
        return;
    }
    if let Some(observer) = &observer {
        observer.mark_pending();
    }
    let completion_observer = observer.clone();
    let owner = ReaperOwner::new(move || {
        helpers.join(&command_text);
        drop(lease);
        if let Some(observer) = completion_observer {
            observer.complete();
        }
    });
    let handoff = match observer.as_ref() {
        Some(observer) => observer.handoff_owner(owner),
        None => Reaper::global().handoff(owner),
    };
    handle_uncertain_handoff(observer, handoff);
}

/// Reclaims a rejected runtime cleanup owner or retains it for deferred retry.
///
/// # Parameters
/// * `observer`: Optional observer that can retain an owner when the queue is
///   full.
/// * `result`: Result of submitting the owner to the reaper service.
fn handle_uncertain_handoff(
    observer: Option<ReaperObserver>,
    result: Result<(), crate::execution::backend::HandoffFailure>,
) {
    match result {
        Ok(()) => {}
        Err(failure) if failure.kind == crate::execution::backend::HandoffFailureKind::Full => {
            if let Some(observer) = observer {
                observer.retain_or_defer_reaper_owner(failure.owner);
            } else {
                failure.owner.run_inline();
            }
        }
        Err(failure) => {
            failure.log_unavailable("runtime process cleanup");
            if let Some(observer) = observer {
                observer.retain_local_cleanup_owner(failure.owner);
            } else {
                failure.owner.run_inline();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::io::Cursor;
    #[cfg(unix)]
    use std::io::Read;
    #[cfg(unix)]
    use std::os::fd::RawFd;
    #[cfg(unix)]
    use std::os::unix::process::ExitStatusExt;
    #[cfg(windows)]
    use std::os::windows::process::ExitStatusExt;
    use std::path::PathBuf;
    #[cfg(unix)]
    use std::process::ChildStdout;
    #[cfg(unix)]
    use std::process::Command as ProcessCommand;
    use std::process::ExitStatus;
    #[cfg(unix)]
    use std::process::Stdio;
    use std::sync::Arc;
    use std::sync::Condvar;
    use std::sync::Mutex;
    use std::sync::Weak;
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;
    use std::time::Instant;

    use process_wrap::std::ChildWrapper;
    use qubit_atomic::atomic::primitive::AtomicBool;
    use qubit_atomic::atomic::primitive::AtomicUsize;
    use qubit_clock::ClockDomain;
    use qubit_clock::ManualMonotonicClock;
    use qubit_clock::MonotonicClock;
    use qubit_clock::MonotonicInstant;
    #[cfg(unix)]
    use qubit_clock::StdTimer;
    use qubit_clock::TimeError;
    use qubit_clock::Timer;
    use qubit_clock::TimerFuture;

    #[cfg(unix)]
    use super::super::cancellable_reader::CancellableReader;
    use super::super::captured_output::CapturedOutput;
    use super::super::command_io::CommandIo;
    use super::super::finished_command::FinishedCommand;
    use super::super::io_cancellation::IoCancellation;
    use super::super::io_cancellation_token::IoCancellationToken;
    use super::super::managed_child_process::ManagedChildProcess;
    use super::super::output_capture_error::OutputCaptureError;
    #[cfg(unix)]
    use super::super::output_capture_options::OutputCaptureOptions;
    #[cfg(unix)]
    use super::super::output_collector::read_output_stream;
    use super::super::output_reader::OutputReader;
    use super::super::run_event::RunEvent;
    use super::super::scripted_child::ScriptedChild;
    use super::super::scripted_child::raw_child;
    use super::super::stdin_writer::StdinWriter;
    use super::super::total_output_budget::TotalOutputBudget;
    use super::RunningCommand;
    use super::RunningCommandResources;
    use super::handle_uncertain_handoff;
    use crate::CommandCleanupFailure;
    use crate::CommandError;
    use crate::CommandErrorKind;
    use crate::CommandErrorReason;
    use crate::OutputStream;
    use crate::execution::backend::HandoffFailure;
    use crate::execution::backend::HandoffFailureKind;
    use crate::execution::backend::ReaperObserver;
    use crate::execution::backend::ReaperOwner;
    use crate::execution::backend::StartGate;
    use crate::execution::contracts::ReservationLease;

    struct CleanupGate(std::sync::mpsc::Sender<()>);

    impl Drop for CleanupGate {
        fn drop(&mut self) {
            let _ = self.0.send(());
        }
    }

    #[test]
    fn test_runtime_handoff_retains_owner_when_reaper_service_is_unavailable() {
        let (observer, completed) = ReaperObserver::pair();
        observer.mark_pending();
        let cleanups = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&cleanups);
        let cleanup_observer = observer.clone();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (gate_tx, gate_rx) = std::sync::mpsc::channel();
        let gate_guard = CleanupGate(gate_tx);
        let owner = ReaperOwner::new(move || {
            observed.seq_cst().fetch_add(1);
            started_tx.send(()).unwrap();
            gate_rx.recv().unwrap();
            cleanup_observer.complete();
        });

        handle_uncertain_handoff(
            Some(observer.clone()),
            Err(HandoffFailure {
                kind: HandoffFailureKind::StartFailed,
                owner,
                source: None,
            }),
        );

        assert_eq!(cleanups.load_seq_cst(), 0);
        let owner = observer
            .take_local_cleanup_owner()
            .expect("failed handoff owner should be retained locally");
        let cleanup = std::thread::spawn(move || owner.run_inline());
        started_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(!observer.is_complete());
        drop(gate_guard);
        cleanup.join().unwrap();
        assert_eq!(cleanups.load_seq_cst(), 1);
        assert!(observer.is_complete());
        completed.recv_timeout(Duration::from_secs(1)).unwrap();
    }
    #[cfg(feature = "async")]
    use crate::session::channel::SessionChannels;
    #[cfg(feature = "async")]
    use crate::session::contracts::SessionBridge;
    #[cfg(feature = "async")]
    use crate::session::contracts::SessionStreamPolicy;

    struct FailingTimer {
        clock: CountingClock,
        at_calls: Arc<AtomicUsize>,
    }

    #[derive(Clone)]
    struct CountingClock {
        inner: Arc<ManualMonotonicClock>,
        now_calls: Arc<AtomicUsize>,
    }

    impl MonotonicClock for CountingClock {
        fn domain(&self) -> ClockDomain {
            self.inner.domain()
        }

        fn now(&self) -> MonotonicInstant {
            self.now_calls.seq_cst().fetch_add(1);
            self.inner.now()
        }

        fn new_timer(&self) -> Arc<dyn Timer> {
            self.inner.new_timer()
        }
    }

    struct ReadyCountingTimer {
        clock: CountingClock,
        at_calls: Arc<AtomicUsize>,
    }

    impl Timer for ReadyCountingTimer {
        fn clock(&self) -> &dyn MonotonicClock {
            &self.clock
        }

        fn at(&self, _deadline: MonotonicInstant) -> Result<TimerFuture, TimeError> {
            self.at_calls.seq_cst().fetch_add(1);
            Ok(Box::pin(async { Ok(()) }))
        }
    }

    impl Timer for FailingTimer {
        fn clock(&self) -> &dyn MonotonicClock {
            &self.clock
        }

        fn at(&self, _deadline: MonotonicInstant) -> Result<TimerFuture, TimeError> {
            self.at_calls.seq_cst().fetch_add(1);
            Err(TimeError::InstantOverflow)
        }
    }

    fn failing_timer() -> (Arc<FailingTimer>, Arc<AtomicUsize>) {
        let at_calls = Arc::new(AtomicUsize::new(0));
        let now_calls = Arc::new(AtomicUsize::new(0));
        (
            Arc::new(FailingTimer {
                clock: CountingClock {
                    inner: ManualMonotonicClock::new_shared(),
                    now_calls,
                },
                at_calls: Arc::clone(&at_calls),
            }),
            at_calls,
        )
    }

    #[cfg(unix)]
    fn status(code: i32) -> ExitStatus {
        ExitStatus::from_raw(code << 8)
    }

    #[cfg(windows)]
    fn status(code: i32) -> ExitStatus {
        ExitStatus::from_raw(code as u32)
    }

    fn terminating_child(exit_status: ExitStatus) -> ManagedChildProcess {
        let calls = Arc::new(Mutex::new(Vec::new()));
        ManagedChildProcess::new(
            Box::new(ScriptedChild::new("child", raw_child(), calls).wait_status(exit_status)),
            true,
        )
    }

    fn fallback_race_child(exit_status: ExitStatus) -> ManagedChildProcess {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let direct = ScriptedChild::new("child", raw_child(), Arc::clone(&calls))
            .kill_error(io::Error::other("child termination failed"));
        let tree = ScriptedChild::new("tree", Box::new(direct), calls)
            .kill_error(io::Error::other("tree termination failed"))
            .try_wait_results((0..8).map(|_| Ok(None)).chain(std::iter::once(Ok(Some(exit_status)))));
        ManagedChildProcess::new(Box::new(tree), true)
    }

    fn completed_reader(result: Result<CapturedOutput, OutputCaptureError>) -> OutputReader {
        let (cancellation, token) = IoCancellation::pair().expect("reader cancellation should create");
        OutputReader::new(
            thread::spawn(move || {
                wait_for_cancellation(&token);
                result
            }),
            cancellation,
        )
    }

    fn completed_writer(result: io::Result<()>) -> StdinWriter {
        let (cancellation, token) = IoCancellation::pair().expect("writer cancellation should create");
        StdinWriter::new(
            thread::spawn(move || {
                wait_for_cancellation(&token);
                result
            }),
            cancellation,
        )
    }

    #[cfg(unix)]
    fn wait_for_cancellation(token: &IoCancellationToken) {
        let mut byte = [0_u8; 1];
        loop {
            match (&token.wakeup).read(&mut byte) {
                Ok(0) => thread::yield_now(),
                Ok(_) => return,
                Err(source) if source.kind() == io::ErrorKind::WouldBlock => thread::yield_now(),
                Err(source) => panic!("cancellation wakeup should be readable: {source}"),
            }
        }
    }

    #[cfg(windows)]
    fn wait_for_cancellation(token: &IoCancellationToken) {
        while !token.is_cancelled() {
            thread::yield_now();
        }
    }

    fn successful_reader() -> OutputReader {
        completed_reader(Ok(CapturedOutput::default()))
    }

    fn immediate_successful_reader() -> OutputReader {
        let (cancellation, _token) = IoCancellation::pair().expect("reader cancellation should create");
        OutputReader::new(thread::spawn(|| Ok(CapturedOutput::default())), cancellation)
    }

    fn failing_stdout() -> OutputReader {
        completed_reader(Err(OutputCaptureError::Read {
            source: io::Error::other("stdout read failed"),
            output: CapturedOutput::default(),
        }))
    }

    fn failing_stderr() -> OutputReader {
        completed_reader(Err(OutputCaptureError::Write {
            path: PathBuf::from("stderr.log"),
            source: io::Error::other("stderr write failed"),
            output: CapturedOutput::default(),
        }))
    }

    fn io_with_failures() -> CommandIo {
        CommandIo::new(
            failing_stdout(),
            failing_stderr(),
            Some(completed_writer(Err(io::Error::other("stdin write failed")))),
        )
    }

    fn completed_io_with_cancellation_failures() -> CommandIo {
        let stdout = OutputReader::new(
            thread::spawn(|| {
                Err(OutputCaptureError::Read {
                    source: io::Error::other("stdout read failed"),
                    output: CapturedOutput::default(),
                })
            }),
            IoCancellation::failing("stdout cancellation failed"),
        );
        let stderr = OutputReader::new(
            thread::spawn(|| {
                Err(OutputCaptureError::Write {
                    path: PathBuf::from("stderr.log"),
                    source: io::Error::other("stderr write failed"),
                    output: CapturedOutput::default(),
                })
            }),
            IoCancellation::failing("stderr cancellation failed"),
        );
        let stdin = StdinWriter::new(
            thread::spawn(|| Err(io::Error::other("stdin write failed"))),
            IoCancellation::failing("stdin cancellation failed"),
        );
        let deadline = Instant::now() + Duration::from_secs(1);
        while !(stdout.is_finished() && stderr.is_finished() && stdin.is_finished()) {
            assert!(
                Instant::now() < deadline,
                "failing helpers should finish before finalization"
            );
            thread::yield_now();
        }
        CommandIo::new(stdout, stderr, Some(stdin))
    }

    #[derive(Debug)]
    struct BudgetTripChild {
        inner: Box<dyn ChildWrapper>,
        budget: Arc<TotalOutputBudget>,
        status: ExitStatus,
        tripped: bool,
    }

    impl ChildWrapper for BudgetTripChild {
        fn inner(&self) -> &dyn ChildWrapper {
            self.inner.as_ref()
        }

        fn inner_mut(&mut self) -> &mut dyn ChildWrapper {
            self.inner.as_mut()
        }

        fn into_inner(self: Box<Self>) -> Box<dyn ChildWrapper> {
            self.inner
        }

        fn start_kill(&mut self) -> io::Result<()> {
            self.inner.start_kill()
        }

        fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
            if !self.tripped {
                let mut source = Cursor::new(*b"x");
                let mut buffer = [0; 1];
                self.budget
                    .read_ready(&mut source, &mut buffer, 1, OutputStream::Stdout)?;
                self.tripped = true;
            }
            Ok(Some(self.status))
        }

        fn wait(&mut self) -> io::Result<ExitStatus> {
            self.inner.wait()
        }
    }

    fn running(child: ManagedChildProcess, io: CommandIo) -> RunningCommand {
        let clock = ManualMonotonicClock::new_shared();
        let started_at = clock.now();
        RunningCommand::new(
            "test command".to_owned(),
            child,
            io,
            started_at,
            clock.new_timer(),
            None,
            None,
        )
    }

    fn running_with_budget(
        child: ManagedChildProcess,
        io: CommandIo,
        budget: Arc<TotalOutputBudget>,
    ) -> RunningCommand {
        let clock = ManualMonotonicClock::new_shared();
        let started_at = clock.now();
        RunningCommand::new(
            "test command".to_owned(),
            child,
            io,
            started_at,
            clock.new_timer(),
            None,
            Some(budget),
        )
    }

    fn running_with_budget_and_timer(
        child: ManagedChildProcess,
        io: CommandIo,
        budget: Arc<TotalOutputBudget>,
        timer: Arc<dyn Timer>,
    ) -> RunningCommand {
        let started_at = timer.clock().now();
        RunningCommand::new(
            "test command".to_owned(),
            child,
            io,
            started_at,
            timer,
            None,
            Some(budget),
        )
    }

    #[derive(Debug)]
    struct AuditChildState {
        status: Mutex<Option<ExitStatus>>,
        changed: Condvar,
        events: Mutex<Vec<&'static str>>,
        wait_started: Mutex<Option<mpsc::Sender<()>>>,
    }

    #[derive(Debug)]
    struct AuditChild {
        state: Arc<AuditChildState>,
    }

    impl AuditChild {
        fn new(events: Arc<AuditChildState>) -> Self {
            Self { state: events }
        }

        fn release(&self, status: ExitStatus) {
            *self.state.status.lock().expect("audit child state should lock") = Some(status);
            self.state.changed.notify_all();
        }
    }

    impl ChildWrapper for AuditChild {
        fn inner(&self) -> &dyn ChildWrapper {
            self
        }
        fn inner_mut(&mut self) -> &mut dyn ChildWrapper {
            self
        }
        fn into_inner(self: Box<Self>) -> Box<dyn ChildWrapper> {
            self
        }

        fn start_kill(&mut self) -> io::Result<()> {
            self.state.events.lock().expect("events should lock").push("kill");
            self.release(status(137));
            Ok(())
        }

        fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
            Ok(*self.state.status.lock().expect("audit child state should lock"))
        }

        fn wait(&mut self) -> io::Result<ExitStatus> {
            self.state.events.lock().expect("events should lock").push("wait");
            if let Some(wait_started) = self
                .state
                .wait_started
                .lock()
                .expect("wait-started signal should lock")
                .as_ref()
            {
                let _ = wait_started.send(());
            }
            let mut status = self.state.status.lock().expect("audit child state should lock");
            while status.is_none() {
                status = self.state.changed.wait(status).expect("audit child wait should wake");
            }
            Ok(status.expect("released child has an exit status"))
        }
    }

    struct AuditTimer {
        clock: CountingClock,
        registered: mpsc::Sender<()>,
    }

    impl Timer for AuditTimer {
        fn clock(&self) -> &dyn MonotonicClock {
            &self.clock
        }

        fn at(&self, deadline: MonotonicInstant) -> Result<TimerFuture, TimeError> {
            let _ = self.registered.send(());
            self.clock.inner.new_timer().at(deadline)
        }
    }

    #[cfg(unix)]
    struct FaultInjectedStdout {
        inner: ChildStdout,
        read_failed: mpsc::Sender<()>,
    }

    #[cfg(unix)]
    impl Read for FaultInjectedStdout {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let count = self.inner.read(buffer)?;
            if count > 0 {
                let _ = self.read_failed.send(());
                Err(io::Error::other("injected ready-pipe read failure"))
            } else {
                Ok(0)
            }
        }
    }

    #[cfg(unix)]
    impl CancellableReader for FaultInjectedStdout {
        fn prepare_for_cancellation(&self) -> io::Result<()> {
            self.inner.prepare_for_cancellation()
        }

        fn raw_fd(&self) -> RawFd {
            self.inner.raw_fd()
        }
    }

    fn audit_read_failure_reader(sender: mpsc::Sender<Instant>, events: Arc<AuditChildState>) -> OutputReader {
        let (cancellation, _token) = IoCancellation::pair().expect("reader cancellation should create");
        OutputReader::new(
            thread::spawn(move || {
                events.events.lock().expect("events should lock").push("reader-failed");
                sender.send(Instant::now()).expect("test should receive reader failure");
                Err(OutputCaptureError::Read {
                    source: io::Error::other("audit stdout read failed"),
                    output: CapturedOutput {
                        bytes: b"partial stdout".to_vec(),
                        truncated: false,
                        complete: false,
                    },
                })
            }),
            cancellation,
        )
    }

    fn audit_live_child(state: Arc<AuditChildState>) -> ManagedChildProcess {
        ManagedChildProcess::new(Box::new(AuditChild::new(state)), false)
    }

    #[test]
    fn test_stderr_read_failure_remains_primary_over_stdout_tee_failure_after_termination() {
        let state = audit_state();
        let (stdout_cancel, _) = IoCancellation::pair().expect("stdout cancellation should create");
        let (stderr_cancel, _) = IoCancellation::pair().expect("stderr cancellation should create");
        let stdout = OutputReader::new(
            thread::spawn(|| {
                Err(OutputCaptureError::Write {
                    path: "stdout.log".into(),
                    source: io::Error::other("stdout tee failed first"),
                    output: CapturedOutput {
                        bytes: b"partial stdout".to_vec(),
                        truncated: false,
                        complete: false,
                    },
                })
            }),
            stdout_cancel,
        );
        let stderr = OutputReader::new(
            thread::spawn(|| {
                Err(OutputCaptureError::Read {
                    source: io::Error::other("stderr read triggered termination"),
                    output: CapturedOutput {
                        bytes: b"partial stderr".to_vec(),
                        truncated: false,
                        complete: false,
                    },
                })
            }),
            stderr_cancel,
        );
        while !stdout.is_finished() || !stderr.is_finished() {
            thread::yield_now();
        }
        let clock = ManualMonotonicClock::new_shared();
        let started_at = clock.now();
        let running = RunningCommand::new(
            "cross-stream read failure".to_owned(),
            audit_live_child(Arc::clone(&state)),
            CommandIo::new(stdout, stderr, None),
            started_at,
            clock.new_timer(),
            None,
            None,
        );

        let error = match running.wait_for_completion(None) {
            Err(error) => error,
            Ok(_) => panic!("stderr read failure should terminate the child"),
        };

        assert!(matches!(
            error.reason(),
            CommandErrorReason::ReadOutputFailed {
                stream: OutputStream::Stderr,
                source,
            } if source.to_string() == "stderr read triggered termination"
        ));
        assert!(matches!(
            error.cleanup_failures(),
            [CommandCleanupFailure::StdoutWrite { path, source }]
                if path == std::path::Path::new("stdout.log")
                    && source.to_string() == "stdout tee failed first"
        ));
        let output = error.output().expect("both partial stream captures should remain");
        assert_eq!(output.stdout(), b"partial stdout");
        assert_eq!(output.stderr(), b"partial stderr");
        assert!(!output.stdout_complete());
        assert!(!output.stderr_complete());
    }

    fn audit_state() -> Arc<AuditChildState> {
        Arc::new(AuditChildState {
            status: Mutex::new(None),
            changed: Condvar::new(),
            events: Mutex::new(Vec::new()),
            wait_started: Mutex::new(None),
        })
    }

    #[cfg(unix)]
    #[test]
    fn test_real_child_pipe_read_failure_kills_and_reaps_before_timeout() {
        let mut child = ProcessCommand::new("sh")
            .args(["-c", "printf READY; exec sleep 30"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("real child should start");
        let stdout = child.stdout.take().expect("child stdout should be piped");
        let (read_failed_tx, read_failed_rx) = mpsc::channel();
        let stdout_reader = read_output_stream(
            FaultInjectedStdout {
                inner: stdout,
                read_failed: read_failed_tx,
            },
            OutputCaptureOptions::new(None, None),
        )
        .expect("fault-injected production reader should start");
        let calls = Arc::new(Mutex::new(Vec::new()));
        let child = ManagedChildProcess::new(
            Box::new(ScriptedChild::new("real-child", Box::new(child), Arc::clone(&calls))),
            false,
        );
        let timer: Arc<dyn Timer> = Arc::new(StdTimer::new());
        let started_at = timer.clock().now();
        let running = RunningCommand::new(
            "real pipe read failure".to_owned(),
            child,
            CommandIo::new(stdout_reader, immediate_successful_reader(), None),
            started_at,
            timer,
            None,
            None,
        );
        let (result_tx, result_rx) = mpsc::channel();
        let started = Instant::now();
        let runner = thread::spawn(move || {
            let result = running.wait_for_completion(Some(Duration::from_secs(3)));
            result_tx
                .send((Instant::now(), result))
                .expect("runner result should be observed");
        });

        read_failed_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("real pipe data should reach the injected read failure");
        let prompt_result = result_rx.recv_timeout(Duration::from_secs(2));
        let returned = prompt_result.as_ref().map(|_| ()).is_ok();
        let (returned_at, result) = match prompt_result {
            Ok(result) => result,
            Err(_) => result_rx
                .recv_timeout(Duration::from_secs(4))
                .expect("timeout guard should terminate the child if prompt handling regresses"),
        };
        runner.join().expect("runner thread should join");

        let error = expect_error(result, "pipe read failure should be returned");
        assert_eq!(error.kind(), CommandErrorKind::ReadOutputFailed);
        assert!(returned, "runner should respond before the timeout guard");
        assert!(returned_at.duration_since(started) < Duration::from_secs(2));
        let status = error
            .output()
            .expect("terminated child status should be retained")
            .exit_status();
        assert!(status.signal().is_some(), "the live child should be killed");
        assert!(
            calls
                .lock()
                .expect("child call log should lock")
                .iter()
                .any(|call| call == "real-child.wait"),
            "the terminated child should be reaped"
        );
    }

    #[test]
    fn test_audit_002_read_failure_while_child_alive_with_timeout() {
        let events = audit_state();
        let (failure_tx, failure_rx) = mpsc::channel();
        let (timer_tx, timer_rx) = mpsc::channel();
        let clock = ManualMonotonicClock::new_shared();
        let timer: Arc<dyn Timer> = Arc::new(AuditTimer {
            clock: CountingClock {
                inner: Arc::clone(&clock),
                now_calls: Arc::new(AtomicUsize::new(0)),
            },
            registered: timer_tx,
        });
        let started_at = timer.clock().now();
        let watchdog_child = AuditChild::new(Arc::clone(&events));
        let io = CommandIo::new(
            audit_read_failure_reader(failure_tx, Arc::clone(&events)),
            immediate_successful_reader(),
            None,
        );
        let failure_at = failure_rx.recv_timeout(Duration::from_secs(2));
        let reader_deadline = Instant::now() + Duration::from_secs(2);
        while !io.is_finished() && Instant::now() < reader_deadline {
            thread::yield_now();
        }
        assert!(
            io.is_finished(),
            "reader failure should finish before monitoring starts"
        );
        let failure_at = failure_at.expect("reader should fail");
        let running = RunningCommand::new(
            "audit 002 timeout".to_owned(),
            audit_live_child(Arc::clone(&events)),
            io,
            started_at,
            timer,
            None,
            None,
        );
        let started = Instant::now();
        let (return_tx, return_rx) = mpsc::channel();
        let runner = thread::spawn(move || {
            let result = running.wait_for_completion(Some(Duration::from_secs(5)));
            return_tx
                .send((Instant::now(), result))
                .expect("runner result should be observed");
        });

        let runner_result = return_rx.recv_timeout(Duration::from_secs(2)).ok();
        let watchdog_used = runner_result.is_none();
        if watchdog_used {
            watchdog_child.release(status(0));
            let _ = clock.advance(Duration::from_secs(5));
        }
        let runner_result = runner_result.or_else(|| return_rx.recv_timeout(Duration::from_secs(2)).ok());
        runner.join().expect("runner thread should join");
        let (returned_at, result) = runner_result.expect("runner should finish after timer or watchdog release");
        assert!(
            timer_rx.try_recv().is_err(),
            "reader failure should precede timeout polling"
        );
        let error = expect_error(result, "reader failure should terminate the still-live child");

        events.events.lock().expect("events should lock").push("returned");
        assert_eq!(error.kind(), CommandErrorKind::ReadOutputFailed);
        let capture = error
            .captured_output()
            .expect("timeout should retain partial reader output");
        assert_eq!(capture.stdout(), b"partial stdout");
        assert!(!capture.stdout_complete());
        assert!(returned_at >= failure_at);
        assert!(returned_at.duration_since(started) < Duration::from_secs(2));
        assert!(
            !watchdog_used,
            "controllable timeout timer should release runner without watchdog"
        );
        assert_eq!(
            *events.events.lock().expect("events should lock"),
            ["reader-failed", "kill", "wait", "returned"],
        );
        assert!(error.cleanup_failures().is_empty());
    }

    #[test]
    fn test_audit_002_read_failure_while_child_alive_without_timeout() {
        let events = audit_state();
        let (failure_tx, failure_rx) = mpsc::channel();
        let (wait_started_tx, wait_started_rx) = mpsc::channel();
        let (return_tx, return_rx) = mpsc::channel();
        *events.wait_started.lock().expect("wait-started signal should lock") = Some(wait_started_tx);
        let watchdog_child = AuditChild::new(Arc::clone(&events));
        let running = running(
            audit_live_child(Arc::clone(&events)),
            CommandIo::new(
                audit_read_failure_reader(failure_tx, Arc::clone(&events)),
                immediate_successful_reader(),
                None,
            ),
        );
        let failure_at = failure_rx.recv_timeout(Duration::from_secs(2));
        let started = Instant::now();
        let returned_events = Arc::clone(&events);
        let runner = thread::spawn(move || {
            let result = running.wait_for_completion(None);
            returned_events
                .events
                .lock()
                .expect("events should lock")
                .push("returned");
            return_tx
                .send((Instant::now(), result))
                .expect("runner result should be observed");
        });

        let wait_started = wait_started_rx.recv_timeout(Duration::from_secs(2));
        let early_result = if wait_started.is_ok() {
            return_rx.recv_timeout(Duration::from_secs(2))
        } else {
            Err(mpsc::RecvTimeoutError::Timeout)
        };
        let runner_was_blocked = early_result.is_err();
        if runner_was_blocked {
            events
                .events
                .lock()
                .expect("events should lock")
                .push("watchdog-release");
            watchdog_child.release(status(0));
        }
        let runner_result = early_result
            .ok()
            .or_else(|| return_rx.recv_timeout(Duration::from_secs(2)).ok());
        runner.join().expect("runner thread should join");
        let (returned_at, result) = runner_result.expect("reader failure should stop the runner");
        let failure_at = failure_at.expect("reader should fail");
        assert!(wait_started.is_ok(), "runner should enter child wait");
        let error = expect_error(result, "reader failure should be reported after child exits");

        assert!(returned_at >= failure_at);
        assert!(returned_at.duration_since(started) < Duration::from_secs(2));
        assert_eq!(error.kind(), CommandErrorKind::ReadOutputFailed);
        assert!(
            !runner_was_blocked,
            "reader failure should return without a watchdog release"
        );
        let capture = error
            .captured_output()
            .expect("read failure should retain partial capture");
        assert_eq!(capture.stdout(), b"partial stdout");
        assert!(!capture.stdout_complete());
        assert_eq!(
            *events.events.lock().expect("events should lock"),
            ["reader-failed", "kill", "wait", "returned"],
        );
    }

    #[test]
    fn test_budget_only_timer_live_child_uses_timer() {
        let child =
            ScriptedChild::new("child", raw_child(), Arc::new(Mutex::new(Vec::new()))).try_wait_results([Ok(None)]);
        let (timer, at_calls) = failing_timer();
        let result = running_with_budget_and_timer(
            ManagedChildProcess::new(Box::new(child), true),
            CommandIo::new(successful_reader(), successful_reader(), None),
            Arc::new(TotalOutputBudget::new(10, None, None)),
            timer,
        )
        .wait_for_completion(None);

        let error = expect_error(result, "budget-only monitoring should consult its timer");
        assert_eq!(error.kind(), CommandErrorKind::TimeFailed);
        assert_eq!(at_calls.load_seq_cst(), 1);
    }

    #[test]
    fn test_cancellation_while_waiting_for_io_retains_child_status() {
        let child = ScriptedChild::new("child", raw_child(), Arc::new(Mutex::new(Vec::new())))
            .try_wait_results([Ok(Some(status(0)))]);
        let mut command = running(
            ManagedChildProcess::new(Box::new(child), true),
            CommandIo::new(successful_reader(), successful_reader(), None),
        );
        let cancellation = crate::CommandCancellation::new();
        cancellation.cancel();
        command.cancellation_token = Some(cancellation);

        let result = command.wait_for_io_event(status(0), None);

        assert!(matches!(result, RunEvent::Cancelled { status: Some(value) } if value.success()));
    }

    #[test]
    fn test_active_child_output_budget_precedes_ready_cancellation() {
        let child =
            ScriptedChild::new("child", raw_child(), Arc::new(Mutex::new(Vec::new()))).try_wait_results([Ok(None)]);
        let mut command = running_with_budget(
            ManagedChildProcess::new(Box::new(child), true),
            CommandIo::new(successful_reader(), successful_reader(), None),
            exceeded_total_budget(),
        );
        let cancellation = crate::CommandCancellation::new();
        cancellation.cancel();
        command.cancellation_token = Some(cancellation);

        assert!(matches!(
            command.wait_for_event(None),
            RunEvent::OutputLimitExceeded {
                limit: 1,
                observed: 2,
                status: None
            }
        ));
    }

    #[test]
    fn test_output_budget_stop_terminates_child_and_retains_captured_output() {
        let io = CommandIo::new(
            completed_reader(Ok(CapturedOutput {
                bytes: b"ab".to_vec(),
                truncated: false,
                complete: true,
            })),
            successful_reader(),
            None,
        );
        let result =
            running_with_budget(terminating_child(status(0)), io, exceeded_total_budget()).wait_for_completion(None);

        let error = expect_error(result, "an exceeded output budget should stop the command");
        assert_eq!(error.kind(), CommandErrorKind::OutputLimitExceeded);
        assert!(matches!(
            error.reason(),
            CommandErrorReason::OutputLimitExceeded { limit: 1, observed: 2 }
        ));
        let captured = error
            .captured_output()
            .expect("output collected during cleanup should remain attached to the error");
        assert_eq!(captured.stdout(), b"ab");
        assert!(captured.stdout_complete());
    }

    #[cfg(feature = "async")]
    #[test]
    fn test_session_output_budget_stops_child_and_post_exit_io_monitoring() {
        let channels = SessionChannels::with_policy(SessionStreamPolicy::TerminateAfterBytes(1));
        let bridge: Arc<dyn SessionBridge> = channels.bridge.clone();
        bridge
            .write_stdout(b"ab")
            .expect("session bridge should record bytes against its budget");

        let child = ScriptedChild::new("child", raw_child(), Arc::new(Mutex::new(Vec::new())))
            .try_wait_results([Ok(Some(status(0)))]);
        let clock = ManualMonotonicClock::new_shared();
        let started_at = clock.now();
        let mut running = RunningCommand::new_with_reaper(
            "session output budget".to_owned(),
            ManagedChildProcess::new(Box::new(child), false),
            CommandIo::new(successful_reader(), successful_reader(), None),
            started_at,
            clock.new_timer(),
            RunningCommandResources {
                cancellation_token: None,
                operation_cancellation_token: None,
                start_gate: None,
                total_budget: None,
                capacity_lease: None,
                reaper_observer: None,
                session_bridge: Some(Arc::clone(&bridge)),
                operation_context: None,
            },
        );

        assert!(matches!(
            running.wait_for_event(None),
            RunEvent::OutputLimitExceeded {
                limit: 1,
                observed: 2,
                status: Some(value),
            } if value.success()
        ));
        let cleanup_failures = running.io.cancel_and_join(&running.command_text);
        assert!(cleanup_failures.is_empty());

        // A fresh bridge isolates the post-exit phase and keeps the readers
        // blocked until the event has been selected.
        let channels = SessionChannels::with_policy(SessionStreamPolicy::TerminateAfterBytes(1));
        let bridge: Arc<dyn SessionBridge> = channels.bridge.clone();
        bridge
            .write_stderr(b"ab")
            .expect("session bridge should record stderr against the shared budget");
        let clock = ManualMonotonicClock::new_shared();
        let started_at = clock.now();
        let mut running = RunningCommand::new_with_reaper(
            "post-exit session output budget".to_owned(),
            terminating_child(status(0)),
            CommandIo::new(successful_reader(), successful_reader(), None),
            started_at,
            clock.new_timer(),
            RunningCommandResources {
                cancellation_token: None,
                operation_cancellation_token: None,
                start_gate: None,
                total_budget: None,
                capacity_lease: None,
                reaper_observer: None,
                session_bridge: Some(bridge),
                operation_context: None,
            },
        );
        assert!(matches!(
            running.wait_for_io_event(status(0), None),
            RunEvent::OutputLimitExceeded {
                limit: 1,
                observed: 2,
                status: Some(value),
            } if value.success()
        ));
        let cleanup_failures = running.io.cancel_and_join(&running.command_text);
        assert!(cleanup_failures.is_empty());
    }

    #[test]
    fn test_output_budget_exceeded_as_readers_finish_is_reported_after_join() {
        let budget = Arc::new(TotalOutputBudget::new(0, None, None));
        let mut input = Cursor::new(b"sentinel");
        let mut byte = [0_u8; 1];
        budget
            .read_ready(&mut input, &mut byte, 1, OutputStream::Stdout)
            .expect("the sentinel byte should be charged to the output budget");
        assert_eq!(budget.exceeded(), Some((0, 1)));

        let clock = ManualMonotonicClock::new_shared();
        let started_at = clock.now();
        let io = CommandIo::new(immediate_successful_reader(), immediate_successful_reader(), None);
        while !io.is_finished() {
            thread::yield_now();
        }
        let mut running = RunningCommand::new_with_reaper(
            "post-join output budget".to_owned(),
            terminating_child(status(0)),
            io,
            started_at,
            clock.new_timer(),
            RunningCommandResources {
                cancellation_token: None,
                operation_cancellation_token: None,
                start_gate: None,
                total_budget: Some(budget),
                capacity_lease: None,
                reaper_observer: None,
                session_bridge: None,
                operation_context: None,
            },
        );

        assert!(matches!(
            running.wait_for_io_event(status(0), None),
            RunEvent::OutputLimitExceeded {
                limit: 0,
                observed: 1,
                status: Some(value),
            } if value.success()
        ));
        assert!(running.io.cancel_and_join(&running.command_text).is_empty());
    }

    #[test]
    fn test_post_try_wait_budget_crossing_precedes_cached_read_failure() {
        let budget = Arc::new(TotalOutputBudget::new(0, None, None));
        let child = BudgetTripChild {
            inner: raw_child(),
            budget: Arc::clone(&budget),
            status: status(0),
            tripped: false,
        };
        let command = running_with_budget(
            ManagedChildProcess::new(Box::new(child), false),
            CommandIo::new(failing_stdout(), successful_reader(), None),
            budget,
        );

        let error = expect_error(
            command.wait_for_completion(None),
            "post-exit budget crossing should remain the primary error",
        );

        assert_eq!(error.kind(), CommandErrorKind::OutputLimitExceeded);
        assert!(matches!(
            error.reason(),
            CommandErrorReason::OutputLimitExceeded { limit: 0, observed: 1 }
        ));
    }

    #[test]
    fn test_exited_child_precedes_ready_cancellation() {
        let child = ScriptedChild::new("child", raw_child(), Arc::new(Mutex::new(Vec::new())))
            .try_wait_results([Ok(Some(status(7)))]);
        let mut command = running(
            ManagedChildProcess::new(Box::new(child), true),
            CommandIo::new(successful_reader(), successful_reader(), None),
        );
        let cancellation = crate::CommandCancellation::new();
        cancellation.cancel();
        command.cancellation_token = Some(cancellation);

        assert!(matches!(command.wait_for_event(None), RunEvent::Exited(value) if value.code() == Some(7)));
    }

    #[test]
    fn test_managed_external_cancellation_between_observation_and_check_is_reobserved() {
        for status in [None, Some(status(0))] {
            let external = crate::CommandCancellation::new();
            let gate = Arc::new(StartGate::default());
            gate.attach_external_cancellation(Some(external.clone()));
            let child = ScriptedChild::new("child", raw_child(), Arc::new(Mutex::new(Vec::new())))
                .try_wait_results([Ok(status)]);
            let clock = ManualMonotonicClock::new_shared();
            let timer: Arc<dyn Timer> = Arc::new(ReadyCountingTimer {
                clock: CountingClock {
                    inner: Arc::clone(&clock),
                    now_calls: Arc::new(AtomicUsize::new(0)),
                },
                at_calls: Arc::new(AtomicUsize::new(0)),
            });
            let mut running = RunningCommand::new_with_reaper(
                "managed cancellation race".to_owned(),
                ManagedChildProcess::new(Box::new(child), false),
                CommandIo::new(successful_reader(), successful_reader(), None),
                clock.now(),
                timer,
                RunningCommandResources {
                    cancellation_token: Some(external.clone()),
                    operation_cancellation_token: None,
                    start_gate: Some(Arc::clone(&gate)),
                    total_budget: None,
                    capacity_lease: None,
                    reaper_observer: None,
                    session_bridge: None,
                    operation_context: None,
                },
            );
            let cancellation = external.clone();
            running.after_gate_observation = Some(Box::new(move || cancellation.cancel()));

            if status.is_some() {
                let error = expect_error(
                    running.wait_for_completion(None),
                    "external cancellation during pending helper I/O should stop the command",
                );
                assert_eq!(error.kind(), CommandErrorKind::Cancelled);
                assert!(matches!(
                    error.output().map(|output| output.exit_status()),
                    Some(value) if value.success()
                ));
                assert_eq!(gate.stop_reason(), Some(qubit_operation::StopReason::UserCancelled));
                continue;
            }

            let mut timeout_poll_count = 0;

            assert!(
                running
                    .check_cancellation_and_wait(status, None, &mut timeout_poll_count)
                    .is_ok(),
                "a token not seen by this gate observation must wait for the next poll"
            );
            assert_eq!(gate.stop_reason(), None);

            running.after_gate_observation = None;
            assert!(matches!(
                running.check_cancellation_and_wait(status, None, &mut timeout_poll_count),
                Err(RunEvent::Cancelled { .. })
            ));
            assert_eq!(gate.stop_reason(), Some(qubit_operation::StopReason::UserCancelled));
        }
    }

    #[test]
    fn test_exited_child_reader_failure_preserves_status_and_partial_output() {
        let child = ScriptedChild::new("child", raw_child(), Arc::new(Mutex::new(Vec::new())))
            .try_wait_results([Ok(Some(status(0)))])
            .wait_status(status(0));
        let (cancellation, _token) = IoCancellation::pair().expect("reader cancellation should create");
        let stdout = OutputReader::new(
            thread::spawn(|| {
                Err(OutputCaptureError::Read {
                    source: io::Error::other("stdout read failed"),
                    output: CapturedOutput {
                        bytes: b"partial stdout".to_vec(),
                        truncated: false,
                        complete: false,
                    },
                })
            }),
            cancellation,
        );
        let command = running(
            ManagedChildProcess::new(Box::new(child), false),
            CommandIo::new(stdout, immediate_successful_reader(), None),
        );

        let error = expect_error(
            command.wait_for_completion(None),
            "reader failure after child exit should remain observable",
        );

        assert_eq!(error.kind(), CommandErrorKind::ReadOutputFailed);
        assert!(error.output().is_some_and(|output| output.exit_status().success()));
        let captured = error
            .captured_output()
            .expect("the failed reader should retain its partial capture");
        assert_eq!(captured.stdout(), b"partial stdout");
        assert!(!captured.stdout_complete());
    }

    #[test]
    fn test_child_poll_failure_is_reported_as_wait_failure() {
        let child = ScriptedChild::new("child", raw_child(), Arc::new(Mutex::new(Vec::new())))
            .try_wait_results([Err(io::Error::other("injected child poll failure"))]);
        let command = running(
            ManagedChildProcess::new(Box::new(child), false),
            CommandIo::new(successful_reader(), successful_reader(), None),
        );

        let error = expect_error(
            command.wait_for_completion(None),
            "a child polling error should end command monitoring",
        );

        assert_eq!(error.kind(), CommandErrorKind::WaitFailed);
        assert!(matches!(error.reason(), CommandErrorReason::WaitFailed { .. }));
    }

    #[test]
    fn test_post_exit_io_timeout_uses_original_started_at() {
        let clock = ManualMonotonicClock::new_shared();
        let started_at = clock.now();
        let timer = clock.new_timer();
        clock
            .advance(Duration::from_secs(2))
            .expect("manual time should advance");
        let child = ScriptedChild::new("child", raw_child(), Arc::new(Mutex::new(Vec::new())));
        let mut command = RunningCommand::new(
            "test command".to_owned(),
            ManagedChildProcess::new(Box::new(child), true),
            CommandIo::new(successful_reader(), successful_reader(), None),
            started_at,
            timer,
            None,
            None,
        );

        assert!(matches!(
            command.wait_for_io_event(status(0), Some(Duration::from_secs(1))),
            RunEvent::TimedOut { timeout, status: Some(value) }
                if timeout == Duration::from_secs(1) && value.success()
        ));
    }

    #[test]
    fn test_no_timeout_monitor_does_not_sample_elapsed_time() {
        let child = ScriptedChild::new("child", raw_child(), Arc::new(Mutex::new(Vec::new())))
            .try_wait_results([Ok(None), Ok(Some(status(0)))]);
        let clock = CountingClock {
            inner: ManualMonotonicClock::new_shared(),
            now_calls: Arc::new(AtomicUsize::new(0)),
        };
        let now_calls = Arc::clone(&clock.now_calls);
        let at_calls = Arc::new(AtomicUsize::new(0));
        let timer: Arc<dyn Timer> = Arc::new(ReadyCountingTimer {
            clock,
            at_calls: Arc::clone(&at_calls),
        });
        let started_at = timer.clock().now();
        let samples_before_wait = now_calls.load_seq_cst();
        let mut command = RunningCommand::new(
            "test command".to_owned(),
            ManagedChildProcess::new(Box::new(child), true),
            CommandIo::new(successful_reader(), successful_reader(), None),
            started_at,
            timer,
            Some(crate::CommandCancellation::new()),
            None,
        );

        assert!(matches!(command.wait_for_event(None), RunEvent::Exited(value) if value.success()));
        assert_eq!(at_calls.load_seq_cst(), 1);
        assert_eq!(now_calls.load_seq_cst(), samples_before_wait + 1);
    }

    #[test]
    fn test_timeout_monitor_clock_domain_failure_cleans_up_resources() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let child = ScriptedChild::new("child", raw_child(), Arc::clone(&calls)).try_wait_results([Ok(None)]);
        let started_clock = ManualMonotonicClock::new_shared();
        let timer_clock = ManualMonotonicClock::new_shared();
        let releases = Arc::new(AtomicUsize::new(0));
        let released = Arc::clone(&releases);

        let result = RunningCommand::new_with_reaper(
            "clock domain failure".to_owned(),
            ManagedChildProcess::new(Box::new(child), true),
            CommandIo::new(successful_reader(), successful_reader(), None),
            started_clock.now(),
            timer_clock.new_timer(),
            RunningCommandResources {
                cancellation_token: None,
                operation_cancellation_token: None,
                start_gate: None,
                total_budget: None,
                capacity_lease: Some(ReservationLease::new(move || {
                    released.seq_cst().fetch_add(1);
                })),
                reaper_observer: None,
                session_bridge: None,
                operation_context: None,
            },
        )
        .wait_for_completion(Some(Duration::from_secs(1)));

        let error = expect_error(result, "a foreign timer clock should fail timeout monitoring");
        assert_eq!(error.kind(), CommandErrorKind::TimeFailed);
        assert!(matches!(
            error.reason(),
            CommandErrorReason::TimeFailed {
                source: TimeError::ClockDomainMismatch { .. }
            }
        ));
        assert!(error.output().is_none());
        assert!(error.cleanup_failures().is_empty());
        assert_eq!(releases.load_seq_cst(), 1);
        assert!(calls.lock().unwrap().iter().any(|call| call == "child.kill"));
    }

    #[test]
    fn test_budget_only_timer_after_exit_uses_timer() {
        let child = ScriptedChild::new("child", raw_child(), Arc::new(Mutex::new(Vec::new())))
            .try_wait_results([Ok(Some(status(0)))]);
        let budget = Arc::new(TotalOutputBudget::new(10, None, None));
        let (reader, _release) = blocked_budget_reader(Arc::clone(&budget));
        let (timer, at_calls) = failing_timer();
        let result = running_with_budget_and_timer(
            ManagedChildProcess::new(Box::new(child), true),
            CommandIo::new(reader, joined_stderr_reader(), None),
            budget,
            timer,
        )
        .wait_for_completion(None);

        let error = expect_error(result, "budget-only helper monitoring should consult its timer");
        assert_eq!(error.kind(), CommandErrorKind::TimeFailed);
        assert_eq!(at_calls.load_seq_cst(), 1);
    }

    fn exceeded_total_budget() -> Arc<TotalOutputBudget> {
        let budget = Arc::new(TotalOutputBudget::new(1, Some(2), Some(2)));
        let mut reader = Cursor::new(b"ab");
        let mut buffer = [0_u8; 8];
        let ready_capacity = buffer.len();
        assert_eq!(
            budget
                .read_ready(&mut reader, &mut buffer, ready_capacity, crate::OutputStream::Stdout)
                .expect("scripted ready bytes should be read"),
            2,
        );
        assert_eq!(budget.exceeded(), Some((1, 2)));
        budget
    }

    fn budget_with_stdout(limit: u64, maximum: Option<usize>, bytes: &[u8]) -> Arc<TotalOutputBudget> {
        let budget = Arc::new(TotalOutputBudget::new(limit, maximum, Some(16)));
        let mut reader = Cursor::new(bytes);
        let mut buffer = [0_u8; 32];
        let ready_capacity = buffer.len();
        budget
            .read_ready(&mut reader, &mut buffer, ready_capacity, crate::OutputStream::Stdout)
            .expect("scripted ready bytes should be read");
        budget
    }

    struct HelperRelease {
        release: Arc<AtomicBool>,
        worker_lifetime: Weak<AtomicBool>,
    }

    impl Drop for HelperRelease {
        fn drop(&mut self) {
            self.release.store(true);
            while self.worker_lifetime.upgrade().is_some() {
                thread::yield_now();
            }
        }
    }

    fn blocked_budget_reader(budget: Arc<TotalOutputBudget>) -> (OutputReader, HelperRelease) {
        let release = Arc::new(AtomicBool::new(false));
        let started = Arc::new(AtomicBool::new(false));
        let worker_lifetime = Arc::new(AtomicBool::new(false));
        let worker_release = Arc::clone(&release);
        let worker_started = Arc::clone(&started);
        let worker_lifetime_ref = Arc::clone(&worker_lifetime);
        let join = thread::spawn(move || {
            let _worker_lifetime_ref = worker_lifetime_ref;
            worker_started.store(true);
            while !worker_release.load() {
                thread::yield_now();
            }
            Ok(CapturedOutput {
                bytes: b"late bytes".to_vec(),
                truncated: false,
                complete: true,
            })
        });
        while !started.load() {
            thread::yield_now();
        }
        (
            OutputReader::new_with_budget(
                join,
                IoCancellation::failing("stdout cancellation failed"),
                budget,
                crate::OutputStream::Stdout,
            ),
            HelperRelease {
                release,
                worker_lifetime: Arc::downgrade(&worker_lifetime),
            },
        )
    }

    fn blocked_unbudgeted_reader() -> (OutputReader, HelperRelease) {
        let release = Arc::new(AtomicBool::new(false));
        let started = Arc::new(AtomicBool::new(false));
        let worker_lifetime = Arc::new(AtomicBool::new(false));
        let worker_release = Arc::clone(&release);
        let worker_started = Arc::clone(&started);
        let worker_lifetime_ref = Arc::clone(&worker_lifetime);
        let join = thread::spawn(move || {
            let _worker_lifetime_ref = worker_lifetime_ref;
            worker_started.store(true);
            while !worker_release.load() {
                thread::yield_now();
            }
            Ok(CapturedOutput::default())
        });
        while !started.load() {
            thread::yield_now();
        }
        (
            OutputReader::new(join, IoCancellation::failing("stdout cancellation failed")),
            HelperRelease {
                release,
                worker_lifetime: Arc::downgrade(&worker_lifetime),
            },
        )
    }

    fn joined_stderr_reader() -> OutputReader {
        finished_reader(OutputReader::new(
            thread::spawn(|| {
                Ok(CapturedOutput {
                    bytes: b"joined stderr".to_vec(),
                    truncated: false,
                    complete: true,
                })
            }),
            IoCancellation::failing("stderr cancellation failed"),
        ))
    }

    fn joined_budget_reader(budget: Arc<TotalOutputBudget>) -> OutputReader {
        finished_reader(OutputReader::new_with_budget(
            thread::spawn(|| {
                Ok(CapturedOutput {
                    bytes: b"worker bytes must not replace budget ownership".to_vec(),
                    truncated: false,
                    complete: true,
                })
            }),
            IoCancellation::failing("stdout cancellation failed"),
            budget,
            crate::OutputStream::Stdout,
        ))
    }

    fn finished_reader(reader: OutputReader) -> OutputReader {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !reader.is_finished() {
            assert!(Instant::now() < deadline, "fixture reader should finish");
            thread::yield_now();
        }
        reader
    }

    fn assert_detached_budget_snapshot(
        event: RunEvent,
        budget: Arc<TotalOutputBudget>,
        expected_kind: CommandErrorKind,
        expected_stdout: &[u8],
        expected_truncated: bool,
    ) {
        let (stdout, _release) = blocked_budget_reader(Arc::clone(&budget));
        let error = expect_error(
            running_with_budget(
                terminating_child(status(0)),
                CommandIo::new(stdout, joined_stderr_reader(), None),
                budget,
            )
            .resolve_event(event, None),
            "stop reason should remain an error after helper cleanup",
        );
        assert_eq!(error.kind(), expected_kind);
        let captured = error.captured_output().expect("stop reason should retain output");
        assert_eq!(captured.stdout(), expected_stdout);
        assert!(!captured.stdout_complete());
        assert_eq!(captured.stdout_truncated(), expected_truncated);
        assert_eq!(captured.stderr(), b"joined stderr");
        assert!(captured.stderr_complete());
        assert!(
            error
                .cleanup_failures()
                .iter()
                .any(|failure| matches!(failure, CommandCleanupFailure::StdoutCancellation { .. })),
            "failed cancellation must remain in cleanup failures"
        );
    }

    #[test]
    fn test_unjoined_budget_snapshot_is_retained_for_output_limit() {
        assert_detached_budget_snapshot(
            RunEvent::OutputLimitExceeded {
                limit: 1,
                observed: 2,
                status: None,
            },
            budget_with_stdout(1, Some(1), b"ab"),
            CommandErrorKind::OutputLimitExceeded,
            b"a",
            true,
        );
    }

    #[test]
    fn test_unjoined_budget_snapshot_is_retained_for_timeout() {
        assert_detached_budget_snapshot(
            RunEvent::TimedOut {
                timeout: Duration::from_secs(2),
                status: None,
            },
            budget_with_stdout(100, Some(2), b"abc"),
            CommandErrorKind::TimedOut,
            b"ab",
            true,
        );
    }

    #[test]
    fn test_unjoined_budget_snapshot_is_retained_for_cancellation() {
        assert_detached_budget_snapshot(
            RunEvent::Cancelled { status: None },
            budget_with_stdout(100, Some(2), b"abc"),
            CommandErrorKind::Cancelled,
            b"ab",
            true,
        );
    }

    #[test]
    fn test_unjoined_budget_snapshot_preserves_zero_retention_metadata() {
        assert_detached_budget_snapshot(
            RunEvent::TimedOut {
                timeout: Duration::from_secs(2),
                status: None,
            },
            budget_with_stdout(100, Some(0), b"a"),
            CommandErrorKind::TimedOut,
            b"",
            true,
        );
    }

    #[test]
    fn test_joined_budget_output_is_transferred_once_without_detached_snapshot() {
        let budget = budget_with_stdout(1, Some(1), b"ab");
        let error = expect_error(
            running_with_budget(
                terminating_child(status(0)),
                CommandIo::new(joined_budget_reader(Arc::clone(&budget)), joined_stderr_reader(), None),
                Arc::clone(&budget),
            )
            .resolve_event(
                RunEvent::OutputLimitExceeded {
                    limit: 1,
                    observed: 2,
                    status: None,
                },
                None,
            ),
            "output budget violation should remain primary after joined collection",
        );
        assert_eq!(error.kind(), CommandErrorKind::OutputLimitExceeded);
        let captured = error.captured_output().expect("budget error should retain output");
        assert_eq!(captured.stdout(), b"a");
        assert!(captured.stdout_truncated());
        assert!(!captured.stdout_complete());
        assert!(
            budget.captured_output().stdout().is_empty(),
            "joining should transfer the budget prefix exactly once"
        );
        assert_eq!(captured.stderr(), b"joined stderr");
    }

    #[test]
    fn test_unjoined_reader_without_budget_keeps_empty_incomplete_output() {
        let (stdout, _release) = blocked_unbudgeted_reader();
        let error = expect_error(
            running(
                terminating_child(status(0)),
                CommandIo::new(stdout, joined_stderr_reader(), None),
            )
            .resolve_event(
                RunEvent::TimedOut {
                    timeout: Duration::from_secs(2),
                    status: None,
                },
                None,
            ),
            "timeout should remain primary without a budgeted reader",
        );
        let captured = error.captured_output().expect("timeout should retain output metadata");
        assert!(captured.stdout().is_empty());
        assert!(!captured.stdout_complete());
        assert_eq!(captured.stderr(), b"joined stderr");
        assert!(captured.stderr_complete());
    }

    fn termination_failure_child() -> ManagedChildProcess {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let direct = ScriptedChild::new("child", raw_child(), Arc::clone(&calls))
            .kill_error(io::Error::other("child termination failed"))
            .try_wait_results((0..9).map(|_| Ok(None)));
        let tree = ScriptedChild::new("tree", Box::new(direct), calls)
            .kill_error(io::Error::other("tree termination failed"))
            .try_wait_results((0..8).map(|_| Ok(None)));
        ManagedChildProcess::new(Box::new(tree), true)
    }

    #[test]
    fn test_known_exit_detached_helper_keeps_managed_lease_until_join() {
        use std::sync::mpsc::RecvTimeoutError;
        use std::sync::mpsc::TryRecvError;
        use std::time::Duration;

        use qubit_atomic::atomic::primitive::AtomicUsize;

        use crate::execution::backend::ReaperObserver;
        use crate::execution::contracts::ReservationLease;

        let calls = Arc::new(Mutex::new(Vec::new()));
        let child = ScriptedChild::new("child", raw_child(), Arc::clone(&calls)).wait_status(status(0));
        let releases = Arc::new(AtomicUsize::new(0));
        let released = Arc::clone(&releases);
        let lease = ReservationLease::new(move || {
            released.seq_cst().fetch_add(1);
        });
        let (observer, completed) = ReaperObserver::pair();
        let started = ManualMonotonicClock::new_shared();
        let timer = ManualMonotonicClock::new_shared();
        let (stdout, reader_release) = blocked_unbudgeted_reader();
        let writer_release = Arc::clone(&reader_release.release);
        let writer_lifetime = Arc::new(AtomicBool::new(false));
        let writer_lifetime_ref = Arc::clone(&writer_lifetime);
        let stdin = StdinWriter::new(
            thread::spawn(move || {
                let _writer_lifetime_ref = writer_lifetime_ref;
                while !writer_release.load() {
                    thread::yield_now();
                }
                Ok(())
            }),
            IoCancellation::failing("stdin cancellation failed"),
        );
        let command = RunningCommand::new_with_reaper(
            "known exit reaper test".to_owned(),
            ManagedChildProcess::new(Box::new(child), true),
            CommandIo::new(stdout, joined_stderr_reader(), Some(stdin)),
            started.now(),
            timer.new_timer(),
            RunningCommandResources {
                cancellation_token: None,
                operation_cancellation_token: None,
                start_gate: None,
                total_budget: None,
                capacity_lease: Some(lease),
                reaper_observer: Some(observer.clone()),
                session_bridge: None,
                operation_context: None,
            },
        );

        let error = expect_error(
            command.resolve_event(
                RunEvent::Cancelled {
                    status: Some(status(0)),
                },
                None,
            ),
            "cancellation should retain its primary result while detached cleanup continues",
        );
        assert_eq!(error.kind(), CommandErrorKind::Cancelled);
        assert!(observer.is_pending());
        assert_eq!(releases.load_seq_cst(), 0, "lease must remain held before helper join");
        assert_eq!(completed.try_recv(), Err(TryRecvError::Empty));
        assert!(
            error
                .cleanup_failures()
                .iter()
                .any(|failure| matches!(failure, CommandCleanupFailure::StdoutCancellation { .. }))
        );
        assert!(
            error
                .cleanup_failures()
                .iter()
                .any(|failure| matches!(failure, CommandCleanupFailure::StdinCancellation { .. }))
        );

        reader_release.release.store(true);
        completed
            .recv_timeout(Duration::from_secs(3))
            .expect("reaper should join the released helper and complete settlement");
        assert_eq!(
            releases.load_seq_cst(),
            1,
            "lease should be released exactly once after join"
        );
        assert!(observer.is_complete());
        assert!(
            matches!(
                completed.recv_timeout(Duration::from_millis(10)),
                Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected)
            ),
            "ownership should complete once"
        );
        assert!(
            !calls.lock().unwrap().iter().any(|call| call == "child.wait"),
            "known-exited cleanup must not wait on the child again"
        );
    }

    #[test]
    fn test_termination_uncertainty_hands_child_helpers_and_capacity_to_reaper() {
        use std::time::Duration;

        use qubit_atomic::atomic::primitive::AtomicUsize;

        use crate::execution::backend::ReaperObserver;
        use crate::execution::contracts::ReservationLease;

        let calls = Arc::new(Mutex::new(Vec::new()));
        let direct = ScriptedChild::new("child", raw_child(), Arc::clone(&calls))
            .kill_error(io::Error::other("first direct kill denied"))
            .try_wait_results((0..9).map(|_| Ok(None)))
            .wait_status(status(0));
        let tree = ScriptedChild::new("tree", Box::new(direct), calls)
            .kill_error(io::Error::other("first tree kill denied"))
            .try_wait_results((0..8).map(|_| Ok(None)))
            .wait_status(status(0));
        let releases = Arc::new(AtomicUsize::new(0));
        let released = Arc::clone(&releases);
        let lease = ReservationLease::new(move || {
            released.seq_cst().fetch_add(1);
        });
        let (observer, completed) = ReaperObserver::pair();
        let started = ManualMonotonicClock::new_shared();
        let timer = ManualMonotonicClock::new_shared();
        let (stdout, reader_release) = blocked_unbudgeted_reader();
        let command = RunningCommand::new_with_reaper(
            "reaper test".to_owned(),
            ManagedChildProcess::new(Box::new(tree), true),
            CommandIo::new(stdout, joined_stderr_reader(), None),
            started.now(),
            timer.new_timer(),
            RunningCommandResources {
                cancellation_token: None,
                operation_cancellation_token: None,
                start_gate: None,
                total_budget: None,
                capacity_lease: Some(lease),
                reaper_observer: Some(observer.clone()),
                session_bridge: None,
                operation_context: None,
            },
        );
        let error = match command.resolve_event(RunEvent::Cancelled { status: None }, None) {
            Ok(_) => panic!("stop remains an error while the reaper completes cleanup"),
            Err(error) => error,
        };
        assert_eq!(error.kind(), CommandErrorKind::Cancelled);
        assert!(observer.is_pending());
        // Keep the reaper from finishing its I/O join until the lease-retention
        // assertion is observed. `mark_pending` precedes asynchronous cleanup.
        assert_eq!(releases.load_seq_cst(), 0);
        reader_release.release.store(true);
        completed
            .recv_timeout(Duration::from_secs(3))
            .expect("reaper should finish the transferred owner");
        assert_eq!(releases.load_seq_cst(), 1);
    }

    #[test]
    fn test_uncertain_termination_keeps_output_limit_primary_and_budget_snapshot() {
        use std::time::Duration;

        use qubit_atomic::atomic::primitive::AtomicUsize;

        use crate::execution::backend::ReaperObserver;
        use crate::execution::contracts::ReservationLease;

        let budget = budget_with_stdout(1, Some(1), b"ab");
        let (stdout, reader_release) = blocked_budget_reader(Arc::clone(&budget));
        let releases = Arc::new(AtomicUsize::new(0));
        let released = Arc::clone(&releases);
        let lease = ReservationLease::new(move || {
            released.seq_cst().fetch_add(1);
        });
        let (observer, completed) = ReaperObserver::pair();
        let started = ManualMonotonicClock::new_shared();
        let timer = ManualMonotonicClock::new_shared();
        let command = RunningCommand::new_with_reaper(
            "output limit reaper test".to_owned(),
            termination_failure_child(),
            CommandIo::new(stdout, joined_stderr_reader(), None),
            started.now(),
            timer.new_timer(),
            RunningCommandResources {
                cancellation_token: None,
                operation_cancellation_token: None,
                start_gate: None,
                total_budget: Some(budget),
                capacity_lease: Some(lease),
                reaper_observer: Some(observer.clone()),
                session_bridge: None,
                operation_context: None,
            },
        );

        let error = expect_error(
            command.resolve_event(
                RunEvent::OutputLimitExceeded {
                    limit: 1,
                    observed: 2,
                    status: None,
                },
                None,
            ),
            "uncertain termination must preserve the output limit failure",
        );
        assert_eq!(error.kind(), CommandErrorKind::OutputLimitExceeded);
        assert!(matches!(
            error.reason(),
            CommandErrorReason::OutputLimitExceeded { limit: 1, observed: 2 }
        ));
        let captured = error
            .captured_output()
            .expect("the budget snapshot must survive handoff");
        assert_eq!(captured.stdout(), b"a");
        assert!(captured.stdout_truncated());
        assert!(!captured.stdout_complete());
        assert!(observer.is_pending());
        assert_eq!(releases.load_seq_cst(), 0);

        reader_release.release.store(true);
        completed
            .recv_timeout(Duration::from_secs(3))
            .expect("reaper should finish helper cleanup and release the lease");
        assert!(observer.is_complete());
        assert_eq!(releases.load_seq_cst(), 1);
    }

    #[test]
    fn test_reaper_retries_uncertain_tree_termination_before_releasing_lease() {
        use crate::execution::backend::ReaperObserver;

        let calls = Arc::new(Mutex::new(Vec::new()));
        let direct = ScriptedChild::new("child", raw_child(), Arc::clone(&calls))
            .kill_error(io::Error::other("initial direct-child termination denied"))
            .try_wait_results([Ok(None)]);
        let child = ScriptedChild::new("tree", Box::new(direct), Arc::clone(&calls))
            .kill_error(io::Error::other("initial tree termination denied"))
            .kill_error(io::Error::other("reaper retry termination denied"))
            .try_wait_results((0..17).map(|_| Ok(None)))
            .wait_error(io::Error::other("reaper wait should retry"))
            .wait_status(status(0));
        let releases = Arc::new(AtomicUsize::new(0));
        let release_counter = Arc::clone(&releases);
        let lease = ReservationLease::new(move || {
            release_counter.seq_cst().fetch_add(1);
        });
        let (observer, completed) = ReaperObserver::pair();
        let clock = ManualMonotonicClock::new_shared();
        let (stdout, reader_release) = blocked_unbudgeted_reader();
        let command = RunningCommand::new_with_reaper(
            "reaper retry test".to_owned(),
            ManagedChildProcess::new(Box::new(child), true),
            CommandIo::new(stdout, joined_stderr_reader(), None),
            clock.now(),
            clock.new_timer(),
            RunningCommandResources {
                cancellation_token: None,
                operation_cancellation_token: None,
                start_gate: None,
                total_budget: None,
                capacity_lease: Some(lease),
                reaper_observer: Some(observer.clone()),
                session_bridge: None,
                operation_context: None,
            },
        );

        let error = expect_error(
            command.resolve_event(RunEvent::Cancelled { status: None }, None),
            "uncertain termination should transfer cleanup to the reaper",
        );
        assert_eq!(error.kind(), CommandErrorKind::Cancelled);
        assert!(observer.is_pending());
        assert_eq!(releases.load_seq_cst(), 0);

        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let retry_wait_started = calls
                .lock()
                .expect("child calls should lock")
                .iter()
                .filter(|call| call.as_str() == "tree.wait")
                .count()
                > 0;
            if retry_wait_started {
                break;
            }
            assert!(Instant::now() < deadline, "reaper should reach its first wait retry");
            thread::yield_now();
        }
        assert_eq!(releases.load_seq_cst(), 0);
        reader_release.release.store(true);
        completed
            .recv_timeout(Duration::from_secs(3))
            .expect("reaper should finish cleanup after a later successful attempt");
        let calls = calls.lock().expect("child calls should lock");
        let lifecycle_calls = calls
            .iter()
            .filter(|call| matches!(call.as_str(), "tree.kill" | "child.kill" | "tree.wait"))
            .map(String::as_str)
            .collect::<Vec<_>>();
        assert_eq!(
            lifecycle_calls,
            [
                "tree.kill",
                "child.kill",
                "tree.kill",
                "child.kill",
                "tree.wait",
                "tree.kill",
                "tree.wait"
            ]
        );
        assert_eq!(releases.load_seq_cst(), 1);
    }

    fn running_with_elapsed_failure(child: ManagedChildProcess, io: CommandIo) -> RunningCommand {
        let started_clock = ManualMonotonicClock::new_shared();
        let timer_clock = ManualMonotonicClock::new_shared();
        RunningCommand::new(
            "test command".to_owned(),
            child,
            io,
            started_clock.now(),
            timer_clock.new_timer(),
            None,
            None,
        )
    }

    fn expect_error(result: Result<FinishedCommand, CommandError>, message: &str) -> CommandError {
        match result {
            Ok(_) => panic!("{message}"),
            Err(error) => error,
        }
    }

    fn timeout_with_output_failure() -> CommandError {
        expect_error(
            running(
                terminating_child(status(0)),
                CommandIo::new(failing_stdout(), successful_reader(), None),
            )
            .resolve_event(
                RunEvent::TimedOut {
                    timeout: Duration::from_secs(2),
                    status: Some(status(0)),
                },
                Some(Duration::from_secs(2)),
            ),
            "timeout should remain primary after output failure",
        )
    }

    fn cancellation_with_fallback_and_helper_failures() -> CommandError {
        expect_error(
            running_with_elapsed_failure(
                fallback_race_child(status(0)),
                completed_io_with_cancellation_failures(),
            )
            .resolve_event(RunEvent::Cancelled { status: None }, None),
            "termination and helper cleanup failures should retain canonical order",
        )
    }

    fn time_failure_with_helper_failures() -> CommandError {
        expect_error(
            running(terminating_child(status(0)), io_with_failures()).resolve_event(
                RunEvent::TimeFailed {
                    source: TimeError::InstantOverflow,
                    status: Some(status(0)),
                },
                None,
            ),
            "time failure should remain primary",
        )
    }

    fn wait_failure_with_helper_failures() -> CommandError {
        expect_error(
            running(terminating_child(status(0)), io_with_failures())
                .resolve_event(RunEvent::WaitFailed(io::Error::other("wait failed")), None),
            "wait failure should remain primary",
        )
    }

    fn cleanup_order(error: &CommandError) -> Vec<&'static str> {
        error
            .cleanup_failures()
            .iter()
            .map(|failure| match failure {
                CommandCleanupFailure::Wait { .. } => "wait",
                CommandCleanupFailure::Time { .. } => "time",
                CommandCleanupFailure::StdoutRead { .. } => "stdout-read",
                CommandCleanupFailure::StdoutCancellation { .. } => "stdout-cancel",
                CommandCleanupFailure::StderrWrite { .. } => "stderr-write",
                CommandCleanupFailure::StderrCancellation { .. } => "stderr-cancel",
                CommandCleanupFailure::Stdin { .. } => "stdin-write",
                CommandCleanupFailure::StdinCancellation { .. } => "stdin-cancel",
                CommandCleanupFailure::ProcessTreeTermination { .. } => "process-tree",
                CommandCleanupFailure::ChildTermination { .. } => "direct-child",
                other => panic!("unexpected cleanup failure: {other:?}"),
            })
            .collect()
    }

    #[test]
    fn test_total_output_limit_remains_primary_when_helpers_fail_during_cleanup() {
        let error = expect_error(
            running_with_budget(
                terminating_child(status(0)),
                io_with_failures(),
                exceeded_total_budget(),
            )
            .resolve_event(
                RunEvent::OutputLimitExceeded {
                    limit: 1,
                    observed: 2,
                    status: None,
                },
                None,
            ),
            "output budget violation must remain primary after helper cleanup failures",
        );

        assert_eq!(error.kind(), CommandErrorKind::OutputLimitExceeded);
        assert!(matches!(
            error.reason(),
            CommandErrorReason::OutputLimitExceeded { limit: 1, observed: 2 }
        ));
        assert!(
            error.output().is_none(),
            "a budget error must not fabricate an ExitStatus"
        );
        let captured = error
            .captured_output()
            .expect("the consumed prefix must remain available");
        assert_eq!(captured.stdout(), b"ab");
        assert!(!captured.stdout_complete());
        assert_eq!(cleanup_order(&error), ["stdout-read", "stderr-write", "stdin-write"]);
    }

    #[test]
    fn test_total_output_limit_remains_primary_when_tree_termination_fails() {
        let error = expect_error(
            running_with_budget(termination_failure_child(), io_with_failures(), exceeded_total_budget())
                .resolve_event(
                    RunEvent::OutputLimitExceeded {
                        limit: 1,
                        observed: 2,
                        status: None,
                    },
                    None,
                ),
            "output budget violation must survive process termination failure",
        );

        assert_eq!(error.kind(), CommandErrorKind::OutputLimitExceeded);
        assert!(matches!(
            error.reason(),
            CommandErrorReason::OutputLimitExceeded { limit: 1, observed: 2 }
        ));
        let captured = error
            .captured_output()
            .expect("the captured prefix must survive failed termination");
        assert_eq!(captured.stdout(), b"ab");
        assert_eq!(cleanup_order(&error), ["process-tree", "direct-child"]);
    }

    #[derive(Clone, Copy)]
    enum ExpectedReason {
        TimedOut,
        Cancelled,
        TimeFailed,
        WaitFailed,
    }

    #[test]
    fn test_resolve_event_preserves_error_priority_and_cleanup_order() {
        let cases = [
            (
                "timeout plus output read failure",
                timeout_with_output_failure as fn() -> CommandError,
                CommandErrorKind::TimedOut,
                ExpectedReason::TimedOut,
                true,
                &["stdout-read"][..],
            ),
            (
                "cancellation plus tree fallback and helper failures",
                cancellation_with_fallback_and_helper_failures,
                CommandErrorKind::Cancelled,
                ExpectedReason::Cancelled,
                false,
                &[
                    "process-tree",
                    "direct-child",
                    "time",
                    "stdout-read",
                    "stdout-cancel",
                    "stderr-write",
                    "stderr-cancel",
                    "stdin-write",
                    "stdin-cancel",
                ][..],
            ),
            (
                "time failure plus helper failures",
                time_failure_with_helper_failures,
                CommandErrorKind::TimeFailed,
                ExpectedReason::TimeFailed,
                true,
                &["stdout-read", "stderr-write", "stdin-write"][..],
            ),
            (
                "wait failure plus helper failures",
                wait_failure_with_helper_failures,
                CommandErrorKind::WaitFailed,
                ExpectedReason::WaitFailed,
                false,
                &["stdout-read", "stderr-write", "stdin-write"][..],
            ),
        ];

        for (name, run, expected_kind, expected_reason, has_output, expected_cleanup) in cases {
            let error = run();
            assert_eq!(error.kind(), expected_kind, "{name}");
            assert!(
                matches!(
                    (error.reason(), expected_reason),
                    (CommandErrorReason::TimedOut { .. }, ExpectedReason::TimedOut)
                        | (CommandErrorReason::Cancelled, ExpectedReason::Cancelled)
                        | (CommandErrorReason::TimeFailed { .. }, ExpectedReason::TimeFailed)
                        | (CommandErrorReason::WaitFailed { .. }, ExpectedReason::WaitFailed)
                ),
                "{name}"
            );
            assert_eq!(error.output().is_some(), has_output, "{name}");
            assert_eq!(cleanup_order(&error), expected_cleanup, "{name}");
        }
    }
    #[test]
    fn test_resolve_event_preserves_all_stop_reasons_across_cleanup_outcomes() {
        for event_kind in 0..7 {
            for termination_mode in 0..3 {
                let calls = Arc::new(Mutex::new(Vec::new()));
                let child = if termination_mode == 1 {
                    let direct = ScriptedChild::new("child", raw_child(), Arc::clone(&calls))
                        .kill_error(io::Error::other("child denied"));
                    let tree = ScriptedChild::new("tree", Box::new(direct), calls)
                        .kill_error(io::Error::other("tree denied"))
                        .try_wait_results((0..9).map(|_| Ok(None)));
                    ManagedChildProcess::new(Box::new(tree), true)
                } else if termination_mode == 2 {
                    let tree = ScriptedChild::new("tree", raw_child(), calls)
                        .wait_error(io::Error::other("final wait failed"));
                    ManagedChildProcess::new(Box::new(tree), true)
                } else {
                    terminating_child(status(0))
                };
                let (event, expected) = match event_kind {
                    0 => (
                        RunEvent::TimedOut {
                            timeout: Duration::from_secs(2),
                            status: None,
                        },
                        CommandErrorKind::TimedOut,
                    ),
                    1 => (RunEvent::Cancelled { status: None }, CommandErrorKind::Cancelled),
                    2 => (
                        RunEvent::WaitFailed(io::Error::other("initial wait failed")),
                        CommandErrorKind::WaitFailed,
                    ),
                    3 => (
                        RunEvent::TimeFailed {
                            source: TimeError::InstantOverflow,
                            status: None,
                        },
                        CommandErrorKind::TimeFailed,
                    ),
                    4 => (
                        RunEvent::TimedOut {
                            timeout: Duration::from_secs(2),
                            status: Some(status(0)),
                        },
                        CommandErrorKind::TimedOut,
                    ),
                    5 => (
                        RunEvent::Cancelled {
                            status: Some(status(0)),
                        },
                        CommandErrorKind::Cancelled,
                    ),
                    _ => (
                        RunEvent::TimeFailed {
                            source: TimeError::InstantOverflow,
                            status: Some(status(0)),
                        },
                        CommandErrorKind::TimeFailed,
                    ),
                };
                let error = expect_error(
                    running(child, io_with_failures()).resolve_event(event, None),
                    "a stopped command must remain an error",
                );
                assert_eq!(
                    error.kind(),
                    expected,
                    "event {event_kind}, termination mode {termination_mode}"
                );
                let cleanup = cleanup_order(&error);
                if termination_mode == 1 {
                    assert!(cleanup.contains(&"process-tree"));
                } else if termination_mode == 0 {
                    assert!(cleanup.ends_with(&["stdout-read", "stderr-write", "stdin-write"]));
                } else {
                    assert!(cleanup == ["wait"] || cleanup.ends_with(&["stdout-read", "stderr-write", "stdin-write"]));
                }
                assert_eq!(error.process_tree_source().is_some(), termination_mode == 1);
                assert_eq!(error.child_source().is_some(), termination_mode == 1 && event_kind < 4);
                assert_eq!(cleanup.contains(&"wait"), termination_mode == 2 && event_kind < 4);
                assert_eq!(
                    error.output().is_some(),
                    event_kind >= 4 || (termination_mode == 0 && event_kind < 2)
                );
            }
        }
    }

    #[test]
    fn test_timeout_retains_each_individual_helper_failure() {
        for failed_stream in 0..3 {
            let stdout = if failed_stream == 0 {
                failing_stdout()
            } else {
                successful_reader()
            };
            let stderr = if failed_stream == 1 {
                failing_stderr()
            } else {
                successful_reader()
            };
            let stdin = if failed_stream == 2 {
                Some(completed_writer(Err(io::Error::other("stdin failed"))))
            } else {
                None
            };
            let error = expect_error(
                running(terminating_child(status(0)), CommandIo::new(stdout, stderr, stdin)).resolve_event(
                    RunEvent::TimedOut {
                        timeout: Duration::from_secs(2),
                        status: None,
                    },
                    None,
                ),
                "timeout must remain primary",
            );
            assert_eq!(error.kind(), CommandErrorKind::TimedOut);
            assert!(error.output().is_some());
            assert_eq!(
                cleanup_order(&error),
                [match failed_stream {
                    0 => "stdout-read",
                    1 => "stderr-write",
                    _ => "stdin-write",
                }]
            );
        }
    }
}
