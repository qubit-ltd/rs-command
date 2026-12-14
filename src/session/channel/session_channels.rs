// =============================================================================
//    Copyright (c) 2025 - 2026 Haixing Hu.
//
//    SPDX-License-Identifier: Apache-2.0
//
//    Licensed under the Apache License, Version 2.0.
// =============================================================================
//! Session channel endpoints and their process-worker bridge.

use super::Bridge;
use super::ByteChannel;
use super::ChannelReader;
use super::ChannelWriter;
use super::OutputBudget;
use crate::session::contracts::SessionStreamPolicy;

/// The channel half-set shared by the process worker and session endpoints.
#[cfg(feature = "async")]
pub(crate) struct SessionChannels {
    /// Blocking process-worker bridge for all session streams.
    pub(crate) bridge: std::sync::Arc<Bridge>,
    /// Caller endpoint for bytes sent to the child.
    pub(crate) stdin: super::super::endpoints::CommandStdin,
    /// Caller endpoint for bytes received from child stdout.
    pub(crate) stdout: super::super::endpoints::CommandStdout,
    /// Caller endpoint for bytes received from child stderr.
    pub(crate) stderr: super::super::endpoints::CommandStderr,
    /// Worker-owned reader for bytes written through stdin; dropping it
    /// indicates that the child stopped reading.
    pub(crate) stdin_reader: ChannelReader,
    /// Worker-owned writer that publishes child stdout; dropping it publishes
    /// end of stream.
    pub(crate) stdout_writer: ChannelWriter,
    /// Worker-owned writer that publishes child stderr.
    pub(crate) stderr_writer: ChannelWriter,
}

#[cfg(feature = "async")]
impl SessionChannels {
    /// Creates session channels with bounded backpressure.
    pub(crate) fn new() -> Self {
        Self::with_policy(SessionStreamPolicy::Backpressure)
    }

    /// Creates session channels using one output policy for both streams.
    ///
    /// # Parameters
    ///
    /// * `policy` - Behavior applied when either output channel fills.
    pub(crate) fn with_policy(policy: SessionStreamPolicy) -> Self {
        let input = std::sync::Arc::new(ByteChannel::new());
        let budget = match policy {
            SessionStreamPolicy::TerminateAfterBytes(limit) => Some(std::sync::Arc::new(OutputBudget::new(limit))),
            _ => None,
        };
        let output = std::sync::Arc::new(ByteChannel::with_policy(policy, budget.clone()));
        let error = std::sync::Arc::new(ByteChannel::with_policy(policy, budget.clone()));
        Self {
            bridge: std::sync::Arc::new(Bridge {
                input: input.clone(),
                output: output.clone(),
                error: error.clone(),
                output_budget: budget,
            }),
            stdin: super::super::endpoints::CommandStdin::new(input.clone()),
            stdout: super::super::endpoints::CommandStdout::new(output.clone()),
            stderr: super::super::endpoints::CommandStderr::new(error.clone()),
            stdin_reader: ChannelReader(input),
            stdout_writer: ChannelWriter(output),
            stderr_writer: ChannelWriter(error),
        }
    }
}
