use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use reer_core::client;
use reer_core::protocol::{Command, Response};

use reerd::daemon;
use reerd::player::{AudioBackend, FinishedCallback, OutputErrorHandler};

type FinishCallback = Arc<dyn Fn() + Send + Sync>;

#[derive(Default, Clone)]
struct SharedMockState {
    played: Vec<PathBuf>,
    volume: u8,
    stopped: usize,
    paused: usize,
    resumed: usize,
    finished_callback: Option<FinishCallback>,
    output_error_handler: Option<OutputErrorHandler>,
    reopen_calls: usize,
    reopen_failing: bool,
}

struct MockBackend {
    state: Arc<Mutex<SharedMockState>>,
}

impl AudioBackend for MockBackend {
    fn play_file(
        &mut self,
        path: &Path,
        callback: Option<FinishedCallback>,
    ) -> reer_core::Result<()> {
        let mut state = self.state.lock().unwrap();
        state.played.push(path.to_path_buf());
        state.finished_callback = callback;
        Ok(())
    }

    fn stop(&mut self) {
        self.state.lock().unwrap().stopped += 1;
    }

    fn pause(&mut self) {
        self.state.lock().unwrap().paused += 1;
    }

    fn resume(&mut self) {
        self.state.lock().unwrap().resumed += 1;
    }

    fn set_volume(&mut self, volume: u8) {
        self.state.lock().unwrap().volume = volume;
    }

    fn is_finished(&self) -> bool {
        false
    }

    fn set_output_error_handler(&mut self, handler: Option<OutputErrorHandler>) {
        self.state.lock().unwrap().output_error_handler = handler;
    }

    fn reopen_output(&mut self) -> reer_core::Result<()> {
        let mut state = self.state.lock().unwrap();
        state.reopen_calls += 1;
        if state.reopen_failing {
            return Err(reer_core::Error::Audio("reopen failed".into()));
        }
        Ok(())
    }
}

fn temp_socket_path() -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!("reer-test-{}-{nanos}.sock", std::process::id()))
}

fn wait_for_daemon(socket: &Path) {
    for _ in 0..40 {
        if let Ok(Response::Ok(_)) = client::send_command(socket, &Command::Ping) {
            return;
        }
        thread::sleep(Duration::from_millis(20));
    }
    panic!("daemon did not become ready in time");
}

fn trigger_finished(state: &Arc<Mutex<SharedMockState>>) {
    let callback = state.lock().unwrap().finished_callback.clone();
    if let Some(callback) = callback {
        callback();
    }
}

fn snapshot_callback(state: &Arc<Mutex<SharedMockState>>) -> FinishCallback {
    state
        .lock()
        .unwrap()
        .finished_callback
        .clone()
        .expect("a track should have installed a finish callback")
}

#[test]
fn full_daemon_client_workflow() {
    let socket = temp_socket_path();
    let socket_srv = socket.clone();
    let state = Arc::new(Mutex::new(SharedMockState::default()));
    let backend = MockBackend {
        state: Arc::clone(&state),
    };

    let server = thread::spawn(move || daemon::run_with_backend(&socket_srv, backend));
    wait_for_daemon(&socket);

    // Queue management: add, insert, list, shuffle, rm, clear
    assert!(matches!(
        client::send_command(&socket, &Command::Add(PathBuf::from("/music/a.mp3"))).unwrap(),
        Response::Ok(_)
    ));
    assert!(matches!(
        client::send_command(&socket, &Command::Add(PathBuf::from("/music/c.mp3"))).unwrap(),
        Response::Ok(_)
    ));
    assert!(matches!(
        client::send_command(
            &socket,
            &Command::Insert {
                index: 1,
                path: PathBuf::from("/music/b.mp3"),
            }
        )
        .unwrap(),
        Response::Ok(_)
    ));

    let list = client::send_command(&socket, &Command::List).unwrap();
    assert_eq!(
        list,
        Response::Ok(vec![
            "  [0] /music/a.mp3".into(),
            "  [1] /music/b.mp3".into(),
            "  [2] /music/c.mp3".into(),
        ])
    );

    // Playback: play, pause, resume, next-track, prev-track, vol+, vol-, stop
    assert!(matches!(
        client::send_command(&socket, &Command::Play(None)).unwrap(),
        Response::Ok(_)
    ));
    assert!(matches!(
        client::send_command(&socket, &Command::Pause).unwrap(),
        Response::Ok(_)
    ));
    assert!(matches!(
        client::send_command(&socket, &Command::Resume).unwrap(),
        Response::Ok(_)
    ));
    assert!(matches!(
        client::send_command(&socket, &Command::NextTrack).unwrap(),
        Response::Ok(_)
    ));
    assert!(matches!(
        client::send_command(&socket, &Command::PrevTrack).unwrap(),
        Response::Ok(_)
    ));
    assert_eq!(
        client::send_command(&socket, &Command::VolumeUp(10)).unwrap(),
        Response::Ok(vec!["volume: 90%".into()])
    );
    assert_eq!(
        client::send_command(&socket, &Command::VolumeDown(15)).unwrap(),
        Response::Ok(vec!["volume: 75%".into()])
    );

    let status = client::send_command(&socket, &Command::Status).unwrap();
    assert_eq!(
        status,
        Response::Ok(vec![
            "state: playing".into(),
            "volume: 75%".into(),
            "index: 0/3".into(),
            "track: /music/a.mp3".into(),
            "underruns: 0".into(),
        ])
    );

    assert!(matches!(
        client::send_command(&socket, &Command::Shuffle).unwrap(),
        Response::Ok(_)
    ));
    assert!(matches!(
        client::send_command(&socket, &Command::Remove(1)).unwrap(),
        Response::Ok(_)
    ));
    assert!(matches!(
        client::send_command(&socket, &Command::Stop).unwrap(),
        Response::Ok(_)
    ));
    assert!(matches!(
        client::send_command(&socket, &Command::Clear).unwrap(),
        Response::Ok(_)
    ));

    let list_after_clear = client::send_command(&socket, &Command::List).unwrap();
    assert_eq!(list_after_clear, Response::Ok(vec![]));

    assert!(matches!(
        client::send_command(&socket, &Command::Shutdown).unwrap(),
        Response::Ok(_)
    ));

    server.join().unwrap().unwrap();
    assert!(!socket.exists());

    let recorded = state.lock().unwrap();
    assert_eq!(
        recorded.played,
        vec![
            PathBuf::from("/music/a.mp3"),
            PathBuf::from("/music/b.mp3"),
            PathBuf::from("/music/a.mp3"),
        ]
    );
    assert_eq!(recorded.volume, 75);
    assert_eq!(recorded.paused, 1);
    assert_eq!(recorded.resumed, 1);
}

#[test]
fn rejects_second_daemon_and_replaces_stale_socket() {
    let socket = temp_socket_path();
    // Stale socket file left behind by a dead process.
    std::fs::write(&socket, b"stale").unwrap();

    let socket_first = socket.clone();
    let state = Arc::new(Mutex::new(SharedMockState::default()));
    let first = thread::spawn(move || {
        daemon::run_with_backend(
            &socket_first,
            MockBackend {
                state: Arc::clone(&state),
            },
        )
    });
    wait_for_daemon(&socket);

    let second_state = Arc::new(Mutex::new(SharedMockState::default()));
    let err = daemon::run_with_backend(
        &socket,
        MockBackend {
            state: second_state,
        },
    )
    .unwrap_err();
    assert!(matches!(
        err,
        reer_core::Error::Io(ref io_err) if io_err.kind() == std::io::ErrorKind::AddrInUse
    ));

    client::send_command(&socket, &Command::Shutdown).unwrap();
    first.join().unwrap().unwrap();
    assert!(!socket.exists());
}

#[test]
fn waybar_subscribe_receives_live_events() {
    use reer_core::queue::PlaybackState;
    use reer_core::status::StatusSnapshot;

    let socket = temp_socket_path();
    let socket_srv = socket.clone();
    let state = Arc::new(Mutex::new(SharedMockState::default()));
    let backend = MockBackend { state };

    let server = thread::spawn(move || daemon::run_with_backend(&socket_srv, backend));
    wait_for_daemon(&socket);

    let (tx, rx) = std::sync::mpsc::channel();
    let socket_sub = socket.clone();
    let sub_thread = thread::spawn(move || {
        client::subscribe(&socket_sub, |line| {
            if let Some(snap) = StatusSnapshot::from_wire(line) {
                let _ = tx.send(snap);
            }
        })
    });

    // Initial snapshot
    let init = rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(init.state, PlaybackState::Stopped);
    assert_eq!(init.total, 0);

    client::send_command(&socket, &Command::Add(PathBuf::from("/music/one.mp3"))).unwrap();
    let after_add = rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(after_add.total, 1);

    client::send_command(&socket, &Command::Toggle).unwrap();
    let after_play = rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(after_play.state, PlaybackState::Playing);
    assert_eq!(after_play.track.as_deref(), Some("/music/one.mp3"));

    client::send_command(&socket, &Command::Toggle).unwrap();
    let after_pause = rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(after_pause.state, PlaybackState::Paused);

    client::send_command(&socket, &Command::Shutdown).unwrap();
    sub_thread.join().unwrap().unwrap();
    server.join().unwrap().unwrap();
}

#[test]
fn hung_client_does_not_block_other_commands() {
    let socket = temp_socket_path();
    let socket_srv = socket.clone();
    let state = Arc::new(Mutex::new(SharedMockState::default()));
    let backend = MockBackend { state };

    let server = thread::spawn(move || daemon::run_with_backend(&socket_srv, backend));
    wait_for_daemon(&socket);

    // Client A connects and sends nothing. It must not block the daemon.
    let _hung = UnixStream::connect(&socket).unwrap();
    let started = Instant::now();
    let response = client::send_command(&socket, &Command::Ping).unwrap();
    assert!(matches!(response, Response::Ok(_)));
    assert!(started.elapsed() < Duration::from_millis(500));

    client::send_command(&socket, &Command::Shutdown).unwrap();
    server.join().unwrap().unwrap();
}

#[test]
fn non_reading_subscriber_is_dropped_without_blocking_daemon() {
    let socket = temp_socket_path();
    let socket_srv = socket.clone();
    let state = Arc::new(Mutex::new(SharedMockState::default()));
    let backend = MockBackend { state };

    let server = thread::spawn(move || daemon::run_with_backend(&socket_srv, backend));
    wait_for_daemon(&socket);

    // A long track path makes every broadcast snapshot large enough to fill
    // the subscriber's kernel socket buffer quickly.
    let long_path = PathBuf::from(format!("/music/{}.mp3", "x".repeat(2048)));
    assert!(matches!(
        client::send_command(&socket, &Command::Add(long_path)).unwrap(),
        Response::Ok(_)
    ));
    assert!(matches!(
        client::send_command(&socket, &Command::Play(Some(0))).unwrap(),
        Response::Ok(_)
    ));

    let subscriber = UnixStream::connect(&socket).unwrap();
    let mut writer = subscriber.try_clone().unwrap();
    writer.write_all(b"subscribe\n").unwrap();
    writer.flush().unwrap();

    // Read the initial snapshot, then stop reading entirely.
    let mut reader = BufReader::new(subscriber);
    let mut header = String::new();
    reader.read_line(&mut header).unwrap();
    assert_eq!(header.trim_end(), "OK");
    let mut initial = String::new();
    reader.read_line(&mut initial).unwrap();
    assert!(initial.starts_with("playing\t"));

    let started = Instant::now();
    for i in 0..300 {
        let cmd = if i % 2 == 0 {
            Command::VolumeUp(1)
        } else {
            Command::VolumeDown(1)
        };
        assert!(matches!(
            client::send_command(&socket, &cmd).unwrap(),
            Response::Ok(_)
        ));
    }
    assert!(started.elapsed() < Duration::from_secs(5));

    let probe_started = Instant::now();
    let status = client::send_command(&socket, &Command::Status).unwrap();
    assert!(matches!(status, Response::Ok(_)));
    assert!(probe_started.elapsed() < Duration::from_millis(500));

    drop(reader);
    drop(writer);
    client::send_command(&socket, &Command::Shutdown).unwrap();
    server.join().unwrap().unwrap();
}

#[test]
fn track_finished_auto_advances_and_stale_generation_is_ignored() {
    use reer_core::queue::PlaybackState;
    use reer_core::status::StatusSnapshot;

    let socket = temp_socket_path();
    let socket_srv = socket.clone();
    let state = Arc::new(Mutex::new(SharedMockState::default()));
    let backend = MockBackend {
        state: Arc::clone(&state),
    };

    let server = thread::spawn(move || daemon::run_with_backend(&socket_srv, backend));
    wait_for_daemon(&socket);

    for track in [
        "/music/one.mp3",
        "/music/two.mp3",
        "/music/three.mp3",
        "/music/four.mp3",
    ] {
        client::send_command(&socket, &Command::Add(PathBuf::from(track))).unwrap();
    }
    client::send_command(&socket, &Command::Play(Some(0))).unwrap();
    let stale_callback = snapshot_callback(&state);

    // Simulate the backend reporting that track 0 has finished.
    trigger_finished(&state);
    let mut advanced = None;
    for _ in 0..40 {
        if let Response::Ok(lines) = client::send_command(&socket, &Command::Status).unwrap()
            && lines.iter().any(|line| line == "index: 1/4")
        {
            advanced = Some(lines);
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    let advanced = advanced.expect("daemon did not auto-advance to track 1");
    assert!(advanced.iter().any(|line| line == "state: playing"));

    // Manually jump to track 2 and then replay the stale callback from track 0.
    // It must be ignored and not advance to track 3.
    client::send_command(&socket, &Command::NextTrack).unwrap();
    let mut status = client::send_command(&socket, &Command::Status).unwrap();
    assert!(
        matches!(&status, Response::Ok(lines) if lines.iter().any(|line| line == "index: 2/4"))
    );
    stale_callback();
    thread::sleep(Duration::from_millis(100));
    status = client::send_command(&socket, &Command::Status).unwrap();
    assert!(
        matches!(&status, Response::Ok(lines) if lines.iter().any(|line| line == "index: 2/4"))
    );

    // A fresh event for the current generation advances normally.
    trigger_finished(&state);
    let mut reached_end = false;
    for _ in 0..40 {
        if let Response::Ok(lines) = client::send_command(&socket, &Command::Status).unwrap()
            && lines.iter().any(|line| line == "index: 3/4")
        {
            reached_end = true;
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        reached_end,
        "current TrackFinished did not advance to track 3"
    );

    // Live subscription also observes the transition.
    let (tx, rx) = std::sync::mpsc::channel();
    let sub_socket = socket.clone();
    let sub = thread::spawn(move || {
        client::subscribe(&sub_socket, |line| {
            if let Some(snap) = StatusSnapshot::from_wire(line) {
                let _ = tx.send(snap);
            }
        })
    });
    let initial = rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(initial.state, PlaybackState::Playing);
    assert_eq!(initial.index, Some(3));

    client::send_command(&socket, &Command::Shutdown).unwrap();
    sub.join().unwrap().unwrap();
    server.join().unwrap().unwrap();
}

#[test]
fn broadcast_drops_slow_subscriber_without_framing_corruption() {
    use reer_core::status::StatusSnapshot;

    let socket = temp_socket_path();
    let socket_srv = socket.clone();
    let state = Arc::new(Mutex::new(SharedMockState::default()));
    let backend = MockBackend { state };
    let server = thread::spawn(move || daemon::run_with_backend(&socket_srv, backend));
    wait_for_daemon(&socket);

    let long_path = PathBuf::from(format!("/music/{}.mp3", "x".repeat(2048)));
    client::send_command(&socket, &Command::Add(long_path.clone())).unwrap();
    client::send_command(&socket, &Command::Play(Some(0))).unwrap();

    // Actively-reading subscriber records raw lines in a separate thread.
    let good_done = Arc::new(AtomicBool::new(false));
    let good_done_thread = Arc::clone(&good_done);
    let (line_tx, line_rx) = std::sync::mpsc::channel::<String>();
    let good_stream = UnixStream::connect(&socket).unwrap();
    good_stream
        .set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    let mut good_writer = good_stream.try_clone().unwrap();
    good_writer.write_all(b"subscribe\n").unwrap();
    good_writer.flush().unwrap();
    let good_thread = thread::spawn(move || {
        let mut reader = BufReader::new(good_stream);
        let mut header = String::new();
        let _ = reader.read_line(&mut header);
        let mut initial = String::new();
        let _ = reader.read_line(&mut initial);
        loop {
            let mut line = String::new();
            match reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {
                    let _ = line_tx.send(line.trim_end_matches(['\r', '\n']).to_string());
                }
                Err(err)
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                    ) =>
                {
                    if good_done_thread.load(Ordering::Relaxed) {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });

    // Slow subscriber: reads the initial snapshot, then never reads again.
    let slow = UnixStream::connect(&socket).unwrap();
    let mut slow_writer = slow.try_clone().unwrap();
    slow_writer.write_all(b"subscribe\n").unwrap();
    slow_writer.flush().unwrap();
    let mut slow_reader = BufReader::new(slow);
    let mut header = String::new();
    slow_reader.read_line(&mut header).unwrap();
    let mut initial = String::new();
    slow_reader.read_line(&mut initial).unwrap();

    for i in 0..300 {
        let cmd = if i % 2 == 0 {
            Command::VolumeUp(1)
        } else {
            Command::VolumeDown(1)
        };
        assert!(matches!(
            client::send_command(&socket, &cmd).unwrap(),
            Response::Ok(_)
        ));
    }
    thread::sleep(Duration::from_millis(300));
    good_done.store(true, Ordering::Relaxed);
    good_thread.join().unwrap();

    let expected_track = long_path.display().to_string();
    let mut lines = Vec::new();
    while let Ok(line) = line_rx.try_recv() {
        lines.push(line);
    }
    assert!(
        lines.len() > 10,
        "good subscriber got too few lines: {}",
        lines.len()
    );
    for line in &lines {
        let snap = StatusSnapshot::from_wire(line)
            .unwrap_or_else(|| panic!("corrupted broadcast line: {line:?}"));
        assert_eq!(snap.track.as_deref(), Some(expected_track.as_str()));
    }

    let status = client::send_command(&socket, &Command::Status).unwrap();
    assert!(matches!(status, Response::Ok(_)));
    drop(slow_reader);
    drop(slow_writer);
    client::send_command(&socket, &Command::Shutdown).unwrap();
    server.join().unwrap().unwrap();
}

#[test]
fn daemon_enforces_max_concurrent_clients() {
    let socket = temp_socket_path();
    let socket_srv = socket.clone();
    let state = Arc::new(Mutex::new(SharedMockState::default()));
    let backend = MockBackend { state };
    let server = thread::spawn(move || daemon::run_with_backend(&socket_srv, backend));
    wait_for_daemon(&socket);

    // 40 silent connections: only 32 slots are available.
    let mut streams = Vec::new();
    for _ in 0..40 {
        streams.push(UnixStream::connect(&socket).unwrap());
    }
    thread::sleep(Duration::from_millis(200));

    let mut rejected = 0usize;
    for stream in streams.iter_mut().skip(32) {
        stream
            .set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        let mut buf = [0u8; 64];
        if let Ok(n) = stream.read(&mut buf)
            && String::from_utf8_lossy(&buf[..n]).contains("server busy")
        {
            rejected += 1;
        }
    }
    assert!(
        rejected >= 3,
        "expected over-limit streams to be rejected, got {rejected}"
    );

    // Silent client threads time out after about a second, freeing slots.
    drop(streams);
    thread::sleep(Duration::from_millis(1200));
    assert!(matches!(
        client::send_command(&socket, &Command::Ping).unwrap(),
        Response::Ok(_)
    ));

    client::send_command(&socket, &Command::Shutdown).unwrap();
    server.join().unwrap().unwrap();
}

#[test]
fn daemon_socket_permissions_are_0600() {
    use std::os::unix::fs::PermissionsExt;

    let socket = temp_socket_path();
    let socket_srv = socket.clone();
    let state = Arc::new(Mutex::new(SharedMockState::default()));
    let backend = MockBackend { state };
    let server = thread::spawn(move || daemon::run_with_backend(&socket_srv, backend));
    wait_for_daemon(&socket);

    let mode = std::fs::metadata(&socket).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "socket permissions must be 0600, got {mode:o}");

    client::send_command(&socket, &Command::Shutdown).unwrap();
    server.join().unwrap().unwrap();
}

#[test]
fn actor_recovers_output_error_and_stops_after_retry_limit() {
    let socket = temp_socket_path();
    let socket_srv = socket.clone();
    let state = Arc::new(Mutex::new(SharedMockState::default()));
    let backend = MockBackend {
        state: Arc::clone(&state),
    };
    let server = thread::spawn(move || daemon::run_with_backend(&socket_srv, backend));
    wait_for_daemon(&socket);

    client::send_command(&socket, &Command::Add(PathBuf::from("/music/one.mp3"))).unwrap();
    client::send_command(&socket, &Command::Play(Some(0))).unwrap();
    // First play bumps the generation to 1.
    let generation = 1u64;

    let handler = state
        .lock()
        .unwrap()
        .output_error_handler
        .clone()
        .expect("engine must install an output error handler");
    handler(generation, "simulated stream failure".into());

    // First failure: output reopened, still playing.
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if state.lock().unwrap().reopen_calls >= 1 {
            break;
        }
        assert!(Instant::now() < deadline, "output was not reopened");
        thread::sleep(Duration::from_millis(10));
    }
    let status = client::send_command(&socket, &Command::Status).unwrap();
    assert!(
        matches!(&status, Response::Ok(lines) if lines.iter().any(|line| line == "state: playing")),
        "{status:?}"
    );

    // Second failure with reopen failing: retry limit reached, playback stops.
    state.lock().unwrap().reopen_failing = true;
    handler(generation, "simulated stream failure".into());
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let status = client::send_command(&socket, &Command::Status).unwrap();
        if matches!(&status, Response::Ok(lines) if lines.iter().any(|line| line == "state: stopped"))
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "player did not stop after retry limit"
        );
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(state.lock().unwrap().reopen_calls, 2);

    client::send_command(&socket, &Command::Shutdown).unwrap();
    server.join().unwrap().unwrap();
}
