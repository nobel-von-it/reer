use std::fs::{self, File};
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use lofty::prelude::*;
use rodio::cpal::traits::{DeviceTrait, HostTrait};
use rodio::{Decoder, DeviceSinkBuilder, MixerDeviceSink, Player, Source};

use reer_core::error::{Error, Result};
use reer_core::protocol::{Command, Response};
use reer_core::queue::{PlaybackState, Queue};
use reer_core::status::StatusSnapshot;

pub use crate::buffered_source::FinishedCallback;
use crate::buffered_source::{BufferedSource, DecoderHandle};

/// Callback invoked with the track generation and error text when the audio
/// output stream fails.
pub type OutputErrorHandler = Arc<dyn Fn(u64, String) + Send + Sync>;

/// Shared cell holding the currently installed output-error handler.
type OutputErrorCell = Arc<Mutex<Option<OutputErrorHandler>>>;

/// Abstraction over audio output so the engine can be tested without hardware.
pub trait AudioBackend: Send {
    /// Opens and starts `path`, invoking `on_finished` once when it is drained.
    ///
    /// Implementations must not alter the currently playing track's state when
    /// opening `path` fails.
    fn play_file(&mut self, path: &Path, on_finished: Option<FinishedCallback>) -> Result<()>;
    fn stop(&mut self);
    fn pause(&mut self);
    fn resume(&mut self);
    fn set_volume(&mut self, volume: u8);
    fn is_finished(&self) -> bool;

    /// Total counted audio underruns since the backend was opened.
    fn underruns(&self) -> u64 {
        0
    }

    /// Current playback position, if a track is loaded.
    fn position(&self) -> Option<Duration> {
        None
    }

    /// Duration of the loaded track, if known.
    fn duration(&self) -> Option<Duration> {
        None
    }

    /// Seeks the loaded track to `position`.
    fn seek(&mut self, _position: Duration) -> Result<()> {
        Ok(())
    }

    /// Reopens the system default output device if it changed.
    ///
    /// Returns `true` when the output was reconnected. Backends that cannot
    /// detect device changes keep the default no-op implementation.
    fn refresh_default_output(&mut self) -> Result<bool> {
        Ok(false)
    }

    /// Installs a handler invoked when the audio output stream fails.
    fn set_output_error_handler(&mut self, _handler: Option<OutputErrorHandler>) {}

    /// Records the generation of the currently playing track so output-error
    /// callbacks can be attributed to it.
    fn set_track_generation(&mut self, _generation: u64) {}

    /// Forces the output sink to be recreated on the current/default device,
    /// restoring the current track position. Used after a stream error.
    fn reopen_output(&mut self) -> Result<()> {
        self.refresh_default_output().map(|_| ())
    }
}

/// Returns a stable identifier of the current system default output device.
///
/// With CPAL's PulseAudio backend (enabled in `Cargo.toml`) this is the name of
/// the current default sink, so it changes when headphones are plugged in or
/// the user selects another output in the system sound settings.
///
/// The `Host` is reused from [`RodioBackend`]: creating a new host on every
/// check would open a new PulseAudio/PipeWire client each time and leak it
/// (cpal's PulseAudio reactor thread does not close on client drop).
fn default_output_id(host: &rodio::cpal::Host) -> Option<String> {
    host.default_output_device()
        .and_then(|device| device.id().ok())
        .map(|id| id.to_string())
}

fn make_output_error_callback(
    handler_cell: OutputErrorCell,
    generation: Arc<AtomicU64>,
) -> impl FnMut(rodio::cpal::Error) + Send + 'static {
    move |err: rodio::cpal::Error| {
        let generation = generation.load(Ordering::Relaxed);
        let handler = match handler_cell.lock() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        };
        if let Some(handler) = handler {
            handler(generation, err.to_string());
        }
    }
}

/// Opens a fresh stream on the current default output device using an existing
/// `cpal` host so all streams share a single PulseAudio client connection.
///
/// Returns the id of the device that was actually opened (which may be a
/// fallback device when the default one cannot be opened).
fn open_output_from_host(
    host: &rodio::cpal::Host,
    handler_cell: OutputErrorCell,
    generation: Arc<AtomicU64>,
) -> Result<(MixerDeviceSink, Player, Option<String>)> {
    let open_default = host
        .default_output_device()
        .ok_or_else(|| Error::Audio("no default output device".into()))
        .and_then(|device| {
            let opened_id = device.id().ok().map(|id| id.to_string());
            let builder = DeviceSinkBuilder::from_device(device)
                .map_err(|e| Error::Audio(format!("failed to configure output device: {e}")))?;
            builder
                .with_error_callback(make_output_error_callback(
                    Arc::clone(&handler_cell),
                    Arc::clone(&generation),
                ))
                .open_stream()
                .map(|sink| (sink, opened_id))
                .map_err(|e| Error::Audio(format!("failed to open default audio device: {e}")))
        });

    let (mut sink_handle, output_id) = match open_default {
        Ok(opened) => opened,
        Err(original_err) => {
            let devices = host
                .output_devices()
                .map_err(|e| Error::Audio(format!("failed to enumerate output devices: {e}")))?;
            devices
                .filter(|device| {
                    device
                        .description()
                        .map(|desc| desc.driver().is_some_and(|driver| driver != "null"))
                        .unwrap_or(false)
                })
                .filter_map(|device| {
                    let opened_id = device.id().ok().map(|id| id.to_string());
                    let configs = rodio::stream::supported_output_configs(&device).ok()?;
                    for config in configs {
                        if let Ok(sink) = DeviceSinkBuilder::default()
                            .with_device(device.clone())
                            .with_supported_config(&config)
                            .with_error_callback(make_output_error_callback(
                                Arc::clone(&handler_cell),
                                Arc::clone(&generation),
                            ))
                            .open_stream()
                        {
                            return Some((sink, opened_id));
                        }
                    }
                    None
                })
                .next()
                .ok_or(original_err)?
        }
    };

    // Keep the audio stream alive for the lifetime of the backend.
    sink_handle.log_on_drop(false);
    let player = Player::connect_new(sink_handle.mixer());
    Ok((sink_handle, player, output_id))
}

/// Minimum interval between attempts to recreate a disconnected audio host.
const HOST_RECONNECT_BACKOFF: Duration = Duration::from_secs(1);

/// Default audio backend powered by `rodio`.
pub struct RodioBackend {
    /// Single persistent `cpal` host. Its PulseAudio/PipeWire connection is
    /// shared by all devices and streams; never call `cpal::default_host()`
    /// repeatedly or cpal will leak a PulseAudio client per call.
    host: rodio::cpal::Host,
    last_host_reconnect: Option<Instant>,
    // Dropping the sink stops the stream, so it must outlive `player`.
    sink_handle: MixerDeviceSink,
    player: Player,
    decoder: Option<DecoderHandle>,
    underruns: Arc<AtomicU64>,
    finished_callback: Option<FinishedCallback>,
    output_error_handler: OutputErrorCell,
    current_generation: Arc<AtomicU64>,
    position_offset: Duration,
    duration: Option<Duration>,
    /// Track currently loaded in `player`, kept so it can be restored after a
    /// device switch.
    track: Option<PathBuf>,
    volume: u8,
    output_id: Option<String>,
}

impl RodioBackend {
    /// Opens the default system audio output device.
    pub fn open_default() -> Result<Self> {
        let host = rodio::cpal::default_host();
        let output_error_handler: OutputErrorCell = Arc::new(Mutex::new(None));
        let current_generation = Arc::new(AtomicU64::new(0));
        let (sink_handle, player, output_id) = open_output_from_host(
            &host,
            Arc::clone(&output_error_handler),
            Arc::clone(&current_generation),
        )?;
        let volume = Queue::DEFAULT_VOLUME;
        player.set_volume(f32::from(volume) / 100.0);
        Ok(Self {
            host,
            last_host_reconnect: None,
            sink_handle,
            player,
            decoder: None,
            underruns: Arc::new(AtomicU64::new(0)),
            finished_callback: None,
            output_error_handler,
            current_generation,
            position_offset: Duration::ZERO,
            duration: None,
            track: None,
            volume,
            output_id,
        })
    }

    fn stop_decoder(&mut self) {
        if let Some(mut decoder) = self.decoder.take() {
            decoder.stop();
        }
    }

    fn create_replacement_host() -> Result<rodio::cpal::Host> {
        // Use the platform default host selection (PulseAudio/PipeWire on
        // typical Linux desktops, with the ALSA fallback kept intact).
        Ok(rodio::cpal::default_host())
    }

    fn host_connection_lost(&self) -> bool {
        self.host.output_devices().is_err()
    }

    fn reconnect_host_with_backoff(&mut self) -> Result<bool> {
        let now = Instant::now();
        if let Some(last) = self.last_host_reconnect
            && now.duration_since(last) < HOST_RECONNECT_BACKOFF
        {
            return Ok(false);
        }
        self.last_host_reconnect = Some(now);
        eprintln!("reerd: audio output connection lost, recreating PulseAudio host");
        self.host = Self::create_replacement_host()?;
        Ok(true)
    }

    fn open_buffered(
        path: &Path,
        position: Duration,
        underruns: Arc<AtomicU64>,
        callback: Option<FinishedCallback>,
    ) -> Result<(BufferedSource, DecoderHandle, Option<Duration>)> {
        validate_regular_file(path)?;
        let file = File::open(path)
            .map_err(|e| Error::Audio(format!("cannot open '{}': {e}", path.display())))?;
        let reader = BufReader::with_capacity(64 * 1024, file);
        let decoder = Decoder::try_from(reader)
            .map_err(|e| Error::Audio(format!("cannot decode '{}': {e}", path.display())))?;
        let duration = decoder.total_duration();
        let (source, handle) = BufferedSource::new_at(decoder, position, underruns, callback)
            .map_err(|e| {
                Error::Audio(format!(
                    "cannot start decoder for '{}': {e}",
                    path.display()
                ))
            })?;
        Ok((source, handle, duration))
    }
}

impl Drop for RodioBackend {
    fn drop(&mut self) {
        self.player.stop();
        self.stop_decoder();
    }
}

impl AudioBackend for RodioBackend {
    fn play_file(&mut self, path: &Path, callback: Option<FinishedCallback>) -> Result<()> {
        // Lazily (re)connect/switch the output instead of polling it. If this
        // fails, the currently playing track is left untouched.
        self.refresh_default_output()?;
        let stored_callback = callback.clone();
        let (source, handle, duration) =
            Self::open_buffered(path, Duration::ZERO, Arc::clone(&self.underruns), callback)?;

        self.player.stop();
        self.stop_decoder();
        self.player.append(source);
        self.player.play();
        self.decoder = Some(handle);
        self.finished_callback = stored_callback;
        self.position_offset = Duration::ZERO;
        self.duration = duration;
        self.track = Some(path.to_path_buf());
        Ok(())
    }

    fn set_output_error_handler(&mut self, handler: Option<OutputErrorHandler>) {
        match self.output_error_handler.lock() {
            Ok(mut guard) => *guard = handler,
            Err(poisoned) => *poisoned.into_inner() = handler,
        }
    }

    fn set_track_generation(&mut self, generation: u64) {
        self.current_generation.store(generation, Ordering::Relaxed);
    }

    fn underruns(&self) -> u64 {
        self.underruns.load(Ordering::Relaxed)
    }

    fn stop(&mut self) {
        self.player.stop();
        self.stop_decoder();
        self.finished_callback = None;
        self.position_offset = Duration::ZERO;
        self.duration = None;
        self.track = None;
    }

    fn pause(&mut self) {
        self.player.pause();
        if let Some(decoder) = &self.decoder {
            decoder.pause();
        }
    }

    fn resume(&mut self) {
        self.player.play();
        if let Some(decoder) = &self.decoder {
            decoder.resume();
        }
    }

    fn set_volume(&mut self, volume: u8) {
        let clamped = volume.min(Queue::MAX_VOLUME);
        self.volume = clamped;
        self.player.set_volume(f32::from(clamped) / 100.0);
    }

    fn is_finished(&self) -> bool {
        self.player.empty()
    }

    fn position(&self) -> Option<Duration> {
        self.duration
            .map(|_| self.position_offset + self.player.get_pos())
    }

    fn duration(&self) -> Option<Duration> {
        self.duration
    }

    fn seek(&mut self, position: Duration) -> Result<()> {
        let Some(duration) = self.duration else {
            return Err(Error::Audio("no track loaded".into()));
        };
        let Some(path) = self.track.clone() else {
            return Err(Error::Audio("no track loaded".into()));
        };
        let target = position.min(duration);
        let was_paused = self.player.is_paused();

        // Restart-seek: open the new source first so a failure leaves the
        // currently playing track untouched.
        let (source, handle, _) = Self::open_buffered(
            &path,
            target,
            Arc::clone(&self.underruns),
            self.finished_callback.clone(),
        )?;

        self.player.stop();
        self.stop_decoder();
        self.player.append(source);
        if was_paused {
            self.player.play();
            self.player.pause();
            handle.pause();
        } else {
            self.player.play();
        }
        self.decoder = Some(handle);
        self.position_offset = target;
        Ok(())
    }

    fn refresh_default_output(&mut self) -> Result<bool> {
        refresh_backend(self, false)
    }

    fn reopen_output(&mut self) -> Result<()> {
        refresh_backend(self, true).map(|_| ())
    }
}

fn refresh_backend(backend: &mut RodioBackend, force: bool) -> Result<bool> {
    let mut reconnected = false;

    // A dead PulseAudio/PipeWire connection makes the default device lookup
    // fail. Recreate the (single) host lazily, at most once per backoff
    // interval, instead of keeping a dead host forever.
    let first_id = default_output_id(&backend.host);
    if first_id.is_none() && backend.host_connection_lost() {
        match backend.reconnect_host_with_backoff() {
            Ok(true) => reconnected = true,
            Ok(false) => {
                if backend.host_connection_lost() {
                    return Err(Error::Audio(
                        "audio output disconnected (reconnect backoff)".into(),
                    ));
                }
            }
            Err(err) => return Err(err),
        }
    }

    let new_id = if reconnected {
        default_output_id(&backend.host)
    } else {
        first_id
    };
    let Some(new_id) = new_id else {
        // Host is reachable but has no default sink right now.
        return Ok(false);
    };
    if !force && !reconnected && backend.output_id.as_deref() == Some(new_id.as_str()) {
        return Ok(false);
    }

    // Snapshot playback state so the switch is transparent to the user.
    let track = backend.track.clone();
    let duration = backend.duration;
    let volume = backend.volume;
    let position = backend.position();
    let was_paused = backend.player.is_paused();

    let handler_cell = Arc::clone(&backend.output_error_handler);
    let generation = Arc::clone(&backend.current_generation);
    let open_output = |host: &rodio::cpal::Host| {
        open_output_from_host(host, Arc::clone(&handler_cell), Arc::clone(&generation))
    };
    let (sink_handle, player, output_id) = match open_output(&backend.host) {
        Ok(opened) => opened,
        Err(err) if !reconnected => {
            // Opening may have failed because the transport died between
            // the lookup and the stream creation. Recreate the host once
            // and retry; backoff prevents a reconnect storm.
            if backend.reconnect_host_with_backoff()? {
                open_output(&backend.host)?
            } else {
                return Err(err);
            }
        }
        Err(err) => return Err(err),
    };
    player.set_volume(f32::from(volume) / 100.0);
    let mut new_decoder = None;

    if let Some(path) = &track {
        let (source, handle, _) = RodioBackend::open_buffered(
            path,
            position.unwrap_or_default(),
            Arc::clone(&backend.underruns),
            backend.finished_callback.clone(),
        )?;
        player.append(source);
        // Keep the new player paused until the old one has been stopped
        // below so the same audio is not heard from two devices at once.
        player.pause();
        handle.pause();
        new_decoder = Some(handle);
    }

    // Dropping the old sink stops the old stream; `player` is moved over
    // at the same time so no stale handles remain.
    backend.player.stop();
    backend.stop_decoder();
    backend.sink_handle = sink_handle;
    backend.player = player;
    backend.decoder = new_decoder;
    backend.duration = duration;
    backend.output_id = output_id;
    backend.position_offset = if track.is_some() {
        position.unwrap_or_default()
    } else {
        Duration::ZERO
    };

    if track.is_some() && !was_paused {
        backend.player.play();
        if let Some(decoder) = &backend.decoder {
            decoder.resume();
        }
    }
    Ok(true)
}

/// Title/artist tags of the currently loaded track.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct TrackMetadata {
    title: Option<String>,
    artist: Option<String>,
}

/// Maximum number of characters kept from title/artist tags.
const MAX_TAG_CHARS: usize = 256;

/// Reads common tags from `path`, returning empty metadata on any error.
///
/// Cover art is not parsed (it can be megabytes) and long tags are truncated
/// on a char boundary so snapshot lines stay well below protocol limits.
fn read_track_metadata(path: &Path) -> TrackMetadata {
    let options = lofty::config::ParseOptions::new().read_cover_art(false);
    let Ok(tagged_file) = lofty::probe::Probe::open(path)
        .map(|probe| probe.options(options))
        .and_then(|probe| probe.read())
    else {
        return TrackMetadata::default();
    };
    let tag = tagged_file
        .primary_tag()
        .or_else(|| tagged_file.first_tag());
    let Some(tag) = tag else {
        return TrackMetadata::default();
    };

    let clean = |value: Option<std::borrow::Cow<'_, str>>| {
        value
            .map(|value| value.trim().chars().take(MAX_TAG_CHARS).collect::<String>())
            .filter(|value| !value.is_empty())
    };

    TrackMetadata {
        title: clean(tag.title()),
        artist: clean(tag.artist()),
    }
}

/// Callback invoked with the track generation when the current track finishes.
type TrackFinishedHandler = Arc<dyn Fn(u64) + Send + Sync>;

/// Core playback engine combining the queue state machine and an audio backend.
pub struct PlayerEngine<B: AudioBackend> {
    queue: Queue,
    backend: B,
    metadata: TrackMetadata,
    track_generation: u64,
    on_track_finished: Option<TrackFinishedHandler>,
    on_output_error: Option<OutputErrorHandler>,
    output_error_attempts: u32,
}

impl<B: AudioBackend> PlayerEngine<B> {
    pub fn new(mut backend: B) -> Self {
        let queue = Queue::new();
        backend.set_volume(queue.volume());
        Self {
            queue,
            backend,
            metadata: TrackMetadata::default(),
            track_generation: 0,
            on_track_finished: None,
            on_output_error: None,
            output_error_attempts: 0,
        }
    }

    pub fn queue(&self) -> &Queue {
        &self.queue
    }

    /// Registers a handler invoked with the generation of the track that just
    /// finished playing.
    pub fn set_track_finished_handler<F>(&mut self, handler: F)
    where
        F: Fn(u64) + Send + Sync + 'static,
    {
        self.on_track_finished = Some(Arc::new(handler));
    }

    /// Registers a handler invoked by the backend when its output stream fails.
    pub fn set_output_error_handler<F>(&mut self, handler: F)
    where
        F: Fn(u64, String) + Send + Sync + 'static,
    {
        let handler: OutputErrorHandler = Arc::new(handler);
        self.on_output_error = Some(Arc::clone(&handler));
        self.backend
            .set_output_error_handler(Some(Arc::new(move |generation, error| {
                handler(generation, error);
            })));
    }

    /// Handles an output-stream failure for `generation`.
    ///
    /// Tries to reopen the output (restoring position) at most twice per
    /// track; after that playback is stopped instead of reconnect-looping.
    /// Returns `true` if state was handled/changed.
    pub fn output_error(&mut self, generation: u64) -> bool {
        if generation != self.track_generation || self.queue.state() != PlaybackState::Playing {
            return false;
        }
        self.output_error_attempts += 1;
        if self.output_error_attempts > 2 {
            self.stop();
            return true;
        }
        match self.backend.reopen_output() {
            Ok(()) => true,
            Err(err) => {
                eprintln!(
                    "reerd: audio output recovery attempt {}/2 failed: {err}",
                    self.output_error_attempts
                );
                if self.output_error_attempts >= 2 {
                    self.stop();
                }
                true
            }
        }
    }

    /// Identifier of the current track generation. Incremented whenever a new
    /// track is started or playback is stopped so stale finish events can be
    /// ignored.
    pub fn track_generation(&self) -> u64 {
        self.track_generation
    }

    fn finished_callback_for(&self, generation: u64) -> Option<FinishedCallback> {
        self.on_track_finished.as_ref().map(|handler| {
            let handler = Arc::clone(handler);
            Arc::new(move || handler(generation)) as FinishedCallback
        })
    }

    fn invalidate_track(&mut self) {
        self.track_generation = self.track_generation.wrapping_add(1);
    }

    /// Appends a single track to the queue and returns its index.
    ///
    /// Existing non-regular files (FIFOs, sockets, device nodes) are rejected.
    /// Nonexistent paths are still queued, matching the previous behaviour:
    /// they only fail (and are skipped) when playback reaches them.
    pub fn add_path(&mut self, path: PathBuf) -> Result<usize> {
        validate_regular_file(&path)?;
        Ok(self.queue.add(path))
    }

    /// Appends multiple tracks to the queue and returns how many were added.
    pub fn add_paths(&mut self, paths: Vec<PathBuf>) -> Result<usize> {
        for path in &paths {
            validate_regular_file(path)?;
        }
        Ok(self.add_paths_trusted(paths))
    }

    /// Appends paths already validated by the caller (e.g. obtained from
    /// `DirEntry::file_type()` during a directory scan on a client thread),
    /// without stat-ing each file again in the actor.
    pub fn add_paths_trusted(&mut self, paths: Vec<PathBuf>) -> usize {
        let count = paths.len();
        for path in paths {
            self.queue.add(path);
        }
        count
    }

    /// Starts the track at `target` without disturbing the currently playing
    /// track when opening it fails.
    fn play_at(&mut self, target: usize) -> Result<()> {
        if target >= self.queue.len() {
            return Err(Error::IndexOutOfBounds {
                index: target,
                len: self.queue.len(),
            });
        }
        let path = self.queue.tracks()[target].clone();
        let next_generation = self.track_generation.wrapping_add(1);
        let callback = self.finished_callback_for(next_generation);

        // Open the new track first. Backends must leave the running track
        // untouched when this returns an error.
        self.backend.play_file(&path, callback)?;

        self.queue.select(target)?;
        self.track_generation = next_generation;
        self.output_error_attempts = 0;
        self.backend.set_track_generation(next_generation);
        self.metadata = read_track_metadata(&path);
        self.backend.set_volume(self.queue.volume());
        self.queue.set_state(PlaybackState::Playing);
        Ok(())
    }

    /// Starts playback at `index`, or resumes/starts from the current track if `None`.
    pub fn play(&mut self, index: Option<usize>) -> Result<()> {
        if self.queue.is_empty() {
            return Err(Error::QueueEmpty);
        }

        if index.is_none() && self.queue.state() == PlaybackState::Paused {
            return self.resume();
        }

        let target = match index {
            Some(idx) => idx,
            None => self.queue.current_index().unwrap_or(0),
        };

        self.play_at(target)
    }

    fn stop_track_state(&mut self) {
        self.invalidate_track();
        self.output_error_attempts = 0;
        self.backend.set_track_generation(self.track_generation);
        self.backend.stop();
        self.metadata = TrackMetadata::default();
        self.queue.set_state(PlaybackState::Stopped);
    }

    pub fn stop(&mut self) {
        self.stop_track_state();
    }

    pub fn pause(&mut self) {
        if self.queue.state() == PlaybackState::Playing {
            self.backend.pause();
            self.queue.set_state(PlaybackState::Paused);
        }
    }

    pub fn resume(&mut self) -> Result<()> {
        match self.queue.state() {
            PlaybackState::Paused => {
                // Lazily reconnect/switch the output on resume instead of
                // polling it periodically.
                self.backend.refresh_default_output()?;
                self.backend.resume();
                self.queue.set_state(PlaybackState::Playing);
                Ok(())
            }
            PlaybackState::Playing => Ok(()),
            PlaybackState::Stopped => self.play(self.queue.current_index()),
        }
    }

    pub fn toggle(&mut self) -> Result<()> {
        match self.queue.state() {
            PlaybackState::Playing => {
                self.pause();
                Ok(())
            }
            PlaybackState::Paused => self.resume(),
            PlaybackState::Stopped => self.play(None),
        }
    }

    pub fn snapshot(&self) -> StatusSnapshot {
        let state = self.queue.state();
        let (elapsed_ms, duration_ms) =
            if matches!(state, PlaybackState::Playing | PlaybackState::Paused) {
                (
                    self.backend.position().map(duration_millis),
                    self.backend.duration().map(duration_millis),
                )
            } else {
                (None, None)
            };

        StatusSnapshot {
            state,
            volume: self.queue.volume(),
            index: self.queue.current_index(),
            total: self.queue.len(),
            track: self.queue.current_track().map(|p| p.display().to_string()),
            elapsed_ms,
            duration_ms,
            title: self.metadata.title.clone(),
            artist: self.metadata.artist.clone(),
            queue_version: Some(self.queue.version()),
        }
    }

    /// Seeks the current track to `position`.
    pub fn seek(&mut self, position: Duration) -> Result<()> {
        if self.queue.current_track().is_none() {
            return Err(Error::QueueEmpty);
        }
        self.backend.seek(position)
    }

    pub fn next_track(&mut self) -> Result<()> {
        if self.queue.is_empty() {
            return Err(Error::QueueEmpty);
        }

        // Walk with a local cursor so a failed open cannot leave
        // `queue.current` pointing at a broken track while the previous one
        // is still playing. At most `queue.len()` candidates are tried.
        let start = match self.queue.current_index() {
            Some(current) => current.saturating_add(1),
            None => 0,
        };
        if start >= self.queue.len() {
            // Natural end of the queue: clear the current track.
            let _ = self.queue.advance_next();
            self.stop_track_state();
            return Ok(());
        }

        for idx in start..self.queue.len() {
            match self.play_at(idx) {
                Ok(()) => return Ok(()),
                Err(err) => {
                    let path = self.queue.tracks()[idx].display().to_string();
                    eprintln!("reerd: skipping unreadable track '{path}': {err}");
                }
            }
        }

        // All remaining candidates failed to play.
        self.stop_track_state();
        Ok(())
    }

    pub fn prev_track(&mut self) -> Result<()> {
        if self.queue.is_empty() {
            return Err(Error::QueueEmpty);
        }

        // Mirror `next_track`: walk backwards with a local cursor, skipping
        // unreadable tracks, and stop after at most `queue.len()` attempts.
        let mut cursor = match self.queue.current_index() {
            None | Some(0) => 0,
            Some(current) => current - 1,
        };
        loop {
            match self.play_at(cursor) {
                Ok(()) => return Ok(()),
                Err(err) => {
                    let path = self.queue.tracks()[cursor].display().to_string();
                    eprintln!("reerd: skipping unreadable track '{path}': {err}");
                    if cursor == 0 {
                        break;
                    }
                    cursor -= 1;
                }
            }
        }

        self.stop_track_state();
        Ok(())
    }

    /// Advances to the next track when the backend reports that the current
    /// track has finished. Returns `true` if playback state or track changed.
    pub fn track_finished(&mut self) -> bool {
        if self.queue.state() != PlaybackState::Playing {
            return false;
        }
        if self.next_track().is_err() {
            self.stop();
        }
        true
    }

    /// Advances to the next track automatically when the current track finishes.
    /// Returns `true` if playback state or track changed.
    pub fn tick(&mut self) -> bool {
        if self.queue.state() == PlaybackState::Playing && self.backend.is_finished() {
            return self.track_finished();
        }
        false
    }

    /// Reopens the audio output when the system default output device changed.
    /// Returns `true` if playback was moved to a different device.
    pub fn refresh_output(&mut self) -> bool {
        match self.backend.refresh_default_output() {
            Ok(changed) => changed,
            Err(err) => {
                eprintln!("reerd: failed to switch audio output: {err}");
                false
            }
        }
    }

    /// Executes a protocol command and returns a protocol response.
    pub fn execute(&mut self, cmd: Command) -> Response {
        match self.execute_inner(cmd) {
            Ok(resp) => resp,
            Err(err) => Response::err(err.to_string()),
        }
    }

    fn execute_inner(&mut self, cmd: Command) -> Result<Response> {
        match cmd {
            Command::Play(idx) => {
                self.play(idx)?;
                Ok(Response::ok_msg(self.now_playing_summary()))
            }
            Command::Stop => {
                self.stop();
                Ok(Response::ok_msg("stopped"))
            }
            Command::Pause => {
                self.pause();
                Ok(Response::ok_msg("paused"))
            }
            Command::Resume => {
                self.resume()?;
                Ok(Response::ok_msg(self.now_playing_summary()))
            }
            Command::Toggle => {
                self.toggle()?;
                Ok(Response::ok_msg(self.now_playing_summary()))
            }
            Command::NextTrack => {
                self.next_track()?;
                Ok(Response::ok_msg(self.now_playing_summary()))
            }
            Command::PrevTrack => {
                self.prev_track()?;
                Ok(Response::ok_msg(self.now_playing_summary()))
            }
            Command::Seek(secs) => {
                self.seek(Duration::from_secs(secs))?;
                Ok(Response::ok_msg(format!("seek {secs}s")))
            }
            Command::VolumeUp(step) => {
                let vol = self.queue.volume_up(step);
                self.backend.set_volume(vol);
                Ok(Response::ok_msg(format!("volume: {vol}%")))
            }
            Command::VolumeDown(step) => {
                let vol = self.queue.volume_down(step);
                self.backend.set_volume(vol);
                Ok(Response::ok_msg(format!("volume: {vol}%")))
            }
            Command::SetVolume(v) => {
                let vol = self.queue.set_volume(v);
                self.backend.set_volume(vol);
                Ok(Response::ok_msg(format!("volume: {vol}%")))
            }
            Command::Add(path) => {
                let idx = self.add_path(path.clone())?;
                Ok(Response::ok_msg(format!(
                    "added [{idx}] {}",
                    path.display()
                )))
            }
            Command::Insert { index, path } => {
                validate_regular_file(&path)?;
                self.queue.insert(index, path.clone())?;
                Ok(Response::ok_msg(format!(
                    "inserted [{index}] {}",
                    path.display()
                )))
            }
            Command::Remove(index) => {
                let outcome = self.queue.remove(index)?;
                if outcome.was_current {
                    self.invalidate_track();
                    self.backend.stop();
                    self.metadata = TrackMetadata::default();
                }
                Ok(Response::ok_msg(format!(
                    "removed [{index}] {}",
                    outcome.removed_path.display()
                )))
            }
            Command::Clear => {
                self.invalidate_track();
                self.backend.stop();
                self.metadata = TrackMetadata::default();
                self.queue.clear();
                Ok(Response::ok_msg("queue cleared"))
            }
            Command::Shuffle => {
                self.queue.shuffle();
                Ok(Response::ok_msg("queue shuffled"))
            }
            Command::List => {
                let cur = self.queue.current_index();
                let lines = self
                    .queue
                    .tracks()
                    .iter()
                    .enumerate()
                    .map(|(i, p)| {
                        let marker = if cur == Some(i) { ">" } else { " " };
                        format!("{marker} [{i}] {}", p.display())
                    })
                    .collect();
                Ok(Response::ok_lines(lines))
            }
            Command::Status => {
                let track = self
                    .queue
                    .current_track()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "none".into());
                let idx = self
                    .queue
                    .current_index()
                    .map(|i| i.to_string())
                    .unwrap_or_else(|| "-".into());
                Ok(Response::ok_lines(vec![
                    format!("state: {}", self.queue.state().as_str()),
                    format!("volume: {}%", self.queue.volume()),
                    format!("index: {idx}/{}", self.queue.len()),
                    format!("track: {track}"),
                    format!("underruns: {}", self.backend.underruns()),
                ]))
            }
            Command::Subscribe => Ok(Response::ok()),
            Command::Ping => Ok(Response::ok_msg("pong")),
            Command::Shutdown => Ok(Response::ok_msg("shutting down")),
        }
    }

    fn now_playing_summary(&self) -> String {
        match (self.queue.current_index(), self.queue.current_track()) {
            (Some(idx), Some(path)) => {
                format!("{} [{idx}] {}", self.queue.state().as_str(), path.display())
            }
            _ => self.queue.state().as_str().to_string(),
        }
    }
}

fn duration_millis(duration: Duration) -> u64 {
    duration.as_millis().min(u128::from(u64::MAX)) as u64
}

const SUPPORTED_AUDIO_EXTENSIONS: &[&str] = &[
    "mp3", "flac", "wav", "ogg", "oga", "opus", "aac", "m4a", "mp4", "aiff", "aif",
];

/// Rejects paths that exist but are not regular files (FIFOs, sockets,
/// device nodes, directories). Nonexistent paths are allowed here: adding
/// them to the queue is harmless, and opening them for playback reports the
/// real I/O error at that point.
fn validate_regular_file(path: &Path) -> Result<()> {
    match fs::metadata(path) {
        Ok(metadata) if !metadata.is_file() => Err(Error::InvalidArgument(format!(
            "'{}' is not a regular file",
            path.display()
        ))),
        _ => Ok(()),
    }
}

/// Returns `true` if `path` has a supported audio file extension (case-insensitive).
pub fn is_supported_audio_file(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            let lower = ext.to_ascii_lowercase();
            SUPPORTED_AUDIO_EXTENSIONS.contains(&lower.as_str())
        })
}

/// Recursively collects supported audio files in `dir`, sorted by path.
///
/// Unreadable entries and subdirectories are logged and skipped; an error is
/// returned only when the root directory itself cannot be opened.
pub fn collect_audio_files(dir: &Path) -> Result<Vec<PathBuf>> {
    fs::read_dir(dir)?;
    let mut files = Vec::new();
    let mut stack: Vec<PathBuf> = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let entries = match fs::read_dir(&current) {
            Ok(entries) => entries,
            Err(err) => {
                eprintln!(
                    "reerd: warning: skipping unreadable directory '{}': {err}",
                    current.display()
                );
                continue;
            }
        };

        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(err) => {
                    eprintln!(
                        "reerd: warning: skipping unreadable entry in '{}': {err}",
                        current.display()
                    );
                    continue;
                }
            };
            let file_type = match entry.file_type() {
                Ok(file_type) => file_type,
                Err(err) => {
                    eprintln!(
                        "reerd: warning: skipping entry '{}': {err}",
                        entry.path().display()
                    );
                    continue;
                }
            };
            let path = entry.path();
            if file_type.is_dir() {
                stack.push(path);
            } else if (file_type.is_file() || (file_type.is_symlink() && path.is_file()))
                && is_supported_audio_file(&path)
            {
                files.push(path);
            }
        }
    }
    files.sort();
    Ok(files)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::path::PathBuf;

    use super::*;

    #[derive(Default)]
    struct MockBackend {
        played: Vec<PathBuf>,
        attempted: Vec<PathBuf>,
        failing: HashSet<PathBuf>,
        stopped: usize,
        paused: usize,
        resumed: usize,
        volume: u8,
        finished: bool,
        position: Option<Duration>,
        duration: Option<Duration>,
        seeked: Vec<Duration>,
        refreshes: usize,
        refresh_result: bool,
        finished_callback: Option<FinishedCallback>,
        output_error_handler: Option<OutputErrorHandler>,
        current_generation: u64,
        reopen_calls: usize,
        reopen_failing: bool,
        reopened_at: Vec<Duration>,
    }

    impl AudioBackend for MockBackend {
        fn play_file(&mut self, path: &Path, callback: Option<FinishedCallback>) -> Result<()> {
            self.attempted.push(path.to_path_buf());
            if self.failing.contains(path) {
                return Err(Error::Audio(format!("cannot decode '{}'", path.display())));
            }
            self.played.push(path.to_path_buf());
            self.finished_callback = callback;
            self.finished = false;
            self.position = Some(Duration::ZERO);
            self.duration = Some(Duration::from_secs(180));
            Ok(())
        }

        fn stop(&mut self) {
            self.stopped += 1;
            self.finished = true;
            self.position = None;
            self.duration = None;
        }

        fn pause(&mut self) {
            self.paused += 1;
        }

        fn resume(&mut self) {
            self.resumed += 1;
        }

        fn set_volume(&mut self, volume: u8) {
            self.volume = volume;
        }

        fn is_finished(&self) -> bool {
            self.finished
        }

        fn position(&self) -> Option<Duration> {
            self.position
        }

        fn duration(&self) -> Option<Duration> {
            self.duration
        }

        fn seek(&mut self, position: Duration) -> Result<()> {
            self.seeked.push(position);
            self.position = Some(position);
            Ok(())
        }

        fn refresh_default_output(&mut self) -> Result<bool> {
            self.refreshes += 1;
            Ok(self.refresh_result)
        }

        fn set_output_error_handler(&mut self, handler: Option<OutputErrorHandler>) {
            self.output_error_handler = handler;
        }

        fn set_track_generation(&mut self, generation: u64) {
            self.current_generation = generation;
        }

        fn reopen_output(&mut self) -> Result<()> {
            self.reopen_calls += 1;
            if self.reopen_failing {
                return Err(Error::Audio("output reopen failed".into()));
            }
            if let Some(position) = self.position {
                self.reopened_at.push(position);
                self.seeked.push(position);
            }
            Ok(())
        }
    }

    #[test]
    fn engine_playback_lifecycle() {
        let mut engine = PlayerEngine::new(MockBackend::default());
        assert!(matches!(
            engine.execute(Command::Play(None)),
            Response::Err(_)
        ));

        engine.execute(Command::Add(PathBuf::from("/a.mp3")));
        engine.execute(Command::Add(PathBuf::from("/b.mp3")));

        assert!(matches!(
            engine.execute(Command::Play(None)),
            Response::Ok(_)
        ));
        assert_eq!(engine.queue().state(), PlaybackState::Playing);
        assert_eq!(engine.backend.played, vec![PathBuf::from("/a.mp3")]);

        engine.execute(Command::Pause);
        assert_eq!(engine.queue().state(), PlaybackState::Paused);
        assert_eq!(engine.backend.paused, 1);

        engine.execute(Command::Resume);
        assert_eq!(engine.queue().state(), PlaybackState::Playing);
        assert_eq!(engine.backend.resumed, 1);

        engine.execute(Command::NextTrack);
        assert_eq!(engine.queue().current_index(), Some(1));
        assert_eq!(
            engine.backend.played,
            vec![PathBuf::from("/a.mp3"), PathBuf::from("/b.mp3")]
        );

        engine.execute(Command::PrevTrack);
        assert_eq!(engine.queue().current_index(), Some(0));

        engine.execute(Command::VolumeUp(10));
        assert_eq!(engine.queue().volume(), 90);
        assert_eq!(engine.backend.volume, 90);

        engine.execute(Command::VolumeDown(25));
        assert_eq!(engine.queue().volume(), 65);
        assert_eq!(engine.backend.volume, 65);

        engine.execute(Command::Stop);
        assert_eq!(engine.queue().state(), PlaybackState::Stopped);
    }

    #[test]
    fn engine_reports_progress_and_seeks() {
        let mut engine = PlayerEngine::new(MockBackend::default());
        engine.execute(Command::Add(PathBuf::from("/a.mp3")));
        engine.execute(Command::Play(Some(0)));

        let snap = engine.snapshot();
        assert_eq!(snap.elapsed_ms, Some(0));
        assert_eq!(snap.duration_ms, Some(180_000));

        let response = engine.execute(Command::Seek(42));
        assert_eq!(response, Response::ok_msg("seek 42s"));
        assert_eq!(engine.backend.seeked, vec![Duration::from_secs(42)]);
        assert_eq!(engine.snapshot().elapsed_ms, Some(42_000));

        engine.execute(Command::Stop);
        let stopped = engine.snapshot();
        assert_eq!(stopped.elapsed_ms, None);
        assert_eq!(stopped.duration_ms, None);
    }

    #[test]
    fn seek_with_empty_queue_fails() {
        let mut engine = PlayerEngine::new(MockBackend::default());
        assert!(matches!(
            engine.execute(Command::Seek(10)),
            Response::Err(_)
        ));
    }

    #[test]
    fn engine_auto_advances_on_tick() {
        let mut engine = PlayerEngine::new(MockBackend::default());
        engine.execute(Command::Add(PathBuf::from("/1.flac")));
        engine.execute(Command::Add(PathBuf::from("/2.flac")));
        engine.execute(Command::Play(Some(0)));

        engine.backend.finished = true;
        engine.tick();
        assert_eq!(engine.queue().current_index(), Some(1));
        assert_eq!(engine.queue().state(), PlaybackState::Playing);

        engine.backend.finished = true;
        engine.tick();
        assert_eq!(engine.queue().current_index(), None);
        assert_eq!(engine.queue().state(), PlaybackState::Stopped);
    }

    #[test]
    fn next_track_skips_unreadable_tracks() {
        let mut engine = PlayerEngine::new(MockBackend::default());
        let ok1 = PathBuf::from("/ok1.flac");
        let broken = PathBuf::from("/broken.flac");
        let ok2 = PathBuf::from("/ok2.flac");
        engine.execute(Command::Add(ok1.clone()));
        engine.execute(Command::Add(broken.clone()));
        engine.execute(Command::Add(ok2.clone()));
        engine.backend.failing.insert(broken.clone());

        engine.execute(Command::Play(Some(0)));
        engine.backend.finished = true;
        assert!(engine.tick());

        assert_eq!(engine.queue().current_index(), Some(2));
        assert_eq!(engine.queue().state(), PlaybackState::Playing);
        assert_eq!(engine.backend.played, vec![ok1, ok2.clone()]);
        assert!(engine.backend.attempted.contains(&broken));
        assert_eq!(engine.backend.attempted.last(), Some(&ok2));
    }

    #[test]
    fn stops_after_all_tracks_are_unreadable() {
        let mut engine = PlayerEngine::new(MockBackend::default());
        let broken: Vec<PathBuf> = (0..4)
            .map(|i| PathBuf::from(format!("/broken{i}.mp3")))
            .collect();
        for path in &broken {
            engine.execute(Command::Add(path.clone()));
        }
        engine.backend.failing.extend(broken.iter().cloned());

        engine.next_track().unwrap();
        assert_eq!(engine.queue().state(), PlaybackState::Stopped);
        assert_eq!(engine.backend.attempted.len(), broken.len());
        assert!(engine.backend.played.is_empty());
    }

    #[test]
    fn play_broken_track_preserves_running_state() {
        let mut engine = PlayerEngine::new(MockBackend::default());
        let (tx, rx) = std::sync::mpsc::channel();
        engine.set_track_finished_handler(move |generation| {
            let _ = tx.send(generation);
        });
        let ok1 = PathBuf::from("/ok1.flac");
        let broken = PathBuf::from("/broken.flac");
        let ok2 = PathBuf::from("/ok2.flac");
        engine.execute(Command::Add(ok1.clone()));
        engine.execute(Command::Add(broken.clone()));
        engine.execute(Command::Add(ok2.clone()));
        engine.backend.failing.insert(broken.clone());

        engine.execute(Command::Play(Some(0)));
        let generation = engine.track_generation();
        let callback = engine.backend.finished_callback.clone().unwrap();

        // A failed explicit play must not disturb the running track.
        assert!(matches!(
            engine.execute(Command::Play(Some(1))),
            Response::Err(_)
        ));
        assert_eq!(engine.queue().current_index(), Some(0));
        assert_eq!(engine.queue().state(), PlaybackState::Playing);
        assert_eq!(engine.track_generation(), generation);
        assert_eq!(engine.snapshot().track.as_deref(), Some("/ok1.flac"));
        assert_eq!(engine.backend.played, vec![ok1.clone()]);

        // The still-valid finish event for the running track then advances,
        // skipping the broken track.
        callback();
        assert_eq!(rx.recv().unwrap(), generation);
        assert!(engine.track_finished());
        assert_eq!(engine.queue().current_index(), Some(2));
        assert_eq!(engine.queue().state(), PlaybackState::Playing);
        assert_eq!(engine.backend.played, vec![ok1, ok2]);
    }

    #[test]
    fn prev_track_skips_broken_files_and_stops_if_all_broken() {
        let mut engine = PlayerEngine::new(MockBackend::default());
        let ok0 = PathBuf::from("/ok0.flac");
        let broken = PathBuf::from("/broken.flac");
        let ok2 = PathBuf::from("/ok2.flac");
        engine.execute(Command::Add(ok0.clone()));
        engine.execute(Command::Add(broken.clone()));
        engine.execute(Command::Add(ok2.clone()));
        engine.backend.failing.insert(broken.clone());

        engine.execute(Command::Play(Some(2)));
        engine.prev_track().unwrap();
        assert_eq!(engine.queue().current_index(), Some(0));
        assert_eq!(engine.queue().state(), PlaybackState::Playing);
        assert_eq!(engine.backend.played.last(), Some(&ok0));

        let mut all_broken = PlayerEngine::new(MockBackend::default());
        let bad0 = PathBuf::from("/bad0.mp3");
        let bad1 = PathBuf::from("/bad1.mp3");
        all_broken.execute(Command::Add(bad0.clone()));
        all_broken.execute(Command::Add(bad1.clone()));
        all_broken.backend.failing.extend([bad0, bad1]);
        all_broken.prev_track().unwrap();
        assert_eq!(all_broken.queue().state(), PlaybackState::Stopped);
        assert!(all_broken.backend.attempted.len() <= all_broken.queue().len());
    }

    #[cfg(unix)]
    #[test]
    fn add_rejects_non_regular_files() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let fifo =
            std::env::temp_dir().join(format!("reer-fifo-test-{}-{nanos}", std::process::id()));
        let created = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(created.success());
        assert!(!fs::metadata(&fifo).unwrap().is_file());

        let mut engine = PlayerEngine::new(MockBackend::default());
        let response = engine.execute(Command::Add(fifo.clone()));
        assert!(matches!(response, Response::Err(_)), "{response:?}");
        assert!(engine.queue().is_empty());
        assert!(engine.add_path(fifo.clone()).is_err());
        assert!(engine.queue().is_empty());

        fs::remove_file(&fifo).unwrap();
    }

    #[test]
    fn track_finished_callback_receives_current_generation() {
        let mut engine = PlayerEngine::new(MockBackend::default());
        let (tx, rx) = std::sync::mpsc::channel();
        engine.set_track_finished_handler(move |generation| {
            let _ = tx.send(generation);
        });
        engine.execute(Command::Add(PathBuf::from("/1.flac")));
        engine.execute(Command::Add(PathBuf::from("/2.flac")));

        engine.execute(Command::Play(Some(0)));
        let first_generation = engine.track_generation();
        let callback = engine.backend.finished_callback.clone().unwrap();
        callback();
        assert_eq!(rx.recv().unwrap(), first_generation);

        engine.execute(Command::NextTrack);
        let second_generation = engine.track_generation();
        assert_ne!(first_generation, second_generation);
        let callback = engine.backend.finished_callback.clone().unwrap();
        callback();
        assert_eq!(rx.recv().unwrap(), second_generation);
    }

    #[test]
    fn output_error_recovers_then_stops_after_retry_limit() {
        let mut engine = PlayerEngine::new(MockBackend::default());
        engine.execute(Command::Add(PathBuf::from("/1.mp3")));
        engine.execute(Command::Play(Some(0)));
        engine.backend.position = Some(Duration::from_secs(15));
        let generation = engine.track_generation();
        assert_eq!(engine.backend.current_generation, generation);

        // Successful recovery: position restored, still playing.
        assert!(engine.output_error(generation));
        assert_eq!(engine.queue().state(), PlaybackState::Playing);
        assert_eq!(engine.backend.reopen_calls, 1);
        assert_eq!(engine.backend.reopened_at, vec![Duration::from_secs(15)]);

        // Stale generation is ignored.
        assert!(!engine.output_error(generation + 99));
        assert_eq!(engine.backend.reopen_calls, 1);

        // Second attempt fails: retry limit reached, playback stops.
        engine.backend.reopen_failing = true;
        assert!(engine.output_error(generation));
        assert_eq!(engine.backend.reopen_calls, 2);
        assert_eq!(engine.queue().state(), PlaybackState::Stopped);
    }

    #[test]
    fn engine_refreshes_audio_output() {
        let backend = MockBackend {
            refresh_result: true,
            ..Default::default()
        };
        let mut engine = PlayerEngine::new(backend);

        assert!(engine.refresh_output());
        assert_eq!(engine.backend.refreshes, 1);
    }

    #[test]
    fn removing_current_track_stops_backend() {
        let mut engine = PlayerEngine::new(MockBackend::default());
        engine.execute(Command::Add(PathBuf::from("/1.mp3")));
        engine.execute(Command::Play(Some(0)));

        engine.execute(Command::Remove(0));
        assert_eq!(engine.backend.stopped, 1);
        assert_eq!(engine.queue().state(), PlaybackState::Stopped);
        assert!(engine.queue().is_empty());
    }

    #[test]
    fn clear_stops_backend_and_resets_queue() {
        let mut engine = PlayerEngine::new(MockBackend::default());
        engine.execute(Command::Add(PathBuf::from("/1.mp3")));
        engine.execute(Command::Play(Some(0)));
        engine.execute(Command::Clear);
        assert_eq!(engine.backend.stopped, 1);
        assert_eq!(engine.queue().state(), PlaybackState::Stopped);
        assert!(engine.queue().is_empty());
    }

    #[test]
    fn toggle_cycles_stopped_playing_paused() {
        let mut engine = PlayerEngine::new(MockBackend::default());
        engine.execute(Command::Add(PathBuf::from("/1.mp3")));
        engine.execute(Command::Toggle);
        assert_eq!(engine.queue().state(), PlaybackState::Playing);
        engine.execute(Command::Toggle);
        assert_eq!(engine.queue().state(), PlaybackState::Paused);
        engine.execute(Command::Toggle);
        assert_eq!(engine.queue().state(), PlaybackState::Playing);
    }

    #[test]
    fn add_directory_recursively_collects_supported_audio_sorted() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("reer-dir-test-{}-{nanos}", std::process::id()));
        let sub = root.join("nested");
        fs::create_dir_all(&sub).unwrap();

        let f_mp3 = root.join("01_song.MP3");
        let f_wav = root.join("02_track.wav");
        let f_txt = root.join("cover.txt");
        let f_flac = sub.join("03_album.flac");
        let f_opus = sub.join("04_voice.opus");
        for f in [&f_mp3, &f_wav, &f_txt, &f_flac, &f_opus] {
            fs::write(f, b"dummy").unwrap();
        }

        let files = collect_audio_files(&root).unwrap();
        assert_eq!(files, vec![f_mp3, f_wav, f_flac, f_opus]);

        let mut engine = PlayerEngine::new(MockBackend::default());
        assert_eq!(engine.add_paths(files).unwrap(), 4);
        assert_eq!(
            engine.queue().tracks(),
            &[
                root.join("01_song.MP3"),
                root.join("02_track.wav"),
                sub.join("03_album.flac"),
                sub.join("04_voice.opus")
            ]
        );

        let empty_dir = root.join("empty");
        fs::create_dir_all(&empty_dir).unwrap();
        assert!(collect_audio_files(&empty_dir).unwrap().is_empty());

        fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn collect_audio_files_skips_unreadable_subdir() {
        use std::os::unix::fs::PermissionsExt;

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("reer-locked-test-{}-{nanos}", std::process::id()));
        let good_dir = root.join("good");
        let locked_dir = root.join("locked");
        fs::create_dir_all(&good_dir).unwrap();
        fs::create_dir_all(&locked_dir).unwrap();
        let good = good_dir.join("a.mp3");
        let locked_file = locked_dir.join("b.mp3");
        fs::write(&good, b"dummy").unwrap();
        fs::write(&locked_file, b"dummy").unwrap();

        fs::set_permissions(&locked_dir, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read_dir(&locked_dir).is_ok() {
            // Running as root (or another privileged user): permissions do
            // not restrict reads, so there is nothing meaningful to skip.
            fs::set_permissions(&locked_dir, fs::Permissions::from_mode(0o755)).unwrap();
            fs::remove_dir_all(&root).unwrap();
            return;
        }

        let files = collect_audio_files(&root).unwrap();
        fs::set_permissions(&locked_dir, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(files, vec![good]);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn collect_audio_files_iterative_handles_deep_directory_tree() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let mut deep =
            std::env::temp_dir().join(format!("reer-deep-test-{}-{nanos}", std::process::id()));
        for level in 0..60 {
            deep = deep.join(format!("level{level}"));
        }
        fs::create_dir_all(&deep).unwrap();
        let leaf = deep.join("leaf.mp3");
        fs::write(&leaf, b"dummy").unwrap();

        let root = deep.ancestors().nth(60).unwrap().to_path_buf();
        let files = collect_audio_files(&root).unwrap();
        assert_eq!(files, vec![leaf]);

        fs::remove_dir_all(&root).unwrap();
    }
}
