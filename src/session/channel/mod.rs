// =============================================================================
//    Copyright (c) 2025 - 2026 Haixing Hu.
//
//    SPDX-License-Identifier: Apache-2.0
//
//    Licensed under the Apache License, Version 2.0.
// =============================================================================
//! Bounded, runtime-independent byte channels used by managed sessions.

#[cfg(feature = "async")]
mod bridge;
#[cfg(feature = "async")]
mod byte_channel;
#[cfg(feature = "async")]
mod channel_reader;
#[cfg(feature = "async")]
mod channel_state;
#[cfg(feature = "async")]
mod channel_writer;
#[cfg(feature = "async")]
mod output_budget;
#[cfg(feature = "async")]
mod output_budget_state;
#[cfg(feature = "async")]
mod session_channels;

#[cfg(feature = "async")]
pub(crate) use bridge::Bridge;
#[cfg(feature = "async")]
pub(crate) use byte_channel::ByteChannel;
#[cfg(feature = "async")]
pub(crate) use channel_reader::ChannelReader;
#[cfg(feature = "async")]
pub(crate) use channel_writer::ChannelWriter;
#[cfg(feature = "async")]
pub(crate) use output_budget::OutputBudget;
#[cfg(feature = "async")]
pub(crate) use session_channels::SessionChannels;
