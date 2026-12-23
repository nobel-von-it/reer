use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use reer_core::error::{Error, Result};
use reer_core::protocol::{Command, Response};
use reer_core::queue::PlaybackState;

use crate::player::{AudioBackend, PlayerEngine, RodioBackend};

/// How often progress snapshots are published while playing.
const PROGRESS_INTERVAL: Duration = Duration::from_millis(500);

/// How often the system default output device is checked for changes.
const OUTPUT_CHECK_INTERVAL: Duration = Duration::from_secs(1);

/// Runs the daemon using the default `rodio` audio backend.
pub fn run(socket_path: &Path) -> Result<()> {
    let backend = RodioBackend::open_default()?;
    run_with_backend(socket_path, backend)
}

/// Runs the `reer` daemon with a custom [`AudioBackend`].
pub fn run_with_backend<B: AudioBackend + 'static>(socket_path: &Path, backend: B) -> Result<()> {
    prepare_socket_path(socket_path)?;

    let listener = UnixListener::bind(socket_path)?;
    listener.set_nonblocking(true)?;

    let running = Arc::new(AtomicBool::new(true));
    let engine = Arc::new(Mutex::new(PlayerEngine::new(backend)));
    let subscribers: Arc<Mutex<Vec<UnixStream>>> = Arc::new(Mutex::new(Vec::new()));

    let mpris = crate::mpris::spawn(Arc::clone(&engine), Arc::clone(&running));

    let watcher_running = Arc::clone(&running);
    let watcher_engine = Arc::clone(&engine);
    let watcher_subs = Arc::clone(&subscribers);
    let watcher = thread::spawn(move || {
        let mut last_progress = Instant::now();
        let mut last_output_check = Instant::now();
        while watcher_running.load(Ordering::Relaxed) {
            let line = match watcher_engine.lock() {
                Ok(mut guard) => {
                    let changed = guard.tick();
                    // Follow the system default output (e.g. when headphones
                    // are plugged in or selected in the sound settings).
                    let output_changed = if last_output_check.elapsed() >= OUTPUT_CHECK_INTERVAL {
                        last_output_check = Instant::now();
                        guard.refresh_output()
                    } else {
                        false
                    };
                    let playing = guard.queue().state() == PlaybackState::Playing;
                    let progress_due = playing && last_progress.elapsed() >= PROGRESS_INTERVAL;
                    if changed || output_changed || progress_due {
                        Some(guard.snapshot().to_wire())
                    } else {
                        None
                    }
                }
                Err(_) => break,
            };

            if let Some(line) = line {
                broadcast_line(&watcher_subs, &line);
                last_progress = Instant::now();
            }
            thread::sleep(Duration::from_millis(100));
        }
    });

    while running.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _addr)) => {
                if let Err(err) = handle_client(stream, &engine, &subscribers, &running) {
                    eprintln!("reerd client error: {err}");
                }
            }
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(25));
            }
            Err(err) => {
                running.store(false, Ordering::SeqCst);
                let _ = watcher.join();
                let _ = mpris.join();
                let _ = fs::remove_file(socket_path);
                return Err(Error::Io(err));
            }
        }
    }

    let _ = watcher.join();
    let _ = mpris.join();
    let _ = fs::remove_file(socket_path);
    Ok(())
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

fn handle_client<B: AudioBackend>(
    mut stream: UnixStream,
    engine: &Arc<Mutex<PlayerEngine<B>>>,
    subscribers: &Arc<Mutex<Vec<UnixStream>>>,
    running: &Arc<AtomicBool>,
) -> Result<()> {
    stream.set_nonblocking(false)?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    let bytes = reader.read_line(&mut line)?;
    if bytes == 0 {
        return Ok(());
    }

    match Command::parse(&line) {
        Ok(Command::Subscribe) => {
            let initial = match engine.lock() {
                Ok(guard) => guard.snapshot().to_wire(),
                Err(_) => {
                    let err = Response::err("internal engine lock poisoned");
                    stream.write_all(err.to_wire().as_bytes())?;
                    stream.flush()?;
                    return Ok(());
                }
            };
            stream.write_all(format!("OK\n{initial}\n").as_bytes())?;
            stream.flush()?;
            if let Ok(mut subs) = subscribers.lock() {
                subs.push(stream);
            }
            return Ok(());
        }
        Ok(cmd) => {
            let is_shutdown = matches!(cmd, Command::Shutdown);
            let is_mutating = cmd.is_mutating();
            let (resp, snapshot) = match engine.lock() {
                Ok(mut guard) => {
                    let resp = guard.execute(cmd);
                    let snap = if is_mutating && matches!(resp, Response::Ok(_)) {
                        Some(guard.snapshot().to_wire())
                    } else {
                        None
                    };
                    (resp, snap)
                }
                Err(_) => (Response::err("internal engine lock poisoned"), None),
            };
            stream.write_all(resp.to_wire().as_bytes())?;
            stream.flush()?;
            if is_shutdown {
                running.store(false, Ordering::SeqCst);
                if let Ok(mut subs) = subscribers.lock() {
                    subs.clear();
                }
            } else if let Some(snap_line) = snapshot {
                broadcast_line(subscribers, &snap_line);
            }
        }
        Err(err) => {
            let resp = Response::err(err.to_string());
            stream.write_all(resp.to_wire().as_bytes())?;
            stream.flush()?;
        }
    }

    Ok(())
}

fn broadcast_line(subscribers: &Arc<Mutex<Vec<UnixStream>>>, line: &str) {
    let payload = format!("{line}\n");
    if let Ok(mut subs) = subscribers.lock() {
        subs.retain_mut(|stream| {
            stream.write_all(payload.as_bytes()).is_ok() && stream.flush().is_ok()
        });
    }
}
