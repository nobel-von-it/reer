use std::env;
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use crate::error::{Error, Result};
use crate::player::{AudioBackend, PlayerEngine, RodioBackend};
use crate::protocol::{Command, Response};

/// Resolves the default Unix socket path for `reer`.
pub fn default_socket_path() -> PathBuf {
    if let Ok(path) = env::var("REER_SOCKET")
        && !path.is_empty()
    {
        return PathBuf::from(path);
    }

    if let Ok(runtime_dir) = env::var("XDG_RUNTIME_DIR")
        && !runtime_dir.is_empty()
    {
        return PathBuf::from(runtime_dir).join("reer.sock");
    }

    PathBuf::from("/tmp/reer.sock")
}

/// Runs the `reer` daemon using the default `rodio` audio backend.
pub fn run(socket_path: &Path) -> Result<()> {
    let backend = RodioBackend::open_default()?;
    run_with_backend(socket_path, backend)
}

/// Runs the `reer` daemon with a custom [`AudioBackend`].
pub fn run_with_backend<B: AudioBackend + 'static>(
    socket_path: &Path,
    backend: B,
) -> Result<()> {
    prepare_socket_path(socket_path)?;

    let listener = UnixListener::bind(socket_path)?;
    listener.set_nonblocking(true)?;

    let running = Arc::new(AtomicBool::new(true));
    let engine = Arc::new(Mutex::new(PlayerEngine::new(backend)));

    let watcher_running = Arc::clone(&running);
    let watcher_engine = Arc::clone(&engine);
    let watcher = thread::spawn(move || {
        while watcher_running.load(Ordering::Relaxed) {
            if let Ok(mut guard) = watcher_engine.lock() {
                guard.tick();
            }
            thread::sleep(Duration::from_millis(100));
        }
    });

    while running.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _addr)) => {
                if let Err(err) = handle_client(stream, &engine, &running) {
                    eprintln!("reer daemon client error: {err}");
                }
            }
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(25));
            }
            Err(err) => {
                running.store(false, Ordering::SeqCst);
                let _ = watcher.join();
                let _ = fs::remove_file(socket_path);
                return Err(Error::Io(err));
            }
        }
    }

    let _ = watcher.join();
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
    running: &Arc<AtomicBool>,
) -> Result<()> {
    stream.set_nonblocking(false)?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    let bytes = reader.read_line(&mut line)?;
    if bytes == 0 {
        return Ok(());
    }

    let response = match Command::parse(&line) {
        Ok(cmd) => {
            let is_shutdown = matches!(cmd, Command::Shutdown);
            let resp = match engine.lock() {
                Ok(mut guard) => guard.execute(cmd),
                Err(_) => Response::err("internal engine lock poisoned"),
            };
            if is_shutdown {
                running.store(false, Ordering::SeqCst);
            }
            resp
        }
        Err(err) => Response::err(err.to_string()),
    };

    stream.write_all(response.to_wire().as_bytes())?;
    stream.flush()?;
    Ok(())
}
