// =============================================================================
//    Copyright (c) 2025 - 2026 Haixing Hu.
//
//    SPDX-License-Identifier: Apache-2.0
//
//    Licensed under the Apache License, Version 2.0.
// =============================================================================

use std::fs;
use std::process::Child;
use std::process::Command;
use std::process::ExitStatus;
use std::process::Stdio;
use std::thread;
use std::time::Duration;
use std::time::Instant;

const CHILD_MARKER: &str = "QUBIT_COMMAND_BOUNDED_TEST_CHILD";
const EVIDENCE_DIR: &str = "QUBIT_COMMAND_BOUNDED_TEST_EVIDENCE_DIR";
const READY_MARKER: &str = "QUBIT_COMMAND_BOUNDED_TEST_READY_MARKER";

pub(crate) fn run(test_name: &str, child: impl FnOnce()) {
    if std::env::var_os(CHILD_MARKER).is_some() {
        child();
        write_completion_evidence();
        return;
    }

    let error = supervise(test_name, Duration::from_secs(15), false);
    assert!(error.is_none(), "bounded test subprocess failed: {error:?}");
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
    if hang && let Some(error) = wait_until_ready(&mut process, evidence_dir.path().join("ready")) {
        return Some(error);
    }
    let Some(status) = wait_for_exit(&mut process, timeout) else {
        let status = kill_and_reap(&mut process);
        if status.success() {
            return Some(format!(
                "selector {test_name:?} timed out after {timeout:?} and then exited successfully"
            ));
        }
        return Some(format!(
            "selector {test_name:?} exceeded {timeout:?} deadline (exit status {status})"
        ));
    };
    if !status.success() {
        return Some(format!("selector {test_name:?} child exited with {status}"));
    }
    completion_evidence_error(evidence_dir.path(), test_name)
}

fn wait_until_ready(process: &mut Child, ready_path: std::path::PathBuf) -> Option<String> {
    let deadline = Instant::now() + Duration::from_secs(15);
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
            let status = kill_and_reap(process);
            return Some(format!(
                "hanging selector did not become ready within 15s (exit status {status})"
            ));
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

fn kill_and_reap(process: &mut Child) -> ExitStatus {
    let _ = process.kill();
    process.wait().expect("terminated child should be reaped")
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
    if entries.len() != 1
        || entries[0].file_name() != "completed"
        || !entries[0].file_type().is_ok_and(|file_type| file_type.is_file())
    {
        return Some(format!(
            "selector {test_name:?} missing completion evidence or evidence was not unique"
        ));
    }
    None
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
            reason.contains(&format!("selector {test_name:?}")) && reason.contains("exceeded 100ms deadline")
        }),
        "hanging child should be killed and reaped after its deadline: {error:?}"
    );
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
