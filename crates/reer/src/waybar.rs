use std::io::{self, Write};
use std::path::Path;
use std::thread;
use std::time::Duration;

use reer_core::client;
use reer_core::queue::PlaybackState;
use reer_core::status::StatusSnapshot;

pub const DEFAULT_MAX_LEN: usize = 32;

/// Renders a snapshot as a single-line Waybar custom-module JSON object.
pub fn render_waybar_json(snap: &StatusSnapshot, max_len: usize) -> String {
    let icon = match snap.state {
        PlaybackState::Playing => "󰎈",
        PlaybackState::Paused => "󰏤",
        PlaybackState::Stopped => "󰓛",
    };

    let display_name = {
        let name = display_track_name(snap);
        (!name.is_empty()).then_some(name)
    };
    let text = match (snap.state, display_name) {
        (PlaybackState::Stopped, None) => format!("{icon} idle"),
        (PlaybackState::Stopped, Some(name)) => {
            format!("{icon} {}", truncate_chars(&name, max_len))
        }
        (_, Some(name)) => format!("{icon} {}", truncate_chars(&name, max_len)),
        (_, None) => format!("{icon} {}", snap.state.as_str()),
    };

    let pos = match snap.index {
        Some(i) => format!("{}/{}", i + 1, snap.total),
        None => format!("-/{}", snap.total),
    };
    let track_line = snap.track.as_deref().unwrap_or("none");
    let tooltip = format!(
        "state: {} ({pos})\ntrack: {track_line}\nvolume: {}%",
        snap.state.as_str(),
        snap.volume
    );

    format!(
        "{{\"text\":\"{}\",\"tooltip\":\"{}\",\"class\":\"{}\",\"percentage\":{}}}",
        escape_json(&text),
        escape_json(&tooltip),
        snap.state.as_str(),
        snap.volume
    )
}

/// Waybar JSON emitted when the `reerd` daemon is not running.
pub fn offline_json() -> String {
    r#"{"text":"","tooltip":"reerd is offline","class":"offline","percentage":0}"#.to_string()
}

/// Prints a single Waybar JSON line and exits (never fails if daemon is offline).
pub fn run_once(socket: &Path, max_len: usize) -> io::Result<()> {
    let mut out = io::stdout().lock();
    let mut printed = false;
    let _ = client::subscribe_once(socket, |line| {
        if let Some(snap) = StatusSnapshot::from_wire(line) {
            let _ = writeln!(out, "{}", render_waybar_json(&snap, max_len));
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
        let mut write_failed = false;
        let res = client::subscribe(socket, |line| {
            was_offline = false;
            if let Some(snap) = StatusSnapshot::from_wire(line)
                && writeln!(out, "{}", render_waybar_json(&snap, max_len))
                    .and_then(|()| out.flush())
                    .is_err()
            {
                write_failed = true;
            }
        });

        // Downstream (e.g. Waybar) closed the pipe: exit cleanly with code 0
        // instead of spinning forever.
        if write_failed {
            return Ok(());
        }

        if res.is_err() || !was_offline {
            if !was_offline {
                match writeln!(out, "{}", offline_json()).and_then(|()| out.flush()) {
                    Ok(()) => {}
                    Err(err) if err.kind() == io::ErrorKind::BrokenPipe => return Ok(()),
                    Err(err) => return Err(err),
                }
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

/// `Artist — Title` when tags are present, otherwise the file stem.
fn display_track_name(snap: &StatusSnapshot) -> String {
    match (snap.artist.as_deref(), snap.title.as_deref()) {
        (Some(artist), Some(title)) => format!("{artist} — {title}"),
        (Some(artist), None) => artist.to_string(),
        (None, Some(title)) => title.to_string(),
        (None, None) => snap
            .track
            .as_deref()
            .map(track_display_name)
            .unwrap_or_default(),
    }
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
    fn json_rendering() {
        let snap = StatusSnapshot {
            state: PlaybackState::Playing,
            volume: 85,
            index: Some(1),
            total: 4,
            track: Some("/music/02 \"Quoted\" Song.flac".into()),
            elapsed_ms: None,
            duration_ms: None,
            title: None,
            artist: None,
            queue_version: None,
        };

        let json = render_waybar_json(&snap, 12);
        assert!(json.contains("\"class\":\"playing\""));
        assert!(json.contains("\"percentage\":85"));
        assert!(json.contains("󰎈 02 \\\"Quoted\\\"…"));
        assert!(json.contains("state: playing (2/4)\\n"));
    }

    #[test]
    fn renders_tags_over_filename() {
        let snap = StatusSnapshot {
            state: PlaybackState::Playing,
            volume: 50,
            index: Some(0),
            total: 1,
            track: Some("/music/file-stem.flac".into()),
            elapsed_ms: None,
            duration_ms: None,
            title: Some("A Song".into()),
            artist: Some("The Artist".into()),
            queue_version: None,
        };
        let json = render_waybar_json(&snap, 32);
        assert!(json.contains("The Artist — A Song"), "{json}");
    }

    #[test]
    fn stopped_empty_renders_idle() {
        let snap = StatusSnapshot {
            state: PlaybackState::Stopped,
            volume: 80,
            index: None,
            total: 0,
            track: None,
            elapsed_ms: None,
            duration_ms: None,
            title: None,
            artist: None,
            queue_version: None,
        };
        let json = render_waybar_json(&snap, DEFAULT_MAX_LEN);
        assert!(json.contains("\"text\":\"󰓛 idle\""));
        assert!(json.contains("\"class\":\"stopped\""));
    }
}
