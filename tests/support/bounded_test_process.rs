// =============================================================================
//    Copyright (c) 2025 - 2026 Haixing Hu.
//
//    SPDX-License-Identifier: Apache-2.0
//
//    Licensed under the Apache License, Version 2.0.
// =============================================================================

use std::process::Command;
use std::process::Stdio;
use std::thread;
use std::time::Duration;
use std::time::Instant;

const CHILD_MARKER: &str = "QUBIT_COMMAND_BOUNDED_TEST_CHILD";

pub(crate) fn run(test_name: &str, child: impl FnOnce()) {
    if std::env::var_os(CHILD_MARKER).is_some() {
        child();
        return;
    }

    let error = supervise(test_name, Duration::from_secs(15), false);
    assert!(error.is_none(), "bounded test subprocess failed: {error:?}");
}

fn supervise(test_name: &str, timeout: Duration, hang: bool) -> Option<String> {
    let mut command = Command::new(std::env::current_exe().expect("test executable should be available"));
    command
        .args(["--exact", test_name, "--nocapture", "--test-threads=1"])
        .env(CHILD_MARKER, "1")
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if hang {
        command.env("QUBIT_COMMAND_BOUNDED_TEST_HANG", "1");
    }
    let mut process = command.spawn().expect("bounded test subprocess should start");
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = process.try_wait().expect("child exit should be observable") {
            return (!status.success()).then(|| format!("child exited with {status}"));
        }
        if Instant::now() >= deadline {
            process.kill().expect("timed out child should be killed");
            process.wait().expect("timed out child should be reaped");
            return Some(format!("child exceeded {timeout:?} deadline"));
        }
        thread::sleep(Duration::from_millis(10));
    }
}

pub(crate) fn assert_hanging_child_is_reaped(test_name: &str) {
    let error = supervise(test_name, Duration::from_millis(100), true);
    assert_eq!(error, Some("child exceeded 100ms deadline".to_owned()));
}
