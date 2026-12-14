// =============================================================================
//    Copyright (c) 2025 - 2026 Haixing Hu.
//
//    SPDX-License-Identifier: Apache-2.0
//
//    Licensed under the Apache License, Version 2.0.
// =============================================================================
//! Observation and endpoint accessors for managed command sessions.

#[cfg(feature = "async")]
use super::endpoints::CommandStderr;
#[cfg(feature = "async")]
use super::endpoints::CommandStdin;
#[cfg(feature = "async")]
use super::endpoints::CommandStdout;

/// Frozen session observation and endpoint accessors implemented by T6.
#[cfg(feature = "async")]
pub trait CommandSessionApi {
    /// Borrows the operation handle for lifecycle observation.
    fn operation(&self) -> Option<&crate::CommandOperation>;
    /// Takes the operation handle, transferring its unique outcome receiver.
    fn take_operation(&mut self) -> Option<crate::CommandOperation>;
    /// Takes the session input endpoint, when available.
    fn take_stdin(&mut self) -> Option<CommandStdin>;
    /// Takes the session stdout endpoint, when available.
    fn take_stdout(&mut self) -> Option<CommandStdout>;
    /// Takes the session stderr endpoint, when available.
    fn take_stderr(&mut self) -> Option<CommandStderr>;
}
