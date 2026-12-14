// =============================================================================
//    Copyright (c) 2025 - 2026 Haixing Hu.
//
//    SPDX-License-Identifier: Apache-2.0
//
//    Licensed under the Apache License, Version 2.0.
// =============================================================================
//! Managed command session and stream endpoint contracts.
pub mod channel;
#[cfg(feature = "async")]
mod command_session;
#[cfg(feature = "async")]
mod command_session_api;
pub mod contracts;
#[cfg(feature = "async")]
pub use endpoints::CommandStderr;
#[cfg(feature = "async")]
pub use endpoints::CommandStdin;
#[cfg(feature = "async")]
pub use endpoints::CommandStdout;
pub mod endpoints;
#[cfg(feature = "async")]
pub use command_session::CommandSession;
#[cfg(feature = "async")]
pub use command_session_api::CommandSessionApi;
