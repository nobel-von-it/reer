//! A [`rodio::Source`] that decouples audio decoding from the real-time
//! playback callback using a lock-free SPSC ring buffer (`rtrb`).
//!
//! Decoding (file I/O + `rodio::Decoder`) runs on a dedicated producer thread
//! that pushes `f32` samples into an `rtrb::RingBuffer`. The real-time
//! consumer (`Iterator::next()`) only pops already-decoded samples — no
//! mutexes, no allocations and no disk I/O.

use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rodio::source::SeekError;
use rodio::{ChannelCount, SampleRate, Source};
use rtrb::RingBuffer;

/// Producer chunk size aiming for roughly 20 ms of audio.
fn chunk_size(sample_rate: SampleRate, channels: ChannelCount) -> usize {
    let samples = sample_rate.get() as usize * channels.get() as usize * 20 / 1000;
    samples.clamp(64, 16_384)
}
/// Sleep interval when the ring buffer is more than 75% full.
const FULL_SLEEP: Duration = Duration::from_millis(20);
/// Sleep interval while waiting for the consumer to drain a finished source.
const DRAIN_SLEEP: Duration = Duration::from_millis(5);
/// Sleep interval for a producer that cannot make progress.
const IDLE_SLEEP: Duration = Duration::from_millis(5);
/// Target amount of audio to prefill before exposing a new source.
const PREFILL_DURATION: Duration = Duration::from_millis(100);
/// Maximum time the constructor waits for the initial prefill.
const PREFILL_TIMEOUT: Duration = Duration::from_millis(100);

/// Callback invoked once when playback of a buffered source is fully drained.
pub type FinishedCallback = Arc<dyn Fn() + Send + Sync>;

struct ProducerControl {
    cancelled: AtomicBool,
    paused: AtomicBool,
    paused_lock: Mutex<bool>,
    wake: Condvar,
    iterations: AtomicU64,
    prefill_target: usize,
    prefill_lock: Mutex<bool>,
    prefill_wake: Condvar,
}

impl ProducerControl {
    fn new(prefill_target: usize) -> Self {
        Self {
            cancelled: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            paused_lock: Mutex::new(false),
            wake: Condvar::new(),
            iterations: AtomicU64::new(0),
            prefill_target,
            prefill_lock: Mutex::new(false),
            prefill_wake: Condvar::new(),
        }
    }

    fn mark_prefill_done(&self) {
        let mut done = self.prefill_lock.lock().unwrap_or_else(|e| e.into_inner());
        *done = true;
        self.prefill_wake.notify_all();
    }

    fn notify_prefill_if_ready(&self, slots: usize) {
        if slots >= self.prefill_target {
            self.mark_prefill_done();
        }
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Acquire)
    }

    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        let _guard = self.paused_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.wake.notify_all();
    }

    fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Release);
        let mut guard = self.paused_lock.lock().unwrap_or_else(|e| e.into_inner());
        *guard = paused;
        self.wake.notify_all();
    }

    fn wait_while_paused(&self) {
        if !self.is_paused() || self.is_cancelled() {
            return;
        }
        let mut guard = self.paused_lock.lock().unwrap_or_else(|e| e.into_inner());
        while *guard && !self.is_cancelled() {
            guard = self.wake.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Waits for at most `duration`, unless paused: in that case the thread
    /// blocks on the condvar until resumed or cancelled (zero wakeups while
    /// paused).
    fn wait_or_sleep(&self, duration: Duration) {
        if self.is_cancelled() {
            return;
        }
        let mut guard = self.paused_lock.lock().unwrap_or_else(|e| e.into_inner());
        if *guard {
            while *guard && !self.is_cancelled() {
                guard = self.wake.wait(guard).unwrap_or_else(|e| e.into_inner());
            }
            return;
        }
        let (mut guard, _) = self
            .wake
            .wait_timeout(guard, duration)
            .unwrap_or_else(|e| e.into_inner());
        if *guard {
            while *guard && !self.is_cancelled() {
                guard = self.wake.wait(guard).unwrap_or_else(|e| e.into_inner());
            }
        }
    }
}

/// Handle to a running decoder thread.
///
/// Dropping or explicitly [`stop`](Self::stop)-ing the handle requests
/// cancellation and wakes a paused producer. Stopping is deliberately
/// non-blocking: the caller (the daemon actor) must never wait for a slow
/// source's blocking I/O to finish.
pub struct DecoderHandle {
    control: Arc<ProducerControl>,
    thread: Option<thread::JoinHandle<()>>,
}

impl DecoderHandle {
    /// Requests cancellation without waiting for the thread to exit.
    pub fn cancel(&self) {
        self.control.cancel();
    }

    /// Request cancellation and wake a paused decoder. Does not join the
    /// thread so slow file I/O cannot block the caller.
    pub fn stop(&mut self) {
        self.control.cancel();
        if let Some(thread) = self.thread.take() {
            // Detach; the producer observes cancellation and exits on its own.
            drop(thread);
        }
    }

    /// Pauses the producer thread (it blocks on a condvar until resumed).
    pub fn pause(&self) {
        self.control.set_paused(true);
    }

    /// Resumes a paused producer thread.
    pub fn resume(&self) {
        self.control.set_paused(false);
    }

    /// Number of producer loop iterations performed so far (useful for tests
    /// and diagnostics).
    pub fn decode_iterations(&self) -> u64 {
        self.control.iterations.load(Ordering::Relaxed)
    }
}

impl Drop for DecoderHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

/// A [`rodio::Source`] that decodes audio on a dedicated producer thread and
/// exposes already-decoded samples to the real-time playback callback through
/// a lock-free SPSC ring buffer.
///
/// # Behaviour
///
/// * On creation the source decodes the stream metadata (`channels`,
///   `sample_rate`) and allocates an `rtrb::RingBuffer<f32>` large enough for
///   roughly two seconds of audio (`sample_rate * channels * 2`), then waits
///   briefly for a small prefill to avoid a startup underrun.
/// * A producer thread writes samples in chunks. When the buffer is more than
///   75% full it sleeps for 20 ms instead of busy-spinning.
/// * The producer can be paused: while paused it sleeps on a condvar and does
///   zero wakeups.
/// * [`Iterator::next`] (the real-time consumer) only pops samples from the
///   ring buffer — no mutexes, no allocations and no file I/O.
/// * If the buffer is temporarily empty but decoding is not finished,
///   `next()` returns `Some(0.0)` (silence) and increments the atomic
///   `underruns` counter once per underrun episode. Once decoding is finished
///   and the buffer is drained, `next()` returns `None`.
/// * The optional `on_finished` callback is invoked from the producer thread
///   once the consumer has drained the source. Doing it off the audio callback
///   keeps `next()` free of locks and allocations.
pub struct BufferedSource {
    channels: ChannelCount,
    sample_rate: SampleRate,
    consumer: rtrb::Consumer<f32>,
    finished: Arc<AtomicBool>,
    drained: Arc<AtomicBool>,
    underruns: Arc<AtomicU64>,
    control: Arc<ProducerControl>,
    in_underrun: bool,
}

impl BufferedSource {
    /// Creates a new buffered source from any `rodio` source yielding `f32`.
    ///
    /// The returned [`DecoderHandle`] must be kept alive by the caller so the
    /// producer can be paused/resumed/cancelled.
    pub fn new<S>(
        source: S,
        underruns: Arc<AtomicU64>,
        on_finished: Option<FinishedCallback>,
    ) -> std::io::Result<(Self, DecoderHandle)>
    where
        S: Source + Send + 'static,
    {
        Self::new_at(source, Duration::ZERO, underruns, on_finished)
    }

    /// Creates a buffered source starting at `position` in the underlying
    /// source (restart-seek).
    ///
    /// The position is clamped to the source duration when known. A fast
    /// packet seek (`Source::try_seek`) is attempted first; formats that do
    /// not support it fall back to discarding samples in the producer thread.
    pub fn new_at<S>(
        mut source: S,
        position: Duration,
        underruns: Arc<AtomicU64>,
        on_finished: Option<FinishedCallback>,
    ) -> std::io::Result<(Self, DecoderHandle)>
    where
        S: Source + Send + 'static,
    {
        let channels = source.channels();
        let sample_rate = source.sample_rate();
        let position = match source.total_duration() {
            Some(duration) => position.min(duration),
            None => position,
        };

        let mut skip_samples: usize = 0;
        if position > Duration::ZERO {
            match source.try_seek(position) {
                Ok(()) => {}
                Err(SeekError::NotSupported { .. }) => {
                    let frames =
                        (position.as_secs_f64() * sample_rate.get() as f64).round() as usize;
                    skip_samples = frames.saturating_mul(channels.get() as usize);
                }
                Err(err) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("seek to {position:?} failed: {err}"),
                    ));
                }
            }
        }

        let chunk_size = chunk_size(sample_rate, channels);
        let prefill_target = (sample_rate.get() as usize
            * channels.get() as usize
            * PREFILL_DURATION.as_millis() as usize
            / 1000)
            .max(1);

        // ~2 seconds of audio (at least one slot so rtrb stays valid).
        let capacity = (sample_rate.get() as usize * channels.get() as usize * 2).max(1);
        let (producer, consumer) = RingBuffer::<f32>::new(capacity);

        let finished = Arc::new(AtomicBool::new(false));
        let drained = Arc::new(AtomicBool::new(false));
        let control = Arc::new(ProducerControl::new(prefill_target));

        let finished_clone = Arc::clone(&finished);
        let drained_clone = Arc::clone(&drained);
        let control_clone = Arc::clone(&control);

        let thread = thread::Builder::new()
            .name("reer-decoder".into())
            .spawn(move || {
                let mut producer = producer;
                let mut source_eof = false;
                let mut skip_remaining = skip_samples;

                loop {
                    control_clone.wait_while_paused();
                    if control_clone.is_cancelled() {
                        break;
                    }
                    control_clone.iterations.fetch_add(1, Ordering::Relaxed);

                    let slots = producer.slots();
                    let filled = capacity.saturating_sub(slots);
                    if filled * 4 >= capacity * 3 {
                        control_clone.wait_or_sleep(FULL_SLEEP);
                        continue;
                    }

                    let want = slots.clamp(1, chunk_size);
                    let chunk = match producer.write_chunk_uninit(want) {
                        Ok(chunk) => chunk,
                        Err(_) => {
                            control_clone.wait_or_sleep(FULL_SLEEP);
                            continue;
                        }
                    };

                    let mut iter = ChunkIter {
                        source: &mut source,
                        control: &control_clone,
                        eof: &mut source_eof,
                        skip_remaining: &mut skip_remaining,
                    };
                    let written = chunk.fill_from_iter(&mut iter);
                    control_clone.notify_prefill_if_ready(producer.slots());

                    if source_eof {
                        break;
                    }
                    if control_clone.is_cancelled() {
                        break;
                    }
                    if control_clone.is_paused() {
                        continue;
                    }
                    if written == 0 {
                        control_clone.wait_or_sleep(IDLE_SLEEP);
                    }
                }

                finished_clone.store(true, Ordering::Release);
                control_clone.mark_prefill_done();

                if control_clone.is_cancelled() {
                    return;
                }

                while !drained_clone.load(Ordering::Acquire) {
                    control_clone.wait_while_paused();
                    if control_clone.is_cancelled() {
                        return;
                    }
                    if drained_clone.load(Ordering::Acquire) {
                        break;
                    }
                    control_clone.wait_or_sleep(DRAIN_SLEEP);
                }

                if !control_clone.is_cancelled()
                    && let Some(callback) = on_finished
                {
                    callback();
                }
            })
            .map_err(std::io::Error::other)?;

        let source = Self {
            channels,
            sample_rate,
            consumer,
            finished,
            drained,
            underruns,
            control,
            in_underrun: false,
        };
        source.prefill();
        let handle = DecoderHandle {
            control: Arc::clone(&source.control),
            thread: Some(thread),
        };
        Ok((source, handle))
    }

    fn prefill(&self) {
        let deadline = Instant::now() + PREFILL_TIMEOUT;
        let mut done = self
            .control
            .prefill_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        while !*done && !self.finished.load(Ordering::Acquire) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let (guard, timeout) = self
                .control
                .prefill_wake
                .wait_timeout(done, remaining)
                .unwrap_or_else(|e| e.into_inner());
            done = guard;
            if timeout.timed_out() {
                break;
            }
        }
    }

    /// Number of audio underrun episodes (a transition from having data to the
    /// buffer being empty while decoding is still in progress).
    pub fn underrun_episodes(&self) -> u64 {
        self.underruns.load(Ordering::Relaxed)
    }

    /// Alias for [`underrun_episodes`](Self::underrun_episodes), kept for
    /// compatibility with diagnostics/status output.
    pub fn underruns(&self) -> u64 {
        self.underrun_episodes()
    }

    /// Pauses the producer thread.
    pub fn pause(&self) {
        self.control.set_paused(true);
    }

    /// Resumes the producer thread.
    pub fn resume(&self) {
        self.control.set_paused(false);
    }

    /// Number of producer loop iterations performed so far.
    pub fn decode_iterations(&self) -> u64 {
        self.control.iterations.load(Ordering::Relaxed)
    }
}

struct ChunkIter<'a, S> {
    source: &'a mut S,
    control: &'a ProducerControl,
    eof: &'a mut bool,
    skip_remaining: &'a mut usize,
}

impl<S> Iterator for ChunkIter<'_, S>
where
    S: Iterator<Item = f32>,
{
    type Item = f32;

    fn next(&mut self) -> Option<f32> {
        // Fallback restart-seek for sources without `try_seek`: discard the
        // requested number of samples before yielding real audio.
        while *self.skip_remaining > 0 {
            if self.control.is_cancelled() || self.control.is_paused() {
                return None;
            }
            match self.source.next() {
                Some(_) => *self.skip_remaining -= 1,
                None => {
                    *self.eof = true;
                    return None;
                }
            }
        }
        if self.control.is_cancelled() || self.control.is_paused() {
            return None;
        }
        match self.source.next() {
            Some(sample) => Some(sample),
            None => {
                *self.eof = true;
                None
            }
        }
    }
}

impl Iterator for BufferedSource {
    type Item = f32;

    fn next(&mut self) -> Option<f32> {
        match self.consumer.pop() {
            Ok(sample) => {
                self.in_underrun = false;
                Some(sample)
            }
            Err(rtrb::PopError::Empty) => {
                if self.finished.load(Ordering::Acquire) {
                    self.drained.store(true, Ordering::Release);
                    None
                } else {
                    if !self.in_underrun {
                        self.in_underrun = true;
                        self.underruns.fetch_add(1, Ordering::Relaxed);
                    }
                    Some(0.0)
                }
            }
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (0, None)
    }
}

impl Source for BufferedSource {
    fn current_span_len(&self) -> Option<usize> {
        // Unknown; driven by `Iterator::next` returning `None` at EOF.
        None
    }

    fn channels(&self) -> ChannelCount {
        self.channels
    }

    fn sample_rate(&self) -> SampleRate {
        self.sample_rate
    }

    fn total_duration(&self) -> Option<Duration> {
        None
    }
}

#[cfg(test)]
mod tests {
    use std::fs::File;
    use std::io::{BufReader, Write as _};
    use std::path::{Path, PathBuf};
    use std::sync::mpsc;
    use std::time::Instant;

    use rodio::Decoder;

    use super::*;

    fn nonzero_channels() -> ChannelCount {
        ChannelCount::MIN
    }

    fn test_rate(rate: u32) -> SampleRate {
        SampleRate::new(rate).unwrap_or(SampleRate::MIN)
    }

    struct SyntheticSource {
        samples: std::vec::IntoIter<f32>,
        delay: Option<Duration>,
    }

    impl Iterator for SyntheticSource {
        type Item = f32;

        fn next(&mut self) -> Option<f32> {
            if let Some(delay) = self.delay {
                thread::sleep(delay);
            }
            self.samples.next()
        }
    }

    impl Source for SyntheticSource {
        fn current_span_len(&self) -> Option<usize> {
            None
        }

        fn channels(&self) -> ChannelCount {
            nonzero_channels()
        }

        fn sample_rate(&self) -> SampleRate {
            test_rate(8_000)
        }

        fn total_duration(&self) -> Option<Duration> {
            None
        }
    }

    /// A source that yields one full producer chunk and then blocks on a
    /// channel, used to emulate a slow producer in the underrun test.
    struct BlockingSource {
        rx: mpsc::Receiver<f32>,
        initial: usize,
        emitted: usize,
    }

    impl BlockingSource {
        fn new(rx: mpsc::Receiver<f32>, initial: usize) -> Self {
            Self {
                rx,
                initial,
                emitted: 0,
            }
        }
    }

    impl Iterator for BlockingSource {
        type Item = f32;

        fn next(&mut self) -> Option<f32> {
            if self.emitted < self.initial {
                self.emitted += 1;
                return Some(self.emitted as f32);
            }
            self.rx.recv().ok()
        }
    }

    impl Source for BlockingSource {
        fn current_span_len(&self) -> Option<usize> {
            None
        }

        fn channels(&self) -> ChannelCount {
            nonzero_channels()
        }

        fn sample_rate(&self) -> SampleRate {
            test_rate(8_000)
        }

        fn total_duration(&self) -> Option<Duration> {
            None
        }
    }

    struct SequenceSource {
        next: u64,
    }

    impl Iterator for SequenceSource {
        type Item = f32;

        fn next(&mut self) -> Option<f32> {
            self.next += 1;
            Some(self.next as f32)
        }
    }

    impl Source for SequenceSource {
        fn current_span_len(&self) -> Option<usize> {
            None
        }

        fn channels(&self) -> ChannelCount {
            nonzero_channels()
        }

        fn sample_rate(&self) -> SampleRate {
            test_rate(8_000)
        }

        fn total_duration(&self) -> Option<Duration> {
            None
        }
    }

    #[test]
    fn transfers_all_samples_without_loss() {
        let samples: Vec<f32> = (0..1_000).map(|i| i as f32).collect();
        let source = SyntheticSource {
            samples: samples.clone().into_iter(),
            delay: None,
        };
        let underruns = Arc::new(AtomicU64::new(0));
        let (mut buffered, mut handle) =
            BufferedSource::new(source, Arc::clone(&underruns), None).unwrap();

        let mut received = Vec::new();
        for sample in buffered.by_ref() {
            received.push(sample);
        }
        // After EOF the next call stays `None`.
        assert_eq!(buffered.next(), None);
        handle.stop();

        assert_eq!(received, samples);
        assert_eq!(underruns.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn cancellation_stops_decoder_quickly() {
        let source = SyntheticSource {
            samples: vec![0.0; 1_000_000].into_iter(),
            delay: Some(Duration::from_millis(2)),
        };
        let underruns = Arc::new(AtomicU64::new(0));
        let (_buffered, mut handle) = BufferedSource::new(source, underruns, None).unwrap();

        let started = Instant::now();
        handle.stop();
        assert!(started.elapsed() < Duration::from_millis(100));
    }

    #[test]
    fn slow_producer_inserts_silence_and_counts_underruns() {
        let (tx, rx) = mpsc::channel();
        // 1920 = 12 producer chunks of 160 samples (8 kHz mono, ~20 ms each).
        let source = BlockingSource::new(rx, 1920);
        let underruns = Arc::new(AtomicU64::new(0));
        let (mut buffered, mut handle) =
            BufferedSource::new(source, Arc::clone(&underruns), None).unwrap();

        // Wait until all initial samples are committed so draining cannot
        // outrun the producer thread under parallel test load.
        let deadline = Instant::now() + Duration::from_secs(2);
        while buffered.consumer.slots() < 1920 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(buffered.consumer.slots(), 1920);

        // The first chunk is available immediately.
        assert_eq!(buffered.next(), Some(1.0));
        for expected in 2..=1920 {
            assert_eq!(buffered.next(), Some(expected as f32));
        }

        // The producer is now blocked on the channel, so the buffer is empty
        // while decoding is unfinished.
        let started = Instant::now();
        assert_eq!(buffered.next(), Some(0.0));
        assert!(started.elapsed() < Duration::from_millis(50));
        assert!(buffered.underruns() >= 1);

        drop(tx);
        handle.stop();
    }

    #[test]
    fn invokes_finished_callback_when_drained() {
        let source = SyntheticSource {
            samples: vec![1.0, 2.0].into_iter(),
            delay: None,
        };
        let (tx, rx) = mpsc::channel();
        let callback: FinishedCallback = Arc::new(move || {
            let _ = tx.send(());
        });
        let (mut buffered, mut handle) =
            BufferedSource::new(source, Arc::new(AtomicU64::new(0)), Some(callback)).unwrap();

        let mut collected = Vec::new();
        for sample in buffered.by_ref() {
            collected.push(sample);
        }
        assert_eq!(collected, vec![1.0, 2.0]);
        rx.recv_timeout(Duration::from_secs(1)).unwrap();
        handle.stop();
    }

    #[test]
    fn prefill_prevents_startup_underrun() {
        let source = SequenceSource { next: 0 };
        let (mut buffered, mut handle) =
            BufferedSource::new(source, Arc::new(AtomicU64::new(0)), None).unwrap();

        let mut first = Vec::new();
        for _ in 0..100 {
            first.push(buffered.next().expect("prefilled sample"));
        }
        assert_eq!(first[0], 1.0);
        assert!(first.iter().all(|sample| *sample != 0.0));
        assert_eq!(buffered.underrun_episodes(), 0);
        handle.stop();
    }

    #[test]
    fn underruns_counted_by_episodes_not_samples() {
        // Gated (channel-fed) source: the producer can only emit the initial
        // samples and then blocks, so the test does not race the producer
        // thread's scheduling.
        let (tx, rx) = mpsc::channel();
        let source = BlockingSource::new(rx, 4160);
        let (mut buffered, mut handle) =
            BufferedSource::new(source, Arc::new(AtomicU64::new(0)), None).unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        while buffered.consumer.slots() < 4160 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(1));
        }

        // Drain the first phase; no underruns yet.
        for expected in 1..=4160 {
            assert_eq!(buffered.next(), Some(expected as f32));
        }
        assert_eq!(buffered.underrun_episodes(), 0);

        // Producer is blocked on the channel: 500 silent samples are one
        // underrun episode, not 500.
        for _ in 0..500 {
            assert_eq!(buffered.next(), Some(0.0));
        }
        assert_eq!(buffered.underrun_episodes(), 1);

        // Feed the second phase and wait until it is fully committed.
        for i in 0..4160 {
            tx.send(10_000.0 + i as f32).unwrap();
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while buffered.consumer.slots() < 4160 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(buffered.consumer.slots(), 4160);

        // Real data resets the episode without counting a new one yet.
        for i in 0..4160 {
            assert_eq!(buffered.next(), Some(10_000.0 + i as f32));
        }
        assert_eq!(buffered.underrun_episodes(), 1);

        // Producer blocks again: a second, distinct episode.
        for _ in 0..500 {
            assert_eq!(buffered.next(), Some(0.0));
        }
        assert_eq!(buffered.underrun_episodes(), 2);

        drop(tx);
        handle.stop();
    }

    #[test]
    fn pause_parks_producer_with_zero_wakeups() {
        let source = SequenceSource { next: 0 };
        let (mut buffered, mut handle) =
            BufferedSource::new(source, Arc::new(AtomicU64::new(0)), None).unwrap();

        // Let the producer fill the ring and enter the high-water sleep.
        thread::sleep(Duration::from_millis(50));
        buffered.pause();
        thread::sleep(Duration::from_millis(10));
        let before = buffered.decode_iterations();
        thread::sleep(Duration::from_millis(200));
        let after = buffered.decode_iterations();
        assert_eq!(after, before);

        buffered.resume();
        let mut samples = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(2);
        while samples.len() < 100 && Instant::now() < deadline {
            if let Some(sample) = buffered.next()
                && sample != 0.0
            {
                samples.push(sample);
            } else {
                thread::sleep(Duration::from_millis(1));
            }
        }
        assert_eq!(samples.len(), 100);
        for (index, sample) in samples.iter().enumerate() {
            assert_eq!(*sample, (index + 1) as f32);
        }
        handle.stop();
    }

    fn write_stepped_wav(path: &Path, sample_rate: u32, channels: u16, seconds: u32) -> Duration {
        let amplitudes = [0.25f32, 0.5, 0.75, 1.0];
        let mut data: Vec<u8> = Vec::new();
        for sec in 0..seconds {
            let amplitude = amplitudes[(sec as usize).min(amplitudes.len() - 1)];
            let sample = (amplitude * i16::MAX as f32) as i16;
            for _ in 0..sample_rate {
                for _ch in 0..channels {
                    data.extend_from_slice(&sample.to_le_bytes());
                }
            }
        }
        let block_align = channels * 2;
        let mut wav: Vec<u8> = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&((36 + data.len()) as u32).to_le_bytes());
        wav.extend_from_slice(b"WAVE");
        wav.extend_from_slice(b"fmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&channels.to_le_bytes());
        wav.extend_from_slice(&sample_rate.to_le_bytes());
        wav.extend_from_slice(&(sample_rate * block_align as u32).to_le_bytes());
        wav.extend_from_slice(&block_align.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&(data.len() as u32).to_le_bytes());
        wav.extend_from_slice(&data);

        let mut file = File::create(path).unwrap();
        file.write_all(&wav).unwrap();
        Duration::from_secs(seconds as u64)
    }

    fn temp_wav_path(name: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "reer-wav-{name}-{}-{nanos}.wav",
            std::process::id()
        ))
    }

    fn open_wav_at(
        path: &Path,
        position: Duration,
    ) -> (BufferedSource, DecoderHandle, Arc<AtomicU64>) {
        let file = File::open(path).unwrap();
        let reader = BufReader::with_capacity(64 * 1024, file);
        let decoder = Decoder::try_from(reader).unwrap();
        let underruns = Arc::new(AtomicU64::new(0));
        let (source, handle) =
            BufferedSource::new_at(decoder, position, Arc::clone(&underruns), None).unwrap();
        (source, handle, underruns)
    }

    #[test]
    fn real_wav_seek_forward_and_backward() {
        let path = temp_wav_path("seek");
        write_stepped_wav(&path, 8_000, 1, 3);

        let (mut buffered, mut handle, underruns) = open_wav_at(&path, Duration::ZERO);
        let first = buffered.next().expect("first sample");
        assert!((first - 0.25).abs() < 0.01, "first={first}");
        handle.stop();
        assert_eq!(underruns.load(Ordering::Relaxed), 0);

        // Restart-seek forward to the 0.75 segment.
        let (mut buffered, mut handle, underruns) = open_wav_at(&path, Duration::from_secs(2));
        let first = buffered.next().expect("sample at 2s");
        assert!((first - 0.75).abs() < 0.01, "at2s={first}");
        handle.stop();
        assert_eq!(underruns.load(Ordering::Relaxed), 0);

        // Restart-seek backward to the 0.50 segment.
        let (mut buffered, mut handle, underruns) = open_wav_at(&path, Duration::from_secs(1));
        let first = buffered.next().expect("sample at 1s");
        assert!((first - 0.5).abs() < 0.01, "at1s={first}");
        assert!(buffered.next().is_some());
        handle.stop();
        assert_eq!(underruns.load(Ordering::Relaxed), 0);

        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn real_wav_seek_clamps_beyond_duration() {
        let path = temp_wav_path("clamp");
        write_stepped_wav(&path, 8_000, 1, 2);

        let started = Instant::now();
        let (mut buffered, mut handle, underruns) = open_wav_at(&path, Duration::from_secs(999));
        // Position clamps to the 2s duration (EOF): no samples, no hang.
        assert_eq!(buffered.next(), None);
        assert_eq!(underruns.load(Ordering::Relaxed), 0);
        assert!(started.elapsed() < Duration::from_secs(2));
        handle.stop();

        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn prefill_wakes_via_condvar_promptly() {
        let started = Instant::now();
        let (mut buffered, mut handle) = BufferedSource::new(
            SequenceSource { next: 0 },
            Arc::new(AtomicU64::new(0)),
            None,
        )
        .unwrap();
        assert!(
            started.elapsed() < Duration::from_millis(20),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(buffered.next(), Some(1.0));
        assert_eq!(buffered.underrun_episodes(), 0);
        handle.stop();
    }

    #[test]
    fn stop_does_not_block_caller_on_slow_source() {
        let source = SyntheticSource {
            samples: vec![1.0; 10].into_iter(),
            delay: Some(Duration::from_secs(3)),
        };
        let (_buffered, mut handle) =
            BufferedSource::new(source, Arc::new(AtomicU64::new(0)), None).unwrap();

        let started = Instant::now();
        handle.stop();
        assert!(started.elapsed() < Duration::from_millis(50));
    }
}
