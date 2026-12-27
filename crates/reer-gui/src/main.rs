use std::env;
use std::path::{Path, PathBuf};
use std::process;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    App, Bounds, ClickEvent, Context, Entity, ExternalPaths, FocusHandle, Focusable, KeyBinding,
    PathPromptOptions, Render, ScrollStrategy, UniformListScrollHandle, Window, WindowBounds,
    WindowOptions, div, prelude::*, px, size, text,
};
use reer_core::client;
use reer_core::protocol::{Command, DEFAULT_VOLUME_STEP, Response};
use reer_core::socket::default_socket_path;
use reer_core::status::StatusSnapshot;
use reer_gui::state::{self, PlayerEvent};
use reer_gui::ui::controls::CommandAction;
use reer_gui::ui::filter::{self as filter_actions, FilterInput};
use reer_gui::ui::queue::{FilterCache, FilterMapping, QueueEntry, QueueIndexAction, QueueView};
use reer_gui::{ControlsBar, Palette, keybindings};

struct PlayerWindow {
    palette: Palette,
    snapshot: Option<StatusSnapshot>,
    last_error: Option<String>,
    connected: bool,
    socket_path: PathBuf,

    queue: Arc<[QueueEntry]>,
    filter_cache: FilterCache,
    last_queue_version: Option<u64>,
    queue_request_generation: state::GenerationTracker,
    queue_refresh_single_flight: state::SingleFlight,
    command_queue: state::CommandQueueHandle,
    last_window_title: Option<String>,
    selected_index: Option<usize>,
    filter_query: String,
    filter_active: bool,

    queue_focus: FocusHandle,
    queue_scroll: UniformListScrollHandle,
    filter_input: Entity<FilterInput>,
    _listener_guard: state::SocketListenerGuard,
}

impl PlayerWindow {
    fn new(socket_path: PathBuf, cx: &mut Context<Self>) -> Self {
        let queue_focus = cx.focus_handle();
        let filter_input = cx.new(FilterInput::new);

        cx.observe(&filter_input, |this, input, cx| {
            let query = input.read(cx).text().to_string();
            if this.filter_query != query {
                this.filter_query = query;
                let query = this.filter_query.clone();
                this.filter_cache.set_query(&query);
                this.ensure_selection_visible();
                cx.notify();
            }
        })
        .detach();

        let (snapshots, listener_guard) = state::spawn_socket_listener_at(socket_path.clone());

        cx.spawn(async move |this, cx| {
            while snapshots.recv_wake().await.is_ok() {
                let Some(update) = snapshots.take_update() else {
                    continue;
                };
                let updated = this.update(cx, |window, cx| {
                    if update.connected {
                        window.connected = true;
                        window.last_error = None;
                    }
                    if let Some(snapshot) = update.snapshot {
                        let needs_queue_refresh = state::queue_needs_refresh(
                            window.snapshot.as_ref(),
                            &snapshot,
                            window.last_queue_version,
                        );
                        window.snapshot = Some(snapshot);
                        // Progress snapshots must not clear the error banner.
                        window.connected = true;
                        if needs_queue_refresh {
                            window.refresh_queue(cx);
                        }
                    }
                    if let Some(reason) = update.disconnected {
                        window.connected = false;
                        window.last_error = Some(reason);
                    }
                    cx.notify();
                });

                if updated.is_err() {
                    // The window was closed; stop listening.
                    break;
                }
            }
        })
        .detach();

        let (result_tx, result_rx) = async_channel::unbounded::<Option<String>>();
        let command_queue = state::spawn_command_worker(socket_path.clone(), result_tx);
        cx.spawn(async move |this, cx| {
            while let Ok(result) = result_rx.recv().await {
                let updated = this.update(cx, |window, cx| {
                    match result {
                        Some(error) => window.last_error = Some(error),
                        None => {
                            window.last_error =
                                PlayerEvent::CommandSucceeded.next_error(&window.last_error)
                        }
                    }
                    // With queue versions, the subscribe snapshot that follows
                    // a mutating command triggers any needed reload; only fall
                    // back to an explicit List for older daemons.
                    let version_known = window
                        .snapshot
                        .as_ref()
                        .is_some_and(|snapshot| snapshot.queue_version.is_some());
                    if !version_known {
                        window.refresh_queue(cx);
                    }
                    cx.notify();
                });
                if updated.is_err() {
                    break;
                }
            }
        })
        .detach();

        Self {
            palette: Palette::default(),
            snapshot: None,
            last_error: Some("connecting to reerd…".to_string()),
            connected: false,
            socket_path,
            queue: Arc::default(),
            filter_cache: FilterCache::default(),
            last_queue_version: None,
            queue_request_generation: state::GenerationTracker::default(),
            queue_refresh_single_flight: state::SingleFlight::default(),
            command_queue,
            last_window_title: None,
            selected_index: None,
            filter_query: String::new(),
            filter_active: false,
            queue_focus,
            queue_scroll: UniformListScrollHandle::new(),
            filter_input,
            _listener_guard: listener_guard,
        }
    }

    fn refresh_queue(&mut self, cx: &mut Context<Self>) {
        if !self.queue_refresh_single_flight.begin() {
            // A List request is already running; SingleFlight remembers that
            // one rerun is wanted after it finishes.
            return;
        }
        self.start_queue_refresh(cx);
    }

    fn start_queue_refresh(&mut self, cx: &mut Context<Self>) {
        let generation = self.queue_request_generation.begin();
        let requested_version = self
            .snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.queue_version);
        let socket_path = self.socket_path.clone();

        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { client::send_command(&socket_path, &Command::List) })
                .await;

            this.update(cx, |window, cx| {
                let is_current = window.queue_request_generation.is_current(generation);
                let rerun = window.queue_refresh_single_flight.finish();
                if !is_current {
                    // A newer List request superseded this one.
                    if rerun {
                        window.start_queue_refresh(cx);
                    }
                    return;
                }
                match result {
                    Ok(Response::Ok(lines)) => {
                        let queue: Arc<[QueueEntry]> = lines
                            .iter()
                            .filter_map(|line| QueueEntry::from_list_line(line))
                            .collect::<Vec<_>>()
                            .into();
                        window.queue = Arc::clone(&queue);
                        window.filter_cache.set_queue(queue);
                        window.last_queue_version = requested_version;

                        if window
                            .selected_index
                            .is_some_and(|index| index >= window.queue.len())
                        {
                            window.selected_index = None;
                        }
                        if window.selected_index.is_none() {
                            window.selected_index = window
                                .snapshot
                                .as_ref()
                                .and_then(|snapshot| snapshot.index)
                                .filter(|index| *index < window.queue.len());
                        }
                        window.ensure_selection_visible();
                    }
                    Ok(Response::Err(message)) => {
                        window.last_error = Some(message);
                    }
                    Err(error) => {
                        window.last_error = Some(error.to_string());
                    }
                }
                if rerun {
                    window.start_queue_refresh(cx);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn send_command(&mut self, command: Command, cx: &mut Context<Self>) {
        self.send_commands(vec![command], cx);
    }

    fn send_commands(&mut self, commands: Vec<Command>, _cx: &mut Context<Self>) {
        if commands.is_empty() {
            return;
        }
        // FIFO worker: commands always reach the daemon in enqueue order.
        let _ = self.command_queue.enqueue(commands);
    }

    fn add_paths(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        if paths.is_empty() {
            return;
        }
        self.send_commands(paths.into_iter().map(Command::Add).collect(), cx);
    }

    fn open_add_dialog(&mut self, _: &ClickEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: true,
            multiple: true,
            prompt: Some("Добавить треки или папки".into()),
        });

        cx.spawn(async move |this, cx| match receiver.await {
            Ok(Ok(Some(paths))) => {
                this.update(cx, |window, cx| window.add_paths(paths, cx))
                    .ok();
            }
            Ok(Ok(None)) => {}
            Ok(Err(error)) => {
                this.update(cx, |window, cx| {
                    window.last_error = Some(error.to_string());
                    cx.notify();
                })
                .ok();
            }
            Err(error) => {
                this.update(cx, |window, cx| {
                    window.last_error = Some(error.to_string());
                    cx.notify();
                })
                .ok();
            }
        })
        .detach();
    }

    fn ensure_selection_visible(&mut self) {
        let filtered = self.filter_cache.filtered();
        if filtered.is_empty() {
            self.selected_index = None;
            return;
        }
        if !self
            .selected_index
            .is_some_and(|index| filtered.contains(index))
        {
            self.selected_index = filtered.get(0);
        }
    }

    fn visible_indices(&self) -> FilterMapping {
        self.filter_cache.filtered()
    }

    fn move_selection(&mut self, delta: isize) {
        let filtered = self.visible_indices();
        self.selected_index = state::move_selection(self.selected_index, &filtered, delta);
        self.scroll_to_selected();
    }

    fn scroll_to_selected(&self) {
        let filtered = self.visible_indices();
        if let Some(position) = self
            .selected_index
            .and_then(|index| filtered.position_of(index))
        {
            self.queue_scroll
                .scroll_to_item(position, ScrollStrategy::Nearest);
        }
    }

    fn clear_queue(&mut self, _: &ClickEvent, _window: &mut Window, cx: &mut Context<Self>) {
        self.send_command(Command::Clear, cx);
    }

    fn dismiss_error(&mut self, _: &ClickEvent, _window: &mut Window, cx: &mut Context<Self>) {
        self.last_error = None;
        cx.notify();
    }

    fn select_index(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.selected_index = Some(index);
        window.focus(&self.queue_focus, cx);
        cx.notify();
    }

    fn play_index(&mut self, index: usize, _window: &mut Window, cx: &mut Context<Self>) {
        self.selected_index = Some(index);
        self.send_command(Command::Play(Some(index)), cx);
    }

    fn remove_index(&mut self, index: usize, _window: &mut Window, cx: &mut Context<Self>) {
        self.selected_index = None;
        self.send_command(Command::Remove(index), cx);
    }

    fn toggle_play(&mut self, _: &keybindings::TogglePlay, _: &mut Window, cx: &mut Context<Self>) {
        self.send_command(Command::Toggle, cx);
    }

    fn stop_playback(
        &mut self,
        _: &keybindings::StopPlayback,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.send_command(Command::Stop, cx);
    }

    fn next_track(&mut self, _: &keybindings::NextTrack, _: &mut Window, cx: &mut Context<Self>) {
        self.send_command(Command::NextTrack, cx);
    }

    fn prev_track(&mut self, _: &keybindings::PrevTrack, _: &mut Window, cx: &mut Context<Self>) {
        self.send_command(Command::PrevTrack, cx);
    }

    fn shuffle_queue(
        &mut self,
        _: &keybindings::ShuffleQueue,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.send_command(Command::Shuffle, cx);
    }

    fn volume_up(&mut self, _: &keybindings::VolumeUp, _: &mut Window, cx: &mut Context<Self>) {
        self.send_command(Command::VolumeUp(DEFAULT_VOLUME_STEP), cx);
    }

    fn volume_down(&mut self, _: &keybindings::VolumeDown, _: &mut Window, cx: &mut Context<Self>) {
        self.send_command(Command::VolumeDown(DEFAULT_VOLUME_STEP), cx);
    }

    fn select_next(&mut self, _: &keybindings::SelectNext, _: &mut Window, cx: &mut Context<Self>) {
        self.move_selection(1);
        cx.notify();
    }

    fn select_prev(&mut self, _: &keybindings::SelectPrev, _: &mut Window, cx: &mut Context<Self>) {
        self.move_selection(-1);
        cx.notify();
    }

    fn play_selected(
        &mut self,
        _: &keybindings::PlaySelected,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(index) = self.selected_index {
            self.send_command(Command::Play(Some(index)), cx);
        }
    }

    fn remove_selected(
        &mut self,
        _: &keybindings::RemoveSelected,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(index) = self.selected_index {
            self.selected_index = None;
            self.send_command(Command::Remove(index), cx);
        }
    }

    fn focus_filter(
        &mut self,
        _: &keybindings::FocusFilter,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.filter_active = true;
        let focus_handle = self.filter_input.read(cx).focus_handle(cx);
        window.focus(&focus_handle, cx);
        cx.notify();
    }

    fn clear_filter(
        &mut self,
        _: &keybindings::ClearFilter,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.filter_active = false;
        self.filter_input
            .update(cx, |input, cx| input.clear(window, cx));
        self.filter_query.clear();
        self.filter_cache.set_query("");
        self.ensure_selection_visible();
        window.focus(&self.queue_focus, cx);
        cx.notify();
    }

    fn quit(&mut self, _: &keybindings::Quit, _: &mut Window, cx: &mut Context<Self>) {
        cx.quit();
    }

    fn update_window_title(&mut self, window: &mut Window) {
        let title = self
            .snapshot
            .as_ref()
            .and_then(snapshot_display_name)
            .map(|track| format!("reer — {track}"))
            .unwrap_or_else(|| "reer".to_string());
        if self.last_window_title.as_deref() != Some(title.as_str()) {
            window.set_window_title(&title);
            self.last_window_title = Some(title);
        }
    }
}

fn snapshot_display_name(snapshot: &StatusSnapshot) -> Option<String> {
    match (snapshot.artist.as_deref(), snapshot.title.as_deref()) {
        (Some(artist), Some(title)) => Some(format!("{artist} — {title}")),
        (Some(artist), None) => Some(artist.to_string()),
        (None, Some(title)) => Some(title.to_string()),
        (None, None) => snapshot.track.as_deref().map(track_display_name),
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

impl Render for PlayerWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.update_window_title(window);

        let palette = self.palette;
        let filtered = self.visible_indices();
        let filter_visible = self.filter_active || !self.filter_query.is_empty();

        let entity = cx.entity();
        let on_command: CommandAction = {
            let entity = entity.clone();
            Rc::new(move |command, _window, cx| {
                entity.update(cx, |this, cx| this.send_command(command, cx));
            })
        };
        let on_select: QueueIndexAction = {
            let entity = entity.clone();
            Rc::new(move |index, window, cx| {
                entity.update(cx, |this, cx| this.select_index(index, window, cx));
            })
        };
        let on_play: QueueIndexAction = {
            let entity = entity.clone();
            Rc::new(move |index, window, cx| {
                entity.update(cx, |this, cx| this.play_index(index, window, cx));
            })
        };
        let on_remove: QueueIndexAction = {
            let entity = entity.clone();
            Rc::new(move |index, window, cx| {
                entity.update(cx, |this, cx| this.remove_index(index, window, cx));
            })
        };

        let drop_entity = entity.clone();
        let count_label = if self.filter_query.trim().is_empty() {
            format!("Queue ({})", self.queue.len())
        } else {
            format!("Queue ({} / {})", filtered.len(), self.queue.len())
        };

        let mut root = div()
            .id("player-root")
            .flex()
            .flex_col()
            .size_full()
            .key_context("PlayerWindow")
            .bg(palette.bg)
            .text_color(palette.muted_text)
            .border_2()
            .border_color(palette.bg)
            .on_action(cx.listener(Self::toggle_play))
            .on_action(cx.listener(Self::stop_playback))
            .on_action(cx.listener(Self::next_track))
            .on_action(cx.listener(Self::prev_track))
            .on_action(cx.listener(Self::shuffle_queue))
            .on_action(cx.listener(Self::volume_up))
            .on_action(cx.listener(Self::volume_down))
            .on_action(cx.listener(Self::select_next))
            .on_action(cx.listener(Self::select_prev))
            .on_action(cx.listener(Self::play_selected))
            .on_action(cx.listener(Self::remove_selected))
            .on_action(cx.listener(Self::focus_filter))
            .on_action(cx.listener(Self::clear_filter))
            .on_action(cx.listener(Self::quit))
            .on_drop(move |paths: &ExternalPaths, _window, cx: &mut App| {
                let paths = paths.paths().to_vec();
                drop_entity.update(cx, |window, cx| window.add_paths(paths, cx));
            })
            .drag_over::<ExternalPaths>(move |style, _, _, _| style.border_color(palette.accent))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .px_3()
                    .py_2()
                    .border_b_1()
                    .border_color(palette.surface)
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_3()
                            .child(div().text_color(palette.accent).child(text!(count_label))),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .id("clear-button")
                                    .px_3()
                                    .py_1()
                                    .rounded(px(4.0))
                                    .bg(palette.surface)
                                    .text_color(palette.muted_text)
                                    .cursor_pointer()
                                    .hover(|style| style.bg(palette.bg))
                                    .child(text!("Clear"))
                                    .on_click(cx.listener(Self::clear_queue)),
                            )
                            .child(
                                div()
                                    .id("add-button")
                                    .px_3()
                                    .py_1()
                                    .rounded(px(4.0))
                                    .bg(palette.surface)
                                    .text_color(palette.accent)
                                    .cursor_pointer()
                                    .hover(|style| style.bg(palette.bg))
                                    .child(text!("Add..."))
                                    .on_click(cx.listener(Self::open_add_dialog)),
                            ),
                    ),
            )
            .when(filter_visible, |this| {
                this.child(div().px_3().py_2().child(self.filter_input.clone()))
            });

        if let Some(error) = &self.last_error {
            root = root.child(
                div()
                    .mx_3()
                    .mb_2()
                    .px_3()
                    .py_2()
                    .rounded(px(4.0))
                    .bg(palette.surface)
                    .text_color(palette.error)
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(div().min_w_0().text_ellipsis().child(text!(error.clone())))
                    .child(
                        div()
                            .id("dismiss-error")
                            .px_2()
                            .rounded(px(3.0))
                            .cursor_pointer()
                            .hover(|style| style.bg(palette.bg))
                            .child(text!("✕"))
                            .on_click(cx.listener(Self::dismiss_error)),
                    ),
            );
        }

        root.child(QueueView::new(
            self.queue.clone(),
            filtered,
            self.selected_index,
            self.snapshot.as_ref().and_then(|snapshot| snapshot.index),
            self.queue_focus.clone(),
            self.queue_scroll.clone(),
            on_select,
            on_play,
            on_remove,
        ))
        .child(ControlsBar::new(
            self.snapshot.clone(),
            self.connected,
            on_command,
        ))
    }
}

fn main() {
    let socket_path = parse_socket_path();
    gpui_platform::application().run(move |cx: &mut App| {
        cx.bind_keys([
            KeyBinding::new("space", keybindings::TogglePlay, Some("!FilterInput")),
            KeyBinding::new("j", keybindings::SelectNext, Some("!FilterInput")),
            KeyBinding::new("k", keybindings::SelectPrev, Some("!FilterInput")),
            KeyBinding::new("enter", keybindings::PlaySelected, Some("!FilterInput")),
            KeyBinding::new("d", keybindings::RemoveSelected, Some("!FilterInput")),
            KeyBinding::new("n", keybindings::NextTrack, Some("!FilterInput")),
            KeyBinding::new("p", keybindings::PrevTrack, Some("!FilterInput")),
            KeyBinding::new("s", keybindings::ShuffleQueue, Some("!FilterInput")),
            KeyBinding::new("x", keybindings::StopPlayback, Some("!FilterInput")),
            KeyBinding::new("=", keybindings::VolumeUp, Some("!FilterInput")),
            KeyBinding::new("-", keybindings::VolumeDown, Some("!FilterInput")),
            KeyBinding::new("/", keybindings::FocusFilter, Some("!FilterInput")),
            KeyBinding::new("escape", keybindings::ClearFilter, None),
            KeyBinding::new("q", keybindings::Quit, Some("!FilterInput")),
            KeyBinding::new("backspace", filter_actions::Backspace, Some("FilterInput")),
            KeyBinding::new("delete", filter_actions::Delete, Some("FilterInput")),
            KeyBinding::new("left", filter_actions::Left, Some("FilterInput")),
            KeyBinding::new("right", filter_actions::Right, Some("FilterInput")),
            KeyBinding::new(
                "shift-left",
                filter_actions::SelectLeft,
                Some("FilterInput"),
            ),
            KeyBinding::new(
                "shift-right",
                filter_actions::SelectRight,
                Some("FilterInput"),
            ),
            KeyBinding::new("home", filter_actions::Home, Some("FilterInput")),
            KeyBinding::new("end", filter_actions::End, Some("FilterInput")),
            KeyBinding::new("ctrl-a", filter_actions::SelectAll, Some("FilterInput")),
            KeyBinding::new("ctrl-v", filter_actions::Paste, Some("FilterInput")),
            KeyBinding::new("ctrl-c", filter_actions::Copy, Some("FilterInput")),
            KeyBinding::new("ctrl-x", filter_actions::Cut, Some("FilterInput")),
        ]);

        let bounds = Bounds::centered(None, size(px(800.0), px(560.0)), cx);
        if let Err(err) = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..Default::default()
            },
            move |window, cx| {
                let view = cx.new(|cx| PlayerWindow::new(socket_path, cx));
                let queue_focus = view.read(cx).queue_focus.clone();
                window.focus(&queue_focus, cx);
                view.update(cx, |view, cx| view.refresh_queue(cx));
                view
            },
        ) {
            eprintln!("error: failed to open the player window: {err}");
            process::exit(1);
        }

        cx.activate(true);
    });
}

fn parse_socket_path() -> PathBuf {
    let mut socket = default_socket_path();
    let mut args = env::args().skip(1);

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--socket" | "-s" => {
                socket = match args.next() {
                    Some(path) => PathBuf::from(path),
                    None => {
                        eprintln!("error: missing path after {arg}");
                        process::exit(2);
                    }
                };
            }
            "--help" | "-h" => {
                println!(
                    "reer-gui — graphical client for reerd\n\nUSAGE:\n    reer-gui [--socket <PATH>]"
                );
                process::exit(0);
            }
            other => {
                eprintln!("error: unexpected argument: {other}");
                process::exit(2);
            }
        }
    }

    socket
}
