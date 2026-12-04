//! A [`rodio::Source`] that decouples audio decoding from the real-time
//! playback callback using a lock-free SPSC ring buffer (`rtrb`).
//!
//! Decoding (file I/O + `rodio::Decoder`) runs on a dedicated producer thread
//! that pushes `f32` samples into an `rtrb::RingBuffer`. The real-time
//! consumer (`Iterator::next()`) only pops already-decoded samples — no
//! mutexes, no allocations and no disk I/O.

use std::fs::File;
use std::io::{self, BufReader};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Duration;

use rodio::{ChannelCount, Decoder, SampleRate, Source};
use rtrb::RingBuffer;

/// Handle to a running decoder thread.
///
/// Dropping or explicitly [`stop`](Self::stop)-ing the handle requests
/// cancellation and joins the producer thread so no "zombie" decoder threads
/// accumulate when tracks are switched quickly.
pub struct DecoderHandle {
    cancel: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl DecoderHandle {
    /// Request cancellation and wait for the decoder thread to finish.
    pub fn stop(&mut self) {
        self.cancel.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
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
///   roughly two seconds of audio (`sample_rate * channels * 2`).
/// * A producer thread reads samples from the underlying [`Decoder`] and pushes
///   them into the ring buffer. When the buffer is full the thread sleeps
///   briefly instead of busy-spinning.
/// * [`Iterator::next`] (the real-time consumer) only pops samples from the
///   ring buffer — no mutexes, no allocations and no file I/O.
/// * If the buffer is temporarily empty but decoding is not finished,
///   `next()` returns `Some(0.0)` (silence) and increments the atomic
///   `underruns` counter. Once decoding is finished and the buffer is drained,
///   `next()` returns `None`.
pub struct BufferedSource {
    channels: ChannelCount,
    sample_rate: SampleRate,
    consumer: rtrb::Consumer<f32>,
    finished: Arc<AtomicBool>,
    underruns: Arc<AtomicUsize>,
    finished_tx: Option<mpsc::Sender<()>>,
}

impl BufferedSource {
    /// Creates a new buffered source from a `rodio` decoder.
    ///
    /// The returned [`DecoderHandle`] must be kept alive (and stopped on track
    /// change / shutdown) by the caller so the producer thread is joined
    /// instead of leaking.
    ///
    /// `finished_tx`, if provided, is signalled once when the source is fully
    /// drained (`Iterator::next` returns `None`).
    pub fn new(
        mut decoder: Decoder<BufReader<File>>,
        finished_tx: Option<mpsc::Sender<()>>,
    ) -> io::Result<(Self, DecoderHandle)> {
        let channels = decoder.channels();
        let sample_rate = decoder.sample_rate();

        // ~2 seconds of audio.
        let capacity = sample_rate.get() as usize * channels.get() as usize * 2;
        let (producer, consumer) = RingBuffer::<f32>::new(capacity);

        let finished = Arc::new(AtomicBool::new(false));
        let underruns = Arc::new(AtomicUsize::new(0));
        let cancel = Arc::new(AtomicBool::new(false));

        let finished_clone = Arc::clone(&finished);
        let cancel_clone = Arc::clone(&cancel);

        let thread = thread::spawn(move || {
            let mut producer = producer;
            for mut sample in decoder.by_ref() {
                if cancel_clone.load(Ordering::Relaxed) {
                    break;
                }
                // Push one sample; sleep briefly when the buffer is full so we
                // don't busy-spin and waste CPU.
                loop {
                    if cancel_clone.load(Ordering::Relaxed) {
                        break;
                    }
                    match producer.push(sample) {
                        Ok(()) => break,
                        Err(rtrb::PushError::Full(s)) => {
                            sample = s;
                            thread::sleep(Duration::from_micros(100));
                        }
                    }
                }
                if cancel_clone.load(Ordering::Relaxed) {
                    break;
                }
            }
            finished_clone.store(true, Ordering::Release);
        });

        let source = Self {
            channels,
            sample_rate,
            consumer,
            finished,
            underruns,
            finished_tx,
        };
        let handle = DecoderHandle {
            cancel,
            thread: Some(thread),
        };
        Ok((source, handle))
    }

    /// Number of audio underruns (silence inserted because the ring buffer was
    /// empty while decoding was still in progress). Useful for debugging.
    pub fn underruns(&self) -> usize {
        self.underruns.load(Ordering::Relaxed)
    }
}

impl Iterator for BufferedSource {
    type Item = f32;

    fn next(&mut self) -> Option<f32> {
        match self.consumer.pop() {
            Ok(sample) => Some(sample),
            Err(rtrb::PopError::Empty) => {
                if self.finished.load(Ordering::Acquire) {
                    if let Some(tx) = &self.finished_tx {
                        let _ = tx.send(());
                    }
                    None
                } else {
                    self.underruns.fetch_add(1, Ordering::Relaxed);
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

    fn total_duration(&self) -> Option<std::time::Duration> {
        None
    }
}
