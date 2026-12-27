//! Queue list rendering and in-memory filtering helpers.

use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    App, ClickEvent, FocusHandle, IntoElement, ParentElement, RenderOnce, UniformListScrollHandle,
    Window, div, prelude::*, px, text, uniform_list,
};

use crate::theme::Palette;

/// A track in the daemon queue together with its display name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueEntry {
    pub raw_path: PathBuf,
    pub display_name: String,
    /// Precomputed lowercase `display_name + raw_path` for filtering.
    pub search_key: String,
}

impl QueueEntry {
    pub fn new(raw_path: PathBuf) -> Self {
        let display_name = raw_path
            .file_stem()
            .or_else(|| raw_path.file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| raw_path.display().to_string());
        let search_key = format!("{} {}", display_name, raw_path.display()).to_lowercase();
        Self {
            raw_path,
            display_name,
            search_key,
        }
    }

    /// Parses a line produced by the daemon's `list` command:
    /// `> [3] /music/Artist/Track.flac`.
    pub fn from_list_line(line: &str) -> Option<Self> {
        let (_, path) = line.split_once("] ")?;
        Some(Self::new(PathBuf::from(path)))
    }

    fn matches(&self, lowercase_query: &str) -> bool {
        lowercase_query.is_empty() || self.search_key.contains(lowercase_query)
    }
}

/// Returns original queue indices matching `query` (case-insensitive substring
/// search over both the display name and the raw path).
pub fn filtered_indices(entries: &[QueueEntry], query: &str) -> Vec<usize> {
    let query = query.trim().to_lowercase();
    entries
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| entry.matches(&query).then_some(index))
        .collect()
}

/// Mapping from filtered positions to original queue indices.
///
/// With an empty filter this is the identity mapping and allocates nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FilterMapping {
    Identity { len: usize },
    Filtered(Arc<[usize]>),
}

impl FilterMapping {
    pub fn len(&self) -> usize {
        match self {
            Self::Identity { len } => *len,
            Self::Filtered(indices) => indices.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Original queue index at filtered position `position`.
    pub fn get(&self, position: usize) -> Option<usize> {
        match self {
            Self::Identity { len } => (position < *len).then_some(position),
            Self::Filtered(indices) => indices.get(position).copied(),
        }
    }

    /// Filtered position of original index `index`, if visible.
    pub fn position_of(&self, index: usize) -> Option<usize> {
        match self {
            Self::Identity { len } => (index < *len).then_some(index),
            Self::Filtered(indices) => indices.binary_search(&index).ok(),
        }
    }

    pub fn contains(&self, index: usize) -> bool {
        self.position_of(index).is_some()
    }
}

/// Cached filter result for a queue snapshot.
///
/// Recomputed only when the queue or the filter query changes; repeated
/// `filtered()` calls return the same mapping.
pub struct FilterCache {
    queue: Arc<[QueueEntry]>,
    query: String,
    filtered: FilterMapping,
}

impl Default for FilterCache {
    fn default() -> Self {
        Self::new(Arc::from([]), "")
    }
}

impl FilterCache {
    pub fn new(queue: Arc<[QueueEntry]>, query: &str) -> Self {
        let filtered = compute_mapping(&queue, query);
        Self {
            queue,
            query: query.to_string(),
            filtered,
        }
    }

    pub fn set_queue(&mut self, queue: Arc<[QueueEntry]>) {
        self.queue = queue;
        self.recompute();
    }

    pub fn set_query(&mut self, query: &str) {
        if self.query != query {
            self.query = query.to_string();
            self.recompute();
        }
    }

    pub fn queue(&self) -> Arc<[QueueEntry]> {
        Arc::clone(&self.queue)
    }

    pub fn filtered(&self) -> FilterMapping {
        self.filtered.clone()
    }

    fn recompute(&mut self) {
        self.filtered = compute_mapping(&self.queue, &self.query);
    }
}

fn compute_mapping(queue: &[QueueEntry], query: &str) -> FilterMapping {
    if query.trim().is_empty() {
        FilterMapping::Identity { len: queue.len() }
    } else {
        FilterMapping::Filtered(Arc::from(filtered_indices(queue, query).as_slice()))
    }
}

/// Callback invoked for a queue row, always with the **original** queue index.
pub type QueueIndexAction = Rc<dyn Fn(usize, &mut Window, &mut App)>;

/// Stateless virtualized queue list. All state lives in the parent view; this
/// component only renders the visible subset and forwards the original indices
/// back to the parent.
#[derive(gpui::IntoElement)]
pub struct QueueView {
    entries: Arc<[QueueEntry]>,
    filtered: FilterMapping,
    selected: Option<usize>,
    current: Option<usize>,
    focus_handle: FocusHandle,
    scroll_handle: UniformListScrollHandle,
    on_select: QueueIndexAction,
    on_play: QueueIndexAction,
    on_remove: QueueIndexAction,
}

impl QueueView {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        entries: Arc<[QueueEntry]>,
        filtered: FilterMapping,
        selected: Option<usize>,
        current: Option<usize>,
        focus_handle: FocusHandle,
        scroll_handle: UniformListScrollHandle,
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
            scroll_handle,
            on_select,
            on_play,
            on_remove,
        }
    }
}

impl RenderOnce for QueueView {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let palette = Palette::default();
        let QueueView {
            entries,
            filtered,
            selected,
            current,
            focus_handle,
            scroll_handle,
            on_select,
            on_play,
            on_remove,
        } = self;

        let content = if entries.is_empty() {
            div()
                .flex()
                .flex_col()
                .flex_1()
                .items_center()
                .justify_center()
                .gap_2()
                .py_8()
                .text_color(palette.muted_text)
                .child(text!("Очередь пуста — перетащите файлы или нажмите Add"))
                .into_any_element()
        } else if filtered.is_empty() {
            div()
                .flex()
                .flex_1()
                .items_center()
                .justify_center()
                .py_8()
                .text_color(palette.muted_text)
                .child(text!("Ничего не найдено"))
                .into_any_element()
        } else {
            uniform_list("queue-list", filtered.len(), move |range, _window, _cx| {
                let mut rows = Vec::with_capacity(range.len());
                for position in range {
                    let Some(index) = filtered.get(position) else {
                        continue;
                    };
                    let Some(entry) = entries.get(index) else {
                        continue;
                    };
                    let is_selected = selected == Some(index);
                    let is_current = current == Some(index);

                    let on_select = on_select.clone();
                    let on_play = on_play.clone();
                    let on_remove = on_remove.clone();

                    let row = div()
                        .id(("queue-row", index))
                        .group("queue-row")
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
                        .on_click(
                            move |event: &ClickEvent, window: &mut Window, cx: &mut App| {
                                on_select(index, window, cx);
                                if event.click_count() >= 2 {
                                    on_play(index, window, cx);
                                }
                            },
                        )
                        .child(
                            div()
                                .w(px(36.0))
                                .flex_none()
                                .text_sm()
                                .text_color(palette.muted_text)
                                .child(text!(format!("{}", index + 1))),
                        )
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
                                .id(("queue-remove", index))
                                .flex_none()
                                .px_2()
                                .py_1()
                                .rounded(px(3.0))
                                .text_color(palette.error)
                                .invisible()
                                .group_hover("queue-row", |style| style.visible())
                                .hover(|style| style.bg(palette.bg))
                                .child(text!("✕"))
                                .on_click(move |_, window, cx| {
                                    cx.stop_propagation();
                                    on_remove(index, window, cx);
                                }),
                        );

                    rows.push(row);
                }
                rows
            })
            .track_scroll(&scroll_handle)
            .flex_1()
            .min_h_0()
            .w_full()
            .into_any_element()
        };

        div()
            .id("queue-root")
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .w_full()
            .p_2()
            .track_focus(&focus_handle)
            .key_context("Queue")
            .on_mouse_down(gpui::MouseButton::Left, move |_, window, cx| {
                window.focus(&focus_handle, cx)
            })
            .child(content)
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
    fn gui_filter_cache_and_original_index_mapping() {
        let entries: Arc<[QueueEntry]> = (0..1000)
            .map(|i| entry(&format!("/music/track_{i:03}.flac")))
            .collect::<Vec<_>>()
            .into();
        let cache = FilterCache::new(Arc::clone(&entries), "track_042");
        assert_eq!(cache.filtered().get(0), Some(42));
        assert_eq!(cache.filtered().len(), 1);
        // No queue/query change: the same Arc is handed out again.
        let FilterMapping::Filtered(first) = cache.filtered() else {
            panic!("expected Filtered mapping");
        };
        let FilterMapping::Filtered(second) = cache.filtered() else {
            panic!("expected Filtered mapping");
        };
        assert!(Arc::ptr_eq(&first, &second));

        // Empty query: identity mapping without allocating indices.
        let identity_cache = FilterCache::new(entries, "");
        assert_eq!(
            identity_cache.filtered(),
            FilterMapping::Identity { len: 1000 }
        );
        assert_eq!(identity_cache.filtered().get(999), Some(999));
        assert_eq!(identity_cache.filtered().get(1000), None);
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
