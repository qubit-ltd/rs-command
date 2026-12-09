// =============================================================================
//    Copyright (c) 2026 Haixing Hu.
//
//    SPDX-License-Identifier: Apache-2.0
//
//    Licensed under the Apache License, Version 2.0.
// =============================================================================
//! Bounded subprocess support for tests that can block or detach helper work.

use std::fs;
use std::io;
use std::io::Read;
use std::process::Child;
use std::process::Command;
use std::process::Stdio;
use std::thread;
use std::time::Duration;
use std::time::Instant;

const CHILD_MARKER: &str = "QUBIT_BOUNDED_TEST_CHILD";
const SELECTOR: &str = "QUBIT_BOUNDED_TEST_SELECTOR";
const EVIDENCE_DIR: &str = "QUBIT_BOUNDED_TEST_EVIDENCE_DIR";
const STALLED_CHILD: &str = "QUBIT_BOUNDED_TEST_STALLED_CHILD";
const STALL_FALLBACK: &str = "QUBIT_BOUNDED_TEST_STALL_FALLBACK";
const REAP_POLL_INTERVAL: Duration = Duration::from_millis(10);
const REAP_GRACE: Duration = Duration::from_secs(1);
const STALL_FALLBACK_TIMEOUT: Duration = Duration::from_secs(3);
const DIAGNOSTIC_LIMIT: u64 = 8 * 1024;

pub(crate) enum ReapState<T> {
    Reaped(T),
    Unconfirmed(Option<io::Error>),
}

pub(crate) struct TerminationResult<T> {
    pub(crate) kill: io::Result<()>,
    pub(crate) reap: ReapState<T>,
}

#[derive(Debug)]
pub(crate) struct BoundedTestResult {
    pub(crate) elapsed: Duration,
    pub(crate) timed_out: bool,
    pub(crate) reaped: bool,
    pub(crate) fallback_exit_observed: bool,
    pub(crate) completed: bool,
    pub(crate) error: Option<String>,
}

/// Releases a test helper when its enclosing test returns or unwinds.
pub(crate) struct ReleaseGuard(Option<Box<dyn FnOnce()>>);

impl ReleaseGuard {
    pub(crate) fn new(release: impl FnOnce() + 'static) -> Self {
        Self(Some(Box::new(release)))
    }
}

impl Drop for ReleaseGuard {
    fn drop(&mut self) {
        if let Some(release) = self.0.take() {
            release();
        }
    }
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = terminate_and_reap_with(self.0.kill(), || self.0.try_wait(), REAP_POLL_INTERVAL, REAP_GRACE);
        }
    }
}

pub(crate) fn terminate_and_reap_with<T>(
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
        let now = Instant::now();
        if now >= deadline {
            return TerminationResult {
                kill,
                reap: ReapState::Unconfirmed(None),
            };
        }
        thread::sleep(poll_interval.min(deadline.saturating_duration_since(now)));
    }
}

pub(crate) fn termination_error<T>(test_name: &str, pid: u32, result: TerminationResult<T>) -> String {
    let kill_error = result.kill.err().map(|error| error.to_string());
    match result.reap {
        ReapState::Reaped(_) => {
            format!("selector {test_name:?} pid {pid} termination kill_error={kill_error:?} reap_state=reaped")
        }
        ReapState::Unconfirmed(observe_error) => format!(
            "selector {test_name:?} pid {pid} termination kill_error={kill_error:?} reap_state=unconfirmed observe_error={:?}",
            observe_error.map(|error| error.to_string())
        ),
    }
}

pub(crate) fn run_bounded_test(test_name: &str, body: impl FnOnce()) {
    let result = run_bounded_test_with_config(test_name, Duration::from_secs(15), None, false, body);
    if let Some(error) = result.and_then(|result| result.error) {
        panic!("bounded test subprocess failed: {error}");
    }
}

pub(crate) fn run_bounded_test_with_stall(
    test_name: &str,
    timeout: Duration,
    startup_timeout: Duration,
    body: impl FnOnce(),
) -> Option<BoundedTestResult> {
    run_bounded_test_with_config(test_name, timeout, Some(startup_timeout), true, body)
}

fn run_bounded_test_with_config(
    test_name: &str,
    timeout: Duration,
    startup_timeout: Option<Duration>,
    stalled_child: bool,
    body: impl FnOnce(),
) -> Option<BoundedTestResult> {
    if std::env::var_os(CHILD_MARKER).is_some() {
        assert_eq!(
            std::env::var(SELECTOR).as_deref(),
            Ok(test_name),
            "child test selector must match exactly"
        );
        body();
        let directory = std::env::var_os(EVIDENCE_DIR).expect("parent should provide evidence directory");
        fs::write(std::path::PathBuf::from(directory).join("completed"), b"completed")
            .expect("completion witness should be written after test assertions");
        return None;
    }
    Some(supervise_bounded_test_inner(
        test_name,
        timeout,
        startup_timeout,
        stalled_child,
    ))
}

pub(crate) fn supervise_bounded_test(test_name: &str, timeout: Duration) -> Option<String> {
    supervise_bounded_test_inner(test_name, timeout, None, false).error
}

fn supervise_bounded_test_inner(
    test_name: &str,
    timeout: Duration,
    startup_timeout: Option<Duration>,
    stalled_child: bool,
) -> BoundedTestResult {
    let evidence_dir = tempfile::tempdir().expect("completion evidence directory should be created");
    let ready_path = evidence_dir.path().join("ready");
    let fallback_path = evidence_dir.path().join("fallback");
    let diagnostics_path = evidence_dir.path().join("diagnostics");
    let diagnostics = fs::File::create(&diagnostics_path).expect("diagnostics file should be created");
    let mut command = Command::new(std::env::current_exe().expect("test executable should be available"));
    command
        .args(["--exact", test_name, "--nocapture", "--test-threads=1"])
        .env(CHILD_MARKER, "1")
        .env(SELECTOR, test_name)
        .env(EVIDENCE_DIR, evidence_dir.path())
        .stdout(Stdio::from(
            diagnostics.try_clone().expect("diagnostic handle should clone"),
        ))
        .stderr(Stdio::from(diagnostics));
    if stalled_child {
        command.env(STALLED_CHILD, "1").env(STALL_FALLBACK, "1");
    }
    let child = command.spawn();
    let mut child = match child {
        Ok(child) => ChildGuard(child),
        Err(error) => {
            return BoundedTestResult {
                elapsed: Duration::ZERO,
                timed_out: false,
                reaped: false,
                fallback_exit_observed: false,
                completed: false,
                error: Some(format!("selector {test_name:?} child could not start: {error}")),
            };
        }
    };
    let started = Instant::now();
    if let Some(startup_timeout) = startup_timeout {
        let startup_deadline = started + startup_timeout;
        loop {
            if ready_path.is_file() {
                break;
            }
            match child.0.try_wait() {
                Ok(Some(status)) => {
                    return BoundedTestResult {
                        elapsed: started.elapsed(),
                        timed_out: false,
                        reaped: true,
                        fallback_exit_observed: fallback_path.is_file(),
                        completed: completion_witness(evidence_dir.path()).unwrap_or(false),
                        error: Some(format!(
                            "selector {test_name:?} child exited before readiness with {status}: {}",
                            read_diagnostics(&diagnostics_path)
                        )),
                    };
                }
                Ok(None) => {}
                Err(error) => {
                    return BoundedTestResult {
                        elapsed: started.elapsed(),
                        timed_out: false,
                        reaped: false,
                        fallback_exit_observed: fallback_path.is_file(),
                        completed: false,
                        error: Some(format!(
                            "selector {test_name:?} child exit could not be observed: {error}"
                        )),
                    };
                }
            }
            if Instant::now() >= startup_deadline {
                let result =
                    terminate_and_reap_with(child.0.kill(), || child.0.try_wait(), REAP_POLL_INTERVAL, REAP_GRACE);
                let reaped = matches!(result.reap, ReapState::Reaped(_));
                return BoundedTestResult {
                    elapsed: started.elapsed(),
                    timed_out: false,
                    reaped,
                    fallback_exit_observed: fallback_path.is_file(),
                    completed: false,
                    error: Some(format!(
                        "selector {test_name:?} did not publish readiness before {startup_timeout:?}"
                    )),
                };
            }
            thread::sleep(Duration::from_millis(5));
        }
    }
    let deadline = Instant::now() + timeout;

    loop {
        if Instant::now() >= deadline {
            let pid = child.0.id();
            let result = terminate_and_reap_with(child.0.kill(), || child.0.try_wait(), REAP_POLL_INTERVAL, REAP_GRACE);
            let (reaped, termination_message) = match result {
                TerminationResult {
                    kill,
                    reap: ReapState::Reaped(status),
                } => (
                    true,
                    format!(
                        "exit status {status}; kill_error={:?}; reap_state=reaped",
                        kill.err().map(|error| error.to_string())
                    ),
                ),
                other => (false, termination_error(test_name, pid, other)),
            };
            return BoundedTestResult {
                elapsed: started.elapsed(),
                timed_out: true,
                reaped,
                fallback_exit_observed: fallback_path.is_file(),
                completed: completion_witness(evidence_dir.path()).unwrap_or(false),
                error: Some(format!(
                    "selector {test_name:?} exceeded {timeout:?} deadline ({termination_message})"
                )),
            };
        }
        match child.0.try_wait() {
            Ok(Some(status)) => {
                let elapsed = started.elapsed();
                let completed = completion_witness(evidence_dir.path()).unwrap_or(false);
                let error = if status.success() && completed {
                    None
                } else if !status.success() {
                    Some(format!(
                        "selector {test_name:?} child exited with {status}: {}",
                        read_diagnostics(&diagnostics_path)
                    ))
                } else {
                    Some(format!(
                        "selector {test_name:?} missing completion evidence or evidence was not unique: {}",
                        read_diagnostics(&diagnostics_path)
                    ))
                };
                return BoundedTestResult {
                    elapsed,
                    timed_out: false,
                    reaped: true,
                    fallback_exit_observed: fallback_path.is_file(),
                    completed,
                    error,
                };
            }
            Ok(None) => {}
            Err(error) => {
                return BoundedTestResult {
                    elapsed: started.elapsed(),
                    timed_out: false,
                    reaped: false,
                    fallback_exit_observed: fallback_path.is_file(),
                    completed: false,
                    error: Some(format!(
                        "selector {test_name:?} child exit could not be observed: {error}"
                    )),
                };
            }
        }
        thread::sleep(Duration::from_millis(5));
    }
}

fn completion_witness(directory: &std::path::Path) -> io::Result<bool> {
    let entries = fs::read_dir(directory)?.collect::<Result<Vec<_>, _>>()?;
    Ok(entries.len() == 2
        && entries
            .iter()
            .any(|entry| entry.file_name() == "completed" && entry.file_type().is_ok_and(|kind| kind.is_file()))
        && entries.iter().any(|entry| entry.file_name() == "diagnostics"))
}

fn read_diagnostics(path: &std::path::Path) -> String {
    let Ok(file) = fs::File::open(path) else {
        return "<diagnostics unavailable>".to_owned();
    };
    let mut bytes = Vec::new();
    if file.take(DIAGNOSTIC_LIMIT).read_to_end(&mut bytes).is_err() {
        return "<diagnostics unreadable>".to_owned();
    }
    let text = String::from_utf8_lossy(&bytes);
    if bytes.len() as u64 >= DIAGNOSTIC_LIMIT {
        format!("{}<diagnostics truncated>", text)
    } else {
        text.into_owned()
    }
}

pub(crate) fn run_stalled_child_if_selected(test_name: &str) -> bool {
    if std::env::var_os(STALLED_CHILD).is_none() {
        return false;
    }
    assert_eq!(
        std::env::var(SELECTOR).as_deref(),
        Ok(test_name),
        "stalled child selector must match exactly"
    );
    let directory =
        std::path::PathBuf::from(std::env::var_os(EVIDENCE_DIR).expect("parent should provide evidence directory"));
    fs::write(directory.join("ready"), b"ready").expect("readiness witness should be written");
    let fallback = std::env::var_os(STALL_FALLBACK).is_some();
    if fallback {
        thread::sleep(STALL_FALLBACK_TIMEOUT);
        fs::write(directory.join("fallback"), b"fallback").expect("fallback exit witness should be written");
        std::process::exit(86);
    }
    false
}
