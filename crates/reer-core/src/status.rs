#[cfg(test)]
use crate::client::MAX_LINE_BYTES;
use std::borrow::Cow;

use crate::queue::PlaybackState;

/// Per-field byte caps used by `to_wire` so the total line always stays
/// below `MAX_LINE_BYTES` even for pathological tags/paths.
const MAX_TRACK_BYTES: usize = 4 * 1024;
const MAX_TAG_BYTES: usize = 8 * 1024;

/// Compact snapshot of player state shared between the daemon and frontends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusSnapshot {
    pub state: PlaybackState,
    pub volume: u8,
    pub index: Option<usize>,
    pub total: usize,
    pub track: Option<String>,
    /// Position of the current track in milliseconds, when known.
    pub elapsed_ms: Option<u64>,
    /// Duration of the current track in milliseconds, when known.
    pub duration_ms: Option<u64>,
    /// Title tag of the current track, when available.
    pub title: Option<String>,
    /// Artist tag of the current track, when available.
    pub artist: Option<String>,
    /// Structural queue version, when reported by the daemon.
    pub queue_version: Option<u64>,
}

impl StatusSnapshot {
    /// Serializes to a single-line tab-separated wire event.
    ///
    /// Format: `state\tvolume\tindex\ttotal\ttrack\telapsed\tduration\ttitle\tartist\tqueue_version`.
    /// The first five fields match the legacy wire format; the trailing optional
    /// fields use `-`/empty placeholders when unknown.
    pub fn to_wire(&self) -> String {
        let idx = self
            .index
            .map(|i| i.to_string())
            .unwrap_or_else(|| "-".into());
        let sanitized_track = sanitize_field(self.track.as_deref().unwrap_or(""));
        let track = truncate_bytes(&sanitized_track, MAX_TRACK_BYTES);
        let elapsed = optional_number(self.elapsed_ms);
        let duration = optional_number(self.duration_ms);
        let sanitized_title = sanitize_field(self.title.as_deref().unwrap_or(""));
        let title = truncate_bytes(&sanitized_title, MAX_TAG_BYTES);
        let sanitized_artist = sanitize_field(self.artist.as_deref().unwrap_or(""));
        let artist = truncate_bytes(&sanitized_artist, MAX_TAG_BYTES);
        let queue_version = optional_number(self.queue_version);
        format!(
            "{}\t{}\t{idx}\t{}\t{track}\t{elapsed}\t{duration}\t{title}\t{artist}\t{queue_version}",
            self.state.as_str(),
            self.volume,
            self.total
        )
    }

    /// Parses a wire event produced by [`StatusSnapshot::to_wire`].
    ///
    /// Legacy five-field events (without progress/metadata) are still accepted;
    /// the optional fields are simply left as `None`.
    pub fn from_wire(line: &str) -> Option<Self> {
        let mut parts = line.splitn(5, '\t');
        let state = match parts.next()? {
            "playing" => PlaybackState::Playing,
            "paused" => PlaybackState::Paused,
            "stopped" => PlaybackState::Stopped,
            _ => return None,
        };
        let volume = parts.next()?.parse::<u8>().ok()?;
        let idx_str = parts.next()?;
        let index = if idx_str == "-" {
            None
        } else {
            Some(idx_str.parse::<usize>().ok()?)
        };
        let total = parts.next()?.parse::<usize>().ok()?;

        // The fifth field may contain the legacy track plus any appended
        // optional fields, so split it further.
        let mut tail = parts.next()?.split('\t');
        let track_raw = tail.next()?;
        let track = optional_string(track_raw);

        let elapsed_ms = tail.next().and_then(|field| field.parse::<u64>().ok());
        let duration_ms = tail.next().and_then(|field| field.parse::<u64>().ok());
        let title = tail.next().and_then(optional_string);
        let artist = tail.next().and_then(optional_string);
        let queue_version = tail.next().and_then(|field| field.parse::<u64>().ok());

        Some(Self {
            state,
            volume,
            index,
            total,
            track,
            elapsed_ms,
            duration_ms,
            title,
            artist,
            queue_version,
        })
    }
}

fn sanitize_field(value: &str) -> Cow<'_, str> {
    if value.contains(['\t', '\r', '\n']) {
        Cow::Owned(value.replace(['\t', '\r', '\n'], " "))
    } else {
        Cow::Borrowed(value)
    }
}

/// Truncates to at most `max_bytes` bytes on a char boundary.
fn truncate_bytes<'a>(value: &'a str, max_bytes: usize) -> Cow<'a, str> {
    if value.len() <= max_bytes {
        return Cow::Borrowed(value);
    }
    let mut end = max_bytes;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    Cow::Borrowed(&value[..end])
}

fn optional_number(value: Option<u64>) -> String {
    value.map(|n| n.to_string()).unwrap_or_else(|| "-".into())
}

fn optional_string(value: &str) -> Option<String> {
    if value.is_empty() {
        None
    } else {
        Some(value.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> StatusSnapshot {
        StatusSnapshot {
            state: PlaybackState::Playing,
            volume: 85,
            index: Some(1),
            total: 4,
            track: Some("/music/02 \"Quoted\" Song.flac".into()),
            elapsed_ms: Some(84_000),
            duration_ms: Some(225_000),
            title: Some("Quoted Song".into()),
            artist: Some("The Artist".into()),
            queue_version: Some(42),
        }
    }

    #[test]
    fn wire_roundtrip() {
        let snap = sample();
        let wire = snap.to_wire();
        assert_eq!(StatusSnapshot::from_wire(&wire), Some(snap));
        assert_eq!(
            wire,
            "playing\t85\t1\t4\t/music/02 \"Quoted\" Song.flac\t84000\t225000\tQuoted Song\tThe Artist\t42"
        );
    }

    #[test]
    fn parses_legacy_five_field_wire() {
        let snap = StatusSnapshot::from_wire("playing\t80\t1\t3\t/a.mp3").unwrap();
        assert_eq!(snap.state, PlaybackState::Playing);
        assert_eq!(snap.volume, 80);
        assert_eq!(snap.index, Some(1));
        assert_eq!(snap.total, 3);
        assert_eq!(snap.track.as_deref(), Some("/a.mp3"));
        assert_eq!(snap.elapsed_ms, None);
        assert_eq!(snap.duration_ms, None);
        assert_eq!(snap.title, None);
        assert_eq!(snap.artist, None);
        assert_eq!(snap.queue_version, None);
    }

    #[test]
    fn progress_wire_without_queue_version_is_backward_compatible() {
        let wire = "playing\t80\t1\t3\t/a.mp3\t1000\t2000\tTitle\tArtist";
        let snap = StatusSnapshot::from_wire(wire).unwrap();
        assert_eq!(snap.queue_version, None);
        assert_eq!(snap.title.as_deref(), Some("Title"));
    }

    #[test]
    fn unknown_progress_fields_parse_as_none() {
        let wire = "paused\t50\t-\t2\t/a.mp3\t-\t-\t\t";
        let snap = StatusSnapshot::from_wire(wire).unwrap();
        assert_eq!(snap.state, PlaybackState::Paused);
        assert_eq!(snap.track.as_deref(), Some("/a.mp3"));
        assert_eq!(snap.elapsed_ms, None);
        assert_eq!(snap.duration_ms, None);
        assert_eq!(snap.title, None);
        assert_eq!(snap.artist, None);
    }

    #[test]
    fn rejects_malformed_wire_events() {
        assert_eq!(StatusSnapshot::from_wire("bogus\t80\t-\t0\t"), None);
        assert_eq!(StatusSnapshot::from_wire("playing\tx\t-\t0\t"), None);
    }

    #[test]
    fn long_utf8_tags_truncated_safely_within_wire_limit() {
        let snap = StatusSnapshot {
            state: PlaybackState::Playing,
            volume: 80,
            index: Some(0),
            total: 1,
            track: Some(format!("/{}", "x".repeat(4095))),
            elapsed_ms: Some(1),
            duration_ms: Some(2),
            title: Some("あ".repeat(40_000)),
            artist: Some("Привет".repeat(20_000)),
            queue_version: Some(1),
        };
        let wire = snap.to_wire();
        assert!(
            wire.len() < MAX_LINE_BYTES,
            "wire length {} exceeds {MAX_LINE_BYTES}",
            wire.len()
        );
        let parsed = StatusSnapshot::from_wire(&wire).expect("wire must still parse");
        assert!(parsed.title.is_some());
        assert!(parsed.artist.is_some());
        assert!(parsed.track.is_some());
    }

    #[test]
    fn sanitizes_tabs_and_newlines_in_fields() {
        let snap = StatusSnapshot {
            state: PlaybackState::Playing,
            volume: 50,
            index: Some(0),
            total: 1,
            track: Some("/music/a\tb\nc\r.mp3".into()),
            elapsed_ms: None,
            duration_ms: None,
            title: Some("Ti\ttle\n".into()),
            artist: Some("Art\r\nist".into()),
            queue_version: None,
        };
        let wire = snap.to_wire();
        let parsed = StatusSnapshot::from_wire(&wire).unwrap();
        assert_eq!(parsed.track.as_deref(), Some("/music/a b c .mp3"));
        assert_eq!(parsed.title.as_deref(), Some("Ti tle "));
        assert_eq!(parsed.artist.as_deref(), Some("Art  ist"));
    }
}
