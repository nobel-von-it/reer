use crate::queue::PlaybackState;

/// Compact snapshot of player state shared between the daemon and frontends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusSnapshot {
    pub state: PlaybackState,
    pub volume: u8,
    pub index: Option<usize>,
    pub total: usize,
    pub track: Option<String>,
}

impl StatusSnapshot {
    /// Serializes to a single-line tab-separated wire event.
    pub fn to_wire(&self) -> String {
        let idx = self
            .index
            .map(|i| i.to_string())
            .unwrap_or_else(|| "-".into());
        let track = self
            .track
            .as_deref()
            .unwrap_or("")
            .replace(['\t', '\r', '\n'], " ");
        format!(
            "{}\t{}\t{idx}\t{}\t{track}",
            self.state.as_str(),
            self.volume,
            self.total
        )
    }

    /// Parses a wire event produced by [`StatusSnapshot::to_wire`].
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
        let track_raw = parts.next()?;
        let track = if track_raw.is_empty() {
            None
        } else {
            Some(track_raw.to_string())
        };
        Some(Self {
            state,
            volume,
            index,
            total,
            track,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_roundtrip() {
        let snap = StatusSnapshot {
            state: PlaybackState::Playing,
            volume: 85,
            index: Some(1),
            total: 4,
            track: Some("/music/02 \"Quoted\" Song.flac".into()),
        };
        let wire = snap.to_wire();
        assert_eq!(StatusSnapshot::from_wire(&wire), Some(snap.clone()));
        assert_eq!(wire, "playing\t85\t1\t4\t/music/02 \"Quoted\" Song.flac");
    }

    #[test]
    fn rejects_malformed_wire_events() {
        assert_eq!(StatusSnapshot::from_wire("bogus\t80\t-\t0\t"), None);
        assert_eq!(StatusSnapshot::from_wire("playing\tx\t-\t0\t"), None);
    }
}
