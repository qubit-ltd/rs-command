// =============================================================================
//    Copyright (c) 2025 - 2026 Haixing Hu.
//
//    SPDX-License-Identifier: Apache-2.0
//
//    Licensed under the Apache License, Version 2.0.
// =============================================================================
//! Linearizes cancellation against the first operation with external effects.
use std::sync::Mutex;

use qubit_operation::StopReason;

use super::internal::StartPermit;
use super::internal::State;
use crate::CommandCancellation;
use crate::execution::contracts::StopPort;

/// Represents the start gate state or contract used by managed command
/// execution.
#[derive(Debug, Default)]
pub(crate) struct StartGate {
    /// Stores the state value used by this execution component.
    state: Mutex<State>,
    /// Stores the cancellation value used by this execution component.
    cancellation: CommandCancellation,
}

impl StartGate {
    /// Accepts an attached external cancellation without propagating local
    /// stops back into the caller-owned token, and reports whether a stop has
    /// been accepted by this gate.
    pub(crate) fn observe_external_cancellation(&self) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !state
            .external_cancellation
            .as_ref()
            .is_some_and(CommandCancellation::is_cancelled)
        {
            return state.stopped;
        }
        state.stopped = true;
        state.reason.get_or_insert(StopReason::UserCancelled);
        self.cancellation.cancel();
        state.stopped
    }

    /// Returns a permit only when no stop request has won the start race.
    pub(crate) fn authorize(&self) -> Option<StartPermit> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state
            .external_cancellation
            .as_ref()
            .is_some_and(CommandCancellation::is_cancelled)
        {
            state.stopped = true;
            state.reason.get_or_insert(StopReason::UserCancelled);
            self.cancellation.cancel();
        }
        if state.stopped {
            return None;
        }
        if state.authorized {
            return Some(StartPermit(()));
        }
        state.authorized = true;
        Some(StartPermit(()))
    }

    /// Records stop without waiting for the authorized system call to finish.
    ///
    /// # Parameters
    pub(crate) fn request_stop(&self, reason: StopReason) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let won_before_start = !state.authorized;
        state.stopped = true;
        state.reason.get_or_insert(reason);
        self.cancellation.cancel();
        won_before_start
    }

    #[cfg(test)]
    pub(crate) fn stop_requested(&self) -> bool {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).stopped
    }

    /// Performs the stop reason step in the managed command execution
    /// lifecycle.
    pub(crate) fn stop_reason(&self) -> Option<StopReason> {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).reason
    }
}

impl StartGate {
    /// Performs the cancellation step in the managed command execution
    /// lifecycle.
    pub(crate) fn cancellation(&self) -> CommandCancellation {
        self.cancellation.clone()
    }

    /// Stores the attach external cancellation value used by this execution
    /// component.
    ///
    /// # Parameters
    /// * `cancellation`: Optional external cancellation source attached to this
    ///   start gate.
    pub(crate) fn attach_external_cancellation(&self, cancellation: Option<CommandCancellation>) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.external_cancellation = cancellation;
        if state
            .external_cancellation
            .as_ref()
            .is_some_and(CommandCancellation::is_cancelled)
        {
            state.stopped = true;
            state.reason.get_or_insert(StopReason::UserCancelled);
            self.cancellation.cancel();
        }
    }
}

impl StopPort for StartGate {
    /// Records a stop request unless start authorization has already won.
    ///
    /// # Parameters
    /// * `reason`: Stop reason to retain if this request wins the race.
    fn request_stop(&self, reason: StopReason) {
        let _ = Self::request_stop(self, reason);
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::fs;
    use std::io;
    use std::io::Cursor;
    use std::io::Read;
    use std::sync::Arc;
    use std::sync::Mutex;
    #[cfg(unix)]
    use std::task::Waker;
    use std::thread;
    #[cfg(unix)]
    use std::time::Duration;
    #[cfg(unix)]
    use std::time::Instant;

    use qubit_atomic::atomic::primitive::AtomicBool;
    use qubit_atomic::atomic::primitive::AtomicU64;
    use qubit_operation::StopReason;

    use super::StartGate;
    use crate::Command;
    use crate::CommandErrorKind;
    use crate::CommandRunOptions;
    use crate::CommandRunner;
    use crate::execution::contracts::StopPort;
    use crate::session::contracts::SessionBridge;

    #[cfg(unix)]
    struct ManualContextClock {
        domain: qubit_operation::ClockDomainId,
        ticks: Arc<AtomicU64>,
    }

    #[cfg(unix)]
    impl qubit_operation::ClockSource for ManualContextClock {
        fn now(&self) -> qubit_operation::MonotonicTime {
            qubit_operation::MonotonicTime::new(self.domain, self.ticks.load_seq_cst())
        }

        fn register_deadline(
            &self,
            _at: qubit_operation::MonotonicTime,
            _wake: Waker,
        ) -> Box<dyn qubit_operation::TimerRegistration> {
            struct NoopRegistration;
            impl qubit_operation::TimerRegistration for NoopRegistration {
                fn cancel(self: Box<Self>) {}
            }
            Box::new(NoopRegistration)
        }
    }

    struct RecordingBridge {
        stdin: Mutex<Cursor<Vec<u8>>>,
        stdout: Mutex<Vec<u8>>,
        stderr: Mutex<Vec<u8>>,
        closed: AtomicBool,
        broken_pipe: AtomicBool,
        output_limit: Option<u64>,
        observed_output: AtomicU64,
    }

    impl RecordingBridge {
        fn new(stdin: &[u8], output_limit: Option<u64>) -> Self {
            Self {
                stdin: Mutex::new(Cursor::new(stdin.to_vec())),
                stdout: Mutex::new(Vec::new()),
                stderr: Mutex::new(Vec::new()),
                closed: AtomicBool::new(false),
                broken_pipe: AtomicBool::new(false),
                output_limit,
                observed_output: AtomicU64::new(0),
            }
        }

        fn record(&self, output: &Mutex<Vec<u8>>, bytes: &[u8]) {
            output.lock().unwrap().extend_from_slice(bytes);
            self.observed_output.seq_cst().fetch_add(bytes.len() as u64);
        }
    }

    impl SessionBridge for RecordingBridge {
        fn read_stdin(&self, buffer: &mut [u8]) -> io::Result<usize> {
            self.stdin.lock().unwrap().read(buffer)
        }

        fn write_stdout(&self, bytes: &[u8]) -> io::Result<()> {
            self.record(&self.stdout, bytes);
            Ok(())
        }

        fn write_stderr(&self, bytes: &[u8]) -> io::Result<()> {
            self.record(&self.stderr, bytes);
            Ok(())
        }

        fn close_stdin(&self) {
            self.closed.store_seq_cst(true);
        }

        fn stdin_broken_pipe(&self) -> bool {
            self.broken_pipe.load_seq_cst()
        }

        fn record_stdin_broken_pipe(&self) {
            self.broken_pipe.store_seq_cst(true);
        }

        fn output_budget_exceeded(&self) -> bool {
            self.output_limit
                .is_some_and(|limit| self.observed_output.load_seq_cst() > limit)
        }

        fn output_budget_limit(&self) -> Option<u64> {
            self.output_limit
        }

        fn output_bytes_observed(&self) -> u64 {
            self.observed_output.load_seq_cst()
        }
    }

    #[test]
    fn test_recording_bridge_tracks_broken_stdin_and_output_budget() {
        let bridge = RecordingBridge::new(b"input", Some(2));

        assert!(!bridge.stdin_broken_pipe());
        bridge.record_stdin_broken_pipe();
        assert!(bridge.stdin_broken_pipe());
        assert_eq!(bridge.output_budget_limit(), Some(2));

        bridge.write_stdout(b"ab").unwrap();
        assert_eq!(bridge.output_bytes_observed(), 2);
        assert!(!bridge.output_budget_exceeded());
        bridge.write_stderr(b"c").unwrap();
        assert_eq!(bridge.output_bytes_observed(), 3);
        assert!(bridge.output_budget_exceeded());
    }

    #[test]
    fn test_stop_wins_start_gate() {
        let gate = StartGate::default();
        assert!(gate.request_stop(StopReason::UserCancelled));
        assert!(gate.authorize().is_none());
    }

    #[test]
    fn test_stop_port_trait_request_cancels_before_authorization_and_keeps_first_reason() {
        let gate = StartGate::default();
        let cancellation = gate.cancellation();

        StopPort::request_stop(&gate, StopReason::Timeout);
        StopPort::request_stop(&gate, StopReason::UserCancelled);

        assert!(gate.authorize().is_none());
        assert!(cancellation.is_cancelled());
        assert_eq!(gate.stop_reason(), Some(StopReason::Timeout));
    }

    #[test]
    fn test_attaching_external_cancellation_after_stop_does_not_cancel_shared_token() {
        let gate = StartGate::default();
        let external = crate::CommandCancellation::new();

        gate.request_stop(StopReason::Timeout);
        gate.attach_external_cancellation(Some(external.clone()));

        assert!(!external.is_cancelled());
        assert_eq!(gate.stop_reason(), Some(StopReason::Timeout));
        assert!(gate.authorize().is_none());
    }

    #[test]
    fn test_stop_after_external_cancellation_attachment_is_operation_local() {
        let gate = StartGate::default();
        let gate_cancellation = gate.cancellation();
        let external = crate::CommandCancellation::new();
        gate.attach_external_cancellation(Some(external.clone()));

        assert!(!external.is_cancelled());
        assert!(gate.request_stop(StopReason::Timeout));

        assert!(!external.is_cancelled());
        assert!(gate_cancellation.is_cancelled());
        assert_eq!(gate.stop_reason(), Some(StopReason::Timeout));
        assert!(gate.authorize().is_none());
    }

    #[test]
    fn test_side_effect_authorization_wins_stop_gate() {
        let gate = StartGate::default();
        assert!(gate.authorize().is_some());
        assert!(!gate.request_stop(StopReason::UserCancelled));
        assert!(gate.stop_requested());
    }

    #[test]
    fn test_independent_activations_have_independent_stop_gates() {
        let first = StartGate::default();
        let second = StartGate::default();
        first.request_stop(StopReason::UserCancelled);
        assert!(first.authorize().is_none());
        assert!(second.authorize().is_some());
    }

    #[test]
    fn test_stopping_one_gate_does_not_cancel_a_shared_external_token() {
        let first = StartGate::default();
        let second = StartGate::default();
        let shared = crate::CommandCancellation::new();
        first.attach_external_cancellation(Some(shared.clone()));
        second.attach_external_cancellation(Some(shared.clone()));

        first.request_stop(StopReason::UserCancelled);

        assert!(!shared.is_cancelled());
        assert!(first.authorize().is_none());
        assert!(second.authorize().is_some());
    }

    #[test]
    fn test_external_cancellation_and_timeout_keep_first_accepted_reason() {
        let gate = StartGate::default();
        let external = crate::CommandCancellation::new();
        gate.attach_external_cancellation(Some(external.clone()));

        gate.request_stop(StopReason::Timeout);
        external.cancel();
        assert!(gate.observe_external_cancellation());
        assert_eq!(gate.stop_reason(), Some(StopReason::Timeout));

        let other = StartGate::default();
        let other_external = crate::CommandCancellation::new();
        other.attach_external_cancellation(Some(other_external.clone()));
        other_external.cancel();
        assert!(other.observe_external_cancellation());
        other.request_stop(StopReason::Timeout);
        assert_eq!(other.stop_reason(), Some(StopReason::UserCancelled));
    }

    #[test]
    fn test_external_cancel_before_authorization_prevents_start() {
        let gate = StartGate::default();
        let cancellation = crate::CommandCancellation::new();
        gate.attach_external_cancellation(Some(cancellation.clone()));
        cancellation.cancel();
        assert!(gate.authorize().is_none());
        assert_eq!(gate.stop_reason(), Some(StopReason::UserCancelled));
    }

    #[test]
    fn test_runner_preflight_external_cancellation_records_gate_reason() {
        let gate = Arc::new(StartGate::default());
        let external = crate::CommandCancellation::new();
        gate.attach_external_cancellation(Some(external.clone()));
        external.cancel();

        let error = CommandRunner::without_timeout()
            .run_with_tree_policy(
                Command::new("__qubit_preflight_must_not_start__"),
                CommandRunOptions::new().cancellation(external),
                crate::command_runner::RunTreePolicy {
                    start_gate: Some(Arc::clone(&gate)),
                    ..Default::default()
                },
            )
            .expect_err("cancelled preflight should prevent startup");

        assert_eq!(error.kind(), CommandErrorKind::CancelledBeforeStart);
        assert_eq!(gate.stop_reason(), Some(StopReason::UserCancelled));
    }

    #[test]
    fn test_new_gate_authorizes_once_and_dropping_permit_does_not_undo_commit() {
        let gate = StartGate::default();
        let cancellation = gate.cancellation();

        assert!(!gate.stop_requested());
        assert_eq!(gate.stop_reason(), None);
        {
            let _permit = gate.authorize().expect("new gate should authorize startup");
        }

        assert!(gate.authorize().is_some());
        assert!(!gate.request_stop(StopReason::UserCancelled));
        assert!(cancellation.is_cancelled());
        assert_eq!(gate.stop_reason(), Some(StopReason::UserCancelled));
    }

    #[test]
    fn test_attaching_absent_external_cancellation_leaves_gate_authorizable() {
        let gate = StartGate::default();
        gate.attach_external_cancellation(None);

        assert!(!gate.stop_requested());
        assert_eq!(gate.stop_reason(), None);
        assert!(gate.authorize().is_some());
    }

    #[test]
    fn test_attaching_pre_cancelled_external_token_stops_and_cancels_gate() {
        let gate = StartGate::default();
        let gate_cancellation = gate.cancellation();
        let external = crate::CommandCancellation::new();
        external.cancel();

        gate.attach_external_cancellation(Some(external.clone()));

        assert!(external.is_cancelled());
        assert!(gate_cancellation.is_cancelled());
        assert!(gate.stop_requested());
        assert_eq!(gate.stop_reason(), Some(StopReason::UserCancelled));
        assert!(gate.authorize().is_none());
    }

    #[test]
    fn test_poisoned_start_gate_state_keeps_stop_and_authorization_contracts() {
        let gate = Arc::new(StartGate::default());
        let poison_gate = Arc::clone(&gate);
        let _ = thread::spawn(move || {
            let _state = poison_gate.state.lock().unwrap();
            panic!("poison the gate state for recovery coverage");
        })
        .join();

        assert!(
            !gate.observe_external_cancellation(),
            "a poisoned gate without an external cancellation should remain unstopped"
        );

        let cancellation = gate.cancellation();
        assert!(gate.authorize().is_some());
        assert!(!gate.request_stop(StopReason::Timeout));
        assert!(gate.stop_requested());
        assert_eq!(gate.stop_reason(), Some(StopReason::Timeout));
        assert!(cancellation.is_cancelled());

        let external = crate::CommandCancellation::new();
        gate.attach_external_cancellation(Some(external.clone()));
        assert!(!external.is_cancelled());
    }

    #[test]
    fn test_authorization_and_stop_race_has_one_linearized_winner() {
        for _ in 0..64 {
            let gate = Arc::new(StartGate::default());
            let barrier = Arc::new(std::sync::Barrier::new(3));
            let authorizing_gate = Arc::clone(&gate);
            let authorizing_barrier = Arc::clone(&barrier);
            let authorize = thread::spawn(move || {
                authorizing_barrier.wait();
                authorizing_gate.authorize().is_some()
            });
            let stopping_gate = Arc::clone(&gate);
            let stopping_barrier = Arc::clone(&barrier);
            let stop_won = thread::spawn(move || {
                stopping_barrier.wait();
                stopping_gate.request_stop(StopReason::UserCancelled)
            });

            barrier.wait();
            let authorized = authorize.join().unwrap();
            let stop_won_before_authorization = stop_won.join().unwrap();

            assert_eq!(authorized, !stop_won_before_authorization);
            assert!(gate.stop_requested());
            assert!(gate.cancellation().is_cancelled());
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_session_bridge_moves_stdin_and_both_output_streams() {
        let bridge = Arc::new(RecordingBridge::new(b"from-session\n", None));
        let gate = Arc::new(StartGate::default());
        let output = CommandRunner::without_timeout()
            .run_with_tree_policy(
                Command::new("sh")
                    .arg("-c")
                    .arg("read value; printf '%s' \"$value\"; printf 'stderr' >&2"),
                CommandRunOptions::new().cancellation(gate.cancellation()),
                crate::command_runner::RunTreePolicy {
                    managed_policy: Some(crate::ProcessTreePolicy::Managed),
                    start_gate: Some(Arc::clone(&gate)),
                    session_bridge: Some(Arc::clone(&bridge) as Arc<dyn SessionBridge>),
                    ..Default::default()
                },
            )
            .expect("session command should complete");

        assert_eq!(output.stdout(), b"from-session");
        assert_eq!(bridge.stdout.lock().unwrap().as_slice(), b"from-session");
        assert_eq!(bridge.stderr.lock().unwrap().as_slice(), b"stderr");
        assert!(bridge.closed.load_seq_cst());
    }

    #[cfg(unix)]
    #[test]
    fn test_session_output_budget_stops_child_with_configured_and_observed_counts() {
        let bridge = Arc::new(RecordingBridge::new(b"", Some(2)));
        let gate = Arc::new(StartGate::default());
        let error = CommandRunner::without_timeout()
            .run_with_tree_policy(
                Command::new("sh").arg("-c").arg("printf abc; exec sleep 30"),
                CommandRunOptions::new().cancellation(gate.cancellation()),
                crate::command_runner::RunTreePolicy {
                    managed_policy: Some(crate::ProcessTreePolicy::Managed),
                    start_gate: Some(Arc::clone(&gate)),
                    session_bridge: Some(Arc::clone(&bridge) as Arc<dyn SessionBridge>),
                    ..Default::default()
                },
            )
            .expect_err("aggregate session limit should stop the child");

        assert_eq!(error.kind(), CommandErrorKind::OutputLimitExceeded);
        assert!(matches!(
            error.reason(),
            crate::CommandErrorReason::OutputLimitExceeded { limit: 2, observed: 3 }
        ));
    }

    #[cfg(unix)]
    #[test]
    fn test_active_command_observes_inherited_operation_deadline() {
        let directory = tempfile::tempdir().unwrap();
        let ready = directory.path().join("deadline-active");
        let ready_arg = ready.to_string_lossy().into_owned();
        let domain = qubit_operation::ClockDomainId::new_unique();
        let ticks = Arc::new(AtomicU64::new(0));
        let clock: Arc<dyn qubit_operation::ClockSource> = Arc::new(ManualContextClock {
            domain,
            ticks: Arc::clone(&ticks),
        });
        let context = qubit_operation::OperationContext::new(qubit_operation::ContextOptions {
            clock: Some(clock),
            deadline: Some(qubit_operation::Deadline::at(qubit_operation::MonotonicTime::new(
                domain, 1,
            ))),
            budget: None,
        })
        .unwrap();
        let gate = Arc::new(StartGate::default());
        let run_gate = Arc::clone(&gate);
        let runner_context = context.clone();
        let runner = thread::spawn(move || {
            CommandRunner::without_timeout().run_with_tree_policy(
                Command::new("sh")
                    .arg("-c")
                    .arg("touch \"$1\"; exec sleep 30")
                    .arg("managed-test")
                    .arg(&ready_arg),
                CommandRunOptions::new().cancellation(run_gate.cancellation()),
                crate::command_runner::RunTreePolicy {
                    managed_policy: Some(crate::ProcessTreePolicy::Managed),
                    start_gate: Some(Arc::clone(&run_gate)),
                    operation_context: Some(runner_context),
                    ..Default::default()
                },
            )
        });
        let started = Instant::now();
        while !ready.exists() && started.elapsed() < Duration::from_secs(5) {
            thread::yield_now();
        }
        assert!(ready.exists(), "child did not reach its active marker");
        ticks.store_seq_cst(1);
        let error = runner.join().unwrap().unwrap_err();
        assert_eq!(error.kind(), CommandErrorKind::Cancelled);
        assert_eq!(context.stop_reason(), Some(StopReason::Timeout));
    }

    #[cfg(unix)]
    #[test]
    fn test_stop_before_commit_does_not_spawn_or_truncate() {
        let directory = tempfile::tempdir().unwrap();
        let marker = directory.path().join("spawned");
        let tee = directory.path().join("tee");
        let marker_arg = marker.to_string_lossy().into_owned();
        fs::write(&tee, b"keep").unwrap();
        let gate = Arc::new(StartGate::default());
        gate.request_stop(StopReason::UserCancelled);
        let result = CommandRunner::without_timeout().run_with_tree_policy(
            Command::new("sh")
                .arg("-c")
                .arg("touch \"$1\"")
                .arg("managed-test")
                .arg(&marker_arg),
            CommandRunOptions::new()
                .cancellation(gate.cancellation())
                .tee_stdout_to_file(&tee),
            crate::command_runner::RunTreePolicy {
                managed_policy: Some(crate::ProcessTreePolicy::Managed),
                start_gate: Some(Arc::clone(&gate)),
                ..Default::default()
            },
        );
        assert_eq!(result.unwrap_err().kind(), CommandErrorKind::CancelledBeforeStart);
        assert!(!marker.exists());
        assert_eq!(fs::read(&tee).unwrap(), b"keep");
    }

    #[cfg(unix)]
    #[test]
    fn test_stop_after_spawn_reaches_child_and_waits_for_runner_cleanup() {
        let directory = tempfile::tempdir().unwrap();
        let ready = directory.path().join("ready");
        let ready_arg = ready.to_string_lossy().into_owned();
        let gate = Arc::new(StartGate::default());
        let external = crate::CommandCancellation::new();
        gate.attach_external_cancellation(Some(external.clone()));
        let run_gate = Arc::clone(&gate);
        let run_external = external.clone();
        let runner = thread::spawn(move || {
            CommandRunner::without_timeout().run_with_tree_policy(
                Command::new("sh")
                    .arg("-c")
                    .arg("touch \"$1\"; exec sleep 30")
                    .arg("managed-test")
                    .arg(&ready_arg),
                CommandRunOptions::new().cancellation(run_external),
                crate::command_runner::RunTreePolicy {
                    managed_policy: Some(crate::ProcessTreePolicy::Managed),
                    start_gate: Some(Arc::clone(&run_gate)),
                    ..Default::default()
                },
            )
        });
        let started = Instant::now();
        let ready_path = directory.path().join("ready");
        while !ready_path.exists() && started.elapsed() < Duration::from_secs(5) {
            thread::yield_now();
        }
        assert!(ready_path.exists(), "child did not reach its readiness marker");
        gate.request_stop(StopReason::UserCancelled);
        let result = runner.join().expect("runner thread should join");
        assert_eq!(result.unwrap_err().kind(), CommandErrorKind::Cancelled);
        assert!(!external.is_cancelled());
    }
}
