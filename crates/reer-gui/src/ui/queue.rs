//! Queue list rendering and in-memory filtering helpers.

use std::path::PathBuf;
use std::rc::Rc;

use gpui::{
    App, FocusHandle, IntoElement, ParentElement, RenderOnce, Window, div, prelude::*, px, text,
};

use crate::theme::Palette;

/// A track in the daemon queue together with its display name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueEntry {
    pub raw_path: PathBuf,
    pub display_name: String,
}

impl QueueEntry {
    pub fn new(raw_path: PathBuf) -> Self {
        let display_name = raw_path
            .file_stem()
            .or_else(|| raw_path.file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| raw_path.display().to_string());
        Self {
            raw_path,
            display_name,
        }
    }

    /// Parses a line produced by the daemon's `list` command:
    /// `> [3] /music/Artist/Track.flac`.
    pub fn from_list_line(line: &str) -> Option<Self> {
        let (_, path) = line.split_once("] ")?;
        Some(Self::new(PathBuf::from(path)))
    }

    fn matches(&self, query: &str) -> bool {
        if query.is_empty() {
            return true;
        }
        let query = query.to_lowercase();
        self.display_name.to_lowercase().contains(&query)
            || self
                .raw_path
                .to_string_lossy()
                .to_lowercase()
                .contains(&query)
    }
}

/// Returns original queue indices matching `query` (case-insensitive substring
/// search over both the display name and the raw path).
pub fn filtered_indices(entries: &[QueueEntry], query: &str) -> Vec<usize> {
    let query = query.trim();
    entries
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| entry.matches(query).then_some(index))
        .collect()
}

/// Callback invoked for a queue row, always with the **original** queue index.
pub type QueueIndexAction = Rc<dyn Fn(usize, &mut Window, &mut App)>;

/// Stateless queue list.  All state lives in the parent view; this component
/// only renders the visible subset and forwards the original indices back.
#[derive(gpui::IntoElement)]
pub struct QueueView {
    entries: Vec<QueueEntry>,
    filtered: Vec<usize>,
    selected: Option<usize>,
    current: Option<usize>,
    focus_handle: FocusHandle,
    on_select: QueueIndexAction,
    on_play: QueueIndexAction,
    on_remove: QueueIndexAction,
}

impl QueueView {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        entries: Vec<QueueEntry>,
        filtered: Vec<usize>,
        selected: Option<usize>,
        current: Option<usize>,
        focus_handle: FocusHandle,
        on_select: QueueIndexAction,
        on_play: QueueIndexAction,
        on_remove: QueueIndexAction,
    ) -> Self {
        Self {
            entries,
            filtered,
            selected,
            current,
            focus_handle,
            on_select,
            on_play,
            on_remove,
        }
    }
}

impl RenderOnce for QueueView {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let palette = Palette::default();

        let mut list = div()
            .id("queue-list")
            .flex()
            .flex_col()
            .gap_1()
            .flex_1()
            .w_full()
            .p_2()
            .overflow_y_scroll()
            .track_focus(&self.focus_handle)
            .key_context("Queue")
            .on_mouse_down(gpui::MouseButton::Left, {
                let focus_handle = self.focus_handle.clone();
                move |_, window, cx| window.focus(&focus_handle, cx)
            });

        if self.entries.is_empty() {
            list = list.child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .py_8()
                    .text_color(palette.muted_text)
                    .child(text!("Очередь пуста — перетащите файлы или нажмите Add")),
            );
        } else if self.filtered.is_empty() {
            list = list.child(
                div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .py_8()
                    .text_color(palette.muted_text)
                    .child(text!("Ничего не найдено")),
            );
        } else {
            for &index in &self.filtered {
                let entry = &self.entries[index];
                let is_selected = self.selected == Some(index);
                let is_current = self.current == Some(index);

                let on_select = self.on_select.clone();
                let on_play = self.on_play.clone();
                let on_remove = self.on_remove.clone();

                let row = div()
                    .id(("queue-row", index))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_3()
                    .px_2()
                    .py_1()
                    .rounded(px(4.0))
                    .cursor_pointer()
                    .when(is_selected, |style| style.bg(palette.surface))
                    .hover(|style| style.bg(palette.surface))
                    .on_click(move |_, window, cx| {
                        on_select(index, window, cx);
                    })
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .when(is_current, |style| style.text_color(palette.accent))
                                    .child(text!(entry.display_name.clone()))
                                    .text_ellipsis(),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(palette.muted_text)
                                    .text_ellipsis()
                                    .child(text!(entry.raw_path.display().to_string())),
                            ),
                    )
                    .child(
                        div()
                            .id(("queue-play", index))
                            .px_2()
                            .py_1()
                            .rounded(px(3.0))
                            .text_color(palette.accent)
                            .child(text!("▶"))
                            .hover(|style| style.bg(palette.bg))
                            .on_click(move |_, window, cx| {
                                cx.stop_propagation();
                                on_play(index, window, cx);
                            }),
                    )
                    .child(
                        div()
                            .id(("queue-remove", index))
                            .px_2()
                            .py_1()
                            .rounded(px(3.0))
                            .text_color(palette.error)
                            .child(text!("✕"))
                            .hover(|style| style.bg(palette.bg))
                            .on_click(move |_, window, cx| {
                                cx.stop_propagation();
                                on_remove(index, window, cx);
                            }),
                    );

                list = list.child(row);
            }
        }

        list
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(path: &str) -> QueueEntry {
        QueueEntry::new(PathBuf::from(path))
    }

    #[test]
    fn parses_list_lines_with_and_without_current_marker() {
        assert_eq!(
            QueueEntry::from_list_line("> [0] /music/Artist/Track.flac"),
            Some(entry("/music/Artist/Track.flac"))
        );
        assert_eq!(
            QueueEntry::from_list_line("  [12] /music/Other Song.mp3"),
            Some(entry("/music/Other Song.mp3"))
        );
        assert_eq!(QueueEntry::from_list_line("not a queue line"), None);
    }

    #[test]
    fn display_name_prefers_file_stem() {
        assert_eq!(
            entry("/music/Artist/My Track.flac").display_name,
            "My Track"
        );
        assert_eq!(entry("/music/dir.with.dots/song").display_name, "song");
    }

    #[test]
    fn filtering_is_case_insensitive_and_returns_original_indices() {
        let entries = vec![
            entry("/music/Alpha Song.flac"),
            entry("/music/beta.mp3"),
            entry("/other/Gamma.flac"),
        ];

        assert_eq!(filtered_indices(&entries, ""), vec![0, 1, 2]);
        assert_eq!(filtered_indices(&entries, "alpha"), vec![0]);
        assert_eq!(filtered_indices(&entries, "BETA"), vec![1]);
        // Matches the raw path even when the display name does not contain it.
        assert_eq!(filtered_indices(&entries, "other"), vec![2]);
        assert_eq!(filtered_indices(&entries, "no-match"), Vec::<usize>::new());
    }

    #[test]
    fn filtering_preserves_original_indices_when_rows_are_hidden() {
        let entries = vec![
            entry("/music/one.flac"),
            entry("/music/two.flac"),
            entry("/music/three.flac"),
        ];

        let visible = filtered_indices(&entries, "t");
        assert_eq!(visible, vec![1, 2]);
        // Rows render `visible` entries, but actions receive these original indices.
        assert_eq!(visible[0], 1);
        assert_eq!(visible[1], 2);
    }
}
