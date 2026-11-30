use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reer_core::client;
use reer_core::protocol::{Command, Response};

use reerd::daemon;
use reerd::player::AudioBackend;

#[derive(Default, Clone)]
struct SharedMockState {
    played: Vec<PathBuf>,
    volume: u8,
    stopped: usize,
    paused: usize,
    resumed: usize,
}

struct MockBackend {
    state: Arc<Mutex<SharedMockState>>,
}

impl AudioBackend for MockBackend {
    fn play_file(&mut self, path: &Path) -> reer_core::Result<()> {
        self.state.lock().unwrap().played.push(path.to_path_buf());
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
