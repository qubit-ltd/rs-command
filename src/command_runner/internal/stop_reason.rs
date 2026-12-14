// =============================================================================
//    Copyright (c) 2026 Haixing Hu.
//
//    SPDX-License-Identifier: Apache-2.0
//
//    Licensed under the Apache License, Version 2.0.
// =============================================================================
//! Reasons for stopping a running command and its I/O helpers.

use std::io;
use std::process::ExitStatus;
use std::time::Duration;

use qubit_clock::TimeError;

use crate::CommandError;
use crate::CommandErrorReason;
use crate::CommandOutput;
use crate::OutputStream;

/// Primary reason that a running command must be stopped.
#[derive(Debug)]
pub(super) enum StopReason {
    /// The configured timeout elapsed.
    TimedOut {
        /// Timeout exceeded by the command.
        timeout: Duration,
        /// Direct-child status already observed while collecting output.
        status: Option<ExitStatus>,
    },
    /// Cancellation was requested.
    Cancelled {
        /// Direct-child status already observed while collecting output.
        status: Option<ExitStatus>,
    },
    /// Combined stdout/stderr output exceeded its hard budget.
    OutputLimitExceeded {
        /// Configured maximum combined output size.
        limit: u64,
        /// Combined output size observed when the limit was exceeded.
        observed: u128,
        /// Direct-child status observed during the same poll, if any.
        status: Option<ExitStatus>,
    },
    /// A stdout or stderr reader failed before output collection completed.
    OutputReadFailed {
        /// Direct-child status already observed while collecting output.
        status: Option<ExitStatus>,
        /// Stream whose read failure triggered process termination.
        stream: OutputStream,
    },
    /// Waiting for the direct child failed.
    WaitFailed(
        /// Error returned while waiting for the direct child.
        io::Error,
    ),
    /// Monotonic time handling failed.
    TimeFailed {
        /// Timer or monotonic-clock failure.
        source: TimeError,
        /// Direct-child status already observed while collecting output.
        status: Option<ExitStatus>,
    },
}

impl StopReason {
    /// Returns a direct-child status observed before cleanup began.
    ///
    /// # Returns
    ///
    /// The observed status for post-exit failures, otherwise `None`.
    #[inline]
    pub(super) const fn observed_status(&self) -> Option<ExitStatus> {
        match self {
            Self::TimedOut { status, .. }
            | Self::Cancelled { status }
            | Self::OutputLimitExceeded { status, .. }
            | Self::OutputReadFailed { status, .. }
            | Self::TimeFailed { status, .. } => *status,
            Self::WaitFailed(_) => None,
        }
    }

    /// Reports whether successful termination should produce captured output.
    ///
    /// Timeout and cancellation always report the final termination status.
    /// Wait and time failures do so only when monitoring had already observed
    /// the direct child exit.
    #[must_use]
    #[inline]
    pub(super) const fn retains_termination_output(&self) -> bool {
        match self {
            Self::TimedOut { .. } | Self::Cancelled { .. } | Self::OutputLimitExceeded { .. } => true,
            Self::OutputReadFailed { .. } => true,
            Self::WaitFailed(_) => false,
            Self::TimeFailed { status, .. } => status.is_some(),
        }
    }

    /// Builds the primary command error represented by this reason.
    ///
    /// # Parameters
    ///
    /// * `command` - Human-readable command text for diagnostics.
    /// * `output` - Captured output retained while stopping the command.
    ///
    /// # Returns
    ///
    /// Structured command error preserving this primary reason and output.
    pub(super) fn into_primary_error(
        self,
        command: impl Into<String>,
        output: Option<Box<CommandOutput>>,
    ) -> CommandError {
        let reason = match self {
            Self::TimedOut { timeout, .. } => CommandErrorReason::TimedOut { timeout },
            Self::Cancelled { .. } => CommandErrorReason::Cancelled,
            Self::OutputLimitExceeded { limit, observed, .. } => {
                CommandErrorReason::OutputLimitExceeded { limit, observed }
            }
            Self::WaitFailed(source) => CommandErrorReason::WaitFailed { source },
            Self::TimeFailed { source, .. } => CommandErrorReason::TimeFailed { source },
            Self::OutputReadFailed { .. } => CommandErrorReason::WaitFailed {
                source: io::Error::other(
                    "internal command-runner invariant failed: output-read stop event had no cached reader error",
                ),
            },
        };
        CommandError::from_reason(command, reason, output)
    }

    /// Preserves this stop reason when I/O finalization also fails.
    ///
    /// # Parameters
    ///
    /// * `command` - Human-readable command text for diagnostics.
    /// * `finalize_error` - Lower-priority failure from cancelling or joining
    ///   I/O helpers.
    ///
    /// # Returns
    ///
    /// This stop reason as the primary error with helper failures demoted to
    /// cleanup details.
    pub(super) fn into_error_after_finalize(
        self,
        command: impl Into<String>,
        finalize_error: CommandError,
    ) -> CommandError {
        self.into_primary_error(command, None)
            .with_finalization_error(finalize_error)
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    #[cfg(unix)]
    use std::os::unix::process::ExitStatusExt;
    #[cfg(windows)]
    use std::os::windows::process::ExitStatusExt;
    use std::process::ExitStatus;

    use qubit_clock::TimeError;

    use super::super::captured_output::CapturedOutput;
    use super::super::output_collector::collect_output_results;
    use super::StopReason;
    use crate::CommandCleanupFailure;
    use crate::CommandError;
    use crate::CommandErrorKind;
    use crate::CommandErrorReason;
    use crate::OutputStream;

    #[cfg(unix)]
    fn status(code: i32) -> ExitStatus {
        ExitStatus::from_raw(code << 8)
    }

    #[cfg(windows)]
    fn status(code: i32) -> ExitStatus {
        ExitStatus::from_raw(code as u32)
    }

    #[test]
    fn test_time_failure_after_exit_demotes_finalize_failure_to_cleanup() {
        let reason = StopReason::TimeFailed {
            source: TimeError::InstantOverflow,
            status: Some(status(0)),
        };
        let finalize_error = CommandError::from_reason(
            "command",
            CommandErrorReason::ReadOutputFailed {
                stream: OutputStream::Stdout,
                source: io::Error::other("stdout failed"),
            },
            None,
        );

        let error = reason.into_error_after_finalize("command", finalize_error);

        assert_eq!(error.kind(), CommandErrorKind::TimeFailed);
        assert!(matches!(
            error.cleanup_failures(),
            [CommandCleanupFailure::StdoutRead { .. }]
        ));
    }

    #[test]
    fn test_output_read_stop_invariant_fallback_does_not_claim_a_stream() {
        let reason = StopReason::OutputReadFailed {
            status: None,
            stream: OutputStream::Stdout,
        };
        let error = reason.into_primary_error("command", None);

        assert_eq!(error.kind(), CommandErrorKind::WaitFailed);
        assert!(matches!(
            error.reason(),
            CommandErrorReason::WaitFailed { source }
                if source.to_string().contains("internal command-runner invariant failed")
        ));
    }

    #[test]
    fn test_finalization_retains_collected_bytes_after_clock_failure() {
        let finalize_error = collect_output_results(
            "command",
            status(0),
            Err(TimeError::InstantOverflow),
            Ok(CapturedOutput {
                bytes: b"prefix".to_vec(),
                truncated: true,
                complete: false,
            }),
            Ok(CapturedOutput {
                bytes: b"err".to_vec(),
                truncated: false,
                complete: true,
            }),
            Ok(()),
        )
        .expect_err("clock failure must produce a finalization error");
        let reason = StopReason::Cancelled {
            status: Some(status(0)),
        };
        let error = reason.into_error_after_finalize("command", finalize_error);

        assert_eq!(error.kind(), CommandErrorKind::Cancelled);
        assert!(error.output().is_none());
        let captured = error.captured_output().expect("collected bytes must survive");
        assert_eq!(captured.stdout(), b"prefix");
        assert_eq!(captured.stderr(), b"err");
        assert!(captured.stdout_truncated());
        assert!(!captured.stderr_truncated());
        assert!(!captured.stdout_complete());
        assert!(captured.stderr_complete());
        assert!(matches!(error.cleanup_failures(), [CommandCleanupFailure::Time { .. }]));
    }
}
