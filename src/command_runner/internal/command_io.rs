// =============================================================================
//    Copyright (c) 2026 Haixing Hu.
//
//    SPDX-License-Identifier: Apache-2.0
//
//    Licensed under the Apache License, Version 2.0.
// =============================================================================
use std::io;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use qubit_clock::TimeError;

use super::captured_output::CapturedOutput;
use super::output_capture_error::OutputCaptureError;
use super::output_collector::collect_output;
use super::output_collector::join_output_reader;
use super::output_collector::output_cleanup_failure;
use super::output_collector::split_output_result;
use super::output_reader::OutputReader;
use super::output_reader_finish::OutputReaderFinish;
use super::stdin_pipe::join_stdin_writer;
use super::stdin_writer::OptionalStdinWriter;
use super::stdin_writer::StdinWriter;
use crate::CommandCleanupFailure;
use crate::CommandError;
use crate::CommandOutput;
use crate::OutputStream;
use crate::session::contracts::SessionBridge;

/// Maximum time spent confirming that a helper stopped after cancellation
/// itself failed.
const HELPER_CANCELLATION_CONFIRMATION_TIMEOUT: Duration = Duration::from_millis(100);

/// Delay between checks while confirming a failed helper cancellation.
const HELPER_CANCELLATION_POLL_INTERVAL: Duration = Duration::from_millis(1);

/// Helpers that could not be joined during bounded cancellation confirmation.
#[must_use = "detached helpers must be transferred to managed cleanup"]
pub(in crate::command_runner) struct PendingIoHelpers {
    stdout: Option<OutputReader>,
    stderr: Option<OutputReader>,
    stdin: Option<StdinWriter>,
}

impl PendingIoHelpers {
    /// Returns whether cancellation joined every I/O helper.
    pub(in crate::command_runner) fn is_empty(&self) -> bool {
        self.stdout.is_none() && self.stderr.is_none() && self.stdin.is_none()
    }

    /// Joins every helper after the reaper observes that it has finished.
    pub(in crate::command_runner) fn join(self, command: &str) {
        if let Some(reader) = self.stdout {
            let _ = reader.join();
        }
        if let Some(reader) = self.stderr {
            let _ = reader.join();
        }
        if let Some(writer) = self.stdin {
            let _ = join_stdin_writer(command, Some(writer));
        }
    }
}

/// Output and stdin helper threads for one running command.
#[must_use = "command I/O owns helper threads that must be collected"]
pub(in crate::command_runner) struct CommandIo {
    /// Reader thread draining stdout.
    stdout_reader: OutputReader,
    /// Reader thread draining stderr.
    stderr_reader: OutputReader,
    /// Optional writer thread feeding stdin.
    stdin_writer: OptionalStdinWriter,
    /// Bridge whose close operation wakes a blocked session stdin reader.
    session_bridge: Option<std::sync::Arc<dyn SessionBridge>>,
}

impl CommandIo {
    /// Creates a command I/O helper bundle.
    ///
    /// # Parameters
    ///
    /// * `stdout_reader` - Reader thread draining stdout.
    /// * `stderr_reader` - Reader thread draining stderr.
    /// * `stdin_writer` - Optional writer thread feeding stdin.
    ///
    /// # Returns
    ///
    /// I/O helper bundle consumed when output is collected or drained.
    #[inline]
    pub(in crate::command_runner) fn new(
        stdout_reader: OutputReader,
        stderr_reader: OutputReader,
        stdin_writer: OptionalStdinWriter,
    ) -> Self {
        Self {
            stdout_reader,
            stderr_reader,
            stdin_writer,
            session_bridge: None,
        }
    }

    /// Associates a session bridge whose shutdown releases blocked session I/O.
    ///
    /// # Parameters
    ///
    /// * `bridge` - Optional bridge used by this command's stream helpers.
    ///
    /// # Returns
    ///
    /// This helper bundle configured with the supplied bridge.
    pub(in crate::command_runner) fn with_session_bridge(
        mut self,
        bridge: Option<std::sync::Arc<dyn SessionBridge>>,
    ) -> Self {
        self.session_bridge = bridge;
        self
    }

    /// Returns whether all helper threads have finished.
    ///
    /// # Returns
    ///
    /// `true` when stdout, stderr, and optional stdin helpers can be joined
    /// without blocking.
    #[must_use]
    #[inline]
    pub(in crate::command_runner) fn is_finished(&self) -> bool {
        self.stdout_reader.is_finished()
            && self.stderr_reader.is_finished()
            && self.stdin_writer.as_ref().is_none_or(|writer| writer.is_finished())
    }

    /// Stops session channels before cleanup waits for helper completion.
    pub(in crate::command_runner) fn stop_session_bridge(&self) {
        if let Some(bridge) = &self.session_bridge {
            bridge.request_output_stop();
            bridge.close_stdin();
        }
    }

    /// Requests every helper to stop while retaining the helper handles.
    pub(in crate::command_runner) fn request_cancel(&self) {
        self.stop_session_bridge();
        let _ = self.stdout_reader.cancel();
        let _ = self.stderr_reader.cancel();
        if let Some(writer) = self.stdin_writer.as_ref() {
            let _ = writer.cancel();
        }
    }

    /// Collects completed stdout and stderr results and reports read failures.
    pub(in crate::command_runner) fn poll_read_failure(&mut self) -> Option<OutputStream> {
        let stdout_failed = self.stdout_reader.poll_read_failure();
        let stderr_failed = self.stderr_reader.poll_read_failure();
        match (stdout_failed, stderr_failed) {
            (true, _) => Some(OutputStream::Stdout),
            (_, true) => Some(OutputStream::Stderr),
            (false, false) => None,
        }
    }

    /// Collects output from all helper threads.
    ///
    /// # Parameters
    ///
    /// * `command` - Human-readable command text for diagnostics.
    /// * `status` - Process exit status.
    /// * `elapsed` - Callback that samples command duration after all helper
    ///   threads have finished.
    ///
    /// # Returns
    ///
    /// Captured command output.
    ///
    /// # Errors
    ///
    /// Returns [`CommandError`] if stream collection or stdin writing fails.
    /// # Type Parameters
    ///
    /// * `F` - Callback type used to sample command elapsed time.
    #[inline]
    pub(in crate::command_runner) fn collect<F>(
        self,
        command: &str,
        status: std::process::ExitStatus,
        elapsed: F,
    ) -> Result<CommandOutput, CommandError>
    where
        F: FnOnce() -> Result<Duration, TimeError>,
    {
        collect_output(
            command,
            status,
            elapsed,
            self.stdout_reader,
            self.stderr_reader,
            self.stdin_writer,
        )
    }

    /// Cancels and joins every helper after process termination.
    ///
    /// # Parameters
    ///
    /// * `command` - Human-readable command text for diagnostics.
    /// * `status` - Process exit status.
    /// * `elapsed` - Callback that samples command duration after helpers have
    ///   been cancelled and joined.
    ///
    /// # Returns
    ///
    /// Captured output plus cancellation failures in stdout/stderr/stdin
    /// order. Interrupted streams whose helper could not be joined are marked
    /// incomplete. Helpers that remain unfinished are returned to the caller
    /// for managed ownership transfer.
    ///
    /// # Errors
    ///
    /// Returns [`CommandError`] if a completed helper or elapsed-time sampling
    /// failed.
    /// # Type Parameters
    ///
    /// * `F` - Callback type used to sample command elapsed time.
    #[must_use = "handle output failures and retained cancellation failures"]
    pub(in crate::command_runner) fn cancel_and_collect<F>(
        self,
        command: &str,
        status: std::process::ExitStatus,
        elapsed: F,
    ) -> (
        Result<CommandOutput, CommandError>,
        Vec<CommandCleanupFailure>,
        PendingIoHelpers,
    )
    where
        F: FnOnce() -> Result<Duration, TimeError>,
    {
        self.cancel_and_collect_with_preferred_stream(command, status, None, elapsed)
    }

    /// Cancels and collects helpers while preferring failures from the stream
    /// that triggered monitored termination.
    pub(in crate::command_runner) fn cancel_and_collect_with_preferred_stream<F>(
        self,
        command: &str,
        status: std::process::ExitStatus,
        preferred_stream: Option<OutputStream>,
        elapsed: F,
    ) -> (
        Result<CommandOutput, CommandError>,
        Vec<CommandCleanupFailure>,
        PendingIoHelpers,
    )
    where
        F: FnOnce() -> Result<Duration, TimeError>,
    {
        self.stop_session_bridge();
        let Self {
            stdout_reader,
            stderr_reader,
            stdin_writer,
            ..
        } = self;
        finish_helpers(
            command,
            Some(stdout_reader),
            Some(stderr_reader),
            stdin_writer,
            move |stdout_result,
                  stderr_result,
                  stdin_result,
                  stdout_cancellation,
                  stderr_cancellation,
                  stdin_cancellation| {
                let mut cleanup_failures = Vec::new();
                if let Some(source) = stdout_cancellation {
                    cleanup_failures.push(CommandCleanupFailure::StdoutCancellation { source });
                }
                if let Some(source) = stderr_cancellation {
                    cleanup_failures.push(CommandCleanupFailure::StderrCancellation { source });
                }
                if let Some(source) = stdin_cancellation {
                    cleanup_failures.push(CommandCleanupFailure::StdinCancellation { source });
                }
                let (stdout_output, stdout_pending) = stdout_result
                    .map(OutputReaderFinish::into_parts)
                    .unwrap_or_else(|| (detached_output(), None));
                let (stderr_output, stderr_pending) = stderr_result
                    .map(OutputReaderFinish::into_parts)
                    .unwrap_or_else(|| (detached_output(), None));
                let (stdin_output, stdin_pending) = match stdin_result {
                    Some(StdinWriterFinish::Joined(result)) => (result, None),
                    Some(StdinWriterFinish::Detached(writer)) => (Ok(()), Some(writer)),
                    None => (Ok(()), None),
                };
                let output = super::output_collector::collect_output_results_with_preferred_stream(
                    command,
                    status,
                    elapsed(),
                    stdout_output,
                    stderr_output,
                    stdin_output,
                    preferred_stream,
                );
                (
                    output,
                    cleanup_failures,
                    PendingIoHelpers {
                        stdout: stdout_pending,
                        stderr: stderr_pending,
                        stdin: stdin_pending,
                    },
                )
            },
        )
    }

    /// Cancels and joins every helper without process status.
    ///
    /// # Parameters
    ///
    /// * `command` - Human-readable command text for diagnostics.
    ///
    /// # Returns
    ///
    /// Cleanup failures in stdout/stderr/stdin order and handles for helpers
    /// that remain unfinished after bounded cancellation confirmation.
    #[must_use = "handle helper cleanup failures and transfer pending helpers"]
    pub(in crate::command_runner) fn cancel_and_join_with_pending(
        self,
        command: &str,
    ) -> (Vec<CommandCleanupFailure>, PendingIoHelpers) {
        self.stop_session_bridge();
        let Self {
            stdout_reader,
            stderr_reader,
            stdin_writer,
            ..
        } = self;
        let (failures, pending) = finish_helpers(
            command,
            Some(stdout_reader),
            Some(stderr_reader),
            stdin_writer,
            |stdout_result,
             stderr_result,
             stdin_result,
             stdout_cancellation,
             stderr_cancellation,
             stdin_cancellation| {
                let mut failures = Vec::new();
                let stdout = match stdout_result {
                    Some(OutputReaderFinish::Joined(result)) => {
                        push_stdout_failures(
                            &mut failures,
                            Some(OutputReaderFinish::Joined(result)),
                            stdout_cancellation,
                        );
                        None
                    }
                    Some(OutputReaderFinish::Detached { reader, .. }) => {
                        if let Some(source) = stdout_cancellation {
                            failures.push(CommandCleanupFailure::StdoutCancellation { source });
                        }
                        Some(reader)
                    }
                    None => None,
                };
                let stderr = match stderr_result {
                    Some(OutputReaderFinish::Joined(result)) => {
                        push_stderr_failures(
                            &mut failures,
                            Some(OutputReaderFinish::Joined(result)),
                            stderr_cancellation,
                        );
                        None
                    }
                    Some(OutputReaderFinish::Detached { reader, .. }) => {
                        if let Some(source) = stderr_cancellation {
                            failures.push(CommandCleanupFailure::StderrCancellation { source });
                        }
                        Some(reader)
                    }
                    None => None,
                };
                let stdin = match stdin_result {
                    Some(StdinWriterFinish::Joined(result)) => {
                        push_stdin_failures(
                            &mut failures,
                            Some(StdinWriterFinish::Joined(result)),
                            stdin_cancellation,
                        );
                        None
                    }
                    Some(StdinWriterFinish::Detached(writer)) => {
                        if let Some(source) = stdin_cancellation {
                            failures.push(CommandCleanupFailure::StdinCancellation { source });
                        }
                        Some(writer)
                    }
                    None => None,
                };
                (failures, PendingIoHelpers { stdout, stderr, stdin })
            },
        );
        (failures, pending)
    }

    /// Test-only compatibility helper for verifying cancellation diagnostics.
    #[cfg(test)]
    pub(in crate::command_runner) fn cancel_and_join(self, command: &str) -> Vec<CommandCleanupFailure> {
        let (failures, _pending_helpers) = self.cancel_and_join_with_pending(command);
        failures
    }
}

/// Cancels and joins every helper that started before command initialization
/// failed.
///
/// Cancellation requests are issued as one batch. Failures are returned in
/// stdout, stderr, stdin order, with a helper's read or write failure before
/// its cancellation failure. A helper whose cancellation fails and whose
/// completion is not observed before the shared confirmation deadline may be
/// detached; its cancellation failure is still returned.
///
/// # Parameters
///
/// * `command` - Redacted command text used in diagnostics.
/// * `stdout_reader` - Optional stdout reader helper; `None` means it was not
///   started. Any supplied helper is consumed.
/// * `stderr_reader` - Optional stderr reader helper; `None` means it was not
///   started. Any supplied helper is consumed.
/// * `stdin_writer` - Optional stdin writer helper; `None` means it was not
///   started. Any supplied helper is consumed.
///
/// # Returns
///
/// The observed cleanup failures: stdout read or tee-write failures followed
/// by stdout cancellation failure, then the corresponding stderr failures,
/// then stdin write and cancellation failures. The vector is empty when no
/// cleanup failures are observed. When cancellation fails and a helper is
/// detached, its cancellation failure is reported; no later helper result is
/// available for that detached helper.
#[must_use = "handle helper cleanup failures"]
pub(super) fn cancel_and_join_started_helpers(
    command: &str,
    stdout_reader: Option<OutputReader>,
    stderr_reader: Option<OutputReader>,
    stdin_writer: OptionalStdinWriter,
) -> Vec<CommandCleanupFailure> {
    finish_helpers(
        command,
        stdout_reader,
        stderr_reader,
        stdin_writer,
        |stdout_result, stderr_result, stdin_result, stdout_cancellation, stderr_cancellation, stdin_cancellation| {
            let mut failures = Vec::new();
            push_stdout_failures(&mut failures, stdout_result, stdout_cancellation);
            push_stderr_failures(&mut failures, stderr_result, stderr_cancellation);
            push_stdin_failures(&mut failures, stdin_result, stdin_cancellation);
            failures
        },
    )
}

enum StdinWriterFinish {
    Joined(Result<(), CommandError>),
    Detached(StdinWriter),
}

/// Cancels every supplied helper and passes bounded join results to one
/// finalizer.
/// # Parameters
///
/// * `command` - Redacted command text used in diagnostics.
/// * `stdout_reader` - Helper draining stdout.
/// * `stderr_reader` - Helper draining stderr.
/// * `stdin_writer` - Optional helper writing stdin.
/// * `finish` - Finalizer applied to the helper outcomes.
///
/// # Type Parameters
///
/// * `R` - Result returned by the helper finalizer.
fn finish_helpers<R>(
    command: &str,
    stdout_reader: Option<OutputReader>,
    stderr_reader: Option<OutputReader>,
    stdin_writer: OptionalStdinWriter,
    finish: impl FnOnce(
        Option<OutputReaderFinish>,
        Option<OutputReaderFinish>,
        Option<StdinWriterFinish>,
        Option<io::Error>,
        Option<io::Error>,
        Option<io::Error>,
    ) -> R,
) -> R {
    finish_helpers_with_wait(
        command,
        stdout_reader,
        stderr_reader,
        stdin_writer,
        |is_finished, confirmation_deadline| wait_until_finished(is_finished, confirmation_deadline),
        finish,
    )
}

/// Cancels every supplied helper and passes bounded join results to one
/// finalizer using the supplied confirmation wait.
///
/// The deadline is created once before cancellation requests are issued and
/// passed unchanged to every helper whose cancellation failed. The wait
/// callback returns whether completion was observed before that deadline.
///
/// # Parameters
///
/// * `command` - Redacted command text used in diagnostics.
/// * `stdout_reader` - Helper draining stdout.
/// * `stderr_reader` - Helper draining stderr.
/// * `stdin_writer` - Optional helper writing stdin.
/// * `wait` - Callback that checks completion against the shared deadline.
/// * `finish` - Finalizer applied to the helper outcomes.
///
/// # Type Parameters
///
/// * `R` - Result returned by the helper finalizer.
/// * `W` - Confirmation wait callback.
fn finish_helpers_with_wait<R, W>(
    command: &str,
    stdout_reader: Option<OutputReader>,
    stderr_reader: Option<OutputReader>,
    stdin_writer: OptionalStdinWriter,
    mut wait: W,
    finish: impl FnOnce(
        Option<OutputReaderFinish>,
        Option<OutputReaderFinish>,
        Option<StdinWriterFinish>,
        Option<io::Error>,
        Option<io::Error>,
        Option<io::Error>,
    ) -> R,
) -> R
where
    W: FnMut(&dyn Fn() -> bool, Instant) -> bool,
{
    // Issue every request before waiting for any helper so one failure cannot
    // prevent the remaining helpers from being interrupted.
    let confirmation_deadline = Instant::now() + HELPER_CANCELLATION_CONFIRMATION_TIMEOUT;
    let stdout_cancellation = stdout_reader.as_ref().and_then(|reader| reader.cancel().err());
    let stderr_cancellation = stderr_reader.as_ref().and_then(|reader| reader.cancel().err());
    let stdin_cancellation = stdin_writer.as_ref().and_then(|writer| writer.cancel().err());

    let stdout_result = stdout_reader.and_then(|reader| {
        finish_output_reader(reader, stdout_cancellation.is_some(), confirmation_deadline, &mut wait)
    });
    let stderr_result = stderr_reader.and_then(|reader| {
        finish_output_reader(reader, stderr_cancellation.is_some(), confirmation_deadline, &mut wait)
    });
    let stdin_result = finish_optional_stdin_writer(
        command,
        stdin_writer,
        stdin_cancellation.is_some(),
        confirmation_deadline,
        &mut wait,
    );

    let stdout_cancellation = retain_cancellation_failure(
        stdout_cancellation,
        matches!(stdout_result.as_ref(), Some(OutputReaderFinish::Joined(_))),
    );
    let stderr_cancellation = retain_cancellation_failure(
        stderr_cancellation,
        matches!(stderr_result.as_ref(), Some(OutputReaderFinish::Joined(_))),
    );
    let stdin_cancellation = retain_cancellation_failure(
        stdin_cancellation,
        matches!(stdin_result.as_ref(), Some(StdinWriterFinish::Joined(_))),
    );

    finish(
        stdout_result,
        stderr_result,
        stdin_result,
        stdout_cancellation,
        stderr_cancellation,
        stdin_cancellation,
    )
}

/// Joins the reader unless a failed cancellation remains unconfirmed.
///
/// Cancellation success proceeds directly to joining. If cancellation
/// failed, this waits until the one shared confirmation deadline; an observed
/// finished state proceeds to joining, while an unconfirmed state returns a
/// detached snapshot without joining. The bounded confirmation wait does not
/// bound the subsequent join.
///
/// # Parameters
///
/// * `reader` - Output helper whose cancellation has already been requested.
/// * `cancellation_failed` - Whether that cancellation request returned an
///   error.
/// * `confirmation_deadline` - Shared deadline used to confirm helper
///   completion after cancellation failure.
///
/// # Returns
///
/// `Some(Joined(..))` when the reader is joined, including a captured output
/// or capture error; `Some(Detached(..))` when a failed cancellation remains
/// unconfirmed at the deadline. This function currently always returns
/// `Some`.
fn finish_output_reader(
    reader: OutputReader,
    cancellation_failed: bool,
    confirmation_deadline: Instant,
    wait: &mut impl FnMut(&dyn Fn() -> bool, Instant) -> bool,
) -> Option<OutputReaderFinish> {
    if cancellation_failed && !wait(&|| reader.is_finished(), confirmation_deadline) {
        return Some(OutputReaderFinish::Detached {
            output: reader.detached_output(),
            reader,
        });
    }
    Some(OutputReaderFinish::Joined(join_output_reader(reader)))
}

/// Joins an optional writer unless a failed cancellation remains unconfirmed.
/// # Parameters
///
/// * `command` - Redacted command text used in diagnostics.
/// * `writer` - Optional stdin helper to join after cancellation.
/// * `cancellation_failed` - Whether the cancellation request returned an
///   error.
/// * `confirmation_deadline` - Shared deadline for helper completion.
fn finish_optional_stdin_writer(
    command: &str,
    writer: OptionalStdinWriter,
    cancellation_failed: bool,
    confirmation_deadline: Instant,
    wait: &mut impl FnMut(&dyn Fn() -> bool, Instant) -> bool,
) -> Option<StdinWriterFinish> {
    if cancellation_failed {
        let unfinished = writer
            .as_ref()
            .is_some_and(|writer| !wait(&|| writer.is_finished(), confirmation_deadline));
        if unfinished {
            return writer.map(StdinWriterFinish::Detached);
        }
    }
    Some(StdinWriterFinish::Joined(join_stdin_writer(command, writer)))
}

/// Discards the Windows no-pending-operation race only after bounded
/// confirmation observed helper completion.
/// # Parameters
///
/// * `cancellation` - Cancellation request whose failure may be retained.
/// * `completion_confirmed` - Whether helper completion was observed.
fn retain_cancellation_failure(cancellation: Option<io::Error>, completion_confirmed: bool) -> Option<io::Error> {
    if completion_confirmed {
        cancellation.and_then(|error| (!cancellation_found_no_pending_io(&error)).then_some(error))
    } else {
        cancellation
    }
}

/// Identifies the Windows `ERROR_NOT_FOUND` cancellation race.
/// # Parameters
///
/// * `error` - I/O error returned by the cancellation API.
fn cancellation_found_no_pending_io(error: &io::Error) -> bool {
    #[cfg(windows)]
    {
        super::cancel::cancellation_found_no_pending_io(error)
    }
    #[cfg(not(windows))]
    {
        let _ = error;
        false
    }
}

/// Appends stdout read/write and cancellation failures in causal order.
/// # Parameters
///
/// * `failures` - Cleanup failures accumulated before the wait.
/// * `result` - Helper result to inspect.
/// * `cancellation` - Cancellation request whose failure may be retained.
fn push_stdout_failures(
    failures: &mut Vec<CommandCleanupFailure>,
    result: Option<OutputReaderFinish>,
    cancellation: Option<io::Error>,
) {
    if let Some(OutputReaderFinish::Joined(result)) = result {
        let (_, output_failures) = split_output_result(result);
        failures.extend(
            output_failures
                .into_iter()
                .map(|failure| output_cleanup_failure(OutputStream::Stdout, failure)),
        );
    }
    if let Some(source) = cancellation {
        failures.push(CommandCleanupFailure::StdoutCancellation { source });
    }
}

/// Appends stderr read/write and cancellation failures in causal order.
/// # Parameters
///
/// * `failures` - Cleanup failures accumulated before the wait.
/// * `result` - Helper result to inspect.
/// * `cancellation` - Cancellation request whose failure may be retained.
fn push_stderr_failures(
    failures: &mut Vec<CommandCleanupFailure>,
    result: Option<OutputReaderFinish>,
    cancellation: Option<io::Error>,
) {
    if let Some(OutputReaderFinish::Joined(result)) = result {
        let (_, output_failures) = split_output_result(result);
        failures.extend(
            output_failures
                .into_iter()
                .map(|failure| output_cleanup_failure(OutputStream::Stderr, failure)),
        );
    }
    if let Some(source) = cancellation {
        failures.push(CommandCleanupFailure::StderrCancellation { source });
    }
}

/// Appends stdin write and cancellation failures in causal order.
/// # Parameters
///
/// * `failures` - Cleanup failures accumulated before the wait.
/// * `result` - Helper result to inspect.
/// * `cancellation` - Cancellation request whose failure may be retained.
fn push_stdin_failures(
    failures: &mut Vec<CommandCleanupFailure>,
    result: Option<StdinWriterFinish>,
    cancellation: Option<io::Error>,
) {
    if let Some(StdinWriterFinish::Joined(Err(error))) = result {
        failures.extend(error.into_cleanup_failures());
    }
    if let Some(source) = cancellation {
        failures.push(CommandCleanupFailure::StdinCancellation { source });
    }
}

/// Waits only until the shared cancellation-confirmation deadline.
/// # Parameters
///
/// * `is_finished` - Predicate that observes helper completion.
fn wait_until_finished(is_finished: impl Fn() -> bool, confirmation_deadline: Instant) -> bool {
    while !is_finished() {
        let now = Instant::now();
        if now >= confirmation_deadline {
            return false;
        }
        thread::sleep(HELPER_CANCELLATION_POLL_INTERVAL.min(confirmation_deadline.saturating_duration_since(now)));
    }
    true
}

/// Represents output unavailable because its helper was detached.
fn detached_output() -> Result<CapturedOutput, OutputCaptureError> {
    Ok(CapturedOutput {
        bytes: Vec::new(),
        truncated: false,
        complete: false,
    })
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::sync::Arc;
    use std::thread;
    use std::time::Duration;
    use std::time::Instant;

    use qubit_atomic::atomic::primitive::AtomicBool;

    use super::super::captured_output::CapturedOutput;
    use super::super::io_cancellation::IoCancellation;
    use super::super::output_reader::OutputReader;
    use super::super::stdin_writer::StdinWriter;
    use super::CommandIo;
    use super::HELPER_CANCELLATION_CONFIRMATION_TIMEOUT;
    #[cfg(windows)]
    use super::cancel_and_join_started_helpers;
    use super::finish_helpers_with_wait;
    use crate::CommandCleanupFailure;
    use crate::tests::bounded_test_process::ReleaseGuard;
    use crate::tests::bounded_test_process::run_bounded_test;

    #[cfg(feature = "async")]
    #[test]
    fn test_cancellation_stops_full_session_output_writer_without_dropping_session() {
        use std::task::Context;
        use std::task::Poll;
        use std::task::Waker;

        use qubit_io::AsyncInput;

        use crate::session::channel::SessionChannels;
        use crate::session::contracts::SessionBridge;

        let mut channels = SessionChannels::new();
        let bridge: Arc<dyn SessionBridge> = channels.bridge.clone();
        let chunk = vec![0x5a; 16 * 1024];
        for _ in 0..4 {
            bridge
                .write_stdout(&chunk)
                .expect("buffer should accept one complete channel capacity");
        }

        let writer_bridge = Arc::clone(&bridge);
        let blocked = OutputReader::new(
            thread::spawn(move || {
                writer_bridge
                    .write_stdout(b"blocked output")
                    .expect("output stop should release blocked writer");
                Ok(CapturedOutput::default())
            }),
            IoCancellation::pair().expect("stdout cancellation should initialize").0,
        );
        let stderr = completed_reader(IoCancellation::pair().expect("stderr cancellation should initialize").0);
        channels.bridge.wait_for_stdout_writer_for_test();

        let command_io = CommandIo::new(blocked, stderr, None).with_session_bridge(Some(Arc::clone(&bridge)));
        command_io.request_cancel();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !command_io.is_finished() && Instant::now() < deadline {
            thread::yield_now();
        }
        assert!(
            command_io.is_finished(),
            "output stop should wake the writer before any session endpoint drops"
        );
        assert!(bridge.stdout_incomplete());

        let waker = Waker::noop();
        let mut context = Context::from_waker(waker);
        let mut received = Vec::new();
        let mut buffer = vec![0; 16 * 1024];
        while received.len() < 64 * 1024 {
            match std::pin::Pin::new(&mut channels.stdout).poll_read(&mut context, &mut buffer) {
                Poll::Ready(Ok(count)) if count > 0 => {
                    received.extend_from_slice(&buffer[..count]);
                }
                other => panic!("buffered output should remain readable: {other:?}"),
            }
        }
        assert_eq!(received, vec![0x5a; 64 * 1024]);
        assert!(matches!(
            std::pin::Pin::new(&mut channels.stdout).poll_read(&mut context, &mut buffer),
            Poll::Ready(Ok(0))
        ));
    }

    struct ReleaseOnDrop(Arc<AtomicBool>);

    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            self.0.store(true);
        }
    }

    fn completed_reader(cancellation: IoCancellation) -> OutputReader {
        OutputReader::new(thread::spawn(|| Ok(CapturedOutput::default())), cancellation)
    }

    #[test]
    fn test_request_cancel_signals_every_io_helper() {
        use super::super::io_cancellation_token::IoCancellationToken;

        let (stdout_cancel, stdout_token) = IoCancellation::pair().expect("stdout cancellation should initialize");
        let (stderr_cancel, stderr_token) = IoCancellation::pair().expect("stderr cancellation should initialize");
        let (stdin_cancel, stdin_token) = IoCancellation::pair().expect("stdin cancellation should initialize");
        let reader = |cancellation: IoCancellation, token: IoCancellationToken| {
            OutputReader::new(
                thread::spawn(move || {
                    while !token.is_cancelled() {
                        thread::yield_now();
                    }
                    Ok(CapturedOutput::default())
                }),
                cancellation,
            )
        };
        let writer = StdinWriter::new(
            thread::spawn(move || {
                while !stdin_token.is_cancelled() {
                    thread::yield_now();
                }
                Ok(())
            }),
            stdin_cancel,
        );
        let command_io = CommandIo::new(
            reader(stdout_cancel, stdout_token),
            reader(stderr_cancel, stderr_token),
            Some(writer),
        );

        command_io.request_cancel();
        wait_for_completion(|| command_io.is_finished());
    }

    #[test]
    fn test_poll_read_failure_collects_both_reader_results() {
        use super::super::output_capture_error::OutputCaptureError;

        let (stdout_cancel, _) = IoCancellation::pair().expect("stdout cancellation should create");
        let (stderr_cancel, _) = IoCancellation::pair().expect("stderr cancellation should create");
        let stdout = OutputReader::new(
            thread::spawn(|| {
                Err(OutputCaptureError::Read {
                    source: io::Error::other("stdout read failed"),
                    output: CapturedOutput::default(),
                })
            }),
            stdout_cancel,
        );
        let stderr = OutputReader::new(
            thread::spawn(|| {
                Err(OutputCaptureError::Read {
                    source: io::Error::other("stderr read failed"),
                    output: CapturedOutput::default(),
                })
            }),
            stderr_cancel,
        );
        let mut io = CommandIo::new(stdout, stderr, None);
        while !io.stdout_reader.is_finished() || !io.stderr_reader.is_finished() {
            thread::yield_now();
        }

        assert_eq!(io.poll_read_failure(), Some(crate::OutputStream::Stdout));
        assert_eq!(io.poll_read_failure(), Some(crate::OutputStream::Stdout));
        assert!(io.is_finished());
        let failures = io.cancel_and_join("command");
        assert_eq!(failures.len(), 2);
    }

    fn completed_writer(cancellation: IoCancellation) -> StdinWriter {
        StdinWriter::new(thread::spawn(|| Ok(())), cancellation)
    }

    fn blocked_reader(release: &Arc<AtomicBool>, message: &'static str) -> OutputReader {
        let worker_release = Arc::clone(release);
        OutputReader::new(
            thread::spawn(move || {
                while !worker_release.load() {
                    thread::yield_now();
                }
                Ok(CapturedOutput::default())
            }),
            IoCancellation::failing(message),
        )
    }

    fn blocked_writer(release: &Arc<AtomicBool>, message: &'static str) -> StdinWriter {
        let worker_release = Arc::clone(release);
        StdinWriter::new(
            thread::spawn(move || {
                while !worker_release.load() {
                    thread::yield_now();
                }
                Ok(())
            }),
            IoCancellation::failing(message),
        )
    }

    fn wait_for_completion(is_finished: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(1);
        while !is_finished() && Instant::now() < deadline {
            thread::yield_now();
        }
        assert!(is_finished(), "test helper should finish");
    }

    #[test]
    fn test_finish_helpers_joins_when_all_cancellations_succeed() {
        let (stdout_cancellation, stdout_token) = IoCancellation::pair().expect("stdout cancellation should create");
        let stdout_reader = OutputReader::new(
            thread::spawn(move || {
                while !stdout_token.is_cancelled() {
                    thread::yield_now();
                }
                Ok(CapturedOutput::default())
            }),
            stdout_cancellation,
        );
        let (stderr_cancellation, stderr_token) = IoCancellation::pair().expect("stderr cancellation should create");
        let stderr_reader = OutputReader::new(
            thread::spawn(move || {
                while !stderr_token.is_cancelled() {
                    thread::yield_now();
                }
                Ok(CapturedOutput::default())
            }),
            stderr_cancellation,
        );

        let failures = CommandIo::new(stdout_reader, stderr_reader, None).cancel_and_join("test command");

        assert!(failures.is_empty());
    }

    #[test]
    fn test_finish_helpers_joins_completed_reader_after_cancellation_failure() {
        let reader = completed_reader(IoCancellation::failing("stdout cancellation failed"));
        wait_for_completion(|| reader.is_finished());
        let (stderr_cancellation, _stderr_token) = IoCancellation::pair().expect("stderr cancellation should create");
        let stderr = completed_reader(stderr_cancellation);

        let failures = CommandIo::new(reader, stderr, None).cancel_and_join("test command");

        assert_eq!(failures.len(), 1);
        assert!(matches!(failures[0], CommandCleanupFailure::StdoutCancellation { .. }));
    }

    #[test]
    fn test_finish_helpers_joins_after_confirmation_wait_returns_true() {
        let reader = completed_reader(IoCancellation::failing("stdout cancellation failed"));
        wait_for_completion(|| reader.is_finished());
        let mut confirm = |is_finished: &dyn Fn() -> bool, _deadline: Instant| {
            assert!(is_finished());
            true
        };

        let joined = finish_helpers_with_wait(
            "test command",
            Some(reader),
            None,
            None,
            &mut confirm,
            |stdout_result, _, _, _, _, _| {
                matches!(
                    stdout_result,
                    Some(super::super::output_reader_finish::OutputReaderFinish::Joined(_))
                )
            },
        );

        assert!(joined);
    }

    #[test]
    fn test_finish_helpers_detaches_after_confirmation_timeout() {
        run_bounded_test(
            "command_runner::internal::command_io::tests::test_finish_helpers_detaches_after_confirmation_timeout",
            || {
                let release = Arc::new(AtomicBool::new(false));
                let release_on_drop = Arc::clone(&release);
                let _release_guard = ReleaseGuard::new(move || release_on_drop.store(true));
                let blocked = blocked_reader(&release, "stdout cancellation failed");
                let (stderr_cancellation, _stderr_token) =
                    IoCancellation::pair().expect("stderr cancellation should create");
                let stderr = completed_reader(stderr_cancellation);
                let started = Instant::now();

                let failures = CommandIo::new(blocked, stderr, None).cancel_and_join("test command");
                release.store(true);

                assert!(started.elapsed() >= HELPER_CANCELLATION_CONFIRMATION_TIMEOUT);
                assert!(started.elapsed() < Duration::from_secs(1));
                assert_eq!(failures.len(), 1);
                assert!(matches!(failures[0], CommandCleanupFailure::StdoutCancellation { .. }));
            },
        );
    }

    #[test]
    fn test_detached_output_is_an_empty_incomplete_snapshot() {
        let output = super::detached_output().expect("detached output is represented as a capture");

        assert!(output.bytes.is_empty());
        assert!(!output.truncated);
        assert!(!output.complete);
    }

    #[test]
    fn test_cancel_and_collect_keeps_empty_incomplete_output_for_detached_reader() {
        run_bounded_test(
            "command_runner::internal::command_io::tests::test_cancel_and_collect_keeps_empty_incomplete_output_for_detached_reader",
            || {
                let release = Arc::new(AtomicBool::new(false));
                let release_on_drop = Arc::clone(&release);
                let _release_guard = ReleaseGuard::new(move || release_on_drop.store(true));
                let stdout = blocked_reader(&release, "stdout cancellation failed");
                let stderr = completed_reader(IoCancellation::pair().expect("stderr cancellation should initialize").0);
                let status = std::process::Command::new("rustc")
                    .arg("--version")
                    .status()
                    .expect("rustc should provide an exit status");

                let (result, failures, pending) =
                    CommandIo::new(stdout, stderr, None).cancel_and_collect("command", status, || Ok(Duration::ZERO));
                release.store(true);
                pending.join("command");
                let output = result.expect("detaching a reader should still produce a command result");

                assert!(output.stdout().is_empty());
                assert!(!output.stdout_complete());
                assert_eq!(failures.len(), 1);
                assert!(matches!(failures[0], CommandCleanupFailure::StdoutCancellation { .. }));
            },
        );
    }

    #[test]
    fn test_cancel_and_collect_without_stdin_preserves_joined_output_snapshot() {
        let stdout = OutputReader::new(
            thread::spawn(|| {
                Ok(CapturedOutput {
                    bytes: b"stdout snapshot".to_vec(),
                    truncated: false,
                    complete: true,
                })
            }),
            IoCancellation::pair().expect("stdout cancellation should initialize").0,
        );
        let stderr = OutputReader::new(
            thread::spawn(|| {
                Ok(CapturedOutput {
                    bytes: b"stderr snapshot".to_vec(),
                    truncated: false,
                    complete: true,
                })
            }),
            IoCancellation::pair().expect("stderr cancellation should initialize").0,
        );
        let status = std::process::Command::new("rustc")
            .arg("--version")
            .status()
            .expect("rustc should provide an exit status");

        let (result, failures, pending) =
            CommandIo::new(stdout, stderr, None).cancel_and_collect("command", status, || Ok(Duration::from_millis(3)));
        pending.join("command");
        let output = result.expect("successfully joined readers should produce output");

        assert_eq!(output.stdout(), b"stdout snapshot");
        assert_eq!(output.stderr(), b"stderr snapshot");
        assert!(output.stdout_complete());
        assert!(output.stderr_complete());
        assert_eq!(output.elapsed(), Duration::from_millis(3));
        assert!(failures.is_empty());
    }

    #[test]
    fn test_finish_helpers_orders_all_cancellation_failures_by_helper() {
        let stdout = completed_reader(IoCancellation::failing("stdout cancellation failed"));
        let stderr = completed_reader(IoCancellation::failing("stderr cancellation failed"));
        let stdin = completed_writer(IoCancellation::failing("stdin cancellation failed"));
        wait_for_completion(|| stdout.is_finished());
        wait_for_completion(|| stderr.is_finished());
        wait_for_completion(|| stdin.is_finished());

        let failures = CommandIo::new(stdout, stderr, Some(stdin)).cancel_and_join("test command");

        assert_eq!(failures.len(), 3);
        assert!(matches!(failures[0], CommandCleanupFailure::StdoutCancellation { .. }));
        assert!(matches!(failures[1], CommandCleanupFailure::StderrCancellation { .. }));
        assert!(matches!(failures[2], CommandCleanupFailure::StdinCancellation { .. }));
    }

    #[test]
    fn test_finish_helpers_orders_io_before_cancellation_for_each_helper() {
        let stdout = OutputReader::new(
            thread::spawn(|| {
                Err(super::super::output_capture_error::OutputCaptureError::Read {
                    source: io::Error::other("stdout read failed"),
                    output: CapturedOutput::default(),
                })
            }),
            IoCancellation::failing("stdout cancellation failed"),
        );
        let stderr = OutputReader::new(
            thread::spawn(|| {
                Err(super::super::output_capture_error::OutputCaptureError::Read {
                    source: io::Error::other("stderr read failed"),
                    output: CapturedOutput::default(),
                })
            }),
            IoCancellation::failing("stderr cancellation failed"),
        );
        let stdin = StdinWriter::new(
            thread::spawn(|| Err(io::Error::other("stdin write failed"))),
            IoCancellation::failing("stdin cancellation failed"),
        );
        wait_for_completion(|| stdout.is_finished());
        wait_for_completion(|| stderr.is_finished());
        wait_for_completion(|| stdin.is_finished());

        let failures = CommandIo::new(stdout, stderr, Some(stdin)).cancel_and_join("test command");

        assert_eq!(failures.len(), 6);
        assert!(matches!(failures[0], CommandCleanupFailure::StdoutRead { .. }));
        assert!(matches!(failures[1], CommandCleanupFailure::StdoutCancellation { .. }));
        assert!(matches!(failures[2], CommandCleanupFailure::StderrRead { .. }));
        assert!(matches!(failures[3], CommandCleanupFailure::StderrCancellation { .. }));
        assert!(matches!(failures[4], CommandCleanupFailure::Stdin { .. }));
        assert!(matches!(failures[5], CommandCleanupFailure::StdinCancellation { .. }));
    }

    #[test]
    fn test_started_helpers_share_one_confirmation_deadline() {
        let release = Arc::new(AtomicBool::new(false));
        let _release_on_drop = ReleaseOnDrop(Arc::clone(&release));
        let stdout = blocked_reader(&release, "stdout cancellation failed");
        let stderr = blocked_reader(&release, "stderr cancellation failed");
        let stdin = blocked_writer(&release, "stdin cancellation failed");

        let mut deadlines = Vec::new();
        let mut confirm = |is_finished: &dyn Fn() -> bool, deadline: Instant| {
            assert!(!is_finished());
            deadlines.push(deadline);
            false
        };
        let failures = finish_helpers_with_wait(
            "test command",
            Some(stdout),
            Some(stderr),
            Some(stdin),
            &mut confirm,
            |stdout_result,
             stderr_result,
             stdin_result,
             stdout_cancellation,
             stderr_cancellation,
             stdin_cancellation| {
                let mut failures = Vec::new();
                super::push_stdout_failures(&mut failures, stdout_result, stdout_cancellation);
                super::push_stderr_failures(&mut failures, stderr_result, stderr_cancellation);
                super::push_stdin_failures(&mut failures, stdin_result, stdin_cancellation);
                failures
            },
        );

        assert_eq!(deadlines.len(), 3);
        assert_eq!(deadlines[0], deadlines[1]);
        assert_eq!(deadlines[1], deadlines[2]);
        assert_eq!(failures.len(), 3);
        assert!(matches!(failures[0], CommandCleanupFailure::StdoutCancellation { .. }));
        assert!(matches!(failures[1], CommandCleanupFailure::StderrCancellation { .. }));
        assert!(matches!(failures[2], CommandCleanupFailure::StdinCancellation { .. }));
    }

    #[cfg(windows)]
    #[test]
    fn test_error_not_found_requires_bounded_helper_confirmation() {
        run_bounded_test(
            "command_runner::internal::command_io::tests::test_error_not_found_requires_bounded_helper_confirmation",
            || {
                let release = Arc::new(AtomicBool::new(false));
                let release_on_drop = Arc::clone(&release);
                let _release_guard = ReleaseGuard::new(move || release_on_drop.store(true));
                let worker_release = Arc::clone(&release);
                let reader = OutputReader::new(
                    thread::spawn(move || {
                        while !worker_release.load() {
                            thread::yield_now();
                        }
                        Ok(CapturedOutput::default())
                    }),
                    IoCancellation::failing_raw_os_error(1168),
                );
                let started = Instant::now();

                let failures = cancel_and_join_started_helpers("test command", Some(reader), None, None);
                let elapsed = started.elapsed();
                release.store(true);

                assert!(elapsed >= HELPER_CANCELLATION_CONFIRMATION_TIMEOUT);
                assert!(matches!(
                    failures.as_slice(),
                    [CommandCleanupFailure::StdoutCancellation { source }]
                        if source.raw_os_error() == Some(1168)
                ));
            },
        );
    }

    #[test]
    fn test_bounded_helper_confirmation_reaps_stalled_child() {
        const TEST_NAME: &str =
            "command_runner::internal::command_io::tests::test_bounded_helper_confirmation_reaps_stalled_child";

        let result = crate::tests::bounded_test_process::run_bounded_test_with_stall(
            TEST_NAME,
            Duration::from_millis(150),
            Duration::from_secs(3),
            || {
                assert!(
                    crate::tests::bounded_test_process::run_stalled_child_if_selected(TEST_NAME),
                    "stalled child selector must match exactly"
                );
            },
        );
        let Some(result) = result else {
            return;
        };

        assert!(result.timed_out, "stalled child must expire its deadline");
        assert!(
            result.elapsed >= Duration::from_millis(150),
            "deadline starts after readiness"
        );
        assert!(result.elapsed < Duration::from_secs(2), "deadline must remain bounded");
        assert!(result.reaped, "stalled child must be terminated and reaped");
        assert!(
            !result.fallback_exit_observed,
            "monitor must terminate before the fallback exit"
        );
        assert!(
            !result.completed,
            "a timed out child must not publish completion evidence"
        );
        assert!(
            result
                .error
                .as_deref()
                .is_some_and(|message| message.contains("deadline")),
            "late successful exit must not replace the timeout classification: {:?}",
            result.error
        );
    }

    #[cfg(windows)]
    #[test]
    fn test_error_not_found_is_benign_after_helper_completion() {
        let reader = completed_reader(IoCancellation::failing_raw_os_error(1168));
        wait_for_completion(|| reader.is_finished());

        let failures = cancel_and_join_started_helpers("test command", Some(reader), None, None);

        assert!(failures.is_empty());
    }

    #[test]
    fn test_finish_helpers_keeps_output_error_primary_to_cancellation_failure() {
        let reader = OutputReader::new(
            thread::spawn(|| {
                Err(super::super::output_capture_error::OutputCaptureError::Read {
                    source: io::Error::other("stdout read failed"),
                    output: CapturedOutput::default(),
                })
            }),
            IoCancellation::failing("stdout cancellation failed"),
        );
        wait_for_completion(|| reader.is_finished());
        let (stderr_cancellation, _stderr_token) = IoCancellation::pair().expect("stderr cancellation should create");
        let stderr = completed_reader(stderr_cancellation);

        let (output, failures, pending) = CommandIo::new(reader, stderr, None).cancel_and_collect(
            "test command",
            std::process::Command::new("rustc")
                .arg("--version")
                .status()
                .expect("rustc should provide an exit status"),
            || Ok(Duration::ZERO),
        );
        pending.join("test command");

        assert!(matches!(
            output.expect_err("reader failure should remain primary").reason(),
            crate::CommandErrorReason::ReadOutputFailed { .. }
        ));
        assert_eq!(failures.len(), 1);
        assert!(matches!(failures[0], CommandCleanupFailure::StdoutCancellation { .. }));
    }
}
