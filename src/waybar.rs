use std::io::{self, Write};
use std::path::Path;
use std::thread;
use std::time::Duration;

use crate::client;
use crate::queue::PlaybackState;

pub const DEFAULT_MAX_LEN: usize = 32;

/// Compact snapshot of player state used for Waybar/status bar rendering.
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

    /// Renders this snapshot as a single-line Waybar custom-module JSON object.
    pub fn to_waybar_json(&self, max_len: usize) -> String {
        let icon = match self.state {
            PlaybackState::Playing => "󰎈",
            PlaybackState::Paused => "󰏤",
            PlaybackState::Stopped => "󰓛",
        };

        let display_name = self.track.as_deref().map(track_display_name);
        let text = match (self.state, display_name) {
            (PlaybackState::Stopped, None) => format!("{icon} idle"),
            (PlaybackState::Stopped, Some(name)) => {
                format!("{icon} {}", truncate_chars(&name, max_len))
            }
            (_, Some(name)) => format!("{icon} {}", truncate_chars(&name, max_len)),
            (_, None) => format!("{icon} {}", self.state.as_str()),
        };

        let pos = match self.index {
            Some(i) => format!("{}/{}", i + 1, self.total),
            None => format!("-/{}", self.total),
        };
        let track_line = self.track.as_deref().unwrap_or("none");
        let tooltip = format!(
            "state: {} ({pos})\ntrack: {track_line}\nvolume: {}%",
            self.state.as_str(),
            self.volume
        );

        format!(
            "{{\"text\":\"{}\",\"tooltip\":\"{}\",\"class\":\"{}\",\"percentage\":{}}}",
            escape_json(&text),
            escape_json(&tooltip),
            self.state.as_str(),
            self.volume
        )
    }
}

/// Waybar JSON emitted when the `reer` daemon is not running.
pub fn offline_json() -> String {
    r#"{"text":"","tooltip":"reer daemon is offline","class":"offline","percentage":0}"#
        .to_string()
}

/// Prints a single Waybar JSON line and exits (never fails if daemon is offline).
pub fn run_once(socket: &Path, max_len: usize) -> io::Result<()> {
    let mut out = io::stdout().lock();
    let mut printed = false;
    let _ = client::subscribe_once(socket, |line| {
        if let Some(snap) = StatusSnapshot::from_wire(line) {
            let _ = writeln!(out, "{}", snap.to_waybar_json(max_len));
            let _ = out.flush();
            printed = true;
        }
    });
    if !printed {
        writeln!(out, "{}", offline_json())?;
        out.flush()?;
    }
    Ok(())
}

/// Streams Waybar JSON lines on every daemon state change, reconnecting if needed.
pub fn run_stream(socket: &Path, max_len: usize) -> io::Result<()> {
    let mut out = io::stdout().lock();
    let mut was_offline = false;

    loop {
        let res = client::subscribe(socket, |line| {
            was_offline = false;
            if let Some(snap) = StatusSnapshot::from_wire(line) {
                let _ = writeln!(out, "{}", snap.to_waybar_json(max_len));
                let _ = out.flush();
            }
        });

        if res.is_err() || !was_offline {
            if !was_offline {
                writeln!(out, "{}", offline_json())?;
                out.flush()?;
                was_offline = true;
            }
            thread::sleep(Duration::from_secs(1));
        }
    }
}

/// Returns a Waybar `config` + `style.css` snippet matching the Melancholy Palette.
pub fn config_snippet() -> &'static str {
    r#"// ~/.config/waybar/config (добавь "custom/reer" в modules-center или modules-right)
"custom/reer": {
    "exec": "reer waybar",
    "return-type": "json",
    "on-click": "reer toggle",
    "on-click-right": "reer next-track",
    "on-click-middle": "reer prev-track",
    "on-scroll-up": "reer vol+",
    "on-scroll-down": "reer vol-",
    "tooltip": true
}

/* ~/.config/waybar/style.css (в стиле Melancholy Palette) */
#custom-reer {
    padding: 0 12px;
    background-color: @bg;
    border-left: 1px solid @dark_grey;
    color: @cyan;
}

#custom-reer.playing {
    color: @green;
}

#custom-reer.paused {
    color: @yellow;
}

#custom-reer.stopped {
    color: @grey;
}
"#
}

fn track_display_name(raw_path: &str) -> String {
    let path = Path::new(raw_path);
    path.file_stem()
        .or_else(|| path.file_name())
        .and_then(|s| s.to_str())
        .unwrap_or(raw_path)
        .to_string()
}

fn truncate_chars(s: &str, max_len: usize) -> String {
    if max_len == 0 {
        return String::new();
    }
    let count = s.chars().count();
    if count <= max_len {
        return s.to_string();
    }
    if max_len == 1 {
        return "…".into();
    }
    let mut out: String = s.chars().take(max_len - 1).collect();
    out.push('…');
    out
}

fn escape_json(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_roundtrip_and_json_rendering() {
        let snap = StatusSnapshot {
            state: PlaybackState::Playing,
            volume: 85,
            index: Some(1),
            total: 4,
            track: Some("/music/02 \"Quoted\" Song.flac".into()),
        };

        let wire = snap.to_wire();
        assert_eq!(StatusSnapshot::from_wire(&wire), Some(snap.clone()));

        let json = snap.to_waybar_json(12);
        assert!(json.contains("\"class\":\"playing\""));
        assert!(json.contains("\"percentage\":85"));
        assert!(json.contains("󰎈 02 \\\"Quoted\\\"…"));
        assert!(json.contains("state: playing (2/4)\\n"));
    }

    #[test]
    fn stopped_empty_renders_idle() {
        let snap = StatusSnapshot {
            state: PlaybackState::Stopped,
            volume: 80,
            index: None,
            total: 0,
            track: None,
        };
        let json = snap.to_waybar_json(DEFAULT_MAX_LEN);
        assert!(json.contains("\"text\":\"󰓛 idle\""));
        assert!(json.contains("\"class\":\"stopped\""));
    }
}
