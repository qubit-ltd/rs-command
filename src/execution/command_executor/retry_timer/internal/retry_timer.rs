// =============================================================================
//    Copyright (c) 2025 - 2026 Haixing Hu.
//
//    SPDX-License-Identifier: Apache-2.0
//
//    Licensed under the Apache License, Version 2.0.
// =============================================================================
//! Shared bounded queue for asynchronous retry timer messages.
use std::sync::Arc;

use qubit_atomic::atomic::primitive::AtomicUsize;

use super::retry_timer_failure::RetryTimerFailure;
use super::retry_timer_message::RetryTimerMessage;
use super::retry_timer_permit::RetryTimerPermit;

/// Schedules retry messages under one quota shared by the channel and worker.
pub(super) struct RetryTimer {
    /// Sender for retry messages queued to the worker.
    tx: std::sync::mpsc::SyncSender<RetryTimerMessage>,
    /// Shared count of queued and worker-pending messages.
    in_flight: Arc<AtomicUsize>,
    /// Maximum number of messages allowed in flight.
    capacity: usize,
}

impl RetryTimer {
    /// Creates a timer sender with the supplied total in-flight capacity.
    ///
    /// # Parameters
    /// * `tx`: Bounded channel used to send timer messages to the worker.
    /// * `capacity`: Maximum number of queued and pending messages.
    pub(super) fn new(tx: std::sync::mpsc::SyncSender<RetryTimerMessage>, capacity: usize) -> Self {
        Self {
            tx,
            in_flight: Arc::new(AtomicUsize::new(0)),
            capacity,
        }
    }

    /// Returns the number of queued or pending messages holding a timer slot.
    #[cfg(test)]
    pub(super) fn in_flight(&self) -> usize {
        self.in_flight.load()
    }

    /// Clones the in-flight counter for shutdown assertions.
    #[cfg(test)]
    pub(super) fn in_flight_counter(&self) -> Arc<AtomicUsize> {
        Arc::clone(&self.in_flight)
    }

    /// Reserves a timer slot and queues the supplied message.
    ///
    /// # Parameters
    /// * `item`: Timer message to schedule.
    pub(super) fn schedule(&self, mut item: RetryTimerMessage) -> Result<(), RetryTimerFailure> {
        self.in_flight
            .try_fetch_inc_up_to(self.capacity)
            .map_err(|_| RetryTimerFailure::Full)?;
        item.permit = Some(RetryTimerPermit(Arc::clone(&self.in_flight)));
        item.accepted = true;
        match self.tx.try_send(item) {
            Ok(()) => Ok(()),
            Err(std::sync::mpsc::TrySendError::Full(mut item)) => {
                item.accepted = false;
                drop(item);
                Err(RetryTimerFailure::Full)
            }
            Err(std::sync::mpsc::TrySendError::Disconnected(mut item)) => {
                item.accepted = false;
                drop(item);
                Err(RetryTimerFailure::Disconnected)
            }
        }
    }
}

static RETRY_TIMER: std::sync::OnceLock<Result<RetryTimer, RetryTimerFailure>> = std::sync::OnceLock::new();

/// Returns the process-wide retry timer, starting its worker on first use.
pub(super) fn retry_timer() -> Result<&'static RetryTimer, RetryTimerFailure> {
    RETRY_TIMER
        .get_or_init(|| {
            let (tx, rx) = std::sync::mpsc::sync_channel::<RetryTimerMessage>(1024);
            std::thread::Builder::new()
                .name("qubit-command-admission-timer".to_owned())
                .spawn(move || super::retry_timer_worker::run_retry_timer(rx))
                .map_err(|_| RetryTimerFailure::Startup)?;
            Ok(RetryTimer::new(tx, 1024))
        })
        .as_ref()
        .map_err(|error| *error)
}
