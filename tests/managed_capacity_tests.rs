// =============================================================================
//    Copyright (c) 2025 - 2026 Haixing Hu.
//
//    SPDX-License-Identifier: Apache-2.0
//
//    Licensed under the Apache License, Version 2.0.
// =============================================================================
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::task::Wake;
use std::task::Waker;
use std::time::Duration;
use std::time::Instant;

use qubit_command::Command;
use qubit_command::CommandExecutionConfig as PublicCommandExecutionConfig;
use qubit_command::CommandExecutor;
use qubit_command::CommandResourceRunOptions;
use qubit_command::CommandRunner;
use qubit_command::FileSinkPolicy;
use qubit_command::execution::CapacityFailure;
use qubit_command::execution::CommandExecutionConfig;
use qubit_command::execution::ScheduledJob;
use qubit_command::execution::Scheduler;
use qubit_command::execution::StopPort;
use qubit_command::execution::scheduler::BoundedScheduler;
use qubit_operation::ClockDomainId;
use qubit_operation::ClockSource;
use qubit_operation::ContextOptions;
use qubit_operation::Deadline;
use qubit_operation::ManagerOptions;
use qubit_operation::MonotonicTime;
use qubit_operation::OperationContext;
use qubit_operation::OperationManager;
use qubit_operation::OperationOutcome;
use qubit_operation::StopReason;
use qubit_operation::TimerRegistration;

mod support;
struct ManualClock {
    domain: ClockDomainId,
    ticks: AtomicU64,
}
impl ManualClock {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            domain: ClockDomainId::new_unique(),
            ticks: AtomicU64::new(0),
        })
    }
    fn advance_to(&self, ticks: u64) {
        self.ticks.store(ticks, Ordering::SeqCst);
    }
    fn context(self: &Arc<Self>, deadline: u64) -> OperationContext {
        let source: Arc<dyn ClockSource> = self.clone();
        OperationContext::new(ContextOptions {
            clock: Some(source),
            deadline: Some(Deadline::at(MonotonicTime::new(self.domain, deadline))),
            budget: None,
        })
        .unwrap()
    }
}
struct NoopRegistration;
impl TimerRegistration for NoopRegistration {
    fn cancel(self: Box<Self>) {}
}
impl ClockSource for ManualClock {
    fn now(&self) -> MonotonicTime {
        MonotonicTime::new(self.domain, self.ticks.load(Ordering::SeqCst))
    }
    fn register_deadline(&self, _: MonotonicTime, _: Waker) -> Box<dyn TimerRegistration> {
        Box::new(NoopRegistration)
    }
}
struct Stop;
impl StopPort for Stop {
    fn request_stop(&self, _: StopReason) {}
}
struct PanickingStop;
impl StopPort for PanickingStop {
    fn request_stop(&self, _: StopReason) {
        panic!("stop callback panic");
    }
}
struct RecordingStop(Arc<std::sync::Mutex<Vec<StopReason>>>);
impl StopPort for RecordingStop {
    fn request_stop(&self, reason: StopReason) {
        self.0.lock().unwrap().push(reason);
    }
}
struct ChannelStop(mpsc::Sender<StopReason>);
impl StopPort for ChannelStop {
    fn request_stop(&self, reason: StopReason) {
        let _ = self.0.send(reason);
    }
}
struct GatedStop {
    requested: mpsc::Sender<StopReason>,
    gate: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
}
impl StopPort for GatedStop {
    fn request_stop(&self, reason: StopReason) {
        let _ = self.requested.send(reason);
        let (released, changed) = &*self.gate;
        let mut released = released.lock().unwrap();
        while !*released {
            released = changed.wait(released).unwrap();
        }
    }
}
struct Counter(AtomicUsize);
impl Wake for Counter {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}
fn config(active: usize, queued: usize, waiters: usize, bytes: usize) -> CommandExecutionConfig {
    CommandExecutionConfig {
        max_active: active,
        max_queued: queued,
        max_waiters: waiters,
        max_queued_input_bytes: bytes,
        max_diagnostics: 4,
    }
}
fn job(f: impl FnOnce(qubit_command::execution::Reservation) + Send + 'static) -> ScheduledJob {
    ScheduledJob {
        run: Box::new(f),
        stop: Arc::new(Stop),
    }
}

fn public_executor(bytes: usize) -> CommandExecutor {
    let manager = OperationManager::new(ManagerOptions::default()).unwrap();
    CommandExecutor::new(
        manager,
        PublicCommandExecutionConfig {
            max_active: 1,
            max_queued: 0,
            max_waiters: 0,
            max_queued_input_bytes: bytes,
            max_diagnostics: 4,
        },
    )
    .unwrap()
}

#[test]
fn test_active_resource_admission_obeys_file_byte_estimate() {
    let executor = public_executor(2);
    let mut input = tempfile::tempfile().unwrap();
    input.write_all(b"abc").unwrap();
    let failure = match executor.submit_resources(
        CommandRunner::without_timeout(),
        Command::new("must-not-run-after-input-limit-rejection"),
        CommandResourceRunOptions::new().stdin_file(input),
    ) {
        Err(failure) => failure,
        Ok(_) => panic!("active owned file exceeding the byte budget was admitted"),
    };

    assert_eq!(
        failure.reason,
        qubit_command::execution::CommandSubmitFailureReason::Capacity(CapacityFailure::InputBytesExceeded)
    );
    let mut returned = failure.options.configured_stdin().unwrap().try_clone().unwrap();
    returned.seek(SeekFrom::Start(0)).unwrap();
    let mut contents = Vec::new();
    returned.read_to_end(&mut contents).unwrap();
    assert_eq!(contents, b"abc");
}

#[test]
fn test_existing_output_length_counts_before_truncate() {
    let executor = public_executor(2);
    let mut stdout = tempfile::tempfile().unwrap();
    stdout.write_all(b"old").unwrap();
    let mut observer = stdout.try_clone().unwrap();
    let failure = match executor.submit_resources(
        CommandRunner::without_timeout(),
        Command::new("must-not-run-after-output-limit-rejection"),
        CommandResourceRunOptions::new().stdout_sink(stdout, FileSinkPolicy::Truncate),
    ) {
        Err(failure) => failure,
        Ok(_) => panic!("output file exceeding the byte budget was admitted"),
    };

    assert_eq!(
        failure.reason,
        qubit_command::execution::CommandSubmitFailureReason::Capacity(CapacityFailure::InputBytesExceeded)
    );
    observer.seek(SeekFrom::Start(0)).unwrap();
    let mut contents = Vec::new();
    observer.read_to_end(&mut contents).unwrap();
    assert_eq!(contents, b"old");
}

#[test]
fn test_zero_file_budget_allows_standard_byte_input() {
    let executor = public_executor(0);
    let mut operation = executor
        .submit(
            CommandRunner::without_timeout(),
            Command::new("echo").stdin_bytes(b"small-payload".to_vec()),
            Default::default(),
        )
        .unwrap();
    assert!(matches!(
        operation.wait_outcome().unwrap(),
        OperationOutcome::Succeeded(_)
    ));
    assert!(operation.wait_settlement().unwrap().all_released());
}

#[test]
fn test_capacity_bounds_and_raii_release() {
    let s = BoundedScheduler::new(config(4, 64, 64, 1024)).unwrap();
    let mut permits = Vec::new();
    for _ in 0..68 {
        permits.push(s.try_reserve(1).unwrap())
    }
    let x = s.snapshot();
    assert_eq!((x.active, x.queued, x.input_bytes), (4, 64, 68));
    assert_eq!(s.try_reserve(1).unwrap_err(), CapacityFailure::QueueFull);
    drop(permits.remove(0));
    let x = s.snapshot();
    assert_eq!((x.active, x.queued, x.input_bytes), (4, 63, 67));
}
#[test]
fn test_zero_queue_only_admits_active_slots() {
    let s = BoundedScheduler::new(config(1, 0, 0, 9)).unwrap();
    let p = s.try_reserve(9).unwrap();
    assert_eq!(s.try_reserve(0).unwrap_err(), CapacityFailure::ActiveFull);
    drop(p);
    assert!(s.try_reserve(0).is_ok());
}
#[test]
fn test_input_bytes_precede_slots_and_are_in_capacity_wait_predicate() {
    let s = BoundedScheduler::new(config(1, 2, 2, 2)).unwrap();
    let p = s.try_reserve(2).unwrap();
    assert_eq!(s.try_reserve(1).unwrap_err(), CapacityFailure::InputBytesExceeded);
    let waiting = s.clone();
    let (tx, rx) = mpsc::channel();
    let waiter = std::thread::spawn(move || tx.send(waiting.wait_for_capacity(1, None)).unwrap());
    let until = Instant::now() + Duration::from_secs(1);
    while s.snapshot().waiters == 0 && Instant::now() < until {
        std::thread::yield_now();
    }
    assert_eq!(s.snapshot().waiters, 1);
    assert!(rx.try_recv().is_err());
    drop(p);
    assert!(rx.recv_timeout(Duration::from_secs(1)).unwrap());
    waiter.join().unwrap();
    assert_eq!(s.snapshot().waiters, 0);
}

#[test]
fn test_impossible_input_bytes_waits_return_without_registering_waiters() {
    let scheduler = BoundedScheduler::new(config(1, 1, 1, 2)).unwrap();
    let waiting = scheduler.clone();
    let (tx, rx) = mpsc::channel();
    let waiter = std::thread::spawn(move || tx.send(waiting.wait_for_capacity(3, None)).unwrap());
    let result = rx.recv_timeout(Duration::from_millis(100));
    let waiters = scheduler.snapshot().waiters;

    let counter = Arc::new(Counter(AtomicUsize::new(0)));
    let waker = Waker::from(counter);
    let registration = scheduler.register_waiter_if_full(3, &waker);
    let waiters_after_registration = scheduler.snapshot().waiters;
    assert!(scheduler.wait_for_capacity(2, None));
    scheduler.close_admission();
    waiter.join().unwrap();
    assert_eq!(registration.unwrap_err(), CapacityFailure::InputBytesExceeded);
    assert_eq!(waiters, 0);
    assert_eq!(waiters_after_registration, 0);
    assert!(matches!(result, Ok(false)));
}

#[cfg(panic = "unwind")]
fn assert_timeout_callback_panic_releases_job(scheduler: &BoundedScheduler) {
    assert_eq!(
        (
            scheduler.snapshot().active,
            scheduler.snapshot().queued,
            scheduler.snapshot().input_bytes,
        ),
        (1, 0, 2)
    );
}

#[cfg(panic = "unwind")]
#[test]
fn test_try_next_timeout_callback_panic_removes_only_failed_job_and_releases_capacity() {
    support::bounded_test_process::run(
        "test_try_next_timeout_callback_panic_removes_only_failed_job_and_releases_capacity",
        assert_try_next_timeout_callback_panic_removes_only_failed_job_and_releases_capacity,
    );
}

#[cfg(panic = "unwind")]
fn assert_try_next_timeout_callback_panic_removes_only_failed_job_and_releases_capacity() {
    let scheduler = BoundedScheduler::new(config(1, 1, 1, 8)).unwrap();
    let clock = ManualClock::new();
    let expired = scheduler.try_reserve_until(3, Some(clock.context(10))).unwrap();
    let later = scheduler.try_reserve(2).unwrap();
    let ran = Arc::new(AtomicUsize::new(0));
    let failed_ran = Arc::new(AtomicUsize::new(0));
    let failed_job_ran = Arc::clone(&failed_ran);
    let later_ran = Arc::clone(&ran);
    scheduler
        .enqueue(
            ScheduledJob {
                run: Box::new(move |_| {
                    failed_job_ran.fetch_add(1, Ordering::SeqCst);
                }),
                stop: Arc::new(PanickingStop),
            },
            expired,
        )
        .unwrap();
    scheduler
        .enqueue(
            job(move |_| {
                later_ran.fetch_add(1, Ordering::SeqCst);
            }),
            later,
        )
        .unwrap();
    clock.advance_to(10);

    let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| scheduler.try_next()));
    assert_eq!(*panic.unwrap_err().downcast::<&str>().unwrap(), "stop callback panic");
    assert_eq!(failed_ran.load(Ordering::SeqCst), 0);
    assert_eq!(ran.load(Ordering::SeqCst), 0);
    assert_timeout_callback_panic_releases_job(&scheduler);

    let (job, permit) = scheduler.try_next().unwrap();
    (job.run)(permit);
    assert_eq!(ran.load(Ordering::SeqCst), 1);
    assert_eq!(
        (
            scheduler.snapshot().active,
            scheduler.snapshot().queued,
            scheduler.snapshot().input_bytes,
        ),
        (0, 0, 0)
    );
    scheduler.close_admission();
    assert!(scheduler.wait_next().is_none());
}

#[cfg(panic = "unwind")]
#[test]
fn test_wait_next_timeout_callback_panic_preserves_panic_and_scheduler_progress() {
    support::bounded_test_process::run(
        "test_wait_next_timeout_callback_panic_preserves_panic_and_scheduler_progress",
        assert_wait_next_timeout_callback_panic_preserves_panic_and_scheduler_progress,
    );
}

#[cfg(panic = "unwind")]
fn assert_wait_next_timeout_callback_panic_preserves_panic_and_scheduler_progress() {
    let scheduler = BoundedScheduler::new(config(1, 1, 1, 8)).unwrap();
    let clock = ManualClock::new();
    let expired = scheduler.try_reserve_until(3, Some(clock.context(10))).unwrap();
    let later = scheduler.try_reserve(2).unwrap();
    let ran = Arc::new(AtomicUsize::new(0));
    let failed_ran = Arc::new(AtomicUsize::new(0));
    let failed_job_ran = Arc::clone(&failed_ran);
    let later_ran = Arc::clone(&ran);
    scheduler
        .enqueue(
            ScheduledJob {
                run: Box::new(move |_| {
                    failed_job_ran.fetch_add(1, Ordering::SeqCst);
                }),
                stop: Arc::new(PanickingStop),
            },
            expired,
        )
        .unwrap();
    scheduler
        .enqueue(
            job(move |_| {
                later_ran.fetch_add(1, Ordering::SeqCst);
            }),
            later,
        )
        .unwrap();
    clock.advance_to(10);

    let worker = scheduler.clone();
    let thread = std::thread::spawn(move || worker.wait_next());
    assert_eq!(
        *thread.join().unwrap_err().downcast::<&str>().unwrap(),
        "stop callback panic"
    );
    assert_eq!(failed_ran.load(Ordering::SeqCst), 0);
    assert_eq!(ran.load(Ordering::SeqCst), 0);
    assert_timeout_callback_panic_releases_job(&scheduler);

    let (job, permit) = scheduler.wait_next().unwrap();
    (job.run)(permit);
    assert_eq!(ran.load(Ordering::SeqCst), 1);
    assert_eq!(
        (
            scheduler.snapshot().active,
            scheduler.snapshot().queued,
            scheduler.snapshot().input_bytes,
        ),
        (0, 0, 0)
    );
    scheduler.close_admission();
    assert!(scheduler.wait_next().is_none());
}

#[test]
fn test_bounded_test_process_kills_and_reaps_hanging_child() {
    if std::env::var_os("QUBIT_COMMAND_BOUNDED_TEST_CHILD").is_some() {
        if std::env::var_os("QUBIT_COMMAND_BOUNDED_TEST_HANG").is_some() {
            std::fs::write(
                std::env::var_os("QUBIT_COMMAND_BOUNDED_TEST_READY_MARKER").unwrap(),
                b"ready",
            )
            .unwrap();
            loop {
                std::thread::park();
            }
        }
        return;
    }
    support::bounded_test_process::assert_hanging_child_is_reaped(
        "test_bounded_test_process_kills_and_reaps_hanging_child",
    );
}

#[test]
fn test_bounded_test_process_rejects_missing_completion_evidence() {
    support::bounded_test_process::assert_missing_completion_evidence(
        "test_bounded_test_process_selector_that_does_not_exist",
    );
}

#[test]
fn test_bounded_test_process_does_not_accept_successful_exit_as_hang() {
    support::bounded_test_process::assert_successful_exit_is_not_hanging_termination();
}
#[test]
fn test_waiter_registration_cancel_and_release_are_race_safe() {
    let s = BoundedScheduler::new(config(1, 0, 2, 8)).unwrap();
    let p = s.try_reserve(0).unwrap();
    let counter = Arc::new(Counter(AtomicUsize::new(0)));
    let w = Waker::from(counter.clone());
    let id = s.register_waiter_if_full(0, &w).unwrap().unwrap();
    drop(p);
    assert_eq!(counter.0.load(Ordering::SeqCst), 1);
    s.cancel_waiter(id);
    assert_eq!(s.snapshot().waiters, 0);
    assert!(s.register_waiter_if_full(0, &w).unwrap().is_none());
}
#[test]
fn test_foreign_permit_with_colliding_token_is_rejected_and_returned() {
    let a = BoundedScheduler::new(config(1, 1, 1, 9)).unwrap();
    let b = BoundedScheduler::new(config(1, 1, 1, 9)).unwrap();
    let own_active = a.try_reserve(1).unwrap();
    let own_queued = a.try_reserve(2).unwrap();
    let origin_active = b.try_reserve(3).unwrap();
    let foreign = b.try_reserve(4).unwrap();
    let failure = a.enqueue(job(drop), foreign).unwrap_err();
    assert_eq!(failure.reason, CapacityFailure::ForeignReservation);
    let a_before = a.snapshot();
    let b_before = b.snapshot();
    assert_eq!((a_before.active, a_before.queued, a_before.input_bytes), (1, 1, 3));
    assert_eq!((b_before.active, b_before.queued, b_before.input_bytes), (1, 1, 7));
    drop(failure);
    let a_after = a.snapshot();
    let b_after = b.snapshot();
    assert_eq!((a_after.active, a_after.queued, a_after.input_bytes), (1, 1, 3));
    assert_eq!((b_after.active, b_after.queued, b_after.input_bytes), (1, 0, 3));
    drop(own_queued);
    drop(own_active);
    drop(origin_active);
}
#[test]
fn test_multi_job_queue_promotes_only_after_active_release() {
    let s = BoundedScheduler::new(config(1, 2, 1, 8)).unwrap();
    let first = s.try_reserve(0).unwrap();
    let second = s.try_reserve(0).unwrap();
    let third = s.try_reserve(0).unwrap();
    let (tx, rx) = mpsc::channel();
    s.enqueue(job(move |_| tx.send(1).unwrap()), first).unwrap();
    let (tx, rx2) = mpsc::channel();
    s.enqueue(job(move |_| tx.send(2).unwrap()), second).unwrap();
    s.enqueue(job(|_| {}), third).unwrap();
    let (run, p) = s.wait_next().unwrap();
    (run.run)(p);
    assert_eq!(rx.recv().unwrap(), 1);
    assert_eq!(s.snapshot().active, 1);
    let (run, p) = s.wait_next().unwrap();
    (run.run)(p);
    assert_eq!(rx2.recv().unwrap(), 2);
    assert_eq!(s.snapshot().queued, 0);
}
#[test]
fn test_queued_reservation_dispatches_before_later_submission_after_release() {
    let s = BoundedScheduler::new(config(1, 2, 1, 8)).unwrap();
    let a = s.try_reserve(0).unwrap();
    let b = s.try_reserve(0).unwrap();
    let (tx, rx) = mpsc::channel();
    let tx_a = tx.clone();
    s.enqueue(job(move |_| tx_a.send('A').unwrap()), a).unwrap();
    let tx_b = tx.clone();
    s.enqueue(job(move |_| tx_b.send('B').unwrap()), b).unwrap();

    let (run_a, permit_a) = s.wait_next().unwrap();
    (run_a.run)(permit_a);
    let c = s.try_reserve(0).unwrap();
    s.enqueue(job(move |_| tx.send('C').unwrap()), c).unwrap();
    assert_eq!((s.snapshot().active, s.snapshot().queued), (1, 1));

    let (run_b, permit_b) = s.wait_next().unwrap();
    (run_b.run)(permit_b);
    let (run_c, permit_c) = s.wait_next().unwrap();
    (run_c.run)(permit_c);
    assert_eq!(rx.try_iter().collect::<Vec<_>>(), vec!['A', 'B', 'C']);
}
#[test]
fn test_enqueue_wakes_blocked_worker_and_close_drains() {
    let s = BoundedScheduler::new(config(1, 1, 1, 8)).unwrap();
    let worker = s.clone();
    let (tx, rx) = mpsc::channel();
    let thread = std::thread::spawn(move || {
        tx.send(worker.wait_next().is_some()).unwrap();
        tx.send(worker.wait_next().is_none()).unwrap();
    });
    std::thread::sleep(Duration::from_millis(10));
    s.enqueue(job(|_| {}), s.try_reserve(0).unwrap()).unwrap();
    assert!(rx.recv_timeout(Duration::from_secs(1)).unwrap());
    s.close_admission();
    assert!(rx.recv_timeout(Duration::from_secs(1)).unwrap());
    thread.join().unwrap();
}
#[test]
fn test_manual_clock_deadline_rejects_and_expired_accepted_job_dispatches_completion() {
    let s = BoundedScheduler::new(config(1, 1, 1, 8)).unwrap();
    let clock = ManualClock::new();
    let expired_context = clock.context(0);
    let scheduler_port: &dyn Scheduler = &s;
    assert_eq!(
        scheduler_port.try_reserve_until(0, Some(expired_context)).unwrap_err(),
        CapacityFailure::DeadlineExpired
    );
    let active = s.try_reserve(0).unwrap();
    let deadline_context = clock.context(10);
    let p = scheduler_port.try_reserve_until(0, Some(deadline_context)).unwrap();
    let ran = Arc::new(AtomicUsize::new(0));
    let count = ran.clone();
    let stops = Arc::new(std::sync::Mutex::new(Vec::new()));
    let run_stops = stops.clone();
    let stop_port = Arc::new(RecordingStop(stops.clone()));
    s.enqueue(
        ScheduledJob {
            run: Box::new(move |_| {
                assert!(run_stops.lock().unwrap().contains(&StopReason::Timeout));
                count.fetch_add(1, Ordering::SeqCst);
            }),
            stop: stop_port,
        },
        p,
    )
    .unwrap();
    drop(active);
    clock.advance_to(10);
    let (expired_job, permit) = s.try_next().unwrap();
    (expired_job.run)(permit);
    assert_eq!(stops.lock().unwrap().as_slice(), &[StopReason::Timeout]);
    assert_eq!(ran.load(Ordering::SeqCst), 1);
    assert_eq!((s.snapshot().active, s.snapshot().queued), (0, 0));
}

#[test]
fn test_enqueue_rejects_reservation_that_expires_after_acceptance_and_returns_ownership() {
    let scheduler = BoundedScheduler::new(config(1, 1, 1, 8)).unwrap();
    let clock = ManualClock::new();
    let permit = scheduler
        .try_reserve_until(3, Some(clock.context(10)))
        .expect("reservation should be accepted before its deadline");
    assert_eq!(
        (
            scheduler.snapshot().active,
            scheduler.snapshot().queued,
            scheduler.snapshot().input_bytes,
        ),
        (1, 0, 3)
    );

    clock.advance_to(10);
    let ran = Arc::new(AtomicUsize::new(0));
    let callback_ran = Arc::clone(&ran);
    let stop_reasons = Arc::new(std::sync::Mutex::new(Vec::new()));
    let failure = scheduler
        .enqueue(
            ScheduledJob {
                run: Box::new(move |_| {
                    callback_ran.fetch_add(1, Ordering::SeqCst);
                }),
                stop: Arc::new(RecordingStop(Arc::clone(&stop_reasons))),
            },
            permit,
        )
        .expect_err("expired accepted work must not enter the worker queue");

    assert_eq!(failure.reason, CapacityFailure::DeadlineExpired);
    assert!(stop_reasons.lock().unwrap().is_empty());
    assert_eq!(ran.load(Ordering::SeqCst), 0);
    assert_eq!(
        (
            scheduler.snapshot().active,
            scheduler.snapshot().queued,
            scheduler.snapshot().input_bytes,
        ),
        (1, 0, 3),
        "rejection must return a still-live permit to the caller"
    );

    drop(failure);
    assert_eq!(
        (
            scheduler.snapshot().active,
            scheduler.snapshot().queued,
            scheduler.snapshot().input_bytes,
        ),
        (0, 0, 0),
        "dropping the returned job and permit releases all reserved capacity"
    );
}

#[test]
fn test_capacity_wait_rechecks_inherited_manual_clock_domain() {
    let s = BoundedScheduler::new(config(1, 0, 1, 8)).unwrap();
    let active = s.try_reserve(0).unwrap();
    let clock = ManualClock::new();
    let context = clock.context(10);
    let waiting = s.clone();
    let (tx, rx) = mpsc::channel();
    let thread = std::thread::spawn(move || {
        tx.send(waiting.wait_for_capacity(0, Some(context))).unwrap();
    });
    let until = Instant::now() + Duration::from_secs(1);
    while s.snapshot().waiters == 0 && Instant::now() < until {
        std::thread::yield_now();
    }
    assert_eq!(s.snapshot().waiters, 1);
    clock.advance_to(10);
    assert!(!rx.recv_timeout(Duration::from_secs(1)).unwrap());
    assert_eq!(s.snapshot().waiters, 0);
    drop(active);
    thread.join().unwrap();
}

#[test]
fn test_wait_next_requests_timeout_then_dispatches_completion_when_slot_opens() {
    let s = BoundedScheduler::new(config(1, 1, 1, 8)).unwrap();
    let active = s.try_reserve(0).unwrap();
    let clock = ManualClock::new();
    let scheduler_port: &dyn Scheduler = &s;
    let p = scheduler_port.try_reserve_until(0, Some(clock.context(10))).unwrap();
    let (stop_tx, stop_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();
    s.enqueue(
        ScheduledJob {
            run: Box::new(move |_| done_tx.send("terminal completion").unwrap()),
            stop: Arc::new(ChannelStop(stop_tx)),
        },
        p,
    )
    .unwrap();
    let worker = s.clone();
    let thread = std::thread::spawn(move || {
        let (job, permit) = worker.wait_next().unwrap();
        (job.run)(permit);
    });

    clock.advance_to(10);
    assert_eq!(
        stop_rx.recv_timeout(Duration::from_secs(1)).unwrap(),
        StopReason::Timeout
    );
    assert!(done_rx.try_recv().is_err());
    drop(active);
    assert_eq!(
        done_rx.recv_timeout(Duration::from_secs(1)).unwrap(),
        "terminal completion"
    );
    thread.join().unwrap();
}

#[test]
fn test_concurrent_workers_wait_for_timeout_stop_callback_to_return() {
    support::bounded_test_process::run(
        "test_concurrent_workers_wait_for_timeout_stop_callback_to_return",
        || assert_fifo_cleanup_succeeded(run_fifo_workers(false, false)),
    );
}

#[test]
fn test_fifo_cleanup_reaps_workers_after_early_failure() {
    support::bounded_test_process::run("test_fifo_cleanup_reaps_workers_after_early_failure", || {
        let report = run_fifo_workers(true, false);
        assert_eq!(
            report.first_failure.as_deref(),
            Some("controlled early assertion failure")
        );
        assert!(report.workers_exited, "both workers should be reaped");
        assert!(report.scheduler_closed, "scheduler admission should be closed");
        assert_eq!(report.dispatched, Some(vec!['B', 'C']));
    });
}

#[test]
fn test_fifo_supervisor_preserves_first_failure_during_cleanup_timeout() {
    support::bounded_test_process::run_with_timeout(
        "test_fifo_supervisor_preserves_first_failure_during_cleanup_timeout",
        Duration::from_millis(200),
        "controlled early assertion failure",
        || {
            let report = run_fifo_workers(true, true);
            assert_eq!(
                report.first_failure.as_deref(),
                Some("controlled early assertion failure")
            );
        },
    );
}

struct FifoCleanupReport {
    first_failure: Option<String>,
    dispatched: Option<Vec<char>>,
    workers_exited: bool,
    scheduler_closed: bool,
}

struct FifoCleanupGuard {
    scheduler: BoundedScheduler,
    gate: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
}

impl FifoCleanupGuard {
    fn cleanup(&self) {
        let (released, changed) = &*self.gate;
        *released.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = true;
        changed.notify_all();
        self.scheduler.close_admission();
    }
}

impl Drop for FifoCleanupGuard {
    fn drop(&mut self) {
        self.cleanup();
    }
}

fn run_fifo_workers(inject_early_failure: bool, stall_cleanup: bool) -> FifoCleanupReport {
    let s = BoundedScheduler::new(config(2, 3, 2, 8)).unwrap();
    let active_a = s.try_reserve(0).unwrap();
    let active_b = s.try_reserve(0).unwrap();
    let clock = ManualClock::new();
    let scheduler_port: &dyn Scheduler = &s;
    let expired = scheduler_port.try_reserve_until(0, Some(clock.context(10))).unwrap();
    let later = s.try_reserve(0).unwrap();
    let last = s.try_reserve(0).unwrap();
    let gate = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    let (stop_tx, stop_rx) = mpsc::channel();
    let (run_tx, run_rx) = mpsc::channel();
    let stop_gate = gate.clone();
    s.enqueue(
        ScheduledJob {
            run: Box::new(|_| {}),
            stop: Arc::new(GatedStop {
                requested: stop_tx,
                gate: stop_gate,
            }),
        },
        expired,
    )
    .unwrap();
    let run_b = run_tx.clone();
    s.enqueue(job(move |_| run_b.send('B').unwrap()), later).unwrap();
    s.enqueue(job(move |_| run_tx.send('C').unwrap()), last).unwrap();

    let guard = FifoCleanupGuard {
        scheduler: s.clone(),
        gate: Arc::clone(&gate),
    };
    let (started_tx, started_rx) = mpsc::channel();
    let worker = |scheduler: BoundedScheduler, started: mpsc::Sender<()>| {
        std::thread::spawn(move || {
            started.send(()).unwrap();
            while let Some((job, permit)) = scheduler.wait_next() {
                (job.run)(permit);
            }
        })
    };
    let first = worker(s.clone(), started_tx.clone());
    clock.advance_to(10);
    drop(active_a);
    drop(active_b);
    let second = worker(s.clone(), started_tx);

    let first_started = started_rx.recv_timeout(Duration::from_secs(1));
    let second_started = started_rx.recv_timeout(Duration::from_secs(1));
    let callback_entry = stop_rx.recv_timeout(Duration::from_secs(1));
    let no_early_dispatch = run_rx.recv_timeout(Duration::from_millis(30));

    let mut first_failure = if first_started.is_err() {
        Some("first worker did not report startup".to_owned())
    } else if second_started.is_err() {
        Some("second worker did not report startup".to_owned())
    } else if callback_entry != Ok(StopReason::Timeout) {
        Some(format!("timeout callback entry observation failed: {callback_entry:?}"))
    } else if !matches!(no_early_dispatch, Err(mpsc::RecvTimeoutError::Timeout)) {
        Some(format!(
            "worker dispatched before callback returned: {no_early_dispatch:?}"
        ))
    } else {
        None
    };
    if inject_early_failure && first_failure.is_none() {
        first_failure = Some("controlled early assertion failure".to_owned());
    }

    let diagnostic_recorded = first_failure.is_some();
    if let Some(diagnostic) = &first_failure {
        support::bounded_test_process::record_diagnostic(diagnostic);
    }

    if stall_cleanup {
        support::bounded_test_process::write_ready_evidence();
        let fallback_gate = Arc::clone(&gate);
        let fallback_scheduler = s.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(800));
            let (released, changed) = &*fallback_gate;
            *released.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = true;
            changed.notify_all();
            fallback_scheduler.close_admission();
        });
        let first_join = first.join();
        let second_join = second.join();
        return FifoCleanupReport {
            first_failure,
            dispatched: None,
            workers_exited: first_join.is_ok() && second_join.is_ok(),
            scheduler_closed: matches!(s.try_reserve(0), Err(CapacityFailure::Closed)),
        };
    }

    guard.cleanup();
    let first_dispatch = run_rx.recv_timeout(Duration::from_secs(1));
    let second_dispatch = run_rx.recv_timeout(Duration::from_secs(1));
    let dispatched = if let (Ok(first), Ok(second)) = (first_dispatch, second_dispatch) {
        let mut dispatched = vec![first, second];
        dispatched.sort_unstable();
        Some(dispatched)
    } else {
        if first_failure.is_none() {
            first_failure = Some(format!(
                "workers did not dispatch both queued jobs after cleanup: {first_dispatch:?}, {second_dispatch:?}"
            ));
        }
        None
    };

    let first_join = first.join();
    let second_join = second.join();
    let workers_exited = first_join.is_ok() && second_join.is_ok();
    if !workers_exited && first_failure.is_none() {
        first_failure = Some("a worker panicked before it could be reaped".to_owned());
    }
    let scheduler_closed = matches!(s.try_reserve(0), Err(CapacityFailure::Closed));
    if !scheduler_closed && first_failure.is_none() {
        first_failure = Some("scheduler admission remained open after cleanup".to_owned());
    }

    if !diagnostic_recorded && let Some(diagnostic) = &first_failure {
        support::bounded_test_process::record_diagnostic(diagnostic);
    }

    FifoCleanupReport {
        first_failure,
        dispatched,
        workers_exited,
        scheduler_closed,
    }
}

fn assert_fifo_cleanup_succeeded(report: FifoCleanupReport) {
    assert_eq!(report.first_failure, None, "FIFO worker observation failed");
    assert_eq!(report.dispatched, Some(vec!['B', 'C']));
    assert!(report.workers_exited, "both workers should be reaped");
    assert!(report.scheduler_closed, "scheduler admission should be closed");
}
#[test]
fn test_close_after_reserve_returns_job_and_permit() {
    let s = BoundedScheduler::new(config(1, 1, 1, 9)).unwrap();
    let p = s.try_reserve(3).unwrap();
    s.close_admission();
    let f = s.enqueue(job(drop), p).unwrap_err();
    assert_eq!(f.reason, CapacityFailure::Closed);
    assert_eq!(s.snapshot().input_bytes, 3);
    drop(f);
    assert_eq!(s.snapshot().input_bytes, 0);
    assert_eq!(s.try_reserve(0).unwrap_err(), CapacityFailure::Closed);
}

#[test]
fn test_close_drains_already_accepted_active_and_queued_jobs() {
    let s = BoundedScheduler::new(config(1, 1, 1, 8)).unwrap();
    let a = s.try_reserve(0).unwrap();
    let b = s.try_reserve(0).unwrap();
    let (tx, rx) = mpsc::channel();
    let tx_a = tx.clone();
    s.enqueue(job(move |_| tx_a.send('A').unwrap()), a).unwrap();
    s.enqueue(job(move |_| tx.send('B').unwrap()), b).unwrap();
    s.close_admission();

    let (job_a, permit_a) = s.wait_next().unwrap();
    (job_a.run)(permit_a);
    let (job_b, permit_b) = s.wait_next().unwrap();
    (job_b.run)(permit_b);
    assert_eq!(rx.try_iter().collect::<Vec<_>>(), vec!['A', 'B']);
    assert!(s.wait_next().is_none());
}

#[test]
fn test_blocking_waiters_share_the_configured_waiter_limit() {
    let scheduler = BoundedScheduler::new(config(1, 0, 1, 8)).unwrap();
    let permit = scheduler.try_reserve(0).unwrap();
    let waiting = scheduler.clone();
    let (tx, rx) = mpsc::channel();
    let thread = std::thread::spawn(move || {
        tx.send(waiting.wait_for_capacity(0, None)).unwrap();
    });
    let until = Instant::now() + Duration::from_secs(1);
    while scheduler.snapshot().waiters == 0 && Instant::now() < until {
        std::thread::yield_now();
    }
    assert_eq!(scheduler.snapshot().waiters, 1);
    let expired_clock = ManualClock::new();
    let expired_context = expired_clock.context(0);
    assert!(!scheduler.wait_for_capacity(0, Some(expired_context)));
    drop(permit);
    assert!(rx.recv_timeout(Duration::from_secs(1)).unwrap());
    thread.join().unwrap();
    assert_eq!(scheduler.snapshot().waiters, 0);
}
