// =============================================================================
//    Copyright (c) 2025 - 2026 Haixing Hu.
//
//    SPDX-License-Identifier: Apache-2.0
//
//    Licensed under the Apache License, Version 2.0.
// =============================================================================

use qubit_operation::StopReason;

/// Nonblocking stop-request port held by scheduled domain work.
pub trait StopPort: Send + Sync {
    /// Requests that scheduled work stop for the supplied reason.
    ///
    /// The scheduler invokes this callback without holding its state lock. If
    /// it panics while reporting a timeout, the panic propagates to the
    /// dispatching caller and the associated job is removed from the queue.
    ///
    /// # Parameters
    /// * `reason`: Supplies the reason value used by this operation.
    fn request_stop(&self, reason: StopReason);
}
