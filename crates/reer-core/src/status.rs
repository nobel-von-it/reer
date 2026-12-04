use crate::queue::PlaybackState;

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
}

impl StatusSnapshot {
    /// Serializes to a single-line tab-separated wire event.
    ///
    /// Format: `state\tvolume\tindex\ttotal\ttrack\telapsed\tduration\ttitle\tartist`.
    /// The first five fields match the legacy wire format; the trailing optional
    /// fields use `-`/empty placeholders when unknown.
    pub fn to_wire(&self) -> String {
        let idx = self
            .index
            .map(|i| i.to_string())
            .unwrap_or_else(|| "-".into());
        let track = sanitize_field(self.track.as_deref().unwrap_or(""));
        let elapsed = optional_number(self.elapsed_ms);
        let duration = optional_number(self.duration_ms);
        let title = sanitize_field(self.title.as_deref().unwrap_or(""));
        let artist = sanitize_field(self.artist.as_deref().unwrap_or(""));
        format!(
            "{}\t{}\t{idx}\t{}\t{track}\t{elapsed}\t{duration}\t{title}\t{artist}",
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
        })
    }
}

fn sanitize_field(value: &str) -> String {
    value.replace(['\t', '\r', '\n'], " ")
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
        }
    }

    #[test]
    fn wire_roundtrip() {
        let snap = sample();
        let wire = snap.to_wire();
        assert_eq!(StatusSnapshot::from_wire(&wire), Some(snap));
        assert_eq!(
            wire,
            "playing\t85\t1\t4\t/music/02 \"Quoted\" Song.flac\t84000\t225000\tQuoted Song\tThe Artist"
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
}
