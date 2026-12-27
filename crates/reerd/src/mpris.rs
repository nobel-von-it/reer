//! MPRIS (`org.mpris.MediaPlayer2`) D-Bus service.
//!
//! Desktop shells such as Noctalia expose their media controls through MPRIS.
//! `reerd` owns the playback state, so it publishes a read/write MPRIS view of
//! the running player engine and translates MPRIS method calls back into
//! protocol [`Command`]s.
//!
//! The service is best-effort: when no session bus is available (CI, headless
//! machines) the daemon keeps working and the MPRIS thread simply exits.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use reer_core::protocol::Command;
use reer_core::queue::PlaybackState;
use reer_core::status::StatusSnapshot;
use zbus::blocking::Connection;
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};

/// Well-known bus name used for MPRIS discovery.
pub const BUS_NAME: &str = "org.mpris.MediaPlayer2.reer";

/// Standard MPRIS object path shared by the root and player interfaces.
pub const OBJECT_PATH: &str = "/org/mpris/MediaPlayer2";

const PLAYER_INTERFACE: &str = "org.mpris.MediaPlayer2.Player";
const NO_TRACK_PATH: &str = "/org/mpris/MediaPlayer2/TrackList/NoTrack";

/// Playback operations the MPRIS interfaces need from the daemon.
pub trait MprisController: Send + Sync + 'static {
    fn snapshot(&self) -> StatusSnapshot;
    /// Stores the newest snapshot pushed by the daemon actor.
    ///
    /// Controllers that read live state (rather than a cache) can ignore this.
    fn set_snapshot(&self, _snapshot: StatusSnapshot) {}
    fn execute(&self, command: Command) -> Result<(), String>;
    fn seek_to(&self, position: Duration) -> Result<(), String>;
}

pub(crate) fn empty_snapshot() -> StatusSnapshot {
    StatusSnapshot {
        state: PlaybackState::Stopped,
        volume: 0,
        index: None,
        total: 0,
        track: None,
        elapsed_ms: None,
        duration_ms: None,
        title: None,
        artist: None,
        queue_version: None,
    }
}

/// Starts the MPRIS service on a dedicated thread.
///
/// Snapshots arrive on `snapshots` (pushed by the daemon actor on real state
/// changes); the thread blocks on that channel while idle. It exits when the
/// channel closes or `running` becomes `false`. Connection or
/// name-registration failures are logged and do not stop the daemon. Returns
/// `None` if the thread could not be spawned.
pub fn spawn<C>(
    controller: C,
    snapshots: Receiver<StatusSnapshot>,
    running: Arc<AtomicBool>,
) -> Option<JoinHandle<()>>
where
    C: MprisController,
{
    let controller: Arc<dyn MprisController> = Arc::new(controller);
    match thread::Builder::new()
        .name("reer-mpris".into())
        .spawn(move || {
            if let Err(err) = serve(controller, snapshots, &running) {
                eprintln!("reerd: MPRIS service unavailable: {err}");
            }
        }) {
        Ok(handle) => Some(handle),
        Err(err) => {
            eprintln!("reerd: failed to spawn MPRIS thread: {err}");
            None
        }
    }
}

fn serve(
    controller: Arc<dyn MprisController>,
    snapshots: Receiver<StatusSnapshot>,
    running: &AtomicBool,
) -> zbus::Result<()> {
    let connection = Connection::session()?;

    let root = MediaPlayer2;
    let player = MediaPlayer2Player {
        controller: Arc::clone(&controller),
    };
    connection.object_server().at(OBJECT_PATH, root)?;
    connection.object_server().at(OBJECT_PATH, player)?;
    connection.request_name(BUS_NAME)?;

    let mut previous: Option<MediaState> = None;
    while running.load(Ordering::Relaxed) {
        let Ok(snapshot) = snapshots.recv() else {
            break;
        };
        controller.set_snapshot(snapshot.clone());
        let state = MediaState::from(&snapshot);
        if previous.as_ref() != Some(&state) {
            if previous.is_some()
                && let Err(err) = emit_properties_changed(&connection, &snapshot)
            {
                eprintln!("reerd: failed to emit MPRIS PropertiesChanged: {err}");
            }
            previous = Some(state);
        }
    }

    Ok(())
}

/// Snapshot fields that should trigger a `PropertiesChanged` signal.
///
/// Playback position deliberately changes constantly and is intentionally
/// excluded: MPRIS clients query `Position` on demand instead.
#[derive(Debug, Clone, PartialEq, Eq)]
struct MediaState {
    state: PlaybackState,
    volume: u8,
    index: Option<usize>,
    total: usize,
    track: Option<String>,
    title: Option<String>,
    artist: Option<String>,
    duration_ms: Option<u64>,
}

impl From<&StatusSnapshot> for MediaState {
    fn from(snapshot: &StatusSnapshot) -> Self {
        Self {
            state: snapshot.state,
            volume: snapshot.volume,
            index: snapshot.index,
            total: snapshot.total,
            track: snapshot.track.clone(),
            title: snapshot.title.clone(),
            artist: snapshot.artist.clone(),
            duration_ms: snapshot.duration_ms,
        }
    }
}

fn emit_properties_changed(connection: &Connection, snapshot: &StatusSnapshot) -> zbus::Result<()> {
    let mut changed: HashMap<&'static str, Value<'static>> = HashMap::new();
    changed.insert(
        "PlaybackStatus",
        Value::from(playback_status(snapshot.state)),
    );
    changed.insert("Metadata", Value::from(build_metadata(snapshot)));
    changed.insert("Volume", Value::from(volume(snapshot)));
    changed.insert("CanPlay", Value::from(can_play(snapshot)));
    changed.insert("CanPause", Value::from(can_pause(snapshot)));
    changed.insert("CanGoNext", Value::from(can_go_next(snapshot)));
    changed.insert("CanGoPrevious", Value::from(can_go_previous(snapshot)));
    changed.insert("CanSeek", Value::from(can_seek(snapshot)));

    let body = (PLAYER_INTERFACE, changed, Vec::<&str>::new());
    connection.emit_signal(
        None::<&str>,
        OBJECT_PATH,
        "org.freedesktop.DBus.Properties",
        "PropertiesChanged",
        &body,
    )
}

fn playback_status(state: PlaybackState) -> &'static str {
    match state {
        PlaybackState::Playing => "Playing",
        PlaybackState::Paused => "Paused",
        PlaybackState::Stopped => "Stopped",
    }
}

fn volume(snapshot: &StatusSnapshot) -> f64 {
    f64::from(snapshot.volume) / 100.0
}

fn can_play(snapshot: &StatusSnapshot) -> bool {
    snapshot.track.is_some() || snapshot.total > 0
}

fn can_pause(snapshot: &StatusSnapshot) -> bool {
    snapshot.state == PlaybackState::Playing
}

fn can_go_next(snapshot: &StatusSnapshot) -> bool {
    snapshot.total > 0 && snapshot.index.is_some_and(|idx| idx + 1 < snapshot.total)
}

fn can_go_previous(snapshot: &StatusSnapshot) -> bool {
    snapshot.total > 0
}

fn can_seek(snapshot: &StatusSnapshot) -> bool {
    snapshot.track.is_some()
        && snapshot.duration_ms.is_some()
        && matches!(
            snapshot.state,
            PlaybackState::Playing | PlaybackState::Paused
        )
}

fn current_track_id(snapshot: &StatusSnapshot) -> OwnedObjectPath {
    match (snapshot.track.is_some(), snapshot.index) {
        (true, Some(index)) => OwnedObjectPath::try_from(format!("/org/reer/track/{index}"))
            .unwrap_or_else(|_| no_track_id()),
        _ => no_track_id(),
    }
}

fn no_track_id() -> OwnedObjectPath {
    match OwnedObjectPath::try_from(NO_TRACK_PATH) {
        Ok(path) => path,
        Err(err) => {
            eprintln!("reerd: invalid built-in MPRIS track path: {err}");
            OwnedObjectPath::default()
        }
    }
}

fn build_metadata(snapshot: &StatusSnapshot) -> HashMap<String, OwnedValue> {
    let mut metadata = HashMap::new();
    let track_id = current_track_id(snapshot);
    metadata.insert(
        "mpris:trackid".to_string(),
        OwnedValue::from(ObjectPath::from(track_id)),
    );

    if let Some(title) = track_title(snapshot) {
        metadata.insert("xesam:title".to_string(), owned_string(title));
    }

    let artists = snapshot
        .artist
        .as_deref()
        .map(str::trim)
        .filter(|artist| !artist.is_empty())
        .map(|artist| vec![artist.to_string()])
        .unwrap_or_default();
    metadata.insert("xesam:artist".to_string(), owned_string_array(artists));

    if let Some(duration_ms) = snapshot.duration_ms {
        let length_us = duration_ms.saturating_mul(1_000);
        metadata.insert(
            "mpris:length".to_string(),
            OwnedValue::from(i64::try_from(length_us).unwrap_or(i64::MAX)),
        );
    }

    if let Some(track) = snapshot.track.as_deref() {
        metadata.insert("xesam:url".to_string(), owned_string(file_url(track)));
    }

    metadata
}

fn track_title(snapshot: &StatusSnapshot) -> Option<String> {
    snapshot
        .title
        .as_deref()
        .map(str::trim)
        .filter(|title| !title.is_empty())
        .map(str::to_string)
        .or_else(|| {
            snapshot
                .track
                .as_deref()
                .and_then(|track| Path::new(track).file_stem())
                .and_then(|stem| stem.to_str())
                .map(str::to_string)
        })
}

fn owned_string(value: String) -> OwnedValue {
    match OwnedValue::try_from(Value::from(value)) {
        Ok(value) => value,
        Err(err) => {
            eprintln!("reerd: failed to convert MPRIS string value: {err}");
            OwnedValue::from(0i32)
        }
    }
}

fn owned_string_array(values: Vec<String>) -> OwnedValue {
    match OwnedValue::try_from(Value::from(values)) {
        Ok(value) => value,
        Err(err) => {
            eprintln!("reerd: failed to convert MPRIS string array value: {err}");
            OwnedValue::from(0i32)
        }
    }
}

/// Converts a filesystem path to a `file://` URI.
fn file_url(path: &str) -> String {
    let mut url = String::with_capacity(path.len() + 7);
    url.push_str("file://");
    for byte in path.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'_' | b'.' | b'~' => {
                url.push(char::from(byte));
            }
            _ => {
                use std::fmt::Write as _;
                let _ = write!(url, "%{byte:02X}");
            }
        }
    }
    url
}

struct MediaPlayer2;

#[zbus::interface(name = "org.mpris.MediaPlayer2")]
impl MediaPlayer2 {
    #[zbus(property)]
    fn identity(&self) -> String {
        "reer".to_string()
    }

    #[zbus(property)]
    fn desktop_entry(&self) -> String {
        "reer".to_string()
    }

    #[zbus(property)]
    fn supported_uri_schemes(&self) -> Vec<String> {
        Vec::new()
    }

    #[zbus(property)]
    fn supported_mime_types(&self) -> Vec<String> {
        Vec::new()
    }

    #[zbus(property)]
    fn can_quit(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn can_raise(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn has_track_list(&self) -> bool {
        false
    }

    fn raise(&self) -> zbus::fdo::Result<()> {
        Err(zbus::fdo::Error::NotSupported(
            "reer has no window to raise".to_string(),
        ))
    }

    fn quit(&self) -> zbus::fdo::Result<()> {
        Err(zbus::fdo::Error::NotSupported(
            "use `reer shutdown` to stop the daemon".to_string(),
        ))
    }
}

struct MediaPlayer2Player {
    controller: Arc<dyn MprisController>,
}

#[zbus::interface(name = "org.mpris.MediaPlayer2.Player")]
impl MediaPlayer2Player {
    fn next(&self) -> zbus::fdo::Result<()> {
        self.command(Command::NextTrack)
    }

    fn previous(&self) -> zbus::fdo::Result<()> {
        self.command(Command::PrevTrack)
    }

    fn pause(&self) -> zbus::fdo::Result<()> {
        self.command(Command::Pause)
    }

    fn play_pause(&self) -> zbus::fdo::Result<()> {
        self.command(Command::Toggle)
    }

    fn stop(&self) -> zbus::fdo::Result<()> {
        self.command(Command::Stop)
    }

    fn play(&self) -> zbus::fdo::Result<()> {
        self.command(Command::Resume)
    }

    fn seek(&self, offset: i64) -> zbus::fdo::Result<()> {
        let snapshot = self.controller.snapshot();
        let current_us = snapshot.elapsed_ms.unwrap_or(0).saturating_mul(1_000);
        let target_us = clamp_position(
            i64::try_from(current_us).unwrap_or(i64::MAX),
            offset,
            &snapshot,
        );
        self.controller
            .seek_to(Duration::from_micros(target_us))
            .map_err(zbus::fdo::Error::Failed)
    }

    fn set_position(&self, track_id: OwnedObjectPath, position: i64) -> zbus::fdo::Result<()> {
        let snapshot = self.controller.snapshot();
        let expected = current_track_id(&snapshot);
        if track_id.as_str() != expected.as_str() {
            return Err(zbus::fdo::Error::InvalidArgs(format!(
                "unknown track id '{}'",
                track_id.as_str()
            )));
        }
        if position < 0 {
            return Err(zbus::fdo::Error::InvalidArgs(
                "position must not be negative".to_string(),
            ));
        }

        let target_us = clamp_to_duration(position, &snapshot);
        self.controller
            .seek_to(Duration::from_micros(target_us))
            .map_err(zbus::fdo::Error::Failed)
    }

    fn open_uri(&self, uri: String) -> zbus::fdo::Result<()> {
        Err(zbus::fdo::Error::NotSupported(format!(
            "opening '{uri}' is not supported by reer"
        )))
    }

    #[zbus(property)]
    fn playback_status(&self) -> String {
        playback_status(self.controller.snapshot().state).to_string()
    }

    #[zbus(property)]
    fn loop_status(&self) -> String {
        "None".to_string()
    }

    #[zbus(property)]
    fn rate(&self) -> f64 {
        1.0
    }

    #[zbus(property)]
    fn shuffle(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn metadata(&self) -> HashMap<String, OwnedValue> {
        build_metadata(&self.controller.snapshot())
    }

    #[zbus(property)]
    fn volume(&self) -> f64 {
        volume(&self.controller.snapshot())
    }

    #[zbus(property)]
    fn set_volume(&self, volume: f64) -> zbus::fdo::Result<()> {
        if !volume.is_finite() {
            return Err(zbus::fdo::Error::InvalidArgs(
                "volume must be a finite number".to_string(),
            ));
        }
        let level = (volume.clamp(0.0, 1.0) * 100.0).round() as u8;
        self.command(Command::SetVolume(level))
    }

    #[zbus(property)]
    fn position(&self) -> i64 {
        let snapshot = self.controller.snapshot();
        let position_us = snapshot.elapsed_ms.unwrap_or(0).saturating_mul(1_000);
        i64::try_from(position_us).unwrap_or(i64::MAX)
    }

    #[zbus(property)]
    fn minimum_rate(&self) -> f64 {
        1.0
    }

    #[zbus(property)]
    fn maximum_rate(&self) -> f64 {
        1.0
    }

    #[zbus(property)]
    fn can_go_next(&self) -> bool {
        can_go_next(&self.controller.snapshot())
    }

    #[zbus(property)]
    fn can_go_previous(&self) -> bool {
        can_go_previous(&self.controller.snapshot())
    }

    #[zbus(property)]
    fn can_play(&self) -> bool {
        can_play(&self.controller.snapshot())
    }

    #[zbus(property)]
    fn can_pause(&self) -> bool {
        can_pause(&self.controller.snapshot())
    }

    #[zbus(property)]
    fn can_seek(&self) -> bool {
        can_seek(&self.controller.snapshot())
    }

    #[zbus(property)]
    fn can_control(&self) -> bool {
        true
    }
}

impl MediaPlayer2Player {
    fn command(&self, command: Command) -> zbus::fdo::Result<()> {
        self.controller
            .execute(command)
            .map_err(zbus::fdo::Error::Failed)
    }
}

fn clamp_position(current_us: i64, offset_us: i64, snapshot: &StatusSnapshot) -> u64 {
    let target_us = current_us.saturating_add(offset_us).max(0);
    clamp_to_duration(target_us, snapshot)
}

fn clamp_to_duration(position_us: i64, snapshot: &StatusSnapshot) -> u64 {
    let duration_us = snapshot
        .duration_ms
        .map(|ms| ms.saturating_mul(1_000))
        .unwrap_or(u64::MAX);
    let position_us = u64::try_from(position_us).unwrap_or(0);
    position_us.min(duration_us)
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    fn snapshot() -> StatusSnapshot {
        StatusSnapshot {
            state: PlaybackState::Playing,
            volume: 73,
            index: Some(1),
            total: 3,
            track: Some("/music/My Song.flac".to_string()),
            elapsed_ms: Some(42_000),
            duration_ms: Some(180_000),
            title: Some("My Song".to_string()),
            artist: Some("The Artist".to_string()),
            queue_version: None,
        }
    }

    #[test]
    fn metadata_contains_standard_keys() {
        let metadata = build_metadata(&snapshot());
        assert!(metadata.contains_key("mpris:trackid"));
        assert_eq!(
            metadata
                .get("xesam:title")
                .and_then(value_as_string)
                .as_deref(),
            Some("My Song")
        );
        assert_eq!(
            metadata
                .get("xesam:url")
                .and_then(value_as_string)
                .as_deref(),
            Some("file:///music/My%20Song.flac")
        );
        assert_eq!(
            metadata.get("mpris:length").map(value_as_i64),
            Some(Some(180_000_000))
        );
    }

    #[test]
    fn metadata_falls_back_to_file_stem() {
        let mut snap = snapshot();
        snap.title = None;
        let metadata = build_metadata(&snap);
        assert_eq!(
            metadata
                .get("xesam:title")
                .and_then(value_as_string)
                .as_deref(),
            Some("My Song")
        );
    }

    #[test]
    fn no_track_uses_spec_track_id() {
        let mut snap = snapshot();
        snap.state = PlaybackState::Stopped;
        snap.index = None;
        snap.total = 0;
        snap.track = None;
        snap.title = None;
        snap.artist = None;
        snap.duration_ms = None;
        let metadata = build_metadata(&snap);
        let id = metadata.get("mpris:trackid").unwrap();
        assert_eq!(value_as_object_path(id).as_deref(), Some(NO_TRACK_PATH));
        assert!(!metadata.contains_key("xesam:title"));
    }

    #[test]
    fn capability_flags_follow_queue_state() {
        let mut snap = snapshot();
        assert!(can_play(&snap));
        assert!(can_pause(&snap));
        assert!(can_go_next(&snap));
        assert!(can_go_previous(&snap));
        assert!(can_seek(&snap));

        snap.index = Some(2);
        assert!(!can_go_next(&snap));

        snap.state = PlaybackState::Stopped;
        assert!(!can_pause(&snap));
        assert!(!can_seek(&snap));
    }

    #[test]
    fn seek_offsets_are_clamped_to_track_bounds() {
        let snap = snapshot();
        assert_eq!(clamp_position(42_000_000, 1_000_000, &snap), 43_000_000);
        assert_eq!(clamp_position(42_000_000, -100_000_000, &snap), 0);
        assert_eq!(
            clamp_position(42_000_000, 1_000_000_000, &snap),
            180_000_000
        );
    }

    #[test]
    fn file_url_percent_encodes_special_characters() {
        assert_eq!(
            file_url("/music/Artist & Song #1.flac"),
            "file:///music/Artist%20%26%20Song%20%231.flac"
        );
    }

    #[test]
    fn mpris_progress_updates_cache_without_properties_changed_spam() {
        struct CachedController {
            cache: Mutex<StatusSnapshot>,
        }

        impl MprisController for CachedController {
            fn snapshot(&self) -> StatusSnapshot {
                self.cache.lock().unwrap().clone()
            }

            fn set_snapshot(&self, snapshot: StatusSnapshot) {
                *self.cache.lock().unwrap() = snapshot;
            }

            fn execute(&self, _command: Command) -> Result<(), String> {
                Ok(())
            }

            fn seek_to(&self, _position: Duration) -> Result<(), String> {
                Ok(())
            }
        }

        let controller = CachedController {
            cache: Mutex::new(empty_snapshot()),
        };
        let mut properties_changed = 0usize;
        let mut previous: Option<MediaState> = None;

        for elapsed_ms in [1_000u64, 1_500, 2_000, 2_500, 3_000] {
            let mut snap = snapshot();
            snap.elapsed_ms = Some(elapsed_ms);
            controller.set_snapshot(snap.clone());

            // Mirror serve(): emit only on MediaState changes.
            let state = MediaState::from(&snap);
            if previous.as_ref() != Some(&state) {
                if previous.is_some() {
                    properties_changed += 1;
                }
                previous = Some(state);
            }
        }

        // Position follows the latest progress snapshot...
        assert_eq!(controller.snapshot().elapsed_ms, Some(3_000));
        // ...but elapsed-only updates produce no PropertiesChanged signals.
        assert_eq!(properties_changed, 0);
    }

    #[test]
    fn media_state_ignores_elapsed_time() {
        let mut a = snapshot();
        let mut b = snapshot();
        a.elapsed_ms = Some(1_000);
        b.elapsed_ms = Some(2_000);
        assert_eq!(MediaState::from(&a), MediaState::from(&b));

        b.title = Some("Other".to_string());
        assert_ne!(MediaState::from(&a), MediaState::from(&b));
    }

    fn value_as_string(value: &OwnedValue) -> Option<String> {
        match Value::from(value.try_clone().ok()?) {
            Value::Str(value) => Some(value.to_string()),
            _ => None,
        }
    }

    fn value_as_i64(value: &OwnedValue) -> Option<i64> {
        match Value::from(value.try_clone().ok()?) {
            Value::I64(value) => Some(value),
            _ => None,
        }
    }

    fn value_as_object_path(value: &OwnedValue) -> Option<String> {
        match Value::from(value.try_clone().ok()?) {
            Value::ObjectPath(value) => Some(value.to_string()),
            _ => None,
        }
    }
}
