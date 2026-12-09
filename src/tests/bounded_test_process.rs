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
const REAP_POLL_INTERVAL: Duration = Duration::from_millis(10);
const REAP_GRACE: Duration = Duration::from_secs(1);
const DIAGNOSTIC_LIMIT: u64 = 8 * 1024;

pub(crate) enum ReapState<T> {
    Reaped(T),
    Unconfirmed(Option<io::Error>),
}

pub(crate) struct TerminationResult<T> {
    pub(crate) kill: io::Result<()>,
    pub(crate) reap: ReapState<T>,
}

pub(crate) struct StalledChildResult {
    pub(crate) elapsed: Duration,
    pub(crate) timed_out: bool,
    pub(crate) reaped: bool,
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
            let _ = terminate_and_reap_with(
                self.0.kill(),
                || self.0.try_wait(),
                REAP_POLL_INTERVAL,
                REAP_GRACE,
            );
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

pub(crate) fn termination_error<T>(
    test_name: &str,
    pid: u32,
    result: TerminationResult<T>,
) -> String {
    let kill_error = result.kill.err().map(|error| error.to_string());
    match result.reap {
        ReapState::Reaped(_) => {
            format!(
                "selector {test_name:?} pid {pid} termination kill_error={kill_error:?} reap_state=reaped"
            )
        }
        ReapState::Unconfirmed(observe_error) => format!(
            "selector {test_name:?} pid {pid} termination kill_error={kill_error:?} reap_state=unconfirmed observe_error={:?}",
            observe_error.map(|error| error.to_string())
        ),
    }
}

pub(crate) fn run_bounded_test(test_name: &str, body: impl FnOnce()) {
    if std::env::var_os(CHILD_MARKER).is_some() {
        assert_eq!(
            std::env::var(SELECTOR).as_deref(),
            Ok(test_name),
            "child test selector must match exactly"
        );
        body();
        let directory =
            std::env::var_os(EVIDENCE_DIR).expect("parent should provide evidence directory");
        fs::write(
            std::path::PathBuf::from(directory).join("completed"),
            b"completed",
        )
        .expect("completion witness should be written after test assertions");
        return;
    }
    if let Some(error) = supervise_bounded_test(test_name, Duration::from_secs(15)) {
        panic!("bounded test subprocess failed: {error}");
    }
}

pub(crate) fn supervise_bounded_test(test_name: &str, timeout: Duration) -> Option<String> {
    let evidence_dir =
        tempfile::tempdir().expect("completion evidence directory should be created");
    let diagnostics_path = evidence_dir.path().join("diagnostics");
    let diagnostics =
        fs::File::create(&diagnostics_path).expect("diagnostics file should be created");
    let child = Command::new(std::env::current_exe().expect("test executable should be available"))
        .args(["--exact", test_name, "--nocapture", "--test-threads=1"])
        .env(CHILD_MARKER, "1")
        .env(SELECTOR, test_name)
        .env(EVIDENCE_DIR, evidence_dir.path())
        .stdout(Stdio::from(
            diagnostics
                .try_clone()
                .expect("diagnostic handle should clone"),
        ))
        .stderr(Stdio::from(diagnostics))
        .spawn();
    let mut child = match child {
        Ok(child) => ChildGuard(child),
        Err(error) => {
            return Some(format!(
                "selector {test_name:?} child could not start: {error}"
            ));
        }
    };
    let deadline = Instant::now() + timeout;
    let status = loop {
        if Instant::now() >= deadline {
            let pid = child.0.id();
            let result = terminate_and_reap_with(
                child.0.kill(),
                || child.0.try_wait(),
                REAP_POLL_INTERVAL,
                REAP_GRACE,
            );
            let reap_message = match result {
                TerminationResult {
                    kill,
                    reap: ReapState::Reaped(status),
                } => format!(
                    "exit status {status}; kill_error={:?}; reap_state=reaped",
                    kill.err().map(|error| error.to_string())
                ),
                other => termination_error(test_name, pid, other),
            };
            return Some(format!(
                "selector {test_name:?} exceeded {timeout:?} deadline ({reap_message})"
            ));
        }
        match child.0.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {}
            Err(error) => {
                return Some(format!(
                    "selector {test_name:?} child exit could not be observed: {error}"
                ));
            }
        }
        thread::sleep(Duration::from_millis(10));
    };
    let status = status.expect("child status should be observed");
    if !status.success() {
        return Some(format!(
            "selector {test_name:?} child exited with {status}: {}",
            read_diagnostics(&diagnostics_path)
        ));
    }
    match completion_witness(evidence_dir.path()) {
        Ok(true) => None,
        Ok(false) => Some(format!(
            "selector {test_name:?} missing completion evidence or evidence was not unique: {}",
            read_diagnostics(&diagnostics_path)
        )),
        Err(error) => Some(format!(
            "selector {test_name:?} completion evidence could not be read: {error}"
        )),
    }
}

fn completion_witness(directory: &std::path::Path) -> io::Result<bool> {
    let entries = fs::read_dir(directory)?.collect::<Result<Vec<_>, _>>()?;
    Ok(entries.len() == 2
        && entries.iter().any(|entry| {
            entry.file_name() == "completed" && entry.file_type().is_ok_and(|kind| kind.is_file())
        })
        && entries
            .iter()
            .any(|entry| entry.file_name() == "diagnostics"))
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
        std::env::var_os(EVIDENCE_DIR).expect("parent should provide evidence directory");
    fs::write(std::path::PathBuf::from(directory).join("ready"), b"ready")
        .expect("readiness witness should be written");
    loop {
        thread::sleep(Duration::from_secs(1));
    }
}

pub(crate) fn supervise_stalled_child(test_name: &str, timeout: Duration) -> StalledChildResult {
    let evidence_dir = tempfile::tempdir().expect("child evidence directory should be created");
    let ready = evidence_dir.path().join("ready");
    let diagnostics_path = evidence_dir.path().join("diagnostics");
    let diagnostics =
        fs::File::create(&diagnostics_path).expect("diagnostics file should be created");
    let child = Command::new(std::env::current_exe().expect("test executable should be available"))
        .args(["--exact", test_name, "--nocapture", "--test-threads=1"])
        .env(STALLED_CHILD, "1")
        .env(SELECTOR, test_name)
        .env(EVIDENCE_DIR, evidence_dir.path())
        .stdout(Stdio::from(
            diagnostics
                .try_clone()
                .expect("diagnostic handle should clone"),
        ))
        .stderr(Stdio::from(diagnostics))
        .spawn()
        .expect("stalled child should start");
    let mut child = ChildGuard(child);
    let startup_deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if ready.is_file() {
            break;
        }
        if let Some(status) = child
            .0
            .try_wait()
            .expect("early child exit should be observable")
        {
            panic!(
                "stalled child exited before readiness with {status}: {}",
                read_diagnostics(&diagnostics_path)
            );
        }
        assert!(
            Instant::now() < startup_deadline,
            "stalled child did not publish readiness"
        );
        thread::sleep(Duration::from_millis(5));
    }
    let started = Instant::now();
    let deadline = started + timeout;
    loop {
        if let Some(status) = child.0.try_wait().expect("child exit should be observable") {
            panic!("stalled child exited before deadline with {status}");
        }
        if Instant::now() >= deadline {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    let elapsed = started.elapsed();
    let result = terminate_and_reap_with(
        child.0.kill(),
        || child.0.try_wait(),
        REAP_POLL_INTERVAL,
        REAP_GRACE,
    );
    let reaped = matches!(result.reap, ReapState::Reaped(_));
    assert!(
        result.kill.is_ok(),
        "stalled child kill should succeed: {:?}",
        result.kill.err()
    );
    StalledChildResult {
        elapsed,
        timed_out: true,
        reaped,
    }
}
