use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;

use async_channel::Receiver;
use reer_core::client::SubscriptionHandle;
use reer_core::protocol::{Command, Response};
use reer_core::status::StatusSnapshot;

use crate::ui::queue::FilterMapping;

/// Moves the queue selection by `delta` positions within `visible` (original
/// queue indices), clamping at both ends and handling an empty list safely.
///
/// `visible` is sorted ascending, so the current position is found with a
/// binary search.
pub fn move_selection(
    selected: Option<usize>,
    visible: &FilterMapping,
    delta: isize,
) -> Option<usize> {
    let len = visible.len();
    if len == 0 {
        return None;
    }

    let position = selected.and_then(|index| visible.position_of(index));
    let next = match position {
        Some(position) => (position as isize + delta).clamp(0, len as isize - 1) as usize,
        None if delta > 0 => 0,
        None => len - 1,
    };
    visible.get(next)
}

/// Events produced by the daemon connection thread.
#[derive(Debug, Clone)]
pub enum PlayerEvent {
    /// A fresh playback snapshot received from `reerd`.
    Snapshot(StatusSnapshot),
    /// The connection to `reerd` was (re)established.
    Connected,
    /// A user command completed successfully.
    CommandSucceeded,
    /// The connection was lost or could not be established.
    Disconnected(String),
}

impl PlayerEvent {
    /// Computes the next `last_error` value for this event.
    ///
    /// Progress snapshots deliberately do not clear an existing error:
    /// only a successful user command, a fresh connection, or manual
    /// dismissal clears the banner.
    pub fn next_error(&self, current: &Option<String>) -> Option<String> {
        match self {
            PlayerEvent::Snapshot(_) => current.clone(),
            PlayerEvent::Disconnected(reason) => Some(reason.clone()),
            PlayerEvent::Connected | PlayerEvent::CommandSucceeded => None,
        }
    }
}

/// Monotonic generation counter guarding asynchronous queue refreshes.
#[derive(Debug, Default, Clone)]
pub struct GenerationTracker {
    current: u64,
}

impl GenerationTracker {
    /// Starts a new generation and returns its id.
    pub fn begin(&mut self) -> u64 {
        self.current = self.current.wrapping_add(1);
        self.current
    }

    /// Returns `true` only for the most recently begun generation.
    pub fn is_current(&self, generation: u64) -> bool {
        generation == self.current
    }
}

/// Decides whether `snapshot` requires reloading the queue list.
///
/// With a daemon-reported `queue_version`, only version changes (or the
/// first snapshot) trigger a `List` request. Without one (older daemon),
/// fall back to comparing total/index/track.
pub fn queue_needs_refresh(
    previous: Option<&StatusSnapshot>,
    snapshot: &StatusSnapshot,
    last_queue_version: Option<u64>,
) -> bool {
    match snapshot.queue_version {
        Some(version) => last_queue_version != Some(version),
        None => match previous {
            None => true,
            Some(previous) => {
                previous.total != snapshot.total
                    || previous.index != snapshot.index
                    || previous.track != snapshot.track
            }
        },
    }
}

/// Coalescing channel for daemon snapshots: only the newest snapshot is
/// retained, so a lagging UI never accumulates a queue of stale snapshots.
pub struct SnapshotSender {
    shared: Arc<SnapshotShared>,
}

/// Receiving end of [`snapshot_channel`].
pub struct SnapshotReceiver {
    shared: Arc<SnapshotShared>,
    wake_rx: Receiver<()>,
}

struct SnapshotShared {
    state: Mutex<LatestState>,
    wake_tx: async_channel::Sender<()>,
}

#[derive(Default)]
struct LatestState {
    snapshot: Option<StatusSnapshot>,
    connected_pending: bool,
    disconnected: Option<String>,
}

/// One drained batch of pending listener state.
pub struct LatestUpdate {
    pub snapshot: Option<StatusSnapshot>,
    pub connected: bool,
    pub disconnected: Option<String>,
}

/// Creates a coalescing snapshot channel.
pub fn snapshot_channel() -> (SnapshotSender, SnapshotReceiver) {
    let (wake_tx, wake_rx) = async_channel::bounded(1);
    let shared = Arc::new(SnapshotShared {
        state: Mutex::new(LatestState::default()),
        wake_tx,
    });
    (
        SnapshotSender {
            shared: Arc::clone(&shared),
        },
        SnapshotReceiver { shared, wake_rx },
    )
}

impl SnapshotSender {
    fn wake(&self) {
        let _ = self.shared.wake_tx.try_send(());
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, LatestState> {
        self.shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Stores `snapshot` as the newest pending snapshot, replacing any
    /// not-yet-consumed older one.
    pub fn send_snapshot(&self, snapshot: StatusSnapshot) {
        self.lock_state().snapshot = Some(snapshot);
        self.wake();
    }

    pub fn send_connected(&self) {
        let mut state = self.lock_state();
        state.connected_pending = true;
        state.disconnected = None;
        drop(state);
        self.wake();
    }

    pub fn send_disconnected(&self, reason: String) {
        self.lock_state().disconnected = Some(reason);
        self.wake();
    }
}

impl SnapshotReceiver {
    /// Waits for the next pending update (latest-wins coalescing).
    pub async fn recv_wake(&self) -> Result<(), async_channel::RecvError> {
        self.wake_rx.recv().await
    }

    /// Drains the pending update, if any.
    pub fn take_update(&self) -> Option<LatestUpdate> {
        let mut state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.snapshot.is_none() && !state.connected_pending && state.disconnected.is_none() {
            return None;
        }
        Some(LatestUpdate {
            snapshot: state.snapshot.take(),
            connected: std::mem::replace(&mut state.connected_pending, false),
            disconnected: state.disconnected.take(),
        })
    }
}

/// Single-flight guard for queue refresh requests.
#[derive(Debug, Default, Clone, Copy)]
pub struct SingleFlight {
    in_flight: bool,
    pending: bool,
}

impl SingleFlight {
    /// Tries to start a request. Returns `false` (and remembers that a
    /// rerun is wanted) when one is already in flight.
    pub fn begin(&mut self) -> bool {
        if self.in_flight {
            self.pending = true;
            false
        } else {
            self.in_flight = true;
            true
        }
    }

    /// Marks the current request finished. Returns `true` when a pending
    /// rerun should start immediately (the flight stays occupied).
    pub fn finish(&mut self) -> bool {
        if self.pending {
            self.pending = false;
            true
        } else {
            self.in_flight = false;
            false
        }
    }

    pub fn is_in_flight(&self) -> bool {
        self.in_flight
    }
}

/// Sends commands to the daemon strictly sequentially, returning the last
/// error of the batch (if any). Used by the GUI command worker.
pub fn send_commands_sequentially(socket_path: &Path, commands: Vec<Command>) -> Option<String> {
    let mut last_error = None;
    for command in &commands {
        match reer_core::client::send_command(socket_path, command) {
            Ok(Response::Ok(_)) => {}
            Ok(Response::Err(message)) => last_error = Some(message),
            Err(error) => last_error = Some(error.to_string()),
        }
    }
    last_error
}

/// Handle to the single sequential GUI command worker thread.
pub struct CommandQueueHandle {
    tx: Option<mpsc::Sender<Vec<Command>>>,
    thread: Option<thread::JoinHandle<()>>,
}

/// Starts the FIFO command worker for `socket_path`, reporting each batch's
/// result (`None` = success) on `results`.
pub fn spawn_command_worker(
    socket_path: PathBuf,
    results: async_channel::Sender<Option<String>>,
) -> CommandQueueHandle {
    let (tx, rx) = mpsc::channel::<Vec<Command>>();
    let thread = thread::spawn(move || {
        while let Ok(commands) = rx.recv() {
            let result = send_commands_sequentially(&socket_path, commands);
            if results.send_blocking(result).is_err() {
                break;
            }
        }
    });
    CommandQueueHandle {
        tx: Some(tx),
        thread: Some(thread),
    }
}

impl CommandQueueHandle {
    /// Enqueues a batch of commands at the tail of the FIFO queue.
    pub fn enqueue(&self, commands: Vec<Command>) -> bool {
        match &self.tx {
            Some(tx) => tx.send(commands).is_ok(),
            None => false,
        }
    }

    fn stop_inner(&mut self) {
        drop(self.tx.take());
    }

    /// Stops the worker and waits for it to exit.
    pub fn shutdown(mut self) {
        self.stop_inner();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for CommandQueueHandle {
    fn drop(&mut self) {
        // Close the queue; the worker exits after its current batch. The
        // thread handle is detached so window teardown never blocks on a
        // long-running command.
        self.stop_inner();
    }
}

/// Starts a background thread that subscribes to the daemon at the default socket path.
pub fn spawn_socket_listener() -> (SnapshotReceiver, SocketListenerGuard) {
    spawn_socket_listener_at(reer_core::socket::default_socket_path())
}

/// Guard for the background socket-listener thread.
///
/// Dropping the guard (or calling [`stop`](Self::stop)) cancels the
/// subscription (immediate socket shutdown) and joins the thread, so closing
/// the window never leaks the listener thread or its socket.
pub struct SocketListenerGuard {
    subscription: SubscriptionHandle,
    handle: Option<thread::JoinHandle<()>>,
}

impl SocketListenerGuard {
    /// Cancels the subscription and waits for the listener thread to exit.
    pub fn stop(&mut self) {
        self.subscription.cancel();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for SocketListenerGuard {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Starts a background thread that subscribes to the daemon at `socket_path`.
///
/// The thread reconnects every second while the daemon is unavailable. Keep
/// the returned guard alive for as long as the listener should run.
pub fn spawn_socket_listener_at(socket_path: PathBuf) -> (SnapshotReceiver, SocketListenerGuard) {
    let (sender, receiver) = snapshot_channel();
    let subscription = SubscriptionHandle::new();
    let thread_subscription = subscription.clone();
    let handle = thread::spawn(move || listen(socket_path, sender, thread_subscription));
    (
        receiver,
        SocketListenerGuard {
            subscription,
            handle: Some(handle),
        },
    )
}

fn sleep_cancellable(duration: Duration, subscription: &SubscriptionHandle) {
    let deadline = std::time::Instant::now() + duration;
    while !subscription.is_cancelled() {
        let now = std::time::Instant::now();
        if now >= deadline {
            break;
        }
        thread::sleep(Duration::from_millis(50).min(deadline.saturating_duration_since(now)));
    }
}

fn listen(socket_path: PathBuf, sender: SnapshotSender, subscription: SubscriptionHandle) {
    loop {
        if subscription.is_cancelled() {
            return;
        }

        let mut announced = false;
        let result =
            reer_core::client::subscribe_cancellable(&socket_path, &subscription, &mut |line| {
                if let Some(snapshot) = reer_core::status::StatusSnapshot::from_wire(line) {
                    if !announced {
                        announced = true;
                        sender.send_connected();
                    }
                    sender.send_snapshot(snapshot);
                }
            });

        if subscription.is_cancelled() {
            return;
        }

        let reason = match result {
            Ok(()) => "reerd closed the connection".to_string(),
            Err(err) => err.to_string(),
        };

        sender.send_disconnected(reason);
        sleep_cancellable(Duration::from_secs(1), &subscription);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reer_core::queue::PlaybackState;

    fn filtered(indices: &[usize]) -> FilterMapping {
        FilterMapping::Filtered(Arc::from(indices))
    }

    #[test]
    fn selection_navigation_handles_empty_first_and_last() {
        assert_eq!(move_selection(None, &filtered(&[]), 1), None);
        assert_eq!(move_selection(Some(0), &filtered(&[]), -1), None);
        assert_eq!(move_selection(None, &filtered(&[5, 9]), 1), Some(5));
        assert_eq!(move_selection(None, &filtered(&[5, 9]), -1), Some(9));
        assert_eq!(move_selection(Some(5), &filtered(&[5, 9]), -1), Some(5));
        assert_eq!(move_selection(Some(9), &filtered(&[5, 9]), 1), Some(9));
        assert_eq!(move_selection(Some(5), &filtered(&[5, 9]), 1), Some(9));
        assert_eq!(move_selection(Some(9), &filtered(&[5, 9]), -1), Some(5));
    }

    #[test]
    fn gui_filter_identity_and_binary_search_navigation() {
        // Identity mapping for an empty filter: no index allocation.
        let identity = FilterMapping::Identity { len: 5000 };
        assert_eq!(identity.len(), 5000);
        assert_eq!(identity.get(4999), Some(4999));
        assert_eq!(identity.position_of(4999), Some(4999));
        assert_eq!(move_selection(Some(4999), &identity, 1), Some(4999));
        assert_eq!(move_selection(Some(0), &identity, -1), Some(0));

        // Filtered mapping over every second track of 5000.
        let indices: Arc<[usize]> = (0..5000).filter(|i| i % 2 == 0).collect::<Vec<_>>().into();
        let mapping = FilterMapping::Filtered(indices);
        assert_eq!(mapping.len(), 2500);
        assert_eq!(move_selection(Some(4), &mapping, 1), Some(6));
        assert_eq!(move_selection(Some(4), &mapping, -1), Some(2));
        assert_eq!(move_selection(Some(0), &mapping, -1), Some(0));
        assert_eq!(move_selection(Some(4998), &mapping, 1), Some(4998));
        // Selected index hidden by the filter: next selects the first visible.
        assert_eq!(move_selection(Some(7), &mapping, 1), Some(0));
        assert_eq!(move_selection(Some(7), &mapping, -1), Some(4998));
    }

    #[test]
    fn gui_snapshot_channel_coalesces_under_backpressure() {
        let (sender, receiver) = snapshot_channel();
        for elapsed_ms in 1..=50u64 {
            let mut snap = snapshot(Some(1));
            snap.elapsed_ms = Some(elapsed_ms);
            sender.send_snapshot(snap);
        }
        let update = receiver.take_update().expect("latest update");
        assert_eq!(update.snapshot.unwrap().elapsed_ms, Some(50));
        assert!(receiver.take_update().is_none());
    }

    #[test]
    fn gui_refresh_queue_single_flight_prevents_list_storm() {
        let mut flight = SingleFlight::default();
        let mut requests = 0usize;

        // First refresh starts; four more calls during it only set pending.
        assert!(flight.begin());
        requests += 1;
        for _ in 0..4 {
            assert!(!flight.begin());
        }
        // Finishing the first request starts exactly one rerun.
        assert!(flight.finish());
        requests += 1;
        // The rerun finishes with nothing pending.
        assert!(!flight.finish());
        assert_eq!(requests, 2);
        assert!(!flight.is_in_flight());
    }

    #[test]
    fn gui_command_queue_preserves_strict_fifo_order() {
        use std::io::{BufRead, BufReader, Write as _IoWrite};
        use std::os::unix::net::UnixListener;
        use std::sync::Mutex;

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let socket =
            std::env::temp_dir().join(format!("reer-fifo-{}-{nanos}.sock", std::process::id()));
        let listener = UnixListener::bind(&socket).unwrap();
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let recorded_server = Arc::clone(&recorded);
        let server = thread::spawn(move || {
            for i in 0..20 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                let _ = reader.read_line(&mut line);
                recorded_server
                    .lock()
                    .unwrap()
                    .push(line.trim_end_matches(['\r', '\n']).to_string());
                // Variable server-side delay: a parallel client could reorder.
                thread::sleep(Duration::from_millis(((i * 37) % 5) as u64 * 10));
                let _ = stream.write_all(b"OK\nEND\n");
                let _ = stream.flush();
            }
        });

        let (result_tx, result_rx) = async_channel::unbounded::<Option<String>>();
        let worker = spawn_command_worker(socket.clone(), result_tx);
        let cycle = [
            Command::VolumeUp(5),
            Command::VolumeDown(5),
            Command::NextTrack,
            Command::Pause,
        ];
        let mut expected = Vec::new();
        for i in 0..20 {
            let command = cycle[i % cycle.len()].clone();
            expected.push(command.to_wire());
            assert!(worker.enqueue(vec![command]));
        }
        for _ in 0..20 {
            assert_eq!(result_rx.recv_blocking().unwrap(), None);
        }
        worker.shutdown();
        server.join().unwrap();
        let _ = std::fs::remove_file(&socket);

        assert_eq!(recorded.lock().unwrap().as_slice(), expected.as_slice());
    }

    fn snapshot(queue_version: Option<u64>) -> StatusSnapshot {
        StatusSnapshot {
            state: PlaybackState::Playing,
            volume: 80,
            index: Some(0),
            total: 3,
            track: Some("/music/a.mp3".into()),
            elapsed_ms: Some(123),
            duration_ms: None,
            title: None,
            artist: None,
            queue_version,
        }
    }

    #[test]
    fn gui_progress_snapshot_does_not_clear_last_error() {
        let error = Some("failed to decode".to_string());
        let progress = PlayerEvent::Snapshot(snapshot(Some(1)));
        assert_eq!(progress.next_error(&error), error);
        assert_eq!(PlayerEvent::CommandSucceeded.next_error(&error), None);
        assert_eq!(PlayerEvent::Connected.next_error(&error), None);
        assert_eq!(
            PlayerEvent::Disconnected("gone".into()).next_error(&error),
            Some("gone".to_string())
        );
    }

    #[test]
    fn gui_stale_list_response_is_ignored() {
        let mut tracker = GenerationTracker::default();
        let generation1 = tracker.begin();
        let generation2 = tracker.begin();

        let mut queue = Vec::new();
        if tracker.is_current(generation2) {
            queue = vec!["B", "C"];
        }
        // Late response for the older generation must not overwrite newer data.
        if tracker.is_current(generation1) {
            queue = vec!["A"];
        }
        assert_eq!(queue, vec!["B", "C"]);
    }

    #[test]
    fn queue_refresh_only_when_version_changes() {
        let previous = snapshot(Some(7));
        // Same version (e.g. a progress update): no reload.
        assert!(!queue_needs_refresh(
            Some(&previous),
            &snapshot(Some(7)),
            Some(7)
        ));
        // New version: reload.
        assert!(queue_needs_refresh(
            Some(&previous),
            &snapshot(Some(8)),
            Some(7)
        ));
        // First snapshot ever: reload.
        assert!(queue_needs_refresh(None, &snapshot(Some(1)), None));
        // Older daemon without versions: total/index/track fallback.
        let mut changed = snapshot(None);
        changed.total = 4;
        assert!(queue_needs_refresh(Some(&snapshot(None)), &changed, None));
        assert!(!queue_needs_refresh(
            Some(&snapshot(None)),
            &snapshot(None),
            None
        ));
    }
}
