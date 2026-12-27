use std::cell::Cell;
use std::path::Path;
use std::rc::Rc;

use gpui::{
    App, Bounds, ClickEvent, IntoElement, ParentElement, Pixels, RenderOnce, ScrollDelta, Window,
    div, prelude::*, px, relative, text,
};
use reer_core::protocol::{Command, DEFAULT_VOLUME_STEP};
use reer_core::queue::PlaybackState;
use reer_core::status::StatusSnapshot;

use crate::theme::{Palette, Spacing};

/// Computes a 0..=100 volume percentage from a click offset inside a slider of
/// `width` pixels.
pub fn volume_percent_from_offset(offset_x: Pixels, width: Pixels) -> u8 {
    if width <= px(0.0) {
        return 0;
    }
    let fraction = (offset_x / width).clamp(0.0, 1.0);
    (fraction * 100.0).round().clamp(0.0, 100.0) as u8
}

/// Callback used by the controls to send a command to the daemon.
pub type CommandAction = Rc<dyn Fn(Command, &mut Window, &mut App)>;

/// Compact status/controls strip for the player window.
#[derive(gpui::IntoElement)]
pub struct ControlsBar {
    snapshot: Option<StatusSnapshot>,
    connected: bool,
    on_command: CommandAction,
}

impl ControlsBar {
    pub fn new(
        snapshot: Option<StatusSnapshot>,
        connected: bool,
        on_command: CommandAction,
    ) -> Self {
        Self {
            snapshot,
            connected,
            on_command,
        }
    }
}

impl RenderOnce for ControlsBar {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let palette = Palette::default();
        let spacing = Spacing::default();
        let status_color = if self.connected {
            palette.accent
        } else {
            palette.error
        };

        let state = self.snapshot.as_ref().map(|snapshot| snapshot.state);
        let is_playing = state == Some(PlaybackState::Playing);
        let is_paused = state == Some(PlaybackState::Paused);

        let play_pause_label = if is_playing { "Pause" } else { "Play" };
        let play_pause_command = if is_playing {
            Command::Pause
        } else if is_paused {
            Command::Resume
        } else {
            Command::Play(None)
        };

        let on_command = self.on_command.clone();
        let button = |label: &'static str, command: Command| {
            command_button(
                label,
                palette.surface,
                palette.muted_text,
                on_command.clone(),
                command,
            )
        };

        let prev_btn = button("Prev", Command::PrevTrack);
        let play_pause_btn = command_button(
            play_pause_label,
            palette.accent,
            palette.bg,
            on_command.clone(),
            play_pause_command,
        );
        let next_btn = button("Next", Command::NextTrack);
        let shuffle_btn = button("Shuffle", Command::Shuffle);
        let stop_btn = button("Stop", Command::Stop);

        let vol_down_btn = command_button(
            "-",
            palette.surface,
            palette.muted_text,
            on_command.clone(),
            Command::VolumeDown(DEFAULT_VOLUME_STEP),
        );
        let vol_up_btn = command_button(
            "=",
            palette.surface,
            palette.muted_text,
            on_command.clone(),
            Command::VolumeUp(DEFAULT_VOLUME_STEP),
        );

        let (status_text, track_text, elapsed_ms, duration_ms, volume) = match &self.snapshot {
            Some(snapshot) => {
                let position = snapshot
                    .index
                    .map(|index| (index + 1).to_string())
                    .unwrap_or_else(|| "-".to_string());
                let status = format!(
                    "{} · {position}/{} · vol {}%",
                    snapshot.state.as_str(),
                    snapshot.total,
                    snapshot.volume
                );
                (
                    status,
                    track_label(snapshot),
                    snapshot.elapsed_ms,
                    snapshot.duration_ms,
                    snapshot.volume,
                )
            }
            None if self.connected => (
                "connected · waiting for status".to_string(),
                "(no track)".to_string(),
                None,
                None,
                0,
            ),
            None => (
                "reerd is offline".to_string(),
                "(no track)".to_string(),
                None,
                None,
                0,
            ),
        };

        let progress = match (elapsed_ms, duration_ms) {
            (Some(elapsed), Some(duration)) if duration > 0 => {
                (elapsed as f32 / duration as f32).clamp(0.0, 1.0)
            }
            _ => 0.0,
        };
        let time_text = format!("{} / {}", format_time(elapsed_ms), format_time(duration_ms));

        let bar_bounds: Rc<Cell<Option<Bounds<Pixels>>>> = Rc::new(Cell::new(None));
        let click_bounds = bar_bounds.clone();
        let seek_command = self.on_command.clone();
        let progress_bar = div()
            .relative()
            .h(px(6.0))
            .w_full()
            .rounded_full()
            .bg(palette.bg)
            .cursor_pointer()
            .child(
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .h_full()
                    .w(relative(progress))
                    .rounded_full()
                    .bg(palette.accent),
            )
            .child(
                div()
                    .id("progress-hit")
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full()
                    .on_click(
                        move |event: &ClickEvent, window: &mut Window, cx: &mut App| {
                            let Some(bounds) = click_bounds.get() else {
                                return;
                            };
                            let Some(duration_ms) = duration_ms else {
                                return;
                            };
                            if duration_ms == 0 || bounds.size.width <= px(0.0) {
                                return;
                            }
                            let offset = event.position().x - bounds.origin.x;
                            let fraction = (offset / bounds.size.width).clamp(0.0, 1.0);
                            let seconds = (fraction * (duration_ms as f32 / 1000.0)).round() as u64;
                            seek_command(Command::Seek(seconds), window, cx);
                        },
                    ),
            )
            .on_children_prepainted(
                move |children: Vec<Bounds<Pixels>>, _window: &mut Window, _cx: &mut App| {
                    if let Some(bounds) = children.last() {
                        bar_bounds.set(Some(*bounds));
                    }
                },
            );

        let track_path = self
            .snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.track.clone());
        let volume_fill = (f32::from(volume) / 100.0).clamp(0.0, 1.0);
        let vol_bounds: Rc<Cell<Option<Bounds<Pixels>>>> = Rc::new(Cell::new(None));
        let vol_click_bounds = vol_bounds.clone();
        let vol_click_command = self.on_command.clone();
        let vol_scroll_command = self.on_command.clone();
        let volume_slider = div()
            .relative()
            .w_40()
            .h(px(12.0))
            .on_children_prepainted(
                move |children: Vec<Bounds<Pixels>>, _window: &mut Window, _cx: &mut App| {
                    if let Some(bounds) = children.last() {
                        vol_bounds.set(Some(*bounds));
                    }
                },
            )
            .id("volume-slider")
            .cursor_pointer()
            .on_scroll(
                move |event: &gpui::ScrollEvent, window: &mut Window, cx: &mut App| {
                    let y = match event.delta {
                        ScrollDelta::Lines(point) => point.y,
                        ScrollDelta::Pixels(point) => point.y / px(1.0),
                    };
                    if y > 0.0 {
                        vol_scroll_command(Command::VolumeUp(DEFAULT_VOLUME_STEP), window, cx);
                    } else if y < 0.0 {
                        vol_scroll_command(Command::VolumeDown(DEFAULT_VOLUME_STEP), window, cx);
                    }
                },
            )
            .child(
                div()
                    .absolute()
                    .top(px(4.0))
                    .left_0()
                    .right_0()
                    .h(px(4.0))
                    .rounded_full()
                    .bg(palette.bg),
            )
            .child(
                div()
                    .absolute()
                    .top(px(4.0))
                    .left_0()
                    .h(px(4.0))
                    .w(relative(volume_fill))
                    .rounded_full()
                    .bg(palette.muted_text),
            )
            .child(
                div()
                    .id("volume-hit")
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full()
                    .on_click(
                        move |event: &ClickEvent, window: &mut Window, cx: &mut App| {
                            let Some(bounds) = vol_click_bounds.get() else {
                                return;
                            };
                            if bounds.size.width <= px(0.0) {
                                return;
                            }
                            let offset = event.position().x - bounds.origin.x;
                            let volume = volume_percent_from_offset(offset, bounds.size.width);
                            vol_click_command(Command::SetVolume(volume), window, cx);
                        },
                    ),
            );

        div()
            .flex()
            .flex_col()
            .gap(px(spacing.medium))
            .w_full()
            .px(px(spacing.large))
            .py(px(spacing.medium))
            .bg(palette.surface)
            .text_color(palette.muted_text)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(spacing.medium))
                    .child(prev_btn)
                    .child(play_pause_btn)
                    .child(next_btn)
                    .child(shuffle_btn)
                    .child(stop_btn),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .min_w_0()
                    .gap(px(spacing.small))
                    .child(
                        div()
                            .text_lg()
                            .text_color(status_color)
                            .text_ellipsis()
                            .child(text!(track_text)),
                    )
                    .when_some(track_path, |this, path| {
                        this.child(
                            div()
                                .text_sm()
                                .text_color(palette.muted_text)
                                .text_ellipsis()
                                .child(text!(path)),
                        )
                    })
                    .child(
                        div()
                            .text_sm()
                            .text_color(palette.muted_text)
                            .child(text!(status_text)),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(spacing.medium))
                    .child(div().flex_1().min_w_0().child(progress_bar))
                    .child(
                        div()
                            .text_sm()
                            .text_color(palette.muted_text)
                            .child(text!(time_text)),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(spacing.small))
                    .child(vol_down_btn)
                    .child(volume_slider)
                    .child(vol_up_btn),
            )
    }
}

fn command_button(
    label: &'static str,
    background: gpui::Rgba,
    foreground: gpui::Rgba,
    on_command: CommandAction,
    command: Command,
) -> impl IntoElement {
    div()
        .id(label.to_string())
        .child(text!(label))
        .px_3()
        .py_2()
        .bg(background)
        .text_color(foreground)
        .rounded(px(4.0))
        .cursor_pointer()
        .hover(|style| style.opacity(0.8))
        .on_click(move |_, window, cx| on_command(command.clone(), window, cx))
}

/// Formats a track label, preferring `Artist — Title` when tags are available.
fn track_label(snapshot: &StatusSnapshot) -> String {
    match (snapshot.artist.as_deref(), snapshot.title.as_deref()) {
        (Some(artist), Some(title)) => format!("{artist} — {title}"),
        (Some(artist), None) => artist.to_string(),
        (None, Some(title)) => title.to_string(),
        (None, None) => snapshot
            .track
            .as_deref()
            .map(track_display_name)
            .unwrap_or_else(|| "(no track)".to_string()),
    }
}

fn track_display_name(raw_path: &str) -> String {
    let path = Path::new(raw_path);
    path.file_stem()
        .or_else(|| path.file_name())
        .and_then(|name| name.to_str())
        .unwrap_or(raw_path)
        .to_string()
}

fn format_time(milliseconds: Option<u64>) -> String {
    let Some(milliseconds) = milliseconds else {
        return "--:--".to_string();
    };
    let total_seconds = milliseconds / 1000;
    let minutes = total_seconds / 60;
    let seconds = total_seconds % 60;
    format!("{minutes:02}:{seconds:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> StatusSnapshot {
        StatusSnapshot {
            state: PlaybackState::Playing,
            volume: 80,
            index: Some(0),
            total: 1,
            track: Some("/music/fallback.flac".into()),
            elapsed_ms: Some(84_000),
            duration_ms: Some(225_000),
            title: Some("Song".into()),
            artist: Some("Artist".into()),
            queue_version: None,
        }
    }

    #[test]
    fn formats_time_with_minutes_and_seconds() {
        assert_eq!(format_time(Some(84_000)), "01:24");
        assert_eq!(format_time(Some(225_000)), "03:45");
        assert_eq!(format_time(Some(3_600_000)), "60:00");
        assert_eq!(format_time(None), "--:--");
    }

    #[test]
    fn computes_volume_percent_from_click_offset() {
        assert_eq!(volume_percent_from_offset(px(0.0), px(200.0)), 0);
        assert_eq!(volume_percent_from_offset(px(100.0), px(200.0)), 50);
        assert_eq!(volume_percent_from_offset(px(200.0), px(200.0)), 100);
        assert_eq!(volume_percent_from_offset(px(-10.0), px(200.0)), 0);
        assert_eq!(volume_percent_from_offset(px(250.0), px(200.0)), 100);
        assert_eq!(volume_percent_from_offset(px(10.0), px(0.0)), 0);
        assert_eq!(volume_percent_from_offset(px(125.0), px(200.0)), 63);
    }

    #[test]
    fn prefers_artist_and_title_over_filename() {
        assert_eq!(track_label(&sample()), "Artist — Song");

        let mut only_title = sample();
        only_title.artist = None;
        assert_eq!(track_label(&only_title), "Song");

        let mut only_artist = sample();
        only_artist.title = None;
        assert_eq!(track_label(&only_artist), "Artist");

        let mut no_tags = sample();
        no_tags.title = None;
        no_tags.artist = None;
        assert_eq!(track_label(&no_tags), "fallback");
    }
}
