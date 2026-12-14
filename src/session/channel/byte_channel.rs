// =============================================================================
//    Copyright (c) 2025 - 2026 Haixing Hu.
//
//    SPDX-License-Identifier: Apache-2.0
//
//    Licensed under the Apache License, Version 2.0.
// =============================================================================
use std::collections::VecDeque;
use std::io;
use std::sync::Condvar;
use std::sync::Mutex;
use std::task::Waker;

use super::channel_state::ChannelState;
use super::output_budget::OutputBudget;
use super::output_budget::account;
use crate::session::contracts::SessionStreamPolicy;

/// Maximum number of bytes buffered by one managed stream.
pub(crate) const CHANNEL_CAPACITY: usize = 64 * 1024;
/// Maximum number of bytes accepted or returned by one channel operation.
pub(crate) const MAX_BLOCK: usize = 16 * 1024;

/// Bounded byte queue shared by one producer and one consumer.
pub(crate) struct ByteChannel {
    /// Queue state and lifecycle flags protected from concurrent access.
    state: Mutex<ChannelState>,
    /// Wakes blocking readers and writers after queue state changes.
    changed: Condvar,
    /// Test-only signal that a writer reached the capacity wait.
    #[cfg(test)]
    wait_entered: (Mutex<usize>, Condvar),
    /// Test-only signal that a blocking reader entered the empty-queue wait.
    #[cfg(test)]
    reader_wait_entered: (Mutex<usize>, Condvar),
}

impl ByteChannel {
    /// Creates an empty channel with bounded backpressure.
    pub(crate) fn new() -> Self {
        Self::with_policy(SessionStreamPolicy::Backpressure, None)
    }

    /// Creates an empty channel using the selected output policy.
    ///
    /// # Parameters
    ///
    /// * `policy` - Behavior when the bounded output queue fills.
    /// * `budget` - Optional aggregate limit shared by related output streams.
    pub(crate) fn with_policy(policy: SessionStreamPolicy, budget: Option<std::sync::Arc<OutputBudget>>) -> Self {
        Self {
            state: Mutex::new(ChannelState {
                bytes: VecDeque::new(),
                writer_closed: false,
                stop_writes: false,
                reader_gone: false,
                incomplete: false,
                broken_pipe: false,
                read_waker: None,
                write_waker: None,
                policy,
                budget,
            }),
            changed: Condvar::new(),
            #[cfg(test)]
            wait_entered: (Mutex::new(0), Condvar::new()),
            #[cfg(test)]
            reader_wait_entered: (Mutex::new(0), Condvar::new()),
        }
    }

    /// Signals test observers that a blocking writer reached its wait.
    #[cfg(test)]
    fn note_wait(&self) {
        let (lock, condition) = &self.wait_entered;
        *lock.lock().unwrap_or_else(|e| e.into_inner()) += 1;
        condition.notify_all();
    }

    /// Waits until a writer reports reaching the capacity wait.
    #[cfg(test)]
    pub(crate) fn wait_until_blocked(&self) {
        let (lock, condition) = &self.wait_entered;
        let mut count = lock.lock().unwrap_or_else(|e| e.into_inner());
        while *count == 0 {
            count = condition.wait(count).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Waits up to the supplied duration for a blocking writer to reach
    /// capacity.
    ///
    /// # Parameters
    /// * `timeout` - Maximum time to wait for the test observer signal.
    #[cfg(test)]
    fn wait_until_blocked_for(&self, timeout: std::time::Duration) -> bool {
        let (lock, condition) = &self.wait_entered;
        let count = lock.lock().unwrap_or_else(|e| e.into_inner());
        let (_guard, result) = condition
            .wait_timeout_while(count, timeout, |count| *count == 0)
            .unwrap_or_else(|e| e.into_inner());
        !result.timed_out()
    }

    /// Signals test observers that a blocking reader reached its wait.
    #[cfg(test)]
    fn note_reader_wait(&self) {
        let (lock, condition) = &self.reader_wait_entered;
        *lock.lock().unwrap_or_else(|e| e.into_inner()) += 1;
        condition.notify_all();
    }

    /// Waits until a blocking reader reports reaching the empty-queue wait.
    #[cfg(test)]
    fn wait_until_reader_blocked(&self) {
        let (lock, condition) = &self.reader_wait_entered;
        let mut count = lock.lock().unwrap_or_else(|e| e.into_inner());
        while *count == 0 {
            count = condition.wait(count).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Waits up to the supplied duration for a blocking reader to reach the
    /// empty-queue wait.
    #[cfg(test)]
    pub(crate) fn wait_until_reader_blocked_for(&self, timeout: std::time::Duration) -> bool {
        let (lock, condition) = &self.reader_wait_entered;
        let count = lock.lock().unwrap_or_else(|e| e.into_inner());
        let (_guard, result) = condition
            .wait_timeout_while(count, timeout, |count| *count == 0)
            .unwrap_or_else(|e| e.into_inner());
        !result.timed_out()
    }

    /// Writes a bounded chunk without blocking the async executor.
    ///
    /// # Parameters
    ///
    /// * `cx` - Task context used to register when capacity is unavailable.
    /// * `input` - Bytes offered to the channel, limited to `MAX_BLOCK`.
    pub(crate) fn poll_write(
        &self,
        cx: &mut std::task::Context<'_>,
        input: &[u8],
    ) -> std::task::Poll<io::Result<usize>> {
        use std::task::Poll;
        if input.is_empty() {
            return Poll::Ready(Ok(0));
        }
        if input.len() > MAX_BLOCK {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "stream block exceeds 16 KiB",
            )));
        }
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if s.reader_gone {
            s.broken_pipe = true;
            s.incomplete = true;
            if let Some(budget) = s.budget.clone() {
                let mut b = budget.state.lock().unwrap_or_else(|e| e.into_inner());
                account(&mut b, budget.limit(), input.len());
            }
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "stream reader was dropped",
            )));
        }
        if s.stop_writes {
            s.incomplete = true;
            if let Some(budget) = s.budget.clone() {
                let mut b = budget.state.lock().unwrap_or_else(|e| e.into_inner());
                account(&mut b, budget.limit(), input.len());
            }
            return Poll::Ready(Ok(input.len()));
        }
        if s.writer_closed {
            return Poll::Ready(Err(io::Error::new(io::ErrorKind::BrokenPipe, "stream is closed")));
        }
        if s.policy == SessionStreamPolicy::Discard {
            let n = input.len().min(CHANNEL_CAPACITY - s.bytes.len());
            s.bytes.extend(&input[..n]);
            if let Some(budget) = s.budget.clone() {
                let mut b = budget.state.lock().unwrap_or_else(|e| e.into_inner());
                account(&mut b, budget.limit(), input.len());
            }
            if n < input.len() {
                s.incomplete = true;
            }
            let waker = s.read_waker.take();
            self.changed.notify_all();
            drop(s);
            wake(waker);
            return Poll::Ready(Ok(input.len()));
        }
        if let Some(budget) = s.budget.clone() {
            let mut b = budget.state.lock().unwrap_or_else(|e| e.into_inner());
            if b.exceeded {
                account(&mut b, budget.limit(), input.len());
                s.incomplete = true;
                return Poll::Ready(Ok(input.len()));
            }
            let remaining = budget.limit().saturating_sub(b.observed).min(usize::MAX as u64) as usize;
            let available = CHANNEL_CAPACITY - s.bytes.len();
            if available == 0 && remaining > 0 {
                register(&mut s.write_waker, cx.waker());
                return Poll::Pending;
            }
            if remaining == 0 {
                account(&mut b, budget.limit(), input.len());
                s.incomplete = true;
                return Poll::Ready(Ok(input.len()));
            }
            let n = input.len().min(remaining).min(available);
            s.bytes.extend(&input[..n]);
            account(&mut b, budget.limit(), n);
            let waker = s.read_waker.take();
            self.changed.notify_all();
            drop(b);
            drop(s);
            wake(waker);
            return Poll::Ready(Ok(n));
        }
        let available = CHANNEL_CAPACITY - s.bytes.len();
        if available == 0 {
            register(&mut s.write_waker, cx.waker());
            // Recheck after registration while holding the same lock as
            // consumers.
            if s.bytes.len() == CHANNEL_CAPACITY && !s.reader_gone && !s.writer_closed {
                return Poll::Pending;
            }
        }
        let n = input.len().min(available.max(1));
        s.bytes.extend(&input[..n]);
        let waker = s.read_waker.take();
        self.changed.notify_all();
        drop(s);
        wake(waker);
        Poll::Ready(Ok(n))
    }

    /// Reads currently available bytes without blocking the async executor.
    ///
    /// # Parameters
    ///
    /// * `cx` - Task context used to register when no bytes are available.
    /// * `output` - Buffer receiving the next available bytes.
    pub(crate) fn poll_read(
        &self,
        cx: &mut std::task::Context<'_>,
        output: &mut [u8],
    ) -> std::task::Poll<io::Result<usize>> {
        use std::task::Poll;
        if output.is_empty() {
            return Poll::Ready(Ok(0));
        }
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !s.bytes.is_empty() {
            let n = output.len().min(MAX_BLOCK).min(s.bytes.len());
            for slot in &mut output[..n] {
                *slot = s.bytes.pop_front().expect("length checked");
            }
            let waker = s.write_waker.take();
            self.changed.notify_all();
            drop(s);
            wake(waker);
            return Poll::Ready(Ok(n));
        }
        if s.writer_closed {
            return Poll::Ready(Ok(0));
        }
        register(&mut s.read_waker, cx.waker());
        if s.bytes.is_empty() && !s.writer_closed {
            Poll::Pending
        } else {
            Poll::Ready(Ok(0))
        }
    }

    /// Marks the producer closed and wakes a waiting consumer.
    pub(crate) fn close_writer(&self) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.writer_closed = true;
        let waker = s.read_waker.take();
        self.changed.notify_all();
        drop(s);
        wake(waker);
    }

    /// Marks the consumer gone, discards queued data, and wakes producers.
    pub(crate) fn drop_reader(&self) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.reader_gone = true;
        s.incomplete = !s.bytes.is_empty();
        s.bytes.clear();
        let waker = s.write_waker.take();
        self.changed.notify_all();
        drop(s);
        wake(waker);
    }

    /// Stops future output while retaining bytes already queued.
    pub(crate) fn stop_output(&self) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.stop_writes = true;
        s.writer_closed = true;
        s.incomplete = true;
        let writer_waker = s.write_waker.take();
        let reader_waker = s.read_waker.take();
        self.changed.notify_all();
        drop(s);
        wake(writer_waker);
        wake(reader_waker);
    }

    /// Reports whether bytes were discarded before delivery.
    pub(crate) fn incomplete(&self) -> bool {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).incomplete
    }
    /// Reports whether the producer observed a dropped consumer.
    pub(crate) fn broken_pipe(&self) -> bool {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).broken_pipe
    }

    /// Records a child-side broken-pipe observation.
    pub(crate) fn record_broken_pipe(&self) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).broken_pipe = true;
    }

    /// Blocks until bytes arrive or the channel closes, then reads a chunk.
    ///
    /// # Parameters
    ///
    /// * `out` - Buffer receiving the next available bytes.
    pub(crate) fn blocking_read(&self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while s.bytes.is_empty() && !s.writer_closed && !s.reader_gone {
            #[cfg(test)]
            self.note_reader_wait();
            s = self.changed.wait(s).unwrap_or_else(|e| e.into_inner());
        }
        if s.reader_gone {
            return Ok(0);
        }
        let n = out.len().min(MAX_BLOCK).min(s.bytes.len());
        for slot in &mut out[..n] {
            *slot = s.bytes.pop_front().expect("length checked");
        }
        let waker = s.write_waker.take();
        self.changed.notify_all();
        drop(s);
        wake(waker);
        Ok(n)
    }

    /// Writes all bytes, waiting for bounded queue capacity as needed.
    ///
    /// # Parameters
    ///
    /// * `bytes` - Process output to publish to the session consumer.
    pub(crate) fn blocking_write(&self, bytes: &[u8]) -> io::Result<()> {
        let mut total_offset = 0;
        for chunk in bytes.chunks(MAX_BLOCK) {
            let mut offset = 0;
            while offset < chunk.len() {
                let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if s.stop_writes {
                    s.incomplete = true;
                    if let Some(budget) = s.budget.clone() {
                        let mut b = budget.state.lock().unwrap_or_else(|e| e.into_inner());
                        account(&mut b, budget.limit(), bytes.len() - total_offset);
                    }
                    return Ok(());
                }
                if s.reader_gone {
                    s.incomplete = true;
                    if let Some(budget) = s.budget.clone() {
                        let mut b = budget.state.lock().unwrap_or_else(|e| e.into_inner());
                        account(&mut b, budget.limit(), bytes.len() - total_offset);
                    }
                    return Ok(());
                }
                if s.policy == SessionStreamPolicy::Discard {
                    let remaining = chunk.len() - offset;
                    let n = (CHANNEL_CAPACITY - s.bytes.len()).min(remaining);
                    s.bytes.extend(&chunk[offset..offset + n]);
                    if let Some(budget) = s.budget.clone() {
                        let mut b = budget.state.lock().unwrap_or_else(|e| e.into_inner());
                        account(&mut b, budget.limit(), remaining);
                    }
                    offset += remaining;
                    total_offset += remaining;
                    if n < remaining {
                        s.incomplete = true;
                    }
                    let waker = s.read_waker.take();
                    self.changed.notify_all();
                    drop(s);
                    wake(waker);
                    continue;
                }
                if let Some(budget) = s.budget.clone() {
                    let mut b = budget.state.lock().unwrap_or_else(|e| e.into_inner());
                    if b.exceeded {
                        account(&mut b, budget.limit(), bytes.len() - total_offset);
                        s.incomplete = true;
                        return Ok(());
                    }
                    let remaining = budget.limit().saturating_sub(b.observed).min(usize::MAX as u64) as usize;
                    let offered = chunk.len() - offset;
                    let available = CHANNEL_CAPACITY - s.bytes.len();
                    if available == 0 && remaining > 0 {
                        drop(b);
                        #[cfg(test)]
                        self.note_wait();
                        s = self.changed.wait(s).unwrap_or_else(|e| e.into_inner());
                        continue;
                    }
                    if remaining == 0 {
                        account(&mut b, budget.limit(), bytes.len() - total_offset);
                        s.incomplete = true;
                        return Ok(());
                    }
                    let n = available.min(offered).min(remaining);
                    s.bytes.extend(&chunk[offset..offset + n]);
                    offset += n;
                    total_offset += n;
                    account(&mut b, budget.limit(), n);
                    let waker = s.read_waker.take();
                    self.changed.notify_all();
                    drop(b);
                    drop(s);
                    wake(waker);
                    continue;
                }
                while s.bytes.len() == CHANNEL_CAPACITY && !s.reader_gone && !s.stop_writes {
                    #[cfg(test)]
                    self.note_wait();
                    s = self.changed.wait(s).unwrap_or_else(|e| e.into_inner());
                }
                if s.stop_writes {
                    s.incomplete = true;
                    return Ok(());
                }
                if s.reader_gone {
                    s.incomplete = true;
                    return Ok(());
                }
                let n = (CHANNEL_CAPACITY - s.bytes.len()).min(chunk.len() - offset);
                s.bytes.extend(&chunk[offset..offset + n]);
                offset += n;
                total_offset += n;
                let waker = s.read_waker.take();
                self.changed.notify_all();
                drop(s);
                wake(waker);
            }
        }
        Ok(())
    }
}

/// Replaces a registered task waker when it points to another task.
///
/// # Parameters
///
/// * `slot` - Waker slot protected by the channel state lock.
/// * `w` - Task waker to register.
fn register(slot: &mut Option<Waker>, w: &Waker) {
    if slot.as_ref().is_none_or(|old| !old.will_wake(w)) {
        *slot = Some(w.clone());
    }
}
/// Wakes a task after releasing the channel state lock.
///
/// # Parameters
///
/// * `w` - Optional task waker removed from a channel state slot.
fn wake(w: Option<Waker>) {
    if let Some(w) = w {
        crate::internal::wake_waker(w);
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::sync::Arc;

    use qubit_atomic::atomic::primitive::AtomicUsize;
    use qubit_io::AsyncInput;

    use super::ByteChannel;
    use super::CHANNEL_CAPACITY;
    use super::MAX_BLOCK;
    use crate::session::channel::OutputBudget;
    use crate::session::channel::SessionChannels;
    use crate::session::contracts::SessionBridge;
    use crate::session::contracts::SessionStreamPolicy;
    struct CountWake(AtomicUsize);
    impl std::task::Wake for CountWake {
        fn wake(self: Arc<Self>) {
            self.0.seq_cst().fetch_add(1);
        }
        fn wake_by_ref(self: &Arc<Self>) {
            self.0.seq_cst().fetch_add(1);
        }
    }

    struct PanicWake;
    impl std::task::Wake for PanicWake {
        fn wake(self: Arc<Self>) {
            panic!("controlled session waker panic");
        }
        fn wake_by_ref(self: &Arc<Self>) {
            panic!("controlled session waker panic");
        }
    }

    #[test]
    fn test_channel_notifications_isolate_panicking_wakers() {
        let panic_waker = std::task::Waker::from(Arc::new(PanicWake));
        let mut panic_context = std::task::Context::from_waker(&panic_waker);

        let read_channel = ByteChannel::new();
        assert!(matches!(
            read_channel.poll_read(&mut panic_context, &mut [0; 1]),
            std::task::Poll::Pending
        ));
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| read_channel.close_writer())).is_ok());
        assert!(matches!(
            read_channel.poll_read(&mut panic_context, &mut [0; 1]),
            std::task::Poll::Ready(Ok(0))
        ));

        let write_channel = ByteChannel::new();
        let block = vec![0x7a; MAX_BLOCK];
        for _ in 0..CHANNEL_CAPACITY / MAX_BLOCK {
            assert!(matches!(
                write_channel.poll_write(&mut std::task::Context::from_waker(std::task::Waker::noop()), &block),
                std::task::Poll::Ready(Ok(MAX_BLOCK))
            ));
        }
        assert!(matches!(
            write_channel.poll_write(&mut panic_context, b"blocked"),
            std::task::Poll::Pending
        ));
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| write_channel.drop_reader())).is_ok());

        let bridge_channels = super::super::SessionChannels::new();
        let bridge = Arc::clone(&bridge_channels.bridge);
        let reader_wakes = Arc::new(CountWake(AtomicUsize::new(0)));
        let reader_waker = std::task::Waker::from(reader_wakes.clone());
        let mut reader_context = std::task::Context::from_waker(&reader_waker);
        assert!(matches!(
            bridge.output.poll_read(&mut reader_context, &mut [0; 1]),
            std::task::Poll::Pending
        ));
        assert!(matches!(
            bridge.error.poll_read(&mut reader_context, &mut [0; 1]),
            std::task::Poll::Pending
        ));
        let mut stdout_context = std::task::Context::from_waker(&panic_waker);
        for _ in 0..CHANNEL_CAPACITY / MAX_BLOCK {
            assert!(matches!(
                bridge.output.poll_write(&mut stdout_context, &block),
                std::task::Poll::Ready(Ok(MAX_BLOCK))
            ));
        }
        assert!(matches!(
            bridge.output.poll_write(&mut stdout_context, b"blocked"),
            std::task::Poll::Pending
        ));
        assert!(matches!(
            bridge.input.poll_read(&mut stdout_context, &mut [0; 1]),
            std::task::Poll::Pending
        ));
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| bridge.request_output_stop())).is_ok());
        assert!(bridge.output.incomplete());
        assert!(bridge.error.incomplete());
        assert_eq!(reader_wakes.0.load_seq_cst(), 2);
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| bridge.close_stdin())).is_ok());
        assert!(matches!(
            bridge.input.poll_read(&mut stdout_context, &mut [0; 1]),
            std::task::Poll::Ready(Ok(0))
        ));

        let reader_channel = Arc::new(ByteChannel::new());
        assert!(matches!(
            reader_channel.poll_read(&mut panic_context, &mut [0; 1]),
            std::task::Poll::Pending
        ));
        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                drop(super::super::ChannelWriter(reader_channel))
            }))
            .is_ok()
        );

        let writer_channel = Arc::new(ByteChannel::new());
        for _ in 0..CHANNEL_CAPACITY / MAX_BLOCK {
            assert!(matches!(
                writer_channel.poll_write(&mut std::task::Context::from_waker(std::task::Waker::noop()), &block),
                std::task::Poll::Ready(Ok(MAX_BLOCK))
            ));
        }
        assert!(matches!(
            writer_channel.poll_write(&mut panic_context, b"blocked"),
            std::task::Poll::Pending
        ));
        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                drop(super::super::ChannelReader(writer_channel))
            }))
            .is_ok()
        );
    }
    #[test]
    fn test_capacity_blocking_and_writer_wake() {
        let c = ByteChannel::new();
        let counter = Arc::new(CountWake(AtomicUsize::new(0)));
        let waker = std::task::Waker::from(counter.clone());
        let mut context = std::task::Context::from_waker(&waker);
        let block = vec![9; MAX_BLOCK];
        for _ in 0..CHANNEL_CAPACITY / MAX_BLOCK {
            assert!(matches!(
                c.poll_write(&mut context, &block),
                std::task::Poll::Ready(Ok(MAX_BLOCK))
            ));
        }
        assert!(matches!(c.poll_write(&mut context, &block), std::task::Poll::Pending));
        let mut out = [0; MAX_BLOCK];
        assert!(matches!(
            c.poll_read(&mut context, &mut out),
            std::task::Poll::Ready(Ok(MAX_BLOCK))
        ));
        assert!(counter.0.load_seq_cst() > 0);
        assert!(matches!(
            c.poll_write(&mut context, &block),
            std::task::Poll::Ready(Ok(MAX_BLOCK))
        ));
    }

    #[test]
    fn test_block_limit_eof_drain_and_zero_length() {
        let c = ByteChannel::new();
        let counter = Arc::new(CountWake(AtomicUsize::new(0)));
        let waker = std::task::Waker::from(counter.clone());
        let mut context = std::task::Context::from_waker(&waker);
        assert!(
            matches!(c.poll_write(&mut context, &vec![0; MAX_BLOCK + 1]), std::task::Poll::Ready(Err(ref e)) if e.kind() == io::ErrorKind::InvalidInput)
        );
        assert!(matches!(
            c.poll_read(&mut context, &mut []),
            std::task::Poll::Ready(Ok(0))
        ));
        assert!(matches!(
            c.poll_read(&mut context, &mut [0; 1]),
            std::task::Poll::Pending
        ));
        assert!(matches!(
            c.poll_write(&mut context, b"abc"),
            std::task::Poll::Ready(Ok(3))
        ));
        c.close_writer();
        let mut out = [0; 8];
        assert!(matches!(
            c.poll_read(&mut context, &mut out),
            std::task::Poll::Ready(Ok(3))
        ));
        assert_eq!(&out[..3], b"abc");
        assert!(matches!(
            c.poll_read(&mut context, &mut out),
            std::task::Poll::Ready(Ok(0))
        ));
    }

    #[test]
    fn test_oversized_poll_write_preserves_buffer_and_channel_state() {
        let channel = ByteChannel::new();
        let counter = Arc::new(CountWake(AtomicUsize::new(0)));
        let waker = std::task::Waker::from(counter);
        let mut context = std::task::Context::from_waker(&waker);

        assert!(matches!(
            channel.poll_write(&mut context, b"queued"),
            std::task::Poll::Ready(Ok(6))
        ));
        let oversized = vec![b'x'; MAX_BLOCK + 1];
        assert!(matches!(
            channel.poll_write(&mut context, &oversized),
            std::task::Poll::Ready(Err(ref error)) if error.kind() == io::ErrorKind::InvalidInput
        ));
        assert!(!channel.incomplete());
        assert!(!channel.broken_pipe());

        assert!(matches!(
            channel.poll_write(&mut context, b"tail"),
            std::task::Poll::Ready(Ok(4))
        ));
        channel.close_writer();
        let mut output = [0; 16];
        assert!(matches!(
            channel.poll_read(&mut context, &mut output),
            std::task::Poll::Ready(Ok(10))
        ));
        assert_eq!(&output[..10], b"queuedtail");
        assert!(matches!(
            channel.poll_read(&mut context, &mut output),
            std::task::Poll::Ready(Ok(0))
        ));
    }

    #[test]
    fn test_closed_writer_rejects_writes_and_reader_observes_eof() {
        let channel = ByteChannel::new();
        let counter = Arc::new(CountWake(AtomicUsize::new(0)));
        let waker = std::task::Waker::from(counter);
        let mut context = std::task::Context::from_waker(&waker);

        channel.close_writer();
        assert!(matches!(
            channel.poll_write(&mut context, b"late"),
            std::task::Poll::Ready(Err(ref error)) if error.kind() == io::ErrorKind::BrokenPipe
        ));
        assert!(!channel.broken_pipe());
        assert!(matches!(
            channel.poll_read(&mut context, &mut [0; 4]),
            std::task::Poll::Ready(Ok(0))
        ));
        assert_eq!(channel.blocking_read(&mut []).unwrap(), 0);
        assert_eq!(channel.blocking_read(&mut [0; 1]).unwrap(), 0);
    }

    #[test]
    fn test_discard_policy_accepts_full_write_and_tracks_truncated_buffer() {
        let channel = ByteChannel::with_policy(SessionStreamPolicy::Discard, None);
        let counter = Arc::new(CountWake(AtomicUsize::new(0)));
        let waker = std::task::Waker::from(counter);
        let mut context = std::task::Context::from_waker(&waker);
        let input = vec![0x5a; CHANNEL_CAPACITY + 31];

        let mut written = 0;
        for chunk in input.chunks(MAX_BLOCK) {
            assert!(matches!(
                channel.poll_write(&mut context, chunk),
                std::task::Poll::Ready(Ok(n)) if n == chunk.len()
            ));
            written += chunk.len();
        }
        assert_eq!(written, input.len());
        assert!(channel.incomplete());
        let mut output = vec![0; CHANNEL_CAPACITY + MAX_BLOCK];
        let mut total = 0;
        while total < CHANNEL_CAPACITY {
            match channel.poll_read(&mut context, &mut output[total..]) {
                std::task::Poll::Ready(Ok(n)) => total += n,
                other => panic!("buffered discard-policy output should be readable: {other:?}"),
            }
        }
        assert_eq!(total, CHANNEL_CAPACITY);
        assert!(output[..total].iter().all(|byte| *byte == 0x5a));
    }

    #[test]
    fn test_zero_budget_discards_bytes_but_counts_observed_output() {
        let budget = Arc::new(OutputBudget::new(0));
        let channel = ByteChannel::with_policy(SessionStreamPolicy::TerminateAfterBytes(0), Some(budget.clone()));
        let counter = Arc::new(CountWake(AtomicUsize::new(0)));
        let waker = std::task::Waker::from(counter);
        let mut context = std::task::Context::from_waker(&waker);

        assert!(matches!(
            channel.poll_write(&mut context, b"over limit"),
            std::task::Poll::Ready(Ok(10))
        ));
        assert!(budget.exceeded());
        assert_eq!(budget.observed(), 10);
        assert!(channel.incomplete());
        let mut output = [0; 16];
        assert!(matches!(
            channel.poll_read(&mut context, &mut output),
            std::task::Poll::Pending
        ));
    }

    #[test]
    fn test_dropping_reader_marks_loss_and_broken_pipe() {
        let c = ByteChannel::new();
        let counter = Arc::new(CountWake(AtomicUsize::new(0)));
        let waker = std::task::Waker::from(counter.clone());
        let mut context = std::task::Context::from_waker(&waker);
        assert!(matches!(
            c.poll_write(&mut context, b"lost bytes"),
            std::task::Poll::Ready(Ok(10))
        ));
        c.drop_reader();
        assert!(c.incomplete());
        assert!(
            matches!(c.poll_write(&mut context, b"next"), std::task::Poll::Ready(Err(ref e)) if e.kind() == io::ErrorKind::BrokenPipe)
        );
        assert!(c.broken_pipe());
    }

    #[test]
    fn test_empty_reader_drop_marks_loss_only_when_output_is_attempted() {
        let channel = ByteChannel::new();
        channel.drop_reader();

        assert!(!channel.incomplete());
        assert!(!channel.broken_pipe());

        let waker = std::task::Waker::noop();
        let mut context = std::task::Context::from_waker(waker);
        assert!(matches!(
            channel.poll_write(&mut context, b"unpublished"),
            std::task::Poll::Ready(Err(ref error)) if error.kind() == io::ErrorKind::BrokenPipe
        ));

        assert!(channel.incomplete());
        assert!(channel.broken_pipe());
        assert_eq!(channel.blocking_read(&mut [0; 16]).unwrap(), 0);
    }

    #[test]
    fn test_pending_reader_is_woken_and_streams_are_independent() {
        let stdout = Arc::new(ByteChannel::new());
        let stderr = Arc::new(ByteChannel::new());
        let counter = Arc::new(CountWake(AtomicUsize::new(0)));
        let waker = std::task::Waker::from(counter.clone());
        let mut context = std::task::Context::from_waker(&waker);
        assert!(matches!(
            stdout.poll_read(&mut context, &mut [0; 2]),
            std::task::Poll::Pending
        ));
        assert!(matches!(
            stderr.poll_write(&mut context, b"err"),
            std::task::Poll::Ready(Ok(3))
        ));
        assert_eq!(counter.0.load_seq_cst(), 0);
        assert!(matches!(
            stdout.poll_write(&mut context, b"ok"),
            std::task::Poll::Ready(Ok(2))
        ));
        assert_eq!(counter.0.load_seq_cst(), 1);
    }

    #[test]
    fn test_pending_read_and_write_replace_obsolete_wakers() {
        let channel = ByteChannel::new();
        let first = Arc::new(CountWake(AtomicUsize::new(0)));
        let second = Arc::new(CountWake(AtomicUsize::new(0)));
        let first_waker = std::task::Waker::from(first.clone());
        let second_waker = std::task::Waker::from(second.clone());
        let mut first_context = std::task::Context::from_waker(&first_waker);
        let mut second_context = std::task::Context::from_waker(&second_waker);
        let mut output = [0; 1];

        assert!(matches!(
            channel.poll_read(&mut first_context, &mut output),
            std::task::Poll::Pending
        ));
        assert!(matches!(
            channel.poll_read(&mut second_context, &mut output),
            std::task::Poll::Pending
        ));
        assert!(matches!(
            channel.poll_write(&mut first_context, b"r"),
            std::task::Poll::Ready(Ok(1))
        ));
        assert_eq!(first.0.load_seq_cst(), 0);
        assert_eq!(second.0.load_seq_cst(), 1);

        let channel = ByteChannel::new();
        let block = vec![4; MAX_BLOCK];
        for _ in 0..CHANNEL_CAPACITY / MAX_BLOCK {
            assert!(matches!(
                channel.poll_write(&mut first_context, &block),
                std::task::Poll::Ready(Ok(MAX_BLOCK))
            ));
        }
        assert!(matches!(
            channel.poll_write(&mut first_context, b"blocked"),
            std::task::Poll::Pending
        ));
        assert!(matches!(
            channel.poll_write(&mut second_context, b"blocked"),
            std::task::Poll::Pending
        ));
        assert!(matches!(
            channel.poll_read(&mut first_context, &mut output),
            std::task::Poll::Ready(Ok(1))
        ));
        assert_eq!(first.0.load_seq_cst(), 0);
        assert_eq!(second.0.load_seq_cst(), 2);
    }

    #[test]
    fn test_repolling_with_same_waker_keeps_one_registered_waker() {
        let channel = ByteChannel::new();
        let counter = Arc::new(CountWake(AtomicUsize::new(0)));
        let waker = std::task::Waker::from(counter.clone());
        waker.wake_by_ref();
        assert_eq!(counter.0.load_seq_cst(), 1);
        counter.0.store_seq_cst(0);
        let mut context = std::task::Context::from_waker(&waker);
        let mut output = [0; 1];

        assert!(matches!(
            channel.poll_read(&mut context, &mut output),
            std::task::Poll::Pending
        ));
        assert!(matches!(
            channel.poll_read(&mut context, &mut output),
            std::task::Poll::Pending
        ));

        assert!(matches!(
            channel.poll_write(&mut context, b"x"),
            std::task::Poll::Ready(Ok(1))
        ));

        assert_eq!(counter.0.load_seq_cst(), 1);
        assert!(matches!(
            channel.poll_read(&mut context, &mut output),
            std::task::Poll::Ready(Ok(1))
        ));
        assert_eq!(&output, b"x");
    }

    #[test]
    fn test_channel_operations_recover_state_after_poisoning() {
        let channel = ByteChannel::new();
        let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut state = channel.state.lock().unwrap();
            state.bytes.push_back(b'q');
            panic!("simulate a producer panic while holding channel state");
        }));
        assert!(poisoned.is_err());

        assert!(!channel.incomplete());
        assert!(!channel.broken_pipe());
        let counter = Arc::new(CountWake(AtomicUsize::new(0)));
        let waker = std::task::Waker::from(counter);
        let mut context = std::task::Context::from_waker(&waker);
        let mut output = [0; 2];
        assert!(matches!(
            channel.poll_read(&mut context, &mut output),
            std::task::Poll::Ready(Ok(1))
        ));
        assert_eq!(output[0], b'q');
        assert!(matches!(
            channel.poll_write(&mut context, b"x"),
            std::task::Poll::Ready(Ok(1))
        ));
        assert_eq!(channel.blocking_read(&mut output).unwrap(), 1);
        channel.close_writer();
        assert_eq!(channel.blocking_read(&mut output).unwrap(), 0);
        assert!(matches!(
            channel.poll_read(&mut context, &mut output),
            std::task::Poll::Ready(Ok(0))
        ));

        channel.stop_output();
        channel.blocking_write(b"after stop").unwrap();
        assert!(channel.incomplete());
        channel.drop_reader();
        assert_eq!(channel.blocking_read(&mut output).unwrap(), 0);
        assert!(matches!(
            channel.poll_write(&mut context, b"after drop"),
            std::task::Poll::Ready(Err(ref error)) if error.kind() == io::ErrorKind::BrokenPipe
        ));
        assert!(channel.broken_pipe());
    }

    fn poison_budget(budget: &Arc<OutputBudget>) {
        let budget = Arc::clone(budget);
        let panic = std::thread::spawn(move || {
            let mut state = budget.state.lock().unwrap();
            state.observed = 2;
            panic!("simulate a producer panic while updating aggregate output budget");
        })
        .join();
        assert!(panic.is_err());
    }

    #[test]
    fn test_poll_and_blocking_writes_recover_poisoned_output_budget() {
        let budget = Arc::new(OutputBudget::new(10));
        poison_budget(&budget);
        let channel = ByteChannel::with_policy(SessionStreamPolicy::TerminateAfterBytes(10), Some(budget.clone()));
        let waker = std::task::Waker::noop();
        let mut context = std::task::Context::from_waker(waker);
        assert!(matches!(
            channel.poll_write(&mut context, b"abc"),
            std::task::Poll::Ready(Ok(3))
        ));
        assert_eq!(budget.observed(), 5);

        let budget = Arc::new(OutputBudget::new(10));
        poison_budget(&budget);
        let channel = ByteChannel::with_policy(SessionStreamPolicy::Backpressure, Some(budget.clone()));
        channel.blocking_write(b"abc").unwrap();
        assert_eq!(budget.observed(), 5);

        let budget = Arc::new(OutputBudget::new(10));
        poison_budget(&budget);
        let channel = ByteChannel::with_policy(SessionStreamPolicy::Backpressure, Some(budget.clone()));
        channel.stop_output();
        channel.blocking_write(b"abc").unwrap();
        assert_eq!(budget.observed(), 5);

        let budget = Arc::new(OutputBudget::new(10));
        poison_budget(&budget);
        let channel = ByteChannel::with_policy(SessionStreamPolicy::Backpressure, Some(budget.clone()));
        channel.drop_reader();
        channel.blocking_write(b"abc").unwrap();
        assert_eq!(budget.observed(), 5);

        let budget = Arc::new(OutputBudget::new(10));
        poison_budget(&budget);
        let channel = ByteChannel::with_policy(SessionStreamPolicy::Backpressure, Some(budget.clone()));
        channel.stop_output();
        assert!(matches!(
            channel.poll_write(&mut context, b"abc"),
            std::task::Poll::Ready(Ok(3))
        ));
        assert_eq!(budget.observed(), 5);

        let budget = Arc::new(OutputBudget::new(10));
        poison_budget(&budget);
        let channel = ByteChannel::with_policy(SessionStreamPolicy::Backpressure, Some(budget.clone()));
        channel.drop_reader();
        assert!(matches!(
            channel.poll_write(&mut context, b"abc"),
            std::task::Poll::Ready(Err(ref error)) if error.kind() == io::ErrorKind::BrokenPipe
        ));
        assert_eq!(budget.observed(), 5);

        let budget = Arc::new(OutputBudget::new(10));
        poison_budget(&budget);
        let channel = ByteChannel::with_policy(SessionStreamPolicy::Discard, Some(budget.clone()));
        assert!(matches!(
            channel.poll_write(&mut context, b"abc"),
            std::task::Poll::Ready(Ok(3))
        ));
        assert_eq!(budget.observed(), 5);

        let budget = Arc::new(OutputBudget::new(10));
        poison_budget(&budget);
        let channel = ByteChannel::with_policy(SessionStreamPolicy::Discard, Some(budget.clone()));
        channel.blocking_write(b"abc").unwrap();
        assert_eq!(budget.observed(), 5);
    }

    #[test]
    fn test_wait_observers_recover_poisoned_test_counters() {
        let channel = ByteChannel::new();
        let poisoned_writer_counter = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _counter = channel.wait_entered.0.lock().unwrap();
            panic!("simulate a test observer panic while holding the writer counter");
        }));
        assert!(poisoned_writer_counter.is_err());
        channel.note_wait();
        channel.wait_until_blocked();

        let poisoned_reader_counter = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _counter = channel.reader_wait_entered.0.lock().unwrap();
            panic!("simulate a test observer panic while holding the reader counter");
        }));
        assert!(poisoned_reader_counter.is_err());
        channel.note_reader_wait();
        channel.wait_until_reader_blocked();
    }

    #[test]
    fn test_blocking_waits_recover_state_poisoning_on_wakeup() {
        let channel = Arc::new(ByteChannel::new());
        let reader_channel = Arc::clone(&channel);
        let reader = std::thread::spawn(move || reader_channel.blocking_read(&mut [0; 1]).unwrap());
        channel.wait_until_reader_blocked();
        let poison_channel = Arc::clone(&channel);
        std::thread::spawn(move || {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mut state = poison_channel.state.lock().unwrap();
                state.writer_closed = true;
                panic!("simulate a producer panic while a reader waits");
            }));
        })
        .join()
        .unwrap();
        channel.changed.notify_all();
        assert_eq!(reader.join().unwrap(), 0);

        let budget = Arc::new(OutputBudget::new((CHANNEL_CAPACITY * 2) as u64));
        let channel = Arc::new(ByteChannel::with_policy(
            SessionStreamPolicy::Backpressure,
            Some(budget.clone()),
        ));
        channel.blocking_write(&vec![b'x'; CHANNEL_CAPACITY]).unwrap();
        let writer_channel = Arc::clone(&channel);
        let writer = std::thread::spawn(move || writer_channel.blocking_write(b"tail"));
        assert!(channel.wait_until_blocked_for(std::time::Duration::from_secs(2)));
        let poison_channel = Arc::clone(&channel);
        std::thread::spawn(move || {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mut state = poison_channel.state.lock().unwrap();
                state.stop_writes = true;
                panic!("simulate a producer panic while a writer waits");
            }));
        })
        .join()
        .unwrap();
        channel.changed.notify_all();
        writer.join().unwrap().unwrap();
        assert!(channel.incomplete());
        assert_eq!(budget.observed(), (CHANNEL_CAPACITY + 4) as u64);
    }

    #[test]
    fn test_blocking_write_after_reader_drop_reports_incomplete_output() {
        let channel = ByteChannel::new();
        channel.blocking_write(b"queued output").unwrap();
        channel.drop_reader();

        assert_eq!(channel.blocking_read(&mut [0; 8]).unwrap(), 0);
        let counter = Arc::new(CountWake(AtomicUsize::new(0)));
        let waker = std::task::Waker::from(counter);
        let mut context = std::task::Context::from_waker(&waker);
        assert!(matches!(
            channel.poll_write(&mut context, b"poll after drop"),
            std::task::Poll::Ready(Err(ref error)) if error.kind() == io::ErrorKind::BrokenPipe
        ));
        channel.blocking_write(b"output after reader drop").unwrap();
        assert!(channel.incomplete());
        assert!(channel.broken_pipe());
    }

    #[test]
    fn test_blocking_worker_and_async_endpoint_share_ordered_bytes() {
        let c = Arc::new(ByteChannel::new());
        let producer = c.clone();
        let thread = std::thread::spawn(move || producer.blocking_write(b"one-two-three").unwrap());
        let counter = Arc::new(CountWake(AtomicUsize::new(0)));
        let waker = std::task::Waker::from(counter.clone());
        let mut context = std::task::Context::from_waker(&waker);
        let mut received = Vec::new();
        while received.len() < 13 {
            let mut chunk = [0; 3];
            if let std::task::Poll::Ready(Ok(n)) = c.poll_read(&mut context, &mut chunk) {
                received.extend_from_slice(&chunk[..n]);
            } else {
                std::thread::yield_now();
            }
        }
        thread.join().unwrap();
        assert_eq!(received, b"one-two-three");
    }

    #[test]
    fn test_discard_policy_keeps_draining_and_marks_stream_incomplete() {
        let c = Arc::new(ByteChannel::with_policy(SessionStreamPolicy::Discard, None));
        let payload = vec![3; CHANNEL_CAPACITY + MAX_BLOCK];
        let producer = c.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || done_tx.send(producer.blocking_write(&payload)).unwrap());
        done_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("discard must not block")
            .unwrap();
        thread.join().unwrap();
        assert!(c.incomplete());
        let mut buffer = vec![0; CHANNEL_CAPACITY];
        let mut total = 0;
        while total < buffer.len() {
            let n = c.blocking_read(&mut buffer[total..]).unwrap();
            assert_ne!(n, 0);
            total += n;
        }
        assert!(buffer.iter().all(|byte| *byte == 3));
        c.blocking_write(b"continued").unwrap();
        let mut tail = [0; 9];
        assert_eq!(c.blocking_read(&mut tail).unwrap(), 9);
        assert_eq!(&tail, b"continued");
    }

    #[test]
    fn test_aggregate_budget_is_shared_sticky_and_drains_after_limit() {
        let mut channels = SessionChannels::with_policy(SessionStreamPolicy::TerminateAfterBytes(5));
        channels.bridge.write_stdout(b"abc").unwrap();
        channels.bridge.write_stderr(b"def").unwrap();
        assert_eq!(channels.bridge.output_budget_limit(), Some(5));
        assert_eq!(channels.bridge.output_bytes_observed(), 6);
        assert!(channels.bridge.output_budget_exceeded());
        assert!(!channels.bridge.stdout_incomplete());
        assert!(channels.bridge.stderr_incomplete());

        let counter = Arc::new(CountWake(AtomicUsize::new(0)));
        let waker = std::task::Waker::from(counter);
        let mut context = std::task::Context::from_waker(&waker);
        let mut stdout = [0; 8];
        let mut stderr = [0; 8];
        assert!(matches!(
            std::pin::Pin::new(&mut channels.stdout).poll_read(&mut context, &mut stdout),
            std::task::Poll::Ready(Ok(3))
        ));
        assert!(matches!(
            std::pin::Pin::new(&mut channels.stderr).poll_read(&mut context, &mut stderr),
            std::task::Poll::Ready(Ok(2))
        ));
        assert_eq!(&stdout[..3], b"abc");
        assert_eq!(&stderr[..2], b"de");
        // Further output is discarded and reported without blocking the pipe
        // drainer.
        channels.bridge.write_stdout(b"later").unwrap();
        assert!(channels.bridge.output_budget_exceeded());
        assert!(channels.bridge.stdout_incomplete());
        assert_eq!(channels.bridge.output_bytes_observed(), 11);
    }

    #[test]
    fn test_full_budgeted_channel_discards_after_threshold_without_blocking() {
        let channels = SessionChannels::with_policy(SessionStreamPolicy::TerminateAfterBytes(CHANNEL_CAPACITY as u64));
        let bridge = channels.bridge.clone();
        bridge.write_stdout(&vec![5; CHANNEL_CAPACITY]).unwrap();
        assert!(!bridge.output_budget_exceeded());
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let writer = bridge.clone();
        let thread = std::thread::spawn(move || {
            let result = writer.write_stdout(b"after-limit");
            done_tx.send(result).unwrap();
        });
        done_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("budgeted writer must drain")
            .unwrap();
        thread.join().unwrap();
        assert!(bridge.stdout_incomplete());
    }

    #[test]
    fn test_same_full_stream_waits_for_capacity_before_limit() {
        let budget = Arc::new(OutputBudget::new(CHANNEL_CAPACITY as u64 + 100));
        let channel = Arc::new(ByteChannel::with_policy(
            SessionStreamPolicy::TerminateAfterBytes(CHANNEL_CAPACITY as u64 + 100),
            Some(budget.clone()),
        ));
        channel.blocking_write(&vec![8; CHANNEL_CAPACITY]).unwrap();
        let writer_channel = channel.clone();
        let writer = std::thread::spawn(move || writer_channel.blocking_write(&[8]).unwrap());
        assert!(channel.wait_until_blocked_for(std::time::Duration::from_secs(2)));
        let mut prefix = vec![0; CHANNEL_CAPACITY];
        let mut read = 0;
        while read < prefix.len() {
            read += channel.blocking_read(&mut prefix[read..]).unwrap();
        }
        assert!(prefix.iter().all(|byte| *byte == 8));
        writer.join().unwrap();
        let mut tail = [0; 1];
        assert_eq!(channel.blocking_read(&mut tail).unwrap(), 1);
        assert_eq!(tail, [8]);
        assert_eq!(budget.observed(), (CHANNEL_CAPACITY + 1) as u64);
        assert!(!budget.exceeded());
        assert!(!channel.incomplete());
    }

    #[test]
    fn test_full_budgeted_channel_stop_wakes_blocked_writer() {
        let limit = CHANNEL_CAPACITY as u64 + 100;
        let budget = Arc::new(OutputBudget::new(limit));
        let channel = Arc::new(ByteChannel::with_policy(
            SessionStreamPolicy::TerminateAfterBytes(limit),
            Some(budget.clone()),
        ));
        channel.blocking_write(&vec![4; CHANNEL_CAPACITY]).unwrap();
        let writer_channel = Arc::clone(&channel);
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let writer = std::thread::spawn(move || {
            done_tx.send(writer_channel.blocking_write(b"tail")).unwrap();
        });
        assert!(channel.wait_until_blocked_for(std::time::Duration::from_secs(2)));

        channel.stop_output();

        done_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap()
            .unwrap();
        writer.join().unwrap();
        assert_eq!(budget.observed(), (CHANNEL_CAPACITY + 4) as u64);
        assert!(!budget.exceeded());
        assert!(channel.incomplete());
    }

    #[test]
    fn test_budgeted_poll_write_waits_for_capacity_and_retries_without_double_counting() {
        let limit = CHANNEL_CAPACITY as u64 + 1;
        let budget = Arc::new(OutputBudget::new(limit));
        let channel = ByteChannel::with_policy(SessionStreamPolicy::TerminateAfterBytes(limit), Some(budget.clone()));
        let waker_counter = Arc::new(CountWake(AtomicUsize::new(0)));
        let waker = std::task::Waker::from(waker_counter.clone());
        let mut context = std::task::Context::from_waker(&waker);
        let block = vec![7; MAX_BLOCK];
        for _ in 0..CHANNEL_CAPACITY / MAX_BLOCK {
            assert!(matches!(
                channel.poll_write(&mut context, &block),
                std::task::Poll::Ready(Ok(MAX_BLOCK))
            ));
        }
        assert_eq!(budget.observed(), CHANNEL_CAPACITY as u64);
        assert!(!budget.exceeded());
        assert!(matches!(
            channel.poll_write(&mut context, b"x"),
            std::task::Poll::Pending
        ));

        let mut output = [0; MAX_BLOCK];
        assert!(matches!(
            channel.poll_read(&mut context, &mut output),
            std::task::Poll::Ready(Ok(MAX_BLOCK))
        ));
        assert_eq!(waker_counter.0.load_seq_cst(), 1);
        assert!(matches!(
            channel.poll_write(&mut context, b"x"),
            std::task::Poll::Ready(Ok(1))
        ));
        assert_eq!(budget.observed(), limit);
        assert!(!budget.exceeded());
    }

    #[test]
    fn test_bridge_reports_stdin_broken_pipe_separately() {
        let channels = SessionChannels::new();
        drop(channels.stdin_reader);
        let counter = Arc::new(CountWake(AtomicUsize::new(0)));
        let waker = std::task::Waker::from(counter);
        let mut context = std::task::Context::from_waker(&waker);
        assert!(
            matches!(channels.stdin.state.poll_write(&mut context, b"x"), std::task::Poll::Ready(Err(ref error)) if error.kind() == io::ErrorKind::BrokenPipe)
        );
        assert!(channels.bridge.stdin_broken_pipe());
    }

    #[test]
    fn test_bridge_records_os_side_stdin_broken_pipe() {
        let channels = SessionChannels::new();
        assert!(!channels.bridge.stdin_broken_pipe());
        channels.bridge.record_stdin_broken_pipe();
        assert!(channels.bridge.stdin_broken_pipe());
    }

    #[test]
    fn test_dropped_output_reader_still_trips_aggregate_budget() {
        let channels = SessionChannels::with_policy(SessionStreamPolicy::TerminateAfterBytes(10));
        let bridge = channels.bridge.clone();
        drop(channels.stdout);
        assert_eq!(bridge.output_bytes_observed(), 0);
        bridge.write_stdout(b"more-than-ten").unwrap();
        assert_eq!(bridge.output_bytes_observed(), 13);
        assert!(bridge.output_budget_exceeded());
        assert!(bridge.stdout_incomplete());
    }

    #[test]
    fn test_output_stop_wakes_writer_and_preserves_buffered_output() {
        use qubit_io::AsyncInput;

        let mut channels = SessionChannels::new();
        let bridge = channels.bridge.clone();
        bridge.write_stdout(&vec![0x2a; CHANNEL_CAPACITY]).unwrap();
        let writer_bridge = bridge.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let writer = std::thread::spawn(move || {
            done_tx.send(writer_bridge.write_stdout(b"blocked write")).unwrap();
        });
        bridge.wait_for_stdout_writer_for_test();

        bridge.request_output_stop();
        done_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("output stop must release a blocked bridge writer")
            .unwrap();
        writer.join().unwrap();
        assert!(bridge.stdout_incomplete());

        bridge.write_stdout(b"discard after stop").unwrap();
        bridge.write_stderr(b"stderr after stop").unwrap();
        assert!(bridge.stderr_incomplete());
        let counter = Arc::new(CountWake(AtomicUsize::new(0)));
        let waker = std::task::Waker::from(counter);
        let mut context = std::task::Context::from_waker(&waker);
        let mut actual = Vec::new();
        let mut chunk = vec![0; MAX_BLOCK];
        while actual.len() < CHANNEL_CAPACITY {
            let n = match std::pin::Pin::new(&mut channels.stdout).poll_read(&mut context, &mut chunk) {
                std::task::Poll::Ready(Ok(n)) => n,
                other => panic!("buffered output should remain readable: {other:?}"),
            };
            assert_ne!(n, 0);
            actual.extend_from_slice(&chunk[..n]);
        }
        assert_eq!(actual, vec![0x2a; CHANNEL_CAPACITY]);
        assert!(matches!(
            std::pin::Pin::new(&mut channels.stdout).poll_read(&mut context, &mut chunk),
            std::task::Poll::Ready(Ok(0))
        ));
        assert!(bridge.stdout_incomplete());
    }

    #[test]
    fn test_reader_poll_and_producer_race_never_loses_wakeup() {
        use std::sync::Barrier;
        for _ in 0..64 {
            let c = Arc::new(ByteChannel::new());
            let barrier = Arc::new(Barrier::new(2));
            let producer_channel = c.clone();
            let producer_barrier = barrier.clone();
            let producer = std::thread::spawn(move || {
                let counter = Arc::new(CountWake(AtomicUsize::new(0)));
                let waker = std::task::Waker::from(counter);
                let mut context = std::task::Context::from_waker(&waker);
                producer_barrier.wait();
                assert!(matches!(
                    producer_channel.poll_write(&mut context, b"r"),
                    std::task::Poll::Ready(Ok(1))
                ));
            });
            let counter = Arc::new(CountWake(AtomicUsize::new(0)));
            let waker = std::task::Waker::from(counter.clone());
            let mut context = std::task::Context::from_waker(&waker);
            let mut output = [0; 1];
            barrier.wait();
            let first = c.poll_read(&mut context, &mut output);
            producer.join().unwrap();
            match first {
                std::task::Poll::Ready(Ok(1)) => assert_eq!(&output, b"r"),
                std::task::Poll::Pending => {
                    assert_eq!(counter.0.load_seq_cst(), 1);
                    assert!(matches!(
                        c.poll_read(&mut context, &mut output),
                        std::task::Poll::Ready(Ok(1))
                    ));
                    assert_eq!(&output, b"r");
                }
                other => panic!("unexpected read result: {other:?}"),
            }
        }
    }

    #[test]
    fn test_empty_write_and_close_wakes_pending_reader() {
        let channel = ByteChannel::new();
        let counter = Arc::new(CountWake(AtomicUsize::new(0)));
        let waker = std::task::Waker::from(counter.clone());
        let mut context = std::task::Context::from_waker(&waker);

        assert!(matches!(
            channel.poll_write(&mut context, &[]),
            std::task::Poll::Ready(Ok(0))
        ));
        assert!(matches!(
            channel.poll_read(&mut context, &mut [0; 1]),
            std::task::Poll::Pending
        ));
        channel.close_writer();

        assert_eq!(counter.0.load_seq_cst(), 1);
        assert!(matches!(
            channel.poll_read(&mut context, &mut [0; 1]),
            std::task::Poll::Ready(Ok(0))
        ));
    }

    #[test]
    fn test_dropping_reader_wakes_pending_async_writer() {
        let channel = ByteChannel::new();
        let counter = Arc::new(CountWake(AtomicUsize::new(0)));
        let waker = std::task::Waker::from(counter.clone());
        let mut context = std::task::Context::from_waker(&waker);
        let block = vec![0x5a; MAX_BLOCK];
        for _ in 0..CHANNEL_CAPACITY / MAX_BLOCK {
            assert!(matches!(
                channel.poll_write(&mut context, &block),
                std::task::Poll::Ready(Ok(MAX_BLOCK))
            ));
        }
        assert!(matches!(
            channel.poll_write(&mut context, b"wait for reader"),
            std::task::Poll::Pending
        ));

        channel.drop_reader();

        assert_eq!(counter.0.load_seq_cst(), 1);
        assert!(matches!(
            channel.poll_write(&mut context, b"reader is gone"),
            std::task::Poll::Ready(Err(ref error)) if error.kind() == io::ErrorKind::BrokenPipe
        ));
        assert!(channel.incomplete());
        assert!(channel.broken_pipe());
    }

    #[test]
    fn test_blocking_writer_resumes_after_capacity_is_read_without_reordering() {
        let channel = Arc::new(ByteChannel::new());
        let bytes = (0..=u8::MAX).cycle().take(CHANNEL_CAPACITY + 37).collect::<Vec<_>>();
        let writer_channel = channel.clone();
        let writer_bytes = bytes.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let writer = std::thread::spawn(move || {
            done_tx.send(writer_channel.blocking_write(&writer_bytes)).unwrap();
        });
        channel.wait_until_blocked();

        let mut actual = Vec::with_capacity(bytes.len());
        let mut chunk = vec![0; MAX_BLOCK];
        let n = channel.blocking_read(&mut chunk).unwrap();
        assert_eq!(n, MAX_BLOCK);
        actual.extend_from_slice(&chunk[..n]);
        done_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("reading capacity should release the blocked writer")
            .unwrap();
        writer.join().unwrap();

        while actual.len() < bytes.len() {
            let n = channel.blocking_read(&mut chunk).unwrap();
            assert_ne!(n, 0, "all accepted bytes should be readable");
            actual.extend_from_slice(&chunk[..n]);
        }
        assert_eq!(actual, bytes);
    }

    #[test]
    fn test_blocking_reader_wakes_for_data_and_writer_close() {
        let channel = Arc::new(ByteChannel::new());
        let reader_channel = channel.clone();
        let reader = std::thread::spawn(move || {
            let mut output = [0; 8];
            let count = reader_channel.blocking_read(&mut output).unwrap();
            (count, output)
        });
        channel.wait_until_reader_blocked();
        channel.blocking_write(b"arrived").unwrap();
        let (count, output) = reader.join().unwrap();
        assert_eq!(&output[..count], b"arrived");

        let closed = Arc::new(ByteChannel::new());
        let reader_channel = closed.clone();
        let reader = std::thread::spawn(move || reader_channel.blocking_read(&mut [0; 8]).unwrap());
        closed.wait_until_reader_blocked();
        closed.close_writer();
        assert_eq!(reader.join().unwrap(), 0);
    }

    #[test]
    fn test_blocking_write_after_output_stop_counts_dropped_budget_bytes() {
        let budget = Arc::new(OutputBudget::new(10));
        let channel = ByteChannel::with_policy(SessionStreamPolicy::Backpressure, Some(budget.clone()));
        channel.stop_output();

        channel.blocking_write(b"five!").unwrap();
        assert_eq!(budget.observed(), 5);
        assert!(!budget.exceeded());
        assert!(channel.incomplete());
        channel.blocking_write(b"sixsix").unwrap();
        assert_eq!(budget.observed(), 11);
        assert!(budget.exceeded());

        let counter = Arc::new(CountWake(AtomicUsize::new(0)));
        let waker = std::task::Waker::from(counter);
        let mut context = std::task::Context::from_waker(&waker);
        let mut output = [0; 1];
        assert!(matches!(
            channel.poll_read(&mut context, &mut output),
            std::task::Poll::Ready(Ok(0))
        ));
    }

    #[test]
    fn test_exact_budget_boundary_retains_bytes_then_discards_later_output() {
        let budget = Arc::new(OutputBudget::new(3));
        let channel = ByteChannel::with_policy(SessionStreamPolicy::TerminateAfterBytes(3), Some(budget.clone()));
        let counter = Arc::new(CountWake(AtomicUsize::new(0)));
        let waker = std::task::Waker::from(counter);
        let mut context = std::task::Context::from_waker(&waker);
        let mut output = [0; 8];

        assert!(matches!(
            channel.poll_write(&mut context, b"abc"),
            std::task::Poll::Ready(Ok(3))
        ));
        assert_eq!(budget.observed(), 3);
        assert!(!budget.exceeded());
        assert!(!channel.incomplete());
        assert!(matches!(
            channel.poll_read(&mut context, &mut output),
            std::task::Poll::Ready(Ok(3))
        ));
        assert_eq!(&output[..3], b"abc");

        assert!(matches!(
            channel.poll_write(&mut context, b"d"),
            std::task::Poll::Ready(Ok(1))
        ));
        assert_eq!(budget.observed(), 4);
        assert!(channel.incomplete());
        assert!(matches!(
            channel.poll_read(&mut context, &mut output),
            std::task::Poll::Pending
        ));
    }

    #[test]
    fn test_blocking_write_after_reader_drop_counts_unpublished_output() {
        let budget = Arc::new(OutputBudget::new(3));
        let channel = ByteChannel::with_policy(SessionStreamPolicy::TerminateAfterBytes(3), Some(budget.clone()));
        channel.drop_reader();

        channel.blocking_write(b"four").unwrap();

        assert_eq!(budget.observed(), 4);
        assert!(budget.exceeded());
        assert!(channel.incomplete());
        assert_eq!(channel.blocking_read(&mut [0; 4]).unwrap(), 0);
    }

    #[test]
    fn test_poll_read_caps_each_result_and_preserves_following_bytes() {
        let channel = ByteChannel::new();
        let bytes = (0..=u8::MAX).cycle().take(MAX_BLOCK + 7).collect::<Vec<_>>();
        channel.blocking_write(&bytes).unwrap();
        let counter = Arc::new(CountWake(AtomicUsize::new(0)));
        let waker = std::task::Waker::from(counter);
        let mut context = std::task::Context::from_waker(&waker);
        let mut output = vec![0; MAX_BLOCK * 2];

        assert!(matches!(
            channel.poll_read(&mut context, &mut output),
            std::task::Poll::Ready(Ok(n)) if n == MAX_BLOCK
        ));
        assert_eq!(&output[..MAX_BLOCK], &bytes[..MAX_BLOCK]);
        assert!(matches!(
            channel.poll_read(&mut context, &mut output),
            std::task::Poll::Ready(Ok(7))
        ));
        assert_eq!(&output[..7], &bytes[MAX_BLOCK..]);
    }

    #[test]
    fn test_stop_output_wakes_pending_reader_and_returns_eof() {
        let channel = ByteChannel::new();
        let counter = Arc::new(CountWake(AtomicUsize::new(0)));
        let waker = std::task::Waker::from(counter.clone());
        let mut context = std::task::Context::from_waker(&waker);
        let mut output = [0; 1];

        assert!(matches!(
            channel.poll_read(&mut context, &mut output),
            std::task::Poll::Pending
        ));
        channel.stop_output();

        assert_eq!(counter.0.load_seq_cst(), 1);
        assert!(matches!(
            channel.poll_read(&mut context, &mut output),
            std::task::Poll::Ready(Ok(0))
        ));
        assert!(channel.incomplete());
    }

    #[test]
    fn test_stop_output_accepts_and_accounts_for_later_poll_writes() {
        let budget = Arc::new(OutputBudget::new(5));
        let channel = ByteChannel::with_policy(SessionStreamPolicy::TerminateAfterBytes(5), Some(budget.clone()));
        let counter = Arc::new(CountWake(AtomicUsize::new(0)));
        let waker = std::task::Waker::from(counter);
        let mut context = std::task::Context::from_waker(&waker);
        let mut output = [0; 8];

        assert!(matches!(
            channel.poll_write(&mut context, b"keep"),
            std::task::Poll::Ready(Ok(4))
        ));
        channel.stop_output();
        assert!(channel.incomplete());
        assert!(matches!(
            channel.poll_write(&mut context, b"discard"),
            std::task::Poll::Ready(Ok(7))
        ));
        assert_eq!(budget.observed(), 11);
        assert!(budget.exceeded());
        assert!(matches!(
            channel.poll_read(&mut context, &mut output),
            std::task::Poll::Ready(Ok(4))
        ));
        assert_eq!(&output[..4], b"keep");
        assert!(matches!(
            channel.poll_read(&mut context, &mut output),
            std::task::Poll::Ready(Ok(0))
        ));
    }

    #[test]
    fn test_stop_output_discards_unbudgeted_later_writes_and_retains_queued_bytes() {
        let channel = ByteChannel::new();
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        let mut output = [0; 8];

        channel.blocking_write(b"keep").unwrap();
        channel.stop_output();

        channel.blocking_write(b"discard").unwrap();
        assert!(matches!(
            channel.poll_write(&mut context, b"also discard"),
            std::task::Poll::Ready(Ok(12))
        ));
        assert!(channel.incomplete());
        assert_eq!(channel.blocking_read(&mut output).unwrap(), 4);
        assert_eq!(&output[..4], b"keep");
        assert_eq!(channel.blocking_read(&mut output).unwrap(), 0);
    }

    #[test]
    fn test_exceeded_budget_counts_all_later_async_output_without_buffering() {
        let budget = Arc::new(OutputBudget::new(2));
        let channel = ByteChannel::with_policy(SessionStreamPolicy::TerminateAfterBytes(2), Some(budget.clone()));
        let counter = Arc::new(CountWake(AtomicUsize::new(0)));
        let waker = std::task::Waker::from(counter);
        let mut context = std::task::Context::from_waker(&waker);
        let mut output = [0; 8];

        assert!(matches!(
            channel.poll_write(&mut context, b"abc"),
            std::task::Poll::Ready(Ok(2))
        ));
        assert!(matches!(
            channel.poll_write(&mut context, b"c"),
            std::task::Poll::Ready(Ok(1))
        ));
        assert!(matches!(
            channel.poll_write(&mut context, b"later"),
            std::task::Poll::Ready(Ok(5))
        ));
        assert_eq!(budget.observed(), 8);
        assert!(channel.incomplete());
        assert!(matches!(
            channel.poll_read(&mut context, &mut output),
            std::task::Poll::Ready(Ok(2))
        ));
        assert_eq!(&output[..2], b"ab");
        assert!(matches!(
            channel.poll_read(&mut context, &mut output),
            std::task::Poll::Pending
        ));
    }

    #[test]
    fn test_broken_pipe_can_be_recorded_without_a_poll_write() {
        let channel = ByteChannel::new();
        assert!(!channel.broken_pipe());

        channel.record_broken_pipe();

        assert!(channel.broken_pipe());
        assert!(!channel.incomplete());
    }

    #[test]
    fn test_stop_output_wakes_registered_reader_and_full_channel_writer() {
        let reader_channel = ByteChannel::new();
        let reader_counter = Arc::new(CountWake(AtomicUsize::new(0)));
        let reader_waker = std::task::Waker::from(reader_counter.clone());
        let mut reader_context = std::task::Context::from_waker(&reader_waker);

        assert!(matches!(
            reader_channel.poll_read(&mut reader_context, &mut [0; 1]),
            std::task::Poll::Pending
        ));
        reader_channel.stop_output();
        assert_eq!(reader_counter.0.load_seq_cst(), 1);
        assert!(matches!(
            reader_channel.poll_read(&mut reader_context, &mut [0; 1]),
            std::task::Poll::Ready(Ok(0))
        ));

        let writer_channel = ByteChannel::new();
        let writer_counter = Arc::new(CountWake(AtomicUsize::new(0)));
        let writer_waker = std::task::Waker::from(writer_counter.clone());
        let mut writer_context = std::task::Context::from_waker(&writer_waker);
        let block = vec![0x7a; MAX_BLOCK];
        for _ in 0..CHANNEL_CAPACITY / MAX_BLOCK {
            assert!(matches!(
                writer_channel.poll_write(&mut writer_context, &block),
                std::task::Poll::Ready(Ok(MAX_BLOCK))
            ));
        }
        assert!(matches!(
            writer_channel.poll_write(&mut writer_context, b"blocked"),
            std::task::Poll::Pending
        ));

        writer_channel.stop_output();

        assert_eq!(writer_counter.0.load_seq_cst(), 1);
        assert!(matches!(
            writer_channel.poll_write(&mut writer_context, b"after stop"),
            std::task::Poll::Ready(Ok(10))
        ));
        let mut output = vec![0; CHANNEL_CAPACITY];
        let mut total = 0;
        while total < CHANNEL_CAPACITY {
            match writer_channel.poll_read(&mut writer_context, &mut output[total..]) {
                std::task::Poll::Ready(Ok(n)) => total += n,
                other => panic!("queued output should remain readable after stop: {other:?}"),
            }
        }
        assert!(output.iter().all(|byte| *byte == 0x7a));
        assert!(matches!(
            writer_channel.poll_read(&mut writer_context, &mut [0; 1]),
            std::task::Poll::Ready(Ok(0))
        ));
    }

    #[test]
    fn test_aggregate_budget_backpressures_then_wakes_and_discards_later_bytes() {
        let first = ByteChannel::new();
        let reader_counter = Arc::new(CountWake(AtomicUsize::new(0)));
        let reader_waker = std::task::Waker::from(reader_counter.clone());
        let mut reader_context = std::task::Context::from_waker(&reader_waker);
        assert!(matches!(
            first.poll_read(&mut reader_context, &mut [0; 1]),
            std::task::Poll::Pending
        ));
        let writer_counter = Arc::new(CountWake(AtomicUsize::new(0)));
        let writer_waker = std::task::Waker::from(writer_counter.clone());
        let mut writer_context = std::task::Context::from_waker(&writer_waker);
        let block = vec![b'a'; MAX_BLOCK];
        for _ in 0..CHANNEL_CAPACITY / MAX_BLOCK {
            assert!(matches!(
                first.poll_write(&mut writer_context, &block),
                std::task::Poll::Ready(Ok(MAX_BLOCK))
            ));
        }
        assert!(matches!(
            first.poll_write(&mut writer_context, b"blocked"),
            std::task::Poll::Pending
        ));
        assert!(reader_counter.0.load_seq_cst() > 0);

        let mut drained = vec![0; CHANNEL_CAPACITY];
        let mut offset = 0;
        while offset < drained.len() {
            match first.poll_read(&mut reader_context, &mut drained[offset..]) {
                std::task::Poll::Ready(Ok(n)) => offset += n,
                other => panic!("buffered bytes should be readable: {other:?}"),
            }
        }
        assert!(drained.iter().all(|byte| *byte == b'a'));
        assert!(writer_counter.0.load_seq_cst() > 0);
        let budget = Arc::new(OutputBudget::new(3));
        let second = ByteChannel::with_policy(SessionStreamPolicy::TerminateAfterBytes(3), Some(budget.clone()));
        assert_eq!(
            second.state.lock().unwrap().policy,
            SessionStreamPolicy::TerminateAfterBytes(3)
        );
        assert!(second.state.lock().unwrap().budget.is_some());
        match second.poll_write(&mut writer_context, b"xyz!") {
            std::task::Poll::Ready(Ok(3)) => {}
            other => panic!("unexpected write result: {other:?}"),
        }
        assert_eq!(budget.observed(), 3);
        assert!(!budget.exceeded());
        assert!(matches!(
            second.poll_write(&mut writer_context, b"!"),
            std::task::Poll::Ready(Ok(1))
        ));
        assert_eq!(budget.observed(), 4);
        assert!(budget.exceeded());
        let mut tail = [0; 8];
        assert!(matches!(
            second.poll_read(&mut reader_context, &mut tail),
            std::task::Poll::Ready(Ok(3))
        ));
        assert_eq!(&tail[..3], b"xyz");
        assert!(matches!(
            second.poll_read(&mut reader_context, &mut tail),
            std::task::Poll::Pending
        ));
    }

    #[test]
    fn test_blocking_writer_stopped_while_waiting_keeps_queued_bytes() {
        let channel = Arc::new(ByteChannel::new());
        let queued = vec![0x31; CHANNEL_CAPACITY];
        channel.blocking_write(&queued).unwrap();

        let writer_channel = channel.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let writer = std::thread::spawn(move || {
            done_tx.send(writer_channel.blocking_write(b"stopped output")).unwrap();
        });
        channel.wait_until_blocked();
        channel.stop_output();

        done_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("stopping output must release a blocked writer")
            .unwrap();
        writer.join().unwrap();
        assert!(channel.incomplete());

        let mut actual = Vec::with_capacity(CHANNEL_CAPACITY);
        let mut chunk = vec![0; MAX_BLOCK];
        while actual.len() < CHANNEL_CAPACITY {
            let count = channel.blocking_read(&mut chunk).unwrap();
            assert_ne!(count, 0, "queued bytes must remain readable after stop");
            actual.extend_from_slice(&chunk[..count]);
        }
        assert_eq!(actual, queued);
        assert_eq!(channel.blocking_read(&mut chunk).unwrap(), 0);
    }

    #[test]
    fn test_blocking_writer_dropped_reader_while_waiting_returns_incomplete() {
        let channel = Arc::new(ByteChannel::new());
        channel.blocking_write(&vec![0x42; CHANNEL_CAPACITY]).unwrap();

        let writer_channel = channel.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let writer = std::thread::spawn(move || {
            done_tx
                .send(writer_channel.blocking_write(b"reader disappeared"))
                .unwrap();
        });
        channel.wait_until_blocked();
        channel.drop_reader();

        done_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("dropping the reader must release a blocked writer")
            .unwrap();
        writer.join().unwrap();
        assert!(channel.incomplete());
        assert_eq!(channel.blocking_read(&mut [0; 1]).unwrap(), 0);
    }
}
