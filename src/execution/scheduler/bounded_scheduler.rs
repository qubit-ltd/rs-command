// =============================================================================
//    Copyright (c) 2025 - 2026 Haixing Hu.
//
//    SPDX-License-Identifier: Apache-2.0
//
//    Licensed under the Apache License, Version 2.0.
// =============================================================================

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Condvar;
use std::sync::Mutex;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::task::Waker;

use qubit_operation::OperationContext;
use qubit_operation::StopReason;

use super::SchedulerSnapshot;
use super::WaitOutcome;
use super::internal::Record;
use super::internal::Shared;
use super::internal::State;
use super::kind::Kind;
use super::waiters::Waiters;
use super::worker::Queued;
use super::worker::WorkerQueue;
use crate::execution::CommandExecutionConfig;
use crate::execution::contracts::CapacityFailure;
use crate::execution::contracts::EnqueueFailure;
use crate::execution::contracts::Reservation;
use crate::execution::contracts::ReservationLease;
use crate::execution::contracts::ScheduledJob;
use crate::execution::contracts::Scheduler;

static NEXT_SCHEDULER_ID: AtomicU64 = AtomicU64::new(1);
const CLOCK_RECHECK_INTERVAL: std::time::Duration = std::time::Duration::from_millis(10);

/// Returns an observed terminal state for a wait.
///
/// Scope deadline and stop state take precedence over executor closure.
///
/// # Parameters
/// * `closed`: Whether the scheduler has stopped accepting submissions.
/// * `context`: Optional scope context whose deadline or stop state is
///   observed.
fn wait_outcome(closed: bool, context: Option<&OperationContext>) -> Option<WaitOutcome> {
    if context.is_some_and(OperationContext::is_expired) {
        Some(WaitOutcome::DeadlineExpired)
    } else if context.is_some_and(|context| context.stop_reason().is_some()) {
        Some(WaitOutcome::Stopped)
    } else if closed {
        Some(WaitOutcome::Closed)
    } else {
        None
    }
}

/// Thread-safe bounded scheduler for managed command admission and dispatch.
/// Its queue and active work are limited by configured permits, and its worker
/// threads are owned by the executor.
#[derive(Clone)]
pub struct BoundedScheduler(#[doc = "Shared queue and permit state owned by this scheduler."] Arc<Shared>);
impl BoundedScheduler {
    /// Creates a scheduler with validated local capacity limits.
    ///
    /// # Parameters
    /// * `config`: Limits active work, queued work, waiters, and queued input.
    pub fn new(config: CommandExecutionConfig) -> Result<Self, crate::execution::CommandExecutorCreateError> {
        config.validate()?;
        let id = NEXT_SCHEDULER_ID.fetch_add(1, Ordering::Relaxed);
        Ok(Self(Arc::new(Shared {
            id,
            state: Mutex::new(State {
                closed: false,
                next: 0,
                active: 0,
                queued: 0,
                input_bytes: 0,
                residual_helpers: 0,
                records: HashMap::new(),
                waiters: Waiters::default(),
                workers: WorkerQueue::default(),
            }),
            changed: Condvar::new(),
            config,
        })))
    }
    /// Returns the current scheduler usage and queue counts.
    pub fn snapshot(&self) -> SchedulerSnapshot {
        let s = self.0.state.lock().unwrap();
        SchedulerSnapshot {
            active: s.active,
            queued: s.queued,
            waiters: s.waiters.len(),
            input_bytes: s.input_bytes,
            residual_helpers: s.residual_helpers,
        }
    }
    /// Stores the register waiter value used by this execution component.
    ///
    /// # Parameters
    /// * `waker`: Supplies the waker value used by this operation.
    pub fn register_waiter(&self, waker: Option<&Waker>) -> Result<u64, CapacityFailure> {
        let mut s = self.0.state.lock().unwrap();
        if s.closed {
            return Err(CapacityFailure::Closed);
        }
        s.waiters
            .insert(waker, self.0.config.max_waiters)
            .ok_or(CapacityFailure::QueueFull)
    }
    /// Performs the register waiter if full step in the managed command
    /// execution lifecycle.
    ///
    /// # Parameters
    /// * `input_bytes`: Supplies the input bytes value used by this operation.
    /// * `waker`: Supplies the waker value used by this operation.
    ///
    /// # Returns
    /// `Ok(None)` means capacity is currently available and no waiter was
    /// registered. `Ok(Some(id))` means capacity is full and `id` identifies
    /// a registered waiter; call [`cancel_waiter`](Self::cancel_waiter) when
    /// that registration is no longer needed. The registration does not
    /// reserve capacity.
    ///
    /// # Errors
    /// Returns [`CapacityFailure::Closed`] if the scheduler is closed,
    /// [`CapacityFailure::InputBytesExceeded`] if `input_bytes` exceeds the
    /// absolute queued-input limit, or [`CapacityFailure::QueueFull`] if the
    /// waiter quota has no free slot.
    pub fn register_waiter_if_full(&self, input_bytes: usize, waker: &Waker) -> Result<Option<u64>, CapacityFailure> {
        let mut s = self.0.state.lock().unwrap();
        if s.closed {
            return Err(CapacityFailure::Closed);
        }
        if input_bytes > self.0.config.max_queued_input_bytes {
            return Err(CapacityFailure::InputBytesExceeded);
        }
        if available(&s, &self.0.config, input_bytes) {
            return Ok(None);
        }
        Ok(Some(
            s.waiters
                .insert(Some(waker), self.0.config.max_waiters)
                .ok_or(CapacityFailure::QueueFull)?,
        ))
    }
    /// Rechecks capacity and refreshes a registered waiter's waker under one
    /// lock.
    ///
    /// # Parameters
    /// * `input_bytes`: Supplies the estimated input size.
    /// * `waiter`: Supplies the existing registration, if any.
    /// * `waker`: Supplies the current task waker.
    ///
    /// # Returns
    /// The retained or newly allocated waiter ID, or `None` when capacity is
    /// available.
    ///
    /// # Errors
    /// Returns `Closed` after scheduler closure or `QueueFull` when no waiter
    /// slot remains.
    #[cfg(feature = "async")]
    pub(in crate::execution) fn refresh_capacity_waiter(
        &self,
        input_bytes: usize,
        waiter: Option<u64>,
        waker: &Waker,
    ) -> Result<Option<u64>, CapacityFailure> {
        let mut s = self.0.state.lock().unwrap();
        if s.closed {
            if let Some(id) = waiter {
                s.waiters.remove(id);
            }
            return Err(CapacityFailure::Closed);
        }
        if input_bytes > self.0.config.max_queued_input_bytes {
            if let Some(id) = waiter {
                s.waiters.remove(id);
            }
            return Err(CapacityFailure::InputBytesExceeded);
        }
        if available(&s, &self.0.config, input_bytes) {
            if let Some(id) = waiter {
                s.waiters.remove(id);
            }
            return Ok(None);
        }
        if let Some(id) = waiter
            && s.waiters.update(id, waker)
        {
            return Ok(Some(id));
        }
        s.waiters
            .insert(Some(waker), self.0.config.max_waiters)
            .map(Some)
            .ok_or(CapacityFailure::QueueFull)
    }

    /// Stores the update waiter value used by this execution component.
    ///
    /// # Parameters
    /// * `id`: Supplies the id value used by this operation.
    /// * `w`: Supplies the w value used by this operation.
    pub fn update_waiter(&self, id: u64, w: &Waker) {
        let mut s = self.0.state.lock().unwrap();
        s.waiters.update(id, w);
    }
    /// Stores the cancel waiter value used by this execution component.
    ///
    /// # Parameters
    /// * `id`: Supplies the id value used by this operation.
    pub fn cancel_waiter(&self, id: u64) {
        let mut s = self.0.state.lock().unwrap();
        s.waiters.remove(id);
        drop(s);
        self.0.changed.notify_all()
    }
    /// Performs the wait for capacity step in the managed command execution
    /// lifecycle.
    ///
    /// # Parameters
    /// * `input_bytes`: Supplies the input bytes value used by this operation.
    /// * `deadline`: Supplies the optional scope context whose stop state and
    ///   deadline are observed while waiting.
    ///
    /// # Returns
    /// Returns `true` only when capacity is available at the wait decision
    /// point, so the caller may attempt a reservation. It does not reserve
    /// capacity. Returns `false` when the input exceeds the absolute queued
    /// input limit, the scheduler is closed, the scope is stopped or expired,
    /// or the waiter quota is exhausted.
    pub fn wait_for_capacity(&self, input_bytes: usize, deadline: Option<OperationContext>) -> bool {
        if input_bytes > self.0.config.max_queued_input_bytes {
            return false;
        }
        self.wait_for_capacity_registered(input_bytes, deadline)
            .unwrap_or(false)
    }

    /// Waits for capacity with a result that distinguishes waiter quota
    /// exhaustion.
    ///
    /// # Parameters
    /// * `input_bytes`: Supplies the estimated input size.
    /// * `context`: Supplies the optional scope context.
    ///
    /// # Errors
    /// Returns [`CommandSubmitWaitFailure::WaiterLimit`](crate::execution::CommandSubmitWaitFailure::WaiterLimit)
    /// when the waiter quota is exhausted.
    pub(in crate::execution) fn wait_for_capacity_registered(
        &self,
        input_bytes: usize,
        context: Option<OperationContext>,
    ) -> Result<bool, crate::execution::CommandSubmitWaitFailure> {
        self.wait_for_capacity_registered_outcome(input_bytes, context)
            .map(|outcome| outcome == WaitOutcome::Retry)
    }

    /// Waits for capacity and returns the terminal state that ended the wait.
    ///
    /// Deadline and stop state take precedence over closure; capacity changes
    /// return [`WaitOutcome::Retry`]. The waiter registration is removed before
    /// this method returns.
    ///
    /// # Parameters
    /// * `input_bytes`: Estimated input size used by the capacity predicate.
    /// * `context`: Optional scope context used to observe stop and deadline.
    ///
    /// # Errors
    /// Returns [`CommandSubmitWaitFailure::WaiterLimit`](crate::execution::CommandSubmitWaitFailure::WaiterLimit)
    /// when the waiter quota is exhausted.
    pub(in crate::execution) fn wait_for_capacity_registered_outcome(
        &self,
        input_bytes: usize,
        context: Option<OperationContext>,
    ) -> Result<WaitOutcome, crate::execution::CommandSubmitWaitFailure> {
        if input_bytes > self.0.config.max_queued_input_bytes {
            return Ok(WaitOutcome::Retry);
        }
        let mut s = self.0.state.lock().unwrap();
        if let Some(outcome) = wait_outcome(s.closed, context.as_ref()) {
            return Ok(outcome);
        }
        let waiter_id = if available(&s, &self.0.config, input_bytes) {
            None
        } else {
            Some(
                s.waiters
                    .insert(None, self.0.config.max_waiters)
                    .ok_or(crate::execution::CommandSubmitWaitFailure::WaiterLimit)?,
            )
        };
        let result = loop {
            if let Some(outcome) = wait_outcome(s.closed, context.as_ref()) {
                break outcome;
            }
            if available(&s, &self.0.config, input_bytes) {
                break WaitOutcome::Retry;
            }
            if context.is_some() {
                let (next, _) = self.0.changed.wait_timeout(s, CLOCK_RECHECK_INTERVAL).unwrap();
                s = next;
            } else {
                s = self.0.changed.wait(s).unwrap();
            }
        };
        if let Some(id) = waiter_id {
            s.waiters.remove(id);
        }
        Ok(result)
    }

    /// Waits for a manager Busy retry interval while holding a scheduler waiter
    /// slot.
    ///
    /// # Parameters
    /// * `context`: Supplies the optional scope context.
    /// * `interval`: Supplies the retry interval.
    ///
    /// # Errors
    /// Returns [`CommandSubmitWaitFailure::WaiterLimit`](crate::execution::CommandSubmitWaitFailure::WaiterLimit)
    /// when the waiter quota is exhausted.
    pub(in crate::execution) fn wait_for_retry_tick_blocking_outcome(
        &self,
        context: Option<OperationContext>,
        interval: std::time::Duration,
    ) -> Result<WaitOutcome, crate::execution::CommandSubmitWaitFailure> {
        let mut s = self.0.state.lock().unwrap();
        if let Some(outcome) = wait_outcome(s.closed, context.as_ref()) {
            return Ok(outcome);
        }
        let id = s
            .waiters
            .insert(None, self.0.config.max_waiters)
            .ok_or(crate::execution::CommandSubmitWaitFailure::WaiterLimit)?;
        let retry_at = std::time::Instant::now() + interval;
        let result = loop {
            if let Some(outcome) = wait_outcome(s.closed, context.as_ref()) {
                break outcome;
            }
            let remaining = retry_at.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                break WaitOutcome::Retry;
            }
            let timeout = remaining.min(CLOCK_RECHECK_INTERVAL);
            let (next, _) = self.0.changed.wait_timeout(s, timeout).unwrap();
            s = next;
        };
        s.waiters.remove(id);
        Ok(result)
    }

    /// Returns whether this scheduler has stopped accepting work.
    #[cfg(feature = "async")]
    pub(in crate::execution) fn is_closed(&self) -> bool {
        self.0.state.lock().unwrap().closed
    }
    /// Concrete entry point for submissions carrying their original, inherited
    /// deadline.
    ///
    /// # Parameters
    /// * `input_bytes`: Supplies the input bytes value used by this operation.
    /// * `deadline`: Supplies the deadline value used by this operation.
    pub fn try_reserve_until(
        &self,
        input_bytes: usize,
        deadline: Option<OperationContext>,
    ) -> Result<Reservation, CapacityFailure> {
        if deadline.as_ref().is_some_and(OperationContext::is_expired) {
            return Err(CapacityFailure::DeadlineExpired);
        }
        self.reserve(input_bytes, deadline)
    }
    /// Performs the reserve step in the managed command execution lifecycle.
    ///
    /// # Parameters
    /// * `input_bytes`: Supplies the input bytes value used by this operation.
    /// * `deadline`: Supplies the deadline value used by this operation.
    fn reserve(&self, input_bytes: usize, deadline: Option<OperationContext>) -> Result<Reservation, CapacityFailure> {
        let mut s = self.0.state.lock().unwrap();
        if s.closed {
            return Err(CapacityFailure::Closed);
        }
        if deadline.as_ref().is_some_and(OperationContext::is_expired) {
            return Err(CapacityFailure::DeadlineExpired);
        }
        promote_queued(&mut s, &self.0.config);
        let bytes = s
            .input_bytes
            .checked_add(input_bytes)
            .filter(|b| *b <= self.0.config.max_queued_input_bytes)
            .ok_or(CapacityFailure::InputBytesExceeded)?;
        let kind = if s.active < self.0.config.max_active {
            s.active += 1;
            Kind::Active
        } else if s.queued < self.0.config.max_queued {
            s.queued += 1;
            Kind::Queued
        } else {
            return Err(if self.0.config.max_queued == 0 {
                CapacityFailure::ActiveFull
            } else {
                CapacityFailure::QueueFull
            });
        };
        s.input_bytes = bytes;
        s.next = s.next.wrapping_add(1).max(1);
        let token = s.next;
        s.records.insert(
            token,
            Record {
                kind,
                bytes: input_bytes,
                deadline,
                owner_live: true,
                leases: 0,
            },
        );
        let shared = Arc::clone(&self.0);
        let release_shared = shared.clone();
        Ok(Reservation::new(
            shared.id,
            token,
            move |id| BoundedScheduler::release_owner(&release_shared, id),
            move |id| retain_lease(&shared, id),
        ))
    }
    /// Retrieves immediately when possible. `wait_next` is preferred by worker
    /// threads.
    pub fn try_next(&self) -> Option<(ScheduledJob, Reservation)> {
        loop {
            let mut s = self.0.state.lock().unwrap();
            if let Some((token, stop)) = request_expired_stop(&mut s) {
                drop(s);
                if let Err(payload) = deliver_timeout_stop(&self.0, token, stop) {
                    std::panic::resume_unwind(payload);
                }
                continue;
            }
            let pos = next_job_position(&s, &self.0.config);
            let mut q = s.workers.jobs.remove(pos?)?;
            if is_expired(&s, &q) && !q.timeout_requested {
                q.timeout_requested = true;
                q.timeout_pending = true;
                let token = q.permit.token;
                let stop = Arc::clone(&q.job.stop);
                s.workers.jobs.insert(pos?, q);
                drop(s);
                if let Err(payload) = deliver_timeout_stop(&self.0, token, stop) {
                    std::panic::resume_unwind(payload);
                }
                continue;
            }
            promote(&mut s, &mut q);
            let wakes = s.waiters.wake_all();
            drop(s);
            notify_waiters(&self.0.changed, wakes);
            return Some((q.job, q.permit));
        }
    }

    /// Waits for work using the domain worker's timeout callback recovery
    /// policy.
    ///
    /// The callback's panic hook still observes a panic, and its failed job is
    /// removed before this method continues. Direct scheduler callers use
    /// `Scheduler::wait_next`, which resumes the original panic instead.
    pub(in crate::execution) fn wait_next_for_worker(&self) -> Option<(ScheduledJob, Reservation)> {
        self.wait_next_inner(true)
    }

    /// Performs the wait next step in the managed command execution lifecycle.
    ///
    /// # Parameters
    /// * `recover_timeout_callback_panics`: Whether a worker resumes dispatch
    ///   after the panic hook reports a timeout callback panic.
    fn wait_next_inner(&self, recover_timeout_callback_panics: bool) -> Option<(ScheduledJob, Reservation)> {
        let mut s = self.0.state.lock().unwrap();
        loop {
            if let Some((token, stop)) = request_expired_stop(&mut s) {
                drop(s);
                if let Err(payload) = deliver_timeout_stop(&self.0, token, stop) {
                    if !recover_timeout_callback_panics {
                        std::panic::resume_unwind(payload);
                    }
                    // The panic hook has already reported this callback panic.
                    drop(payload);
                }
                s = self.0.state.lock().unwrap();
                continue;
            }
            if let Some(pos) = next_job_position(&s, &self.0.config) {
                let mut q = s.workers.jobs.remove(pos)?;
                if is_expired(&s, &q) && !q.timeout_requested {
                    q.timeout_requested = true;
                    q.timeout_pending = true;
                    let token = q.permit.token;
                    let stop = Arc::clone(&q.job.stop);
                    s.workers.jobs.insert(pos, q);
                    drop(s);
                    if let Err(payload) = deliver_timeout_stop(&self.0, token, stop) {
                        if !recover_timeout_callback_panics {
                            std::panic::resume_unwind(payload);
                        }
                        // The panic hook has already reported this callback panic.
                        drop(payload);
                    }
                    s = self.0.state.lock().unwrap();
                    continue;
                }
                promote(&mut s, &mut q);
                let wakes = s.waiters.wake_all();
                drop(s);
                notify_waiters(&self.0.changed, wakes);
                return Some((q.job, q.permit));
            }
            if s.closed && s.records.is_empty() {
                return None;
            }
            let has_deadline = s.workers.jobs.iter().any(|q| {
                s.records
                    .get(&q.permit.token)
                    .is_some_and(|r| r.deadline.as_ref().is_some_and(|context| context.deadline().is_some()))
            });
            if has_deadline {
                let (ns, _) = self.0.changed.wait_timeout(s, CLOCK_RECHECK_INTERVAL).unwrap();
                s = ns
            } else {
                s = self.0.changed.wait(s).unwrap()
            }
        }
    }

    /// Stores the release owner value used by this execution component.
    ///
    /// # Parameters
    /// * `shared`: Supplies the shared value used by this operation.
    /// * `token`: Supplies the token value used by this operation.
    fn release_owner(shared: &Arc<Shared>, token: u64) {
        let mut s = shared.state.lock().unwrap();
        let mut freed_active = false;
        if let Some(r) = s.records.get_mut(&token) {
            r.owner_live = false;
            if r.leases == 0 {
                freed_active = remove_record(&mut s, token)
            }
        }
        if freed_active {
            promote_queued(&mut s, &shared.config)
        }
        notify_capacity(shared, s)
    }
    /// Stores the release lease value used by this execution component.
    ///
    /// # Parameters
    /// * `shared`: Supplies the shared value used by this operation.
    /// * `token`: Supplies the token value used by this operation.
    fn release_lease(shared: &Arc<Shared>, token: u64) {
        let mut s = shared.state.lock().unwrap();
        let remove = if let Some(r) = s.records.get_mut(&token) {
            r.leases = r.leases.saturating_sub(1);
            !r.owner_live && r.leases == 0
        } else {
            false
        };
        s.residual_helpers = s.residual_helpers.saturating_sub(1);
        let freed_active = if remove { remove_record(&mut s, token) } else { false };
        if freed_active {
            promote_queued(&mut s, &shared.config)
        }
        notify_capacity(shared, s)
    }
}
/// Stores the available value used by this execution component.
///
/// # Parameters
/// * `s`: Supplies the s value used by this operation.
/// * `c`: Supplies the c value used by this operation.
/// * `bytes`: Supplies the bytes value used by this operation.
fn available(s: &State, c: &CommandExecutionConfig, bytes: usize) -> bool {
    bytes <= c.max_queued_input_bytes
        && s.input_bytes
            .checked_add(bytes)
            .is_some_and(|n| n <= c.max_queued_input_bytes)
        && (s.active < c.max_active || s.queued < c.max_queued)
}
/// Stores the remove record value used by this execution component.
///
/// # Parameters
/// * `s`: Supplies the s value used by this operation.
/// * `token`: Supplies the token value used by this operation.
fn remove_record(s: &mut State, token: u64) -> bool {
    if let Some(r) = s.records.remove(&token) {
        let was_active = r.kind == Kind::Active;
        match r.kind {
            Kind::Active => s.active = s.active.saturating_sub(1),
            Kind::Queued => s.queued = s.queued.saturating_sub(1),
        }
        s.input_bytes = s.input_bytes.saturating_sub(r.bytes);
        was_active
    } else {
        false
    }
}
/// Stores the promote queued value used by this execution component.
///
/// # Parameters
/// * `s`: Supplies the s value used by this operation.
/// * `config`: Supplies the config value used by this operation.
fn promote_queued(s: &mut State, config: &CommandExecutionConfig) {
    while s.active < config.max_active {
        let next = s
            .records
            .iter()
            .filter(|(_, r)| r.kind == Kind::Queued)
            .map(|(token, _)| *token)
            .min();
        let Some(token) = next else { break };
        if let Some(r) = s.records.get_mut(&token) {
            r.kind = Kind::Active;
            s.queued = s.queued.saturating_sub(1);
            s.active += 1;
        }
    }
}
/// Stores the is expired value used by this execution component.
///
/// # Parameters
/// * `s`: Supplies the s value used by this operation.
/// * `q`: Supplies the q value used by this operation.
fn is_expired(s: &State, q: &Queued) -> bool {
    s.records
        .get(&q.permit.token)
        .and_then(|r| r.deadline.as_ref())
        .is_some_and(OperationContext::is_expired)
}
/// Stores the request expired stop value used by this execution component.
///
/// # Parameters
/// * `s`: Supplies the s value used by this operation.
fn request_expired_stop(s: &mut State) -> Option<(u64, Arc<dyn crate::execution::StopPort>)> {
    let pos = s
        .workers
        .jobs
        .iter()
        .position(|q| !q.timeout_requested && is_expired(s, q))?;
    let q = s.workers.jobs.get_mut(pos)?;
    q.timeout_requested = true;
    q.timeout_pending = true;
    Some((q.permit.token, Arc::clone(&q.job.stop)))
}
/// Stores the timeout stop delivered value used by this execution component.
///
/// # Parameters
/// * `shared`: Supplies the shared value used by this operation.
/// * `token`: Supplies the token value used by this operation.
/// * `stop`: Timeout callback to invoke without holding scheduler state.
///
/// # Parameters
/// * `shared`: Scheduler state shared with worker threads.
/// * `token`: Token identifying the queued operation.
/// * `stop`: Callback that requests timeout cancellation.
fn deliver_timeout_stop(
    shared: &Arc<Shared>,
    token: u64,
    stop: Arc<dyn crate::execution::StopPort>,
) -> Result<(), Box<dyn std::any::Any + Send>> {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| stop.request_stop(StopReason::Timeout)));
    match result {
        Ok(()) => {
            timeout_stop_delivered(shared, token);
            Ok(())
        }
        Err(payload) => {
            let mut s = shared.state.lock().unwrap();
            let failed = s
                .workers
                .jobs
                .iter()
                .position(|q| q.permit.token == token)
                .and_then(|position| s.workers.jobs.remove(position));
            drop(s);
            drop(failed);
            shared.changed.notify_all();
            Err(payload)
        }
    }
}
/// Clears the pending marker after a timeout callback has returned.
///
/// # Parameters
/// * `shared`: Scheduler state shared with worker threads.
/// * `token`: Token identifying the queued operation.
fn timeout_stop_delivered(shared: &Arc<Shared>, token: u64) {
    let mut s = shared.state.lock().unwrap();
    if let Some(q) = s.workers.jobs.iter_mut().find(|q| q.permit.token == token) {
        q.timeout_pending = false;
    }
    drop(s);
    shared.changed.notify_all();
}
/// Stores the notify capacity value used by this execution component.
///
/// # Parameters
/// * `shared`: Supplies the shared value used by this operation.
/// * `s`: Supplies the s value used by this operation.
fn notify_capacity(shared: &Arc<Shared>, mut s: std::sync::MutexGuard<'_, State>) {
    let wakes = s.waiters.wake_all();
    drop(s);
    notify_waiters(&shared.changed, wakes)
}
/// Notifies blocking waiters before waking each async waiter independently.
///
/// # Parameters
/// * `changed`: The condition variable used by blocking scheduler waiters.
/// * `wakes`: Wakers removed from the scheduler state while holding its lock.
fn notify_waiters(changed: &Condvar, wakes: Vec<Waker>) {
    changed.notify_all();
    for waker in wakes {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| waker.wake()));
    }
}
/// Stores the retain lease value used by this execution component.
///
/// # Parameters
/// * `shared`: Supplies the shared value used by this operation.
/// * `token`: Supplies the token value used by this operation.
fn retain_lease(shared: &Arc<Shared>, token: u64) -> ReservationLease {
    let mut s = shared.state.lock().unwrap();
    if let Some(r) = s.records.get_mut(&token) {
        r.leases += 1;
        s.residual_helpers += 1
    }
    let shared = Arc::clone(shared);
    ReservationLease::new(move || BoundedScheduler::release_lease(&shared, token))
}
/// Stores the next job position value used by this execution component.
///
/// # Parameters
/// * `s`: Supplies the s value used by this operation.
/// * `c`: Supplies the c value used by this operation.
fn next_job_position(s: &State, c: &CommandExecutionConfig) -> Option<usize> {
    let oldest_active = s
        .workers
        .jobs
        .iter()
        .enumerate()
        .filter_map(|(position, q)| {
            s.records
                .get(&q.permit.token)
                .filter(|r| r.kind == Kind::Active)
                .map(|_| (position, q.permit.token, q.timeout_pending))
        })
        .min_by_key(|(_, token, _)| *token);
    let (position, _, timeout_pending) = if let Some(active) = oldest_active {
        active
    } else if s.active < c.max_active {
        s.workers
            .jobs
            .iter()
            .enumerate()
            .filter_map(|(position, q)| {
                s.records
                    .get(&q.permit.token)
                    .filter(|r| r.kind == Kind::Queued)
                    .map(|_| (position, q.permit.token, q.timeout_pending))
            })
            .min_by_key(|(_, token, _)| *token)?
    } else {
        return None;
    };
    // A job awaiting its Timeout callback retains its FIFO position; later accepted
    // jobs cannot overtake it while the callback is running outside the state lock.
    if timeout_pending {
        return None;
    }
    Some(position)
}
/// Stores the promote value used by this execution component.
///
/// # Parameters
/// * `s`: Supplies the s value used by this operation.
/// * `q`: Supplies the q value used by this operation.
fn promote(s: &mut State, q: &mut Queued) {
    let token = q.permit.token;
    if let Some(r) = s.records.get_mut(&token)
        && r.kind == Kind::Queued
    {
        s.queued = s.queued.saturating_sub(1);
        s.active += 1;
        r.kind = Kind::Active
    }
}
impl Scheduler for BoundedScheduler {
    /// Stores the try reserve value used by this execution component.
    ///
    /// # Parameters
    /// * `input_bytes`: Supplies the input bytes value used by this operation.
    fn try_reserve(&self, input_bytes: usize) -> Result<Reservation, CapacityFailure> {
        self.reserve(input_bytes, None)
    }
    /// Performs the try reserve until step in the managed command execution
    /// lifecycle.
    ///
    /// # Parameters
    /// * `input_bytes`: Supplies the input bytes value used by this operation.
    /// * `deadline`: Supplies the deadline value used by this operation.
    fn try_reserve_until(
        &self,
        input_bytes: usize,
        deadline: Option<OperationContext>,
    ) -> Result<Reservation, CapacityFailure> {
        BoundedScheduler::try_reserve_until(self, input_bytes, deadline)
    }
    /// Stores the enqueue value used by this execution component.
    ///
    /// # Parameters
    /// * `job`: Supplies the job value used by this operation.
    /// * `permit`: Supplies the permit value used by this operation.
    fn enqueue(&self, job: ScheduledJob, permit: Reservation) -> Result<(), EnqueueFailure> {
        let mut s = self.0.state.lock().unwrap();
        if s.closed {
            return Err(EnqueueFailure {
                reason: CapacityFailure::Closed,
                job,
                permit,
            });
        }
        if !permit.belongs_to(self.0.id) {
            return Err(EnqueueFailure {
                reason: CapacityFailure::ForeignReservation,
                job,
                permit,
            });
        }
        if !s.records.contains_key(&permit.token) {
            return Err(EnqueueFailure {
                reason: CapacityFailure::Closed,
                job,
                permit,
            });
        }
        if s.records[&permit.token]
            .deadline
            .as_ref()
            .is_some_and(OperationContext::is_expired)
        {
            return Err(EnqueueFailure {
                reason: CapacityFailure::DeadlineExpired,
                job,
                permit,
            });
        }
        s.workers.jobs.push_back(Queued {
            job,
            permit,
            timeout_requested: false,
            timeout_pending: false,
        });
        drop(s);
        self.0.changed.notify_all();
        Ok(())
    }
    /// Performs the wait next step in the managed command execution lifecycle.
    fn wait_next(&self) -> Option<(ScheduledJob, Reservation)> {
        self.wait_next_inner(false)
    }
    /// Performs the close admission step in the managed command execution
    /// lifecycle.
    fn close_admission(&self) {
        let mut s = self.0.state.lock().unwrap();
        s.closed = true;
        let wakes = s.waiters.wake_all();
        drop(s);
        notify_waiters(&self.0.changed, wakes)
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::sync::Arc;
    use std::sync::atomic::AtomicU64;
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;
    use std::task::Context;
    use std::task::Poll;
    use std::task::Wake;
    use std::task::Waker;
    use std::time::Duration;
    use std::time::Instant;

    use qubit_operation::ClockDomainId;
    use qubit_operation::ClockSource;
    use qubit_operation::ContextOptions;
    use qubit_operation::Deadline;
    use qubit_operation::MonotonicTime;
    use qubit_operation::OperationContext;
    use qubit_operation::TimerRegistration;

    use super::BoundedScheduler;
    use crate::execution::CommandExecutionConfig;
    use crate::execution::contracts::CapacityFailure;
    use crate::execution::contracts::ScheduledJob;
    use crate::execution::contracts::Scheduler;

    struct CountWake(AtomicUsize);

    #[cfg(panic = "unwind")]
    struct PanicWake;

    #[cfg(panic = "unwind")]
    impl Wake for PanicWake {
        fn wake(self: Arc<Self>) {
            panic!("controlled scheduler waker panic");
        }

        fn wake_by_ref(self: &Arc<Self>) {
            panic!("controlled scheduler waker panic");
        }
    }

    struct ManualDeadlineClock {
        domain: ClockDomainId,
        ticks: AtomicU64,
    }

    impl ClockSource for ManualDeadlineClock {
        fn now(&self) -> MonotonicTime {
            MonotonicTime::new(self.domain, self.ticks.load(Ordering::SeqCst))
        }

        fn register_deadline(&self, _deadline: MonotonicTime, _waker: Waker) -> Box<dyn TimerRegistration> {
            Box::new(NoopRegistration)
        }
    }

    struct NoopRegistration;

    impl TimerRegistration for NoopRegistration {
        fn cancel(self: Box<Self>) {}
    }

    struct ElapsedClock {
        domain: ClockDomainId,
        started: Instant,
    }

    impl ClockSource for ElapsedClock {
        fn now(&self) -> MonotonicTime {
            MonotonicTime::new(self.domain, self.started.elapsed().as_nanos() as u64)
        }

        fn register_deadline(&self, _deadline: MonotonicTime, _waker: Waker) -> Box<dyn TimerRegistration> {
            Box::new(NoopRegistration)
        }
    }

    impl Wake for CountWake {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }

        fn wake_by_ref(self: &Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn config(max_queued: usize, max_waiters: usize) -> CommandExecutionConfig {
        CommandExecutionConfig {
            max_active: 1,
            max_queued,
            max_waiters,
            max_queued_input_bytes: 8,
            max_diagnostics: 1,
        }
    }

    #[test]
    fn test_replaced_capacity_waiter_wakes_when_active_reservation_releases() {
        let scheduler = BoundedScheduler::new(config(0, 1)).unwrap();
        let permit = scheduler.try_reserve(3).unwrap();
        let old = Arc::new(CountWake(AtomicUsize::new(0)));
        let replacement = Arc::new(CountWake(AtomicUsize::new(0)));
        let old_waker = Waker::from(old.clone());
        let replacement_waker = Waker::from(replacement.clone());
        let id = scheduler.register_waiter(Some(&old_waker)).unwrap();

        scheduler.update_waiter(id, &replacement_waker);
        scheduler.update_waiter(id + 1, &old_waker);
        drop(permit);

        assert_eq!(old.0.load(Ordering::SeqCst), 0);
        assert_eq!(replacement.0.load(Ordering::SeqCst), 1);
        scheduler.cancel_waiter(id);
        assert_eq!(scheduler.snapshot().waiters, 0);
        assert_eq!(scheduler.snapshot().active, 0);
        assert_eq!(scheduler.snapshot().input_bytes, 0);
    }

    #[test]
    fn test_waiter_cancellation_and_closed_admission_reject_registrations() {
        let scheduler = BoundedScheduler::new(config(0, 1)).unwrap();
        let counter = Arc::new(CountWake(AtomicUsize::new(0)));
        let waker = Waker::from(counter.clone());

        assert_eq!(scheduler.register_waiter_if_full(0, &waker), Ok(None));
        let permit = scheduler.try_reserve(0).unwrap();
        let id = scheduler.register_waiter_if_full(0, &waker).unwrap().unwrap();
        assert_eq!(scheduler.snapshot().waiters, 1);
        scheduler.cancel_waiter(id);
        drop(permit);
        assert_eq!(counter.0.load(Ordering::SeqCst), 0);
        assert_eq!(scheduler.snapshot().waiters, 0);

        scheduler.close_admission();
        assert_eq!(scheduler.register_waiter(None), Err(CapacityFailure::Closed));
        assert_eq!(
            scheduler.register_waiter_if_full(0, &waker),
            Err(CapacityFailure::Closed)
        );
        assert!(!scheduler.wait_for_capacity(0, None));
    }

    #[test]
    fn test_blocking_capacity_waiter_is_removed_when_admission_closes() {
        let scheduler = BoundedScheduler::new(config(0, 1)).unwrap();
        let permit = scheduler.try_reserve(0).unwrap();
        let waiting = scheduler.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            done_tx.send(waiting.wait_for_capacity(0, None)).unwrap();
        });

        let deadline = Instant::now() + Duration::from_secs(2);
        while scheduler.snapshot().waiters == 0 && Instant::now() < deadline {
            std::thread::yield_now();
        }
        assert_eq!(scheduler.snapshot().waiters, 1);
        scheduler.close_admission();

        assert!(!done_rx.recv_timeout(Duration::from_secs(2)).unwrap());
        thread.join().unwrap();
        assert_eq!(scheduler.snapshot().waiters, 0);
        drop(permit);
    }

    #[test]
    fn test_closing_admission_rejects_and_unregisters_all_blocked_waiters() {
        let waiter_count = 3;
        let scheduler = BoundedScheduler::new(config(0, waiter_count)).unwrap();
        let permit = scheduler.try_reserve(0).unwrap();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let mut threads = Vec::new();

        for _ in 0..waiter_count {
            let waiting = scheduler.clone();
            let done = done_tx.clone();
            threads.push(std::thread::spawn(move || {
                done.send(waiting.wait_for_capacity(0, None)).unwrap();
            }));
        }
        drop(done_tx);

        let registration_deadline = Instant::now() + Duration::from_secs(2);
        while scheduler.snapshot().waiters != waiter_count && Instant::now() < registration_deadline {
            std::thread::yield_now();
        }
        assert_eq!(scheduler.snapshot().waiters, waiter_count);

        scheduler.close_admission();
        for _ in 0..waiter_count {
            assert!(
                !done_rx
                    .recv_timeout(Duration::from_secs(2))
                    .expect("closing admission should wake every capacity waiter")
            );
        }
        for thread in threads {
            thread.join().expect("capacity waiter should exit after close");
        }
        assert_eq!(scheduler.snapshot().waiters, 0);
        assert_eq!(scheduler.snapshot().active, 1);
        drop(permit);
        assert_eq!(scheduler.snapshot().active, 0);
    }

    #[test]
    fn test_queued_reservation_promotes_then_releases_capacity_and_bytes() {
        let scheduler = BoundedScheduler::new(config(1, 1)).unwrap();
        let active = scheduler.try_reserve(5).unwrap();
        let queued = scheduler.try_reserve(2).unwrap();
        assert_eq!(
            (
                scheduler.snapshot().active,
                scheduler.snapshot().queued,
                scheduler.snapshot().input_bytes,
            ),
            (1, 1, 7)
        );

        drop(active);
        assert_eq!(
            (
                scheduler.snapshot().active,
                scheduler.snapshot().queued,
                scheduler.snapshot().input_bytes,
            ),
            (1, 0, 2)
        );
        drop(queued);
        assert_eq!(
            (
                scheduler.snapshot().active,
                scheduler.snapshot().queued,
                scheduler.snapshot().input_bytes,
            ),
            (0, 0, 0)
        );
    }

    #[test]
    fn test_reservation_without_inherited_deadline_releases_on_owner_drop() {
        let scheduler = BoundedScheduler::new(config(0, 1)).unwrap();
        let reservation = scheduler.try_reserve_until(6, None).unwrap();
        assert_eq!((scheduler.snapshot().active, scheduler.snapshot().input_bytes,), (1, 6));

        drop(reservation);
        assert_eq!((scheduler.snapshot().active, scheduler.snapshot().input_bytes,), (0, 0));
    }

    #[test]
    fn test_reservation_bytes_remain_until_last_lease_is_dropped() {
        let scheduler = BoundedScheduler::new(config(0, 1)).unwrap();
        let reservation = scheduler.try_reserve(6).unwrap();
        let lease = reservation.retain();

        drop(reservation);
        assert_eq!(scheduler.snapshot().input_bytes, 6);

        drop(lease);
        assert_eq!(scheduler.snapshot().input_bytes, 0);
    }

    #[test]
    fn test_reservation_rejections_report_byte_and_queue_limits() {
        let scheduler = BoundedScheduler::new(config(1, 1)).unwrap();
        let active = scheduler.try_reserve(8).unwrap();
        assert_eq!(
            scheduler.try_reserve(1).unwrap_err(),
            CapacityFailure::InputBytesExceeded
        );
        drop(active);

        let active = scheduler.try_reserve(0).unwrap();
        let queued = scheduler.try_reserve(0).unwrap();
        assert_eq!(scheduler.try_reserve(0).unwrap_err(), CapacityFailure::QueueFull);

        scheduler.close_admission();
        assert_eq!(scheduler.try_reserve(0).unwrap_err(), CapacityFailure::Closed);
        drop((active, queued));
    }

    #[test]
    fn test_enqueue_deadline_rejection_returns_job_and_reservation() {
        use std::sync::atomic::AtomicBool;

        let scheduler = BoundedScheduler::new(config(1, 1)).unwrap();
        let clock = Arc::new(ManualDeadlineClock {
            domain: ClockDomainId::new_unique(),
            ticks: AtomicU64::new(0),
        });
        let context = OperationContext::new(ContextOptions {
            clock: Some(Arc::clone(&clock) as Arc<dyn ClockSource>),
            deadline: Some(Deadline::at(MonotonicTime::new(clock.domain, 5))),
            budget: None,
        })
        .unwrap();
        let mut deadline_signal = Box::pin(context.deadline_signal().expect("context should have a deadline"));
        let waker = Waker::noop().clone();
        let mut task_context = Context::from_waker(&waker);
        assert!(deadline_signal.as_mut().poll(&mut task_context).is_pending());
        let permit = scheduler
            .try_reserve_until(3, Some(context))
            .expect("reservation should succeed before its deadline");
        let invoked = Arc::new(AtomicBool::new(false));
        let callback_invoked = Arc::clone(&invoked);
        let job = ScheduledJob {
            run: Box::new(move |_| {
                callback_invoked.store(true, Ordering::SeqCst);
            }),
            stop: Arc::new(NoopStop),
        };

        clock.ticks.store(5, Ordering::SeqCst);
        assert!(matches!(
            deadline_signal.as_mut().poll(&mut task_context),
            Poll::Ready(())
        ));
        let failure = scheduler
            .enqueue(job, permit)
            .expect_err("expired reservation should be rejected during enqueue");

        assert_eq!(failure.reason, CapacityFailure::DeadlineExpired);
        assert!(!invoked.load(Ordering::SeqCst));
        assert_eq!(
            (
                scheduler.snapshot().active,
                scheduler.snapshot().queued,
                scheduler.snapshot().input_bytes
            ),
            (1, 0, 3),
            "enqueue rejection must return the reservation with its accounted input bytes",
        );
        (failure.job.run)(failure.permit);
        assert!(
            invoked.load(Ordering::SeqCst),
            "rejected enqueue must return the original job"
        );
        assert_eq!((scheduler.snapshot().active, scheduler.snapshot().input_bytes), (0, 0));
    }

    #[test]
    fn test_expired_queued_job_requests_timeout_once_before_dispatch() {
        use std::sync::atomic::AtomicUsize;
        use std::sync::atomic::Ordering;

        struct RecordingStop(Arc<AtomicUsize>);
        impl crate::execution::contracts::StopPort for RecordingStop {
            fn request_stop(&self, reason: qubit_operation::StopReason) {
                assert_eq!(reason, qubit_operation::StopReason::Timeout);
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }

        let scheduler = BoundedScheduler::new(config(1, 1)).unwrap();
        let clock = Arc::new(ManualDeadlineClock {
            domain: ClockDomainId::new_unique(),
            ticks: AtomicU64::new(0),
        });
        let context = OperationContext::new(ContextOptions {
            clock: Some(Arc::clone(&clock) as Arc<dyn ClockSource>),
            deadline: Some(Deadline::at(MonotonicTime::new(clock.domain, 5))),
            budget: None,
        })
        .unwrap();
        let permit = scheduler.try_reserve_until(3, Some(context)).unwrap();
        let stops = Arc::new(AtomicUsize::new(0));
        let stop = Arc::clone(&stops);
        let job = ScheduledJob {
            run: Box::new(|_| {}),
            stop: Arc::new(RecordingStop(stop)),
        };
        scheduler.enqueue(job, permit).unwrap();
        clock.ticks.store(5, Ordering::SeqCst);

        let (_, permit) = scheduler
            .try_next()
            .expect("expired work remains dispatchable after stop");

        assert_eq!(stops.load(Ordering::SeqCst), 1);
        assert_eq!((scheduler.snapshot().active, scheduler.snapshot().queued), (1, 0));
        drop(permit);
        assert_eq!((scheduler.snapshot().active, scheduler.snapshot().input_bytes), (0, 0));
    }

    #[test]
    fn test_waiter_limit_and_release_notification_preserve_capacity() {
        let scheduler = BoundedScheduler::new(config(0, 1)).unwrap();
        let permit = scheduler.try_reserve(0).unwrap();
        let counter = Arc::new(CountWake(AtomicUsize::new(0)));
        let waker = Waker::from(counter.clone());

        let waiter_id = scheduler.register_waiter(Some(&waker)).unwrap();
        assert_eq!(scheduler.register_waiter(None), Err(CapacityFailure::QueueFull));
        drop(permit);
        assert_eq!(counter.0.load(Ordering::SeqCst), 1);
        assert_eq!(scheduler.snapshot().waiters, 1);
        scheduler.cancel_waiter(waiter_id);
        assert_eq!(scheduler.snapshot().waiters, 0);
        assert_eq!(scheduler.register_waiter_if_full(0, &waker), Ok(None));
    }

    #[cfg(panic = "unwind")]
    #[test]
    fn test_capacity_release_isolates_panicking_waker_and_wakes_later_waiters() {
        let scheduler = BoundedScheduler::new(config(0, 3)).unwrap();
        let permit = scheduler.try_reserve(0).unwrap();
        let clock = Arc::new(ElapsedClock {
            domain: ClockDomainId::new_unique(),
            started: Instant::now(),
        });
        let wait_context = OperationContext::new(ContextOptions {
            clock: Some(Arc::clone(&clock) as Arc<dyn ClockSource>),
            deadline: Some(Deadline::at(MonotonicTime::new(clock.domain, 1_000_000_000))),
            budget: None,
        })
        .unwrap();
        let waiting = scheduler.clone();
        let thread_context = wait_context.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            done_tx
                .send(waiting.wait_for_capacity(0, Some(thread_context)))
                .unwrap();
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while scheduler.snapshot().waiters == 0 && Instant::now() < deadline {
            std::thread::yield_now();
        }
        assert_eq!(scheduler.snapshot().waiters, 1);
        let panic_waker = Waker::from(Arc::new(PanicWake));
        let normal = Arc::new(CountWake(AtomicUsize::new(0)));
        let normal_waker = Waker::from(normal.clone());
        scheduler.register_waiter(Some(&panic_waker)).unwrap();
        scheduler.register_waiter(Some(&normal_waker)).unwrap();

        drop(permit);

        assert!(done_rx.recv_timeout(Duration::from_secs(2)).unwrap());
        thread.join().unwrap();
        assert_eq!(normal.0.load(Ordering::SeqCst), 1);
        assert_eq!(scheduler.snapshot().active, 0);
    }

    #[cfg(panic = "unwind")]
    #[test]
    fn test_try_next_delivers_job_after_panicking_waiter() {
        use std::sync::atomic::AtomicBool;

        let scheduler = BoundedScheduler::new(config(0, 2)).unwrap();
        let permit = scheduler.try_reserve(0).unwrap();
        let invoked = Arc::new(AtomicBool::new(false));
        let callback_invoked = Arc::clone(&invoked);
        scheduler
            .enqueue(
                ScheduledJob {
                    run: Box::new(move |_| callback_invoked.store(true, Ordering::SeqCst)),
                    stop: Arc::new(NoopStop),
                },
                permit,
            )
            .unwrap();
        let panic_waker = Waker::from(Arc::new(PanicWake));
        let normal = Arc::new(CountWake(AtomicUsize::new(0)));
        let normal_waker = Waker::from(normal.clone());
        scheduler.register_waiter(Some(&panic_waker)).unwrap();
        scheduler.register_waiter(Some(&normal_waker)).unwrap();

        let (job, permit) = scheduler.try_next().expect("queued job must be delivered");
        (job.run)(permit);

        assert!(invoked.load(Ordering::SeqCst));
        assert_eq!(normal.0.load(Ordering::SeqCst), 1);
    }

    #[cfg(panic = "unwind")]
    #[test]
    fn test_wait_next_delivers_job_after_panicking_waiter() {
        let scheduler = BoundedScheduler::new(config(0, 2)).unwrap();
        let permit = scheduler.try_reserve(0).unwrap();
        scheduler
            .enqueue(
                ScheduledJob {
                    run: Box::new(|_| {}),
                    stop: Arc::new(NoopStop),
                },
                permit,
            )
            .unwrap();
        let panic_waker = Waker::from(Arc::new(PanicWake));
        let normal = Arc::new(CountWake(AtomicUsize::new(0)));
        let normal_waker = Waker::from(normal.clone());
        scheduler.register_waiter(Some(&panic_waker)).unwrap();
        scheduler.register_waiter(Some(&normal_waker)).unwrap();

        let (job, permit) = scheduler.wait_next().expect("queued job must be delivered");
        (job.run)(permit);

        assert_eq!(normal.0.load(Ordering::SeqCst), 1);
    }

    #[cfg(panic = "unwind")]
    #[test]
    fn test_close_admission_completes_after_panicking_waiter() {
        let scheduler = BoundedScheduler::new(config(0, 2)).unwrap();
        let permit = scheduler.try_reserve(0).unwrap();
        let panic_waker = Waker::from(Arc::new(PanicWake));
        let normal = Arc::new(CountWake(AtomicUsize::new(0)));
        let normal_waker = Waker::from(normal.clone());
        scheduler.register_waiter(Some(&panic_waker)).unwrap();
        scheduler.register_waiter(Some(&normal_waker)).unwrap();

        scheduler.close_admission();

        assert_eq!(normal.0.load(Ordering::SeqCst), 1);
        assert_eq!(scheduler.try_reserve(0).unwrap_err(), CapacityFailure::Closed);
        drop(permit);
    }

    #[test]
    fn test_blocking_capacity_wait_succeeds_after_release_notification() {
        let scheduler = BoundedScheduler::new(config(0, 1)).unwrap();
        let permit = scheduler.try_reserve(0).unwrap();
        let waiting = scheduler.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            done_tx.send(waiting.wait_for_capacity(0, None)).unwrap();
        });

        let deadline = Instant::now() + Duration::from_secs(2);
        while scheduler.snapshot().waiters == 0 && Instant::now() < deadline {
            std::thread::yield_now();
        }
        assert_eq!(scheduler.snapshot().waiters, 1);
        drop(permit);

        assert!(done_rx.recv_timeout(Duration::from_secs(2)).unwrap());
        thread.join().unwrap();
        assert_eq!(scheduler.snapshot().waiters, 0);
    }

    #[test]
    fn test_blocking_capacity_wait_stops_without_deadline_while_capacity_stays_held() {
        let scheduler = BoundedScheduler::new(config(0, 1)).unwrap();
        let permit = scheduler.try_reserve(0).unwrap();
        let context = OperationContext::new(ContextOptions::default()).unwrap();
        let waiting = scheduler.clone();
        let waiting_context = context.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            done_tx
                .send(waiting.wait_for_capacity(0, Some(waiting_context)))
                .unwrap();
        });

        let setup_deadline = Instant::now() + Duration::from_secs(2);
        while scheduler.snapshot().waiters == 0 && Instant::now() < setup_deadline {
            std::thread::yield_now();
        }
        assert_eq!(scheduler.snapshot().waiters, 1);
        assert!(context.request_stop(qubit_operation::StopReason::UserCancelled));

        assert!(
            !done_rx
                .recv_timeout(Duration::from_millis(200))
                .expect("scope stop should release a blocking capacity waiter")
        );
        thread.join().unwrap();
        assert_eq!(scheduler.snapshot().waiters, 0);
        assert_eq!(scheduler.snapshot().active, 1);
        drop(permit);
    }

    #[test]
    fn test_blocking_capacity_wait_expires_with_original_deadline() {
        let scheduler = BoundedScheduler::new(config(0, 1)).unwrap();
        let permit = scheduler.try_reserve(0).unwrap();
        let clock = Arc::new(ManualDeadlineClock {
            domain: ClockDomainId::new_unique(),
            ticks: AtomicU64::new(0),
        });
        let context = OperationContext::new(ContextOptions {
            clock: Some(Arc::clone(&clock) as Arc<dyn ClockSource>),
            deadline: Some(Deadline::at(MonotonicTime::new(clock.domain, 5))),
            budget: None,
        })
        .unwrap();
        let waiting = scheduler.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            done_tx.send(waiting.wait_for_capacity(0, Some(context))).unwrap();
        });

        let setup_deadline = Instant::now() + Duration::from_secs(2);
        while scheduler.snapshot().waiters == 0 && Instant::now() < setup_deadline {
            std::thread::yield_now();
        }
        assert_eq!(scheduler.snapshot().waiters, 1);
        clock.ticks.store(5, Ordering::SeqCst);

        assert!(!done_rx.recv_timeout(Duration::from_secs(2)).unwrap());
        thread.join().unwrap();
        assert_eq!(scheduler.snapshot().waiters, 0);
        drop(permit);
    }

    struct NoopStop;

    impl crate::execution::contracts::StopPort for NoopStop {
        fn request_stop(&self, _reason: qubit_operation::StopReason) {}
    }

    #[test]
    fn test_try_next_dispatches_enqueued_job_and_releases_its_permit() {
        use std::sync::atomic::AtomicBool;

        use crate::execution::contracts::ScheduledJob;
        use crate::execution::contracts::Scheduler;

        let scheduler = BoundedScheduler::new(config(0, 1)).unwrap();
        let permit = scheduler.try_reserve(3).unwrap();
        let invoked = Arc::new(AtomicBool::new(false));
        let callback_invoked = Arc::clone(&invoked);
        scheduler
            .enqueue(
                ScheduledJob {
                    run: Box::new(move |_permit| {
                        callback_invoked.store(true, Ordering::SeqCst);
                    }),
                    stop: Arc::new(NoopStop),
                },
                permit,
            )
            .unwrap();

        let (job, permit) = scheduler.try_next().expect("enqueued job should be available");
        (job.run)(permit);

        assert!(invoked.load(Ordering::SeqCst));
        assert_eq!(scheduler.snapshot().active, 0);
        assert_eq!(scheduler.snapshot().input_bytes, 0);
        assert!(scheduler.try_next().is_none());
    }

    #[test]
    fn test_try_next_dispatches_active_reservation_before_earlier_queued_job() {
        use std::sync::Mutex;

        let scheduler = BoundedScheduler::new(config(1, 0)).unwrap();
        let active = scheduler.try_reserve(1).unwrap();
        let queued = scheduler.try_reserve(2).unwrap();
        let dispatched = Arc::new(Mutex::new(Vec::new()));

        let queued_order = Arc::clone(&dispatched);
        scheduler
            .enqueue(
                ScheduledJob {
                    run: Box::new(move |permit| {
                        queued_order.lock().unwrap().push("queued");
                        drop(permit);
                    }),
                    stop: Arc::new(NoopStop),
                },
                queued,
            )
            .unwrap();
        let active_order = Arc::clone(&dispatched);
        scheduler
            .enqueue(
                ScheduledJob {
                    run: Box::new(move |permit| {
                        active_order.lock().unwrap().push("active");
                        drop(permit);
                    }),
                    stop: Arc::new(NoopStop),
                },
                active,
            )
            .unwrap();

        let (job, permit) = scheduler.try_next().expect("active reservation should dispatch first");
        (job.run)(permit);
        assert_eq!(*dispatched.lock().unwrap(), ["active"]);
        assert_eq!((scheduler.snapshot().active, scheduler.snapshot().queued), (1, 0));

        let (job, permit) = scheduler
            .try_next()
            .expect("queued reservation should promote and dispatch");
        (job.run)(permit);
        assert_eq!(*dispatched.lock().unwrap(), ["active", "queued"]);
        assert_eq!((scheduler.snapshot().active, scheduler.snapshot().queued), (0, 0));
    }

    #[test]
    fn test_try_next_dispatches_multiple_queued_jobs_in_reservation_order() {
        use std::sync::Mutex;

        let scheduler = BoundedScheduler::new(config(2, 0)).unwrap();
        let active = scheduler.try_reserve(0).unwrap();
        let first_queued = scheduler.try_reserve(0).unwrap();
        let second_queued = scheduler.try_reserve(0).unwrap();
        let dispatched = Arc::new(Mutex::new(Vec::new()));

        let second_order = Arc::clone(&dispatched);
        scheduler
            .enqueue(
                ScheduledJob {
                    run: Box::new(move |permit| {
                        second_order.lock().unwrap().push("second");
                        drop(permit);
                    }),
                    stop: Arc::new(NoopStop),
                },
                second_queued,
            )
            .unwrap();
        let first_order = Arc::clone(&dispatched);
        scheduler
            .enqueue(
                ScheduledJob {
                    run: Box::new(move |permit| {
                        first_order.lock().unwrap().push("first");
                        drop(permit);
                    }),
                    stop: Arc::new(NoopStop),
                },
                first_queued,
            )
            .unwrap();

        drop(active);
        for expected in ["first", "second"] {
            let (job, permit) = scheduler.try_next().expect("queued job should be dispatched");
            (job.run)(permit);
            assert_eq!(dispatched.lock().unwrap().last(), Some(&expected));
        }
        assert_eq!((scheduler.snapshot().active, scheduler.snapshot().queued), (0, 0));
    }

    #[test]
    fn test_scheduler_trait_dispatches_queued_work_and_drains_after_close() {
        let scheduler = BoundedScheduler::new(config(1, 0)).unwrap();
        let executed = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&executed);
        let job = ScheduledJob {
            run: Box::new(move |_| {
                observed.fetch_add(1, Ordering::SeqCst);
            }),
            stop: Arc::new(NoopStop),
        };
        drop(Scheduler::try_reserve_until(&scheduler, 0, None).unwrap());
        let permit = Scheduler::try_reserve(&scheduler, 0).unwrap();

        Scheduler::enqueue(&scheduler, job, permit).unwrap();
        let (job, permit) = Scheduler::wait_next(&scheduler).expect("queued work should be dispatched");
        (job.run)(permit);
        assert_eq!(executed.load(Ordering::SeqCst), 1);
        assert_eq!(scheduler.snapshot().active, 0);

        Scheduler::close_admission(&scheduler);
        assert!(Scheduler::wait_next(&scheduler).is_none());
    }
}
