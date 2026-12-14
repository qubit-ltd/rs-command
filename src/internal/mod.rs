// =============================================================================
//    Copyright (c) 2026 Haixing Hu.
//
//    SPDX-License-Identifier: Apache-2.0
//
//    Licensed under the Apache License, Version 2.0.
// =============================================================================
//! Private command construction and run-option representations.

pub(crate) mod command_argument;
pub(crate) mod command_run_options_parts;
pub(crate) mod command_stdin;
pub(crate) mod command_stdin_mode;
pub(crate) mod diagnostic_source;
pub(crate) mod wake_waker;
pub(crate) use wake_waker::wake_waker;
