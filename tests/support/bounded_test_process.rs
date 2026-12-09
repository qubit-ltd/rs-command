// =============================================================================
//    Copyright (c) 2025 - 2026 Haixing Hu.
//
//    SPDX-License-Identifier: Apache-2.0
//
//    Licensed under the Apache License, Version 2.0.
// =============================================================================

use std::fs;
use std::io;
use std::io::Read;
use std::process::Child;
use std::process::Command;
use std::process::ExitStatus;
use std::process::Stdio;
use std::thread;
use std::time::Duration;
use std::time::Instant;

const CHILD_MARKER: &str = "QUBIT_COMMAND_BOUNDED_TEST_CHILD";
const EVIDENCE_DIR: &str = "QUBIT_COMMAND_BOUNDED_TEST_EVIDENCE_DIR";
const DIAGNOSTIC_FILE: &str = "diagnostic";
const MAX_DIAGNOSTIC_BYTES: u64 = 4096;
const READY_MARKER: &str = "QUBIT_COMMAND_BOUNDED_TEST_READY_MARKER";
const REAP_POLL_INTERVAL: Duration = Duration::from_millis(10);
const REAP_GRACE: Duration = Duration::from_secs(1);

enum ReapState<T> {
    Reaped(T),
    Unconfirmed(Option<io::Error>),
}

struct TerminationResult<T> {
    kill: io::Result<()>,
    reap: ReapState<T>,
}

fn terminate_and_reap_with<T>(
    kill: io::Result<()>,
    mut observe: impl FnMut() -> io::Result<Option<T>>,
    poll_interval: Duration,
    grace: Duration,
) -> TerminationResult<T> {
    let deadline = Instant::now() + grace;
    loop {
        match observe() {
            Ok(Some(status)) => {
                return TerminationResult {
                    kill,
                    reap: ReapState::Reaped(status),
                };
            }
            Ok(None) => {}
            Err(error) => {
                return TerminationResult {
                    kill,
                    reap: ReapState::Unconfirmed(Some(error)),
                };
            }
        }
        if Instant::now() >= deadline {
            return TerminationResult {
                kill,
                reap: ReapState::Unconfirmed(None),
            };
        }
        thread::sleep(poll_interval.min(deadline.saturating_duration_since(Instant::now())));
    }
}

fn termination_error(test_name: &str, pid: u32, result: TerminationResult<ExitStatus>) -> String {
    let kill_error = result.kill.err().map(|error| error.to_string());
    match result.reap {
        ReapState::Reaped(status) => format!(
            "selector {test_name:?} pid {pid} kill_error={kill_error:?} reap_state=reaped (exit status {status})"
        ),
        ReapState::Unconfirmed(observe_error) => format!(
            "selector {test_name:?} pid {pid} kill_error={kill_error:?} reap_state=unconfirmed observe_error={:?}",
            observe_error.map(|error| error.to_string())
        ),
    }
}

fn is_expected_hanging_termination(running_timeout: bool, result: &TerminationResult<ExitStatus>) -> bool {
    running_timeout && result.kill.is_ok() && matches!(&result.reap, ReapState::Reaped(status) if !status.success())
}

pub(crate) fn run(test_name: &str, child: impl FnOnce()) {
    if std::env::var_os(CHILD_MARKER).is_some() {
        child();
        write_completion_evidence();
        return;
    }
    let error = supervise(test_name, Duration::from_secs(15), false);
    assert!(error.is_none(), "bounded test subprocess failed: {error:?}");
}

pub(crate) fn run_with_timeout(test_name: &str, timeout: Duration, expected_diagnostic: &str, child: impl FnOnce()) {
    if std::env::var_os(CHILD_MARKER).is_some() {
        child();
        write_completion_evidence();
        return;
    }

    let error = supervise(test_name, timeout, true);
    assert!(
        error.as_ref().is_some_and(|reason| {
            reason.contains(&format!("selector {test_name:?}"))
                && reason.contains(&format!("exceeded {timeout:?} deadline"))
                && reason.contains("reap_state=reaped")
                && reason.contains("expected_hang=true")
                && reason.contains(expected_diagnostic)
        }),
        "bounded test subprocess should time out and be reaped: {error:?}"
    );
}

fn supervise(test_name: &str, timeout: Duration, hang: bool) -> Option<String> {
    let evidence_dir = tempfile::tempdir().expect("completion evidence directory should be created");
    let mut command = Command::new(std::env::current_exe().expect("test executable should be available"));
    command
        .args(["--exact", test_name, "--nocapture", "--test-threads=1"])
        .env(CHILD_MARKER, "1")
        .env(EVIDENCE_DIR, evidence_dir.path())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if hang {
        let ready_path = evidence_dir.path().join("ready");
        command
            .env("QUBIT_COMMAND_BOUNDED_TEST_HANG", "1")
            .env(READY_MARKER, ready_path);
    }
    let mut process = command.spawn().expect("bounded test subprocess should start");
    if hang
        && let Some(error) = wait_until_ready(
            test_name,
            &mut process,
            evidence_dir.path().join("ready"),
            Duration::from_secs(2),
        )
    {
        return Some(error);
    }
    let Some(status) = wait_for_exit(&mut process, timeout) else {
        let pid = process.id();
        let kill = process.kill();
        let result = terminate_and_reap_with(kill, || process.try_wait(), REAP_POLL_INTERVAL, REAP_GRACE);
        let expected_hang = is_expected_hanging_termination(true, &result);
        let diagnostic = read_diagnostic_fragment(&evidence_dir.path().join(DIAGNOSTIC_FILE))
            .map(|diagnostic| format!("; diagnostic={diagnostic:?}"))
            .unwrap_or_default();
        return Some(match result {
            TerminationResult {
                kill,
                reap: ReapState::Reaped(status),
            } => format!(
                "selector {test_name:?} pid {pid} exceeded {timeout:?} deadline (exit status {status}; kill_error={:?}; reap_state=reaped; expected_hang={expected_hang}){diagnostic}",
                kill.err().map(|error| error.to_string())
            ),
            TerminationResult {
                kill,
                reap: ReapState::Unconfirmed(observe_error),
            } => format!(
                "selector {test_name:?} pid {pid} exceeded {timeout:?} deadline (kill_error={:?}; reap_state=unconfirmed; observe_error={:?}){diagnostic}",
                kill.err().map(|error| error.to_string()),
                observe_error.map(|error| error.to_string())
            ),
        });
    };
    if !status.success() {
        let diagnostic = read_diagnostic_fragment(&evidence_dir.path().join(DIAGNOSTIC_FILE))
            .map(|diagnostic| format!("; diagnostic={diagnostic:?}"))
            .unwrap_or_default();
        return Some(format!("selector {test_name:?} child exited with {status}{diagnostic}"));
    }
    completion_evidence_error(evidence_dir.path(), test_name)
}

fn read_diagnostic_fragment(path: &std::path::Path) -> Option<String> {
    let file = fs::File::open(path).ok()?;
    let truncated = file.metadata().ok()?.len() > MAX_DIAGNOSTIC_BYTES;
    let mut bytes = Vec::new();
    file.take(MAX_DIAGNOSTIC_BYTES).read_to_end(&mut bytes).ok()?;

    let mut diagnostic = String::from_utf8_lossy(&bytes).into_owned();
    if truncated {
        diagnostic.push_str("...[truncated after 4096 bytes]");
    }
    Some(diagnostic)
}

fn wait_until_ready(
    test_name: &str,
    process: &mut Child,
    ready_path: std::path::PathBuf,
    timeout: Duration,
) -> Option<String> {
    let deadline = Instant::now() + timeout;
    loop {
        if ready_path.is_file() {
            return None;
        }
        if let Some(status) = process.try_wait().expect("child exit should be observable") {
            return Some(format!(
                "hanging selector child exited before ready marker with {status}"
            ));
        }
        if Instant::now() >= deadline {
            let pid = process.id();
            let kill = process.kill();
            let result = terminate_and_reap_with(kill, || process.try_wait(), REAP_POLL_INTERVAL, REAP_GRACE);
            return Some(match result {
                TerminationResult {
                    kill,
                    reap: ReapState::Reaped(status),
                } => format!(
                    "selector {test_name:?} pid {pid} hanging child did not become ready within {timeout:?} (exit status {status}; kill_error={:?}; reap_state=reaped)",
                    kill.err().map(|error| error.to_string())
                ),
                other => termination_error(&format!("{test_name:?} ready timeout"), pid, other),
            });
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn wait_for_exit(process: &mut Child, timeout: Duration) -> Option<ExitStatus> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = process.try_wait().expect("child exit should be observable") {
            return Some(status);
        }
        if Instant::now() >= deadline {
            return None;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn completion_evidence_error(directory: &std::path::Path, test_name: &str) -> Option<String> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) => {
            return Some(format!(
                "selector {test_name:?} evidence directory could not be read: {error}"
            ));
        }
    };
    let entries = match entries.collect::<Result<Vec<_>, _>>() {
        Ok(entries) => entries,
        Err(error) => {
            return Some(format!(
                "selector {test_name:?} evidence entry could not be read: {error}"
            ));
        }
    };
    let completed_count = entries.iter().filter(|entry| entry.file_name() == "completed").count();
    let unexpected_entry = entries
        .iter()
        .any(|entry| entry.file_name() != "completed" && entry.file_name() != DIAGNOSTIC_FILE);
    if completed_count != 1
        || unexpected_entry
        || entries
            .iter()
            .any(|entry| !entry.file_type().is_ok_and(|file_type| file_type.is_file()))
    {
        return Some(format!(
            "selector {test_name:?} missing completion evidence or evidence was not unique"
        ));
    }
    None
}

pub(crate) fn record_diagnostic(diagnostic: &str) {
    let directory = std::env::var_os(EVIDENCE_DIR).expect("parent should provide evidence directory");
    fs::write(std::path::PathBuf::from(directory).join(DIAGNOSTIC_FILE), diagnostic)
        .expect("bounded test diagnostic should be written");
}

pub(crate) fn write_ready_evidence() {
    let path = std::env::var_os(READY_MARKER).expect("parent should provide ready marker");
    fs::write(path, b"ready").expect("ready evidence should be written");
}

fn write_completion_evidence() {
    let directory = std::env::var_os(EVIDENCE_DIR).expect("parent should provide evidence directory");
    fs::write(std::path::PathBuf::from(directory).join("completed"), b"completed")
        .expect("completion evidence should be written");
}

pub(crate) fn assert_hanging_child_is_reaped(test_name: &str) {
    let error = supervise(test_name, Duration::from_millis(100), true);
    assert!(
        error.as_ref().is_some_and(|reason| {
            reason.contains(&format!("selector {test_name:?}"))
                && reason.contains("exceeded 100ms deadline")
                && reason.contains("kill_error=None")
                && reason.contains("expected_hang=true")
        }),
        "hanging child should be killed and reaped after its deadline: {error:?}"
    );
}

pub(crate) fn assert_successful_exit_is_not_hanging_termination() {
    let result = TerminationResult {
        kill: Ok(()),
        reap: ReapState::Reaped(successful_exit_status()),
    };
    assert!(
        !is_expected_hanging_termination(true, &result),
        "a successfully exited child must not satisfy the hanging-child self-check"
    );
}

#[cfg(unix)]
fn successful_exit_status() -> ExitStatus {
    use std::os::unix::process::ExitStatusExt;
    ExitStatus::from_raw(0)
}

#[cfg(windows)]
fn successful_exit_status() -> ExitStatus {
    use std::os::windows::process::ExitStatusExt;
    ExitStatus::from_raw(0)
}

pub(crate) fn assert_missing_completion_evidence(test_name: &str) {
    let error = supervise(test_name, Duration::from_secs(15), false);
    assert!(
        error
            .as_ref()
            .is_some_and(|reason| reason.contains("missing completion evidence")),
        "monitor should report missing completion evidence, got {error:?}"
    );
}
