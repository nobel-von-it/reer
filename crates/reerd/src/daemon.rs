use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use reer_core::error::{Error, Result};
use reer_core::protocol::{Command, Response};
use reer_core::queue::PlaybackState;
use reer_core::status::StatusSnapshot;

use crate::mpris::MprisController;
use crate::player::{AudioBackend, PlayerEngine, RodioBackend, collect_audio_files};

/// How often progress snapshots are published while playing.
const PROGRESS_INTERVAL: Duration = Duration::from_millis(500);

/// Read/write timeout for regular client sockets.
const CLIENT_IO_TIMEOUT: Duration = Duration::from_secs(1);

/// Maximum number of simultaneous client handler threads.
const MAX_CONCURRENT_CLIENTS: usize = 32;
/// Maximum length of one incoming command line.
const MAX_COMMAND_LINE_BYTES: usize = 64 * 1024;
/// How long a client thread waits for the actor to answer a command.
const REPLY_TIMEOUT: Duration = Duration::from_secs(5);

/// Events processed by the single-threaded daemon actor that owns the engine
/// and the subscriber list.
pub enum DaemonEvent {
    Command {
        cmd: Command,
        reply: Sender<Response>,
    },
    /// A directory scan already completed on a client thread; the actor only
    /// appends the pre-collected files to the queue.
    AddPaths {
        paths: Vec<PathBuf>,
        directory: bool,
        source: PathBuf,
        reply: Sender<Response>,
    },
    Subscribe {
        stream: UnixStream,
    },
    TrackFinished {
        generation: u64,
    },
    OutputError {
        generation: u64,
    },
    Seek {
        position: Duration,
        reply: Sender<std::result::Result<(), String>>,
    },
    Shutdown,
}

struct Subscriber {
    stream: UnixStream,
}

/// MPRIS controller backed by the actor's command channel plus a snapshot
/// cache. The cache is updated only by snapshots pushed from the actor, so
/// MPRIS property getters never round-trip into (or block) the actor.
struct ActorMprisController {
    events: Sender<DaemonEvent>,
    cache: Arc<Mutex<StatusSnapshot>>,
}

impl MprisController for ActorMprisController {
    fn snapshot(&self) -> StatusSnapshot {
        match self.cache.lock() {
            Ok(snapshot) => snapshot.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    fn set_snapshot(&self, snapshot: StatusSnapshot) {
        match self.cache.lock() {
            Ok(mut cache) => *cache = snapshot,
            Err(poisoned) => *poisoned.into_inner() = snapshot,
        }
    }

    fn execute(&self, command: Command) -> std::result::Result<(), String> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.events
            .send(DaemonEvent::Command {
                cmd: command,
                reply: reply_tx,
            })
            .map_err(|_| "daemon is not running".to_string())?;
        match reply_rx.recv_timeout(Duration::from_secs(2)) {
            Ok(Response::Ok(_)) => Ok(()),
            Ok(Response::Err(err)) => Err(err),
            Err(_) => Err("daemon did not reply in time".to_string()),
        }
    }

    fn seek_to(&self, position: Duration) -> std::result::Result<(), String> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.events
            .send(DaemonEvent::Seek {
                position,
                reply: reply_tx,
            })
            .map_err(|_| "daemon is not running".to_string())?;
        match reply_rx.recv_timeout(Duration::from_secs(2)) {
            Ok(result) => result,
            Err(_) => Err("daemon did not reply in time".to_string()),
        }
    }
}

/// Runs the daemon using the default `rodio` audio backend.
pub fn run(socket_path: &Path) -> Result<()> {
    let backend = RodioBackend::open_default()?;
    run_with_backend(socket_path, backend)
}

/// Runs the `reer` daemon with a custom [`AudioBackend`].
pub fn run_with_backend<B: AudioBackend + 'static>(socket_path: &Path, backend: B) -> Result<()> {
    prepare_socket_path(socket_path)?;

    let listener = UnixListener::bind(socket_path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(socket_path, fs::Permissions::from_mode(0o600))?;
    }
    let running = Arc::new(AtomicBool::new(true));
    let (event_tx, event_rx) = mpsc::channel();

    let mut engine = PlayerEngine::new(backend);
    let finished_events = event_tx.clone();
    engine.set_track_finished_handler(move |generation| {
        let _ = finished_events.send(DaemonEvent::TrackFinished { generation });
    });
    let output_events = event_tx.clone();
    engine.set_output_error_handler(move |generation, error| {
        eprintln!("reerd: audio output error (generation {generation}): {error}");
        let _ = output_events.send(DaemonEvent::OutputError { generation });
    });

    let (mpris_tx, mpris_rx) = mpsc::sync_channel::<StatusSnapshot>(4);
    let mpris = crate::mpris::spawn(
        ActorMprisController {
            events: event_tx.clone(),
            cache: Arc::new(Mutex::new(crate::mpris::empty_snapshot())),
        },
        mpris_rx,
        Arc::clone(&running),
    );

    let accept_running = Arc::clone(&running);
    let accept_events = event_tx.clone();
    let accept_socket = socket_path.to_path_buf();
    let accept_thread = thread::Builder::new()
        .name("reer-accept".into())
        .spawn(move || accept_loop(listener, accept_socket, accept_events, accept_running))
        .map_err(Error::Io)?;

    actor_loop(
        &mut engine,
        event_rx,
        &event_tx,
        mpris_tx,
        &running,
        &mut Subscribers::default(),
    );

    running.store(false, Ordering::SeqCst);
    // Wake the blocking `accept()` so the listener thread can exit.
    let _ = UnixStream::connect(socket_path);
    let _ = accept_thread.join();
    if let Some(mpris) = mpris {
        let _ = mpris.join();
    }
    let _ = fs::remove_file(socket_path);
    Ok(())
}

#[derive(Default)]
struct Subscribers {
    list: Vec<Subscriber>,
}

impl Subscribers {
    fn broadcast(&mut self, line: &str) {
        let payload = format!("{line}\n");
        // Any write error drops the subscriber immediately. In particular a
        // `WouldBlock` after a partial `write_all` would corrupt the line
        // framing if the subscriber were kept; Waybar/GUI reconnect cleanly.
        self.list.retain_mut(|subscriber| {
            subscriber
                .stream
                .write_all(payload.as_bytes())
                .and_then(|_| subscriber.stream.flush())
                .is_ok()
        });
    }

    fn clear(&mut self) {
        self.list.clear();
    }
}

fn publish_mpris(mpris_tx: &mpsc::SyncSender<StatusSnapshot>, snapshot: StatusSnapshot) {
    // A full/slow channel must never stall the actor; the MPRIS thread keeps
    // the newest delivered snapshot and dedupes unchanged states itself.
    let _ = mpris_tx.try_send(snapshot);
}

fn actor_loop<B: AudioBackend>(
    engine: &mut PlayerEngine<B>,
    event_rx: mpsc::Receiver<DaemonEvent>,
    event_tx: &Sender<DaemonEvent>,
    mpris_tx: mpsc::SyncSender<StatusSnapshot>,
    running: &AtomicBool,
    subscribers: &mut Subscribers,
) {
    publish_mpris(&mpris_tx, engine.snapshot());
    let mut next_progress: Option<Instant> = None;

    loop {
        let playing = engine.queue().state() == PlaybackState::Playing;
        let event = if playing {
            let now = Instant::now();
            let progress = *next_progress.get_or_insert(now + PROGRESS_INTERVAL);
            match event_rx.recv_timeout(progress.saturating_duration_since(now)) {
                Ok(event) => Some(event),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => break,
            }
        } else {
            // Idle daemon: block until a real event arrives (no polling).
            // The audio output is (re)connected lazily on play/resume, never
            // by polling PulseAudio from this loop.
            next_progress = None;
            match event_rx.recv() {
                Ok(event) => Some(event),
                Err(_) => break,
            }
        };

        let Some(event) = event else {
            let now = Instant::now();
            if next_progress.is_some_and(|deadline| now >= deadline) {
                next_progress = Some(now + PROGRESS_INTERVAL);
                if engine.queue().state() == PlaybackState::Playing {
                    let snapshot = engine.snapshot();
                    // Keep the MPRIS Position fresh without emitting signals:
                    // the MPRIS thread dedupes on MediaState (elapsed excluded).
                    publish_mpris(&mpris_tx, snapshot.clone());
                    subscribers.broadcast(&snapshot.to_wire());
                }
            }
            continue;
        };

        match event {
            DaemonEvent::Command { cmd, reply } => {
                let is_shutdown = matches!(cmd, Command::Shutdown);
                let is_mutating = cmd.is_mutating();
                let response = engine.execute(cmd);
                let snapshot = if is_mutating && matches!(response, Response::Ok(_)) {
                    Some(engine.snapshot())
                } else {
                    None
                };
                let _ = reply.send(response);
                if is_shutdown {
                    let _ = event_tx.send(DaemonEvent::Shutdown);
                } else if let Some(snapshot) = snapshot {
                    publish_mpris(&mpris_tx, snapshot.clone());
                    subscribers.broadcast(&snapshot.to_wire());
                }
            }
            DaemonEvent::AddPaths {
                paths,
                directory,
                source,
                reply,
            } => {
                let response = if directory {
                    // Paths came from DirEntry::file_type() during the scan on
                    // a client thread; no need to stat them again here.
                    let count = engine.add_paths_trusted(paths);
                    Response::ok_msg(format!("added {count} track(s) from {}", source.display()))
                } else if let Some(path) = paths.into_iter().next() {
                    match engine.add_path(path.clone()) {
                        Ok(idx) => Response::ok_msg(format!("added [{idx}] {}", path.display())),
                        Err(err) => Response::err(err.to_string()),
                    }
                } else {
                    Response::err("missing track path")
                };
                let snapshot = matches!(response, Response::Ok(_)).then(|| engine.snapshot());
                let _ = reply.send(response);
                if let Some(snapshot) = snapshot {
                    publish_mpris(&mpris_tx, snapshot.clone());
                    subscribers.broadcast(&snapshot.to_wire());
                }
            }
            DaemonEvent::Subscribe { mut stream } => {
                let initial = engine.snapshot().to_wire();
                let payload = format!("OK\n{initial}\n");
                let registered = stream
                    .write_all(payload.as_bytes())
                    .and_then(|_| stream.flush())
                    .and_then(|_| stream.set_nonblocking(true))
                    .is_ok();
                if registered {
                    subscribers.list.push(Subscriber { stream });
                }
            }
            DaemonEvent::TrackFinished { generation } => {
                if generation == engine.track_generation() && engine.track_finished() {
                    let snapshot = engine.snapshot();
                    publish_mpris(&mpris_tx, snapshot.clone());
                    subscribers.broadcast(&snapshot.to_wire());
                }
            }
            DaemonEvent::OutputError { generation } => {
                if engine.output_error(generation) {
                    let snapshot = engine.snapshot();
                    publish_mpris(&mpris_tx, snapshot.clone());
                    subscribers.broadcast(&snapshot.to_wire());
                }
            }
            DaemonEvent::Seek { position, reply } => {
                let result = engine.seek(position).map_err(|err| err.to_string());
                let ok = result.is_ok();
                let _ = reply.send(result);
                if ok {
                    let snapshot = engine.snapshot();
                    publish_mpris(&mpris_tx, snapshot.clone());
                    subscribers.broadcast(&snapshot.to_wire());
                }
            }
            DaemonEvent::Shutdown => {
                running.store(false, Ordering::SeqCst);
                subscribers.clear();
                break;
            }
        }
    }
}

struct ClientSlotGuard(Arc<AtomicUsize>);

impl Drop for ClientSlotGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

fn accept_loop(
    listener: UnixListener,
    socket_path: PathBuf,
    events: Sender<DaemonEvent>,
    running: Arc<AtomicBool>,
) {
    let mut clients: Vec<thread::JoinHandle<()>> = Vec::new();
    let client_count = Arc::new(AtomicUsize::new(0));

    loop {
        match listener.accept() {
            Ok((mut stream, _addr)) => {
                if !running.load(Ordering::SeqCst) {
                    break;
                }
                if client_count.load(Ordering::Relaxed) >= MAX_CONCURRENT_CLIENTS {
                    let _ = stream.set_write_timeout(Some(Duration::from_millis(100)));
                    let _ = stream.write_all(b"ERR server busy\n");
                    let _ = stream.flush();
                    continue;
                }
                clients.retain(|handle| !handle.is_finished());
                client_count.fetch_add(1, Ordering::Relaxed);
                let slot = ClientSlotGuard(Arc::clone(&client_count));
                let events = events.clone();
                match thread::Builder::new()
                    .name("reer-client".into())
                    .spawn(move || {
                        let _slot = slot;
                        if let Err(err) = handle_client(stream, &events)
                            && err.kind() != io::ErrorKind::TimedOut
                        {
                            eprintln!("reerd client error: {err}");
                        }
                    }) {
                    Ok(handle) => clients.push(handle),
                    Err(err) => eprintln!("reerd: failed to spawn client thread: {err}"),
                }
            }
            Err(err) => {
                eprintln!("reerd: accept failed on {}: {err}", socket_path.display());
                let _ = events.send(DaemonEvent::Shutdown);
                break;
            }
        }
    }

    // Detach remaining client threads instead of joining them: a hung or
    // slowly-scanning client must not delay shutdown.
    drop(clients);
}

fn prepare_socket_path(socket_path: &Path) -> Result<()> {
    if let Some(parent) = socket_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }

    if socket_path.exists() {
        if UnixStream::connect(socket_path).is_ok() {
            return Err(Error::Io(io::Error::new(
                io::ErrorKind::AddrInUse,
                format!("daemon is already running at {}", socket_path.display()),
            )));
        }
        fs::remove_file(socket_path)?;
    }

    Ok(())
}

fn recv_reply(reply_rx: mpsc::Receiver<Response>) -> Response {
    reply_rx
        .recv_timeout(REPLY_TIMEOUT)
        .unwrap_or_else(|_| Response::err("daemon did not reply in time"))
}

fn read_command_line(reader: &mut BufReader<UnixStream>) -> io::Result<Option<String>> {
    let mut line = String::new();
    let mut limited = reader.by_ref().take((MAX_COMMAND_LINE_BYTES + 1) as u64);
    let bytes = limited.read_line(&mut line)?;
    if line.len() > MAX_COMMAND_LINE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "command line too large",
        ));
    }
    if bytes == 0 { Ok(None) } else { Ok(Some(line)) }
}

fn handle_client(mut stream: UnixStream, events: &Sender<DaemonEvent>) -> io::Result<()> {
    stream.set_read_timeout(Some(CLIENT_IO_TIMEOUT))?;
    stream.set_write_timeout(Some(CLIENT_IO_TIMEOUT))?;
    stream.set_nonblocking(false)?;

    let mut reader = BufReader::new(stream.try_clone()?);
    let line = match read_command_line(&mut reader) {
        Ok(Some(line)) => line,
        Ok(None) => return Ok(()),
        Err(err) if err.kind() == io::ErrorKind::InvalidData => {
            let response = Response::err("command line too large");
            stream.write_all(response.to_wire().as_bytes())?;
            stream.flush()?;
            return Ok(());
        }
        Err(err) => return Err(err),
    };

    let response = match Command::parse(&line) {
        Ok(Command::Subscribe) => {
            events
                .send(DaemonEvent::Subscribe { stream })
                .map_err(|_| {
                    io::Error::new(io::ErrorKind::BrokenPipe, "daemon is shutting down")
                })?;
            return Ok(());
        }
        Ok(Command::Add(path)) => forward_add(path, events),
        Ok(Command::Insert { index, path }) => {
            // Validate on this client thread so the actor never stats files.
            match fs::metadata(&path) {
                Ok(metadata) if !metadata.is_file() => {
                    Response::err(format!("'{}' is not a regular file", path.display()))
                }
                _ => forward_command(Command::Insert { index, path }, events),
            }
        }
        Ok(cmd) => forward_command(cmd, events),
        Err(err) => Response::err(err.to_string()),
    };

    stream.write_all(response.to_wire().as_bytes())?;
    stream.flush()
}

fn forward_command(cmd: Command, events: &Sender<DaemonEvent>) -> Response {
    let (reply_tx, reply_rx) = mpsc::channel();
    if events
        .send(DaemonEvent::Command {
            cmd,
            reply: reply_tx,
        })
        .is_err()
    {
        Response::err("daemon is shutting down")
    } else {
        recv_reply(reply_rx)
    }
}

fn forward_add(path: PathBuf, events: &Sender<DaemonEvent>) -> Response {
    // Validate on this client thread so the actor never stats files.
    if !path.is_dir()
        && let Ok(metadata) = fs::metadata(&path)
        && !metadata.is_file()
    {
        return Response::err(format!("'{}' is not a regular file", path.display()));
    }

    let (paths, directory) = if path.is_dir() {
        match collect_audio_files(&path) {
            Ok(files) if files.is_empty() => {
                return Response::err(format!(
                    "no supported audio files found in '{}'",
                    path.display()
                ));
            }
            Ok(files) => (files, true),
            Err(err) => return Response::err(err.to_string()),
        }
    } else {
        (vec![path.clone()], false)
    };

    let (reply_tx, reply_rx) = mpsc::channel();
    if events
        .send(DaemonEvent::AddPaths {
            paths,
            directory,
            source: path,
            reply: reply_tx,
        })
        .is_err()
    {
        return Response::err("daemon is shutting down");
    }
    recv_reply(reply_rx)
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    #[test]
    fn mpris_controller_times_out_when_actor_is_unresponsive() {
        // Receiver stays alive but nobody ever reads from it.
        let (event_tx, _event_rx) = mpsc::channel::<DaemonEvent>();
        let controller = ActorMprisController {
            events: event_tx,
            cache: Arc::new(Mutex::new(crate::mpris::empty_snapshot())),
        };

        let started = Instant::now();
        let result = controller.execute(Command::Toggle);
        assert!(result.is_err(), "execute must time out, got {result:?}");
        assert!(started.elapsed() < Duration::from_millis(2500));

        let started = Instant::now();
        let result = controller.seek_to(Duration::from_secs(1));
        assert!(result.is_err(), "seek_to must time out, got {result:?}");
        assert!(started.elapsed() < Duration::from_millis(2500));
    }
}
