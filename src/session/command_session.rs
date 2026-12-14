// =============================================================================
//    Copyright (c) 2025 - 2026 Haixing Hu.
//
//    SPDX-License-Identifier: Apache-2.0
//
//    Licensed under the Apache License, Version 2.0.
// =============================================================================
//! Owned managed command session state.

#[cfg(feature = "async")]
use super::endpoints::CommandStderr;
#[cfg(feature = "async")]
use super::endpoints::CommandStdin;
#[cfg(feature = "async")]
use super::endpoints::CommandStdout;

/// Streaming session owning its operation handle and any untaken endpoints.
#[cfg(feature = "async")]
#[allow(dead_code)]
pub struct CommandSession {
    /// Managed operation whose outcome and settlement belong to this session.
    pub(crate) operation: Option<crate::CommandOperation>,
    /// Input endpoint retained until taken or the session is dropped.
    pub(crate) stdin: Option<CommandStdin>,
    /// Standard-output endpoint retained until taken or the session is dropped.
    pub(crate) stdout: Option<CommandStdout>,
    /// Standard-error endpoint retained until taken or the session is dropped.
    pub(crate) stderr: Option<CommandStderr>,
}
