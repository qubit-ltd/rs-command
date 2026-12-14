// =============================================================================
//    Copyright (c) 2025 - 2026 Haixing Hu.
//
//    SPDX-License-Identifier: Apache-2.0
//
//    Licensed under the Apache License, Version 2.0.
// =============================================================================
//! Blocking byte bridge used by process workers.

use std::io;

/// Blocking byte bridge used by process workers.
pub trait SessionBridge: Send + Sync {
    /// Reads child input from the caller-facing stdin stream.
    ///
    /// # Parameters
    ///
    /// * `buffer` - Destination for the next available input bytes.
    fn read_stdin(&self, buffer: &mut [u8]) -> io::Result<usize>;
    /// Publishes child standard output to the caller-facing stream.
    ///
    /// # Parameters
    ///
    /// * `bytes` - Output bytes produced by the child.
    fn write_stdout(&self, bytes: &[u8]) -> io::Result<()>;
    /// Publishes child standard error to the caller-facing stream.
    ///
    /// # Parameters
    ///
    /// * `bytes` - Error bytes produced by the child.
    fn write_stderr(&self, bytes: &[u8]) -> io::Result<()>;
    /// Closes the child-facing stdin stream after input is complete.
    ///
    /// # Parameters
    ///
    /// This operation has no parameters.
    fn close_stdin(&self);

    /// Stops accepting future stdout and stderr bytes while preserving buffered
    /// output.
    fn request_output_stop(&self) {}

    /// Reports whether stdout bytes were discarded before delivery.
    fn stdout_incomplete(&self) -> bool {
        false
    }

    /// Reports whether stderr bytes were discarded before delivery.
    fn stderr_incomplete(&self) -> bool {
        false
    }

    /// Reports whether the stdin consumer observed a broken pipe.
    fn stdin_broken_pipe(&self) -> bool {
        false
    }

    /// Records a child-side stdin BrokenPipe observed by the process writer.
    fn record_stdin_broken_pipe(&self) {}

    /// Reports whether the aggregate output byte budget requested termination.
    fn output_budget_exceeded(&self) -> bool {
        false
    }

    /// Returns the configured aggregate stdout and stderr observation limit.
    fn output_budget_limit(&self) -> Option<u64> {
        None
    }

    /// Returns the number of stdout and stderr bytes observed against the
    /// aggregate limit.
    fn output_bytes_observed(&self) -> u64 {
        0
    }
}
