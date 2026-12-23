use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::time::Duration;

use lofty::prelude::*;
use rodio::cpal::traits::{DeviceTrait, HostTrait};
use rodio::{Decoder, DeviceSinkBuilder, MixerDeviceSink, Player, Source};

use reer_core::error::{Error, Result};
use reer_core::protocol::{Command, Response};
use reer_core::queue::{PlaybackState, Queue};
use reer_core::status::StatusSnapshot;

/// Abstraction over audio output so the engine can be tested without hardware.
pub trait AudioBackend: Send {
    fn play_file(&mut self, path: &Path) -> Result<()>;
    fn stop(&mut self);
    fn pause(&mut self);
    fn resume(&mut self);
    fn set_volume(&mut self, volume: u8);
    fn is_finished(&self) -> bool;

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
}

/// Returns a stable identifier of the current system default output device.
///
/// With CPAL's PulseAudio backend (enabled in `Cargo.toml`) this is the name of
/// the current default sink, so it changes when headphones are plugged in or
/// the user selects another output in the system sound settings.
fn default_output_id() -> Option<String> {
    rodio::cpal::default_host()
        .default_output_device()
        .and_then(|device| device.id().ok())
        .map(|id| id.to_string())
}

/// Opens a fresh stream on the current default output device.
fn open_default_output() -> Result<(MixerDeviceSink, Player, Option<String>)> {
    let mut sink_handle = DeviceSinkBuilder::open_default_sink()
        .map_err(|e| Error::Audio(format!("failed to open default audio device: {e}")))?;
    // Keep the audio stream alive for the lifetime of the backend.
    sink_handle.log_on_drop(false);
    let player = Player::connect_new(sink_handle.mixer());
    Ok((sink_handle, player, default_output_id()))
}

/// Default audio backend powered by `rodio`.
pub struct RodioBackend {
    // Dropping the sink stops the stream, so it must outlive `player`.
    sink_handle: MixerDeviceSink,
    player: Player,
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
        let (sink_handle, player, output_id) = open_default_output()?;
        let volume = Queue::DEFAULT_VOLUME;
        player.set_volume(f32::from(volume) / 100.0);
        Ok(Self {
            sink_handle,
            player,
            duration: None,
            track: None,
            volume,
            output_id,
        })
    }
}

impl AudioBackend for RodioBackend {
    fn play_file(&mut self, path: &Path) -> Result<()> {
        let file = File::open(path)
            .map_err(|e| Error::Audio(format!("cannot open '{}': {e}", path.display())))?;
        let source = Decoder::try_from(file)
            .map_err(|e| Error::Audio(format!("cannot decode '{}': {e}", path.display())))?;
        let duration = source.total_duration();

        self.player.stop();
        self.player.append(source);
        self.player.play();
        self.duration = duration;
        self.track = Some(path.to_path_buf());
        Ok(())
    }

    fn stop(&mut self) {
        self.player.stop();
        self.duration = None;
        self.track = None;
    }

    fn pause(&mut self) {
        self.player.pause();
    }

    fn resume(&mut self) {
        self.player.play();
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
        self.duration.map(|_| self.player.get_pos())
    }

    fn duration(&self) -> Option<Duration> {
        self.duration
    }

    fn seek(&mut self, position: Duration) -> Result<()> {
        if self.duration.is_none() {
            return Err(Error::Audio("no track loaded".into()));
        }
        self.player
            .try_seek(position)
            .map_err(|e| Error::Audio(format!("seek failed: {e}")))
    }

    fn refresh_default_output(&mut self) -> Result<bool> {
        let Some(new_id) = default_output_id() else {
            return Ok(false);
        };
        if self.output_id.as_deref() == Some(new_id.as_str()) {
            return Ok(false);
        }

        // Snapshot playback state so the switch is transparent to the user.
        let track = self.track.clone();
        let duration = self.duration;
        let volume = self.volume;
        let position = track.as_ref().map(|_| self.player.get_pos());
        let was_paused = self.player.is_paused();

        let (sink_handle, player, output_id) = open_default_output()?;
        let mut player = player;
        player.set_volume(f32::from(volume) / 100.0);

        if let Some(path) = &track {
            let file = File::open(path)
                .map_err(|e| Error::Audio(format!("cannot open '{}': {e}", path.display())))?;
            let source = Decoder::try_from(file)
                .map_err(|e| Error::Audio(format!("cannot decode '{}': {e}", path.display())))?;
            player.append(source);
            player.play();
            if let Some(position) = position
                && position > Duration::ZERO
            {
                player
                    .try_seek(position)
                    .map_err(|e| Error::Audio(format!("seek after output switch failed: {e}")))?;
            }
            if was_paused {
                player.pause();
            }
        }

        // Dropping the old sink stops the old stream; `player` is moved over
        // at the same time so no stale handles remain.
        self.sink_handle = sink_handle;
        self.player = player;
        self.duration = duration;
        self.output_id = output_id;
        Ok(true)
    }
}

/// Title/artist tags of the currently loaded track.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct TrackMetadata {
    title: Option<String>,
    artist: Option<String>,
}

/// Reads common tags from `path`, returning empty metadata on any error.
fn read_track_metadata(path: &Path) -> TrackMetadata {
    let Ok(tagged_file) = lofty::read_from_path(path) else {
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
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    };

    TrackMetadata {
        title: clean(tag.title()),
        artist: clean(tag.artist()),
    }
}

/// Core playback engine combining the queue state machine and an audio backend.
pub struct PlayerEngine<B: AudioBackend> {
    queue: Queue,
    backend: B,
    metadata: TrackMetadata,
}

impl<B: AudioBackend> PlayerEngine<B> {
    pub fn new(mut backend: B) -> Self {
        let queue = Queue::new();
        backend.set_volume(queue.volume());
        Self {
            queue,
            backend,
            metadata: TrackMetadata::default(),
        }
    }

    pub fn queue(&self) -> &Queue {
        &self.queue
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

        let path = self.queue.select(target)?.clone();
        self.backend.play_file(&path)?;
        self.metadata = read_track_metadata(&path);
        self.backend.set_volume(self.queue.volume());
        self.queue.set_state(PlaybackState::Playing);
        Ok(())
    }

    pub fn stop(&mut self) {
        self.backend.stop();
        self.metadata = TrackMetadata::default();
        self.queue.set_state(PlaybackState::Stopped);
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
        match self.queue.advance_next()? {
            Some(idx) => self.play(Some(idx)),
            None => {
                self.backend.stop();
                self.metadata = TrackMetadata::default();
                Ok(())
            }
        }
    }

    pub fn prev_track(&mut self) -> Result<()> {
        let idx = self.queue.move_prev()?;
        self.play(Some(idx))
    }

    /// Advances to the next track automatically when the current track finishes.
    /// Returns `true` if playback state or track changed.
    pub fn tick(&mut self) -> bool {
        if self.queue.state() == PlaybackState::Playing && self.backend.is_finished() {
            if self.next_track().is_err() {
                self.stop();
            }
            return true;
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
                if path.is_dir() {
                    let files = collect_audio_files(&path)?;
                    if files.is_empty() {
                        return Err(Error::InvalidArgument(format!(
                            "no supported audio files found in '{}'",
                            path.display()
                        )));
                    }
                    let count = files.len();
                    for file in files {
                        self.queue.add(file);
                    }
                    Ok(Response::ok_msg(format!(
                        "added {count} track(s) from {}",
                        path.display()
                    )))
                } else {
                    let idx = self.queue.add(path.clone());
                    Ok(Response::ok_msg(format!(
                        "added [{idx}] {}",
                        path.display()
                    )))
                }
            }
            Command::Insert { index, path } => {
                self.queue.insert(index, path.clone())?;
                Ok(Response::ok_msg(format!(
                    "inserted [{index}] {}",
                    path.display()
                )))
            }
            Command::Remove(index) => {
                let outcome = self.queue.remove(index)?;
                if outcome.was_current {
                    self.backend.stop();
                    self.metadata = TrackMetadata::default();
                }
                Ok(Response::ok_msg(format!(
                    "removed [{index}] {}",
                    outcome.removed_path.display()
                )))
            }
            Command::Clear => {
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
pub fn collect_audio_files(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    collect_dir_recursive(dir, &mut files)?;
    files.sort();
    Ok(files)
}

fn collect_dir_recursive(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let path = entry.path();
        if file_type.is_dir() {
            collect_dir_recursive(&path, out)?;
        } else if (file_type.is_file() || (file_type.is_symlink() && path.is_file()))
            && is_supported_audio_file(&path)
        {
            out.push(path);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    #[derive(Default)]
    struct MockBackend {
        played: Vec<PathBuf>,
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
    }

    impl AudioBackend for MockBackend {
        fn play_file(&mut self, path: &Path) -> Result<()> {
            self.played.push(path.to_path_buf());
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
    fn engine_refreshes_audio_output() {
        let mut backend = MockBackend::default();
        backend.refresh_result = true;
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

        let mut engine = PlayerEngine::new(MockBackend::default());
        let resp = engine.execute(Command::Add(root.clone()));
        assert_eq!(
            resp,
            Response::ok_msg(format!("added 4 track(s) from {}", root.display()))
        );
        assert_eq!(engine.queue().tracks(), &[f_mp3, f_wav, f_flac, f_opus]);

        let empty_dir = root.join("empty");
        fs::create_dir_all(&empty_dir).unwrap();
        assert!(matches!(
            engine.execute(Command::Add(empty_dir)),
            Response::Err(_)
        ));

        fs::remove_dir_all(&root).unwrap();
    }
}
