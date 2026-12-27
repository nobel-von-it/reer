use std::io::{self, BufRead, BufReader, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::error::{Error, Result};
use crate::protocol::{Command, Response};

/// Maximum length of a single protocol line accepted from the daemon.
pub const MAX_LINE_BYTES: usize = 64 * 1024;

/// Timeout for one-shot command/response exchanges.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(2);
/// Longer timeout for commands that may scan directories or build large
/// responses on the daemon side.
const LONG_COMMAND_TIMEOUT: Duration = Duration::from_secs(30);
/// Maximum total size of one response (all lines including framing).
const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
/// Maximum number of payload lines in one response.
const MAX_RESPONSE_LINES: usize = 100_000;

fn command_timeout(command: &Command) -> Duration {
    match command {
        Command::Add(_) | Command::List => LONG_COMMAND_TIMEOUT,
        _ => COMMAND_TIMEOUT,
    }
}
/// Cancellation handle for [`subscribe_cancellable`].
///
/// The active subscription socket is registered in the handle; calling
/// [`cancel`](Self::cancel) shuts it down, waking the blocked reader
/// immediately instead of polling a timeout.
#[derive(Clone)]
pub struct SubscriptionHandle {
    inner: Arc<SubscriptionInner>,
}

struct SubscriptionInner {
    cancelled: AtomicBool,
    stream: Mutex<Option<UnixStream>>,
}

impl SubscriptionHandle {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(SubscriptionInner {
                cancelled: AtomicBool::new(false),
                stream: Mutex::new(None),
            }),
        }
    }

    pub fn cancel(&self) {
        self.inner.cancelled.store(true, Ordering::Release);
        let mut guard = match self.inner.stream.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(stream) = guard.take() {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.inner.cancelled.load(Ordering::Acquire)
    }

    fn register_stream(&self, stream: UnixStream) -> bool {
        let mut guard = match self.inner.stream.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if self.is_cancelled() {
            drop(guard);
            let _ = stream.shutdown(Shutdown::Both);
            return false;
        }
        *guard = Some(stream);
        true
    }

    fn unregister_stream(&self) {
        let mut guard = match self.inner.stream.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let _ = guard.take();
    }
}

impl Default for SubscriptionHandle {
    fn default() -> Self {
        Self::new()
    }
}

fn connect(socket_path: &Path) -> Result<UnixStream> {
    UnixStream::connect(socket_path).map_err(|err| {
        Error::Protocol(format!(
            "cannot connect to daemon at '{}': {err} (is `reerd` running?)",
            socket_path.display()
        ))
    })
}

/// Reads one line into `buf` (appending to any partial line already there),
/// enforcing [`MAX_LINE_BYTES`]. Returns the number of bytes read.
fn read_line_limited<R: BufRead>(reader: &mut R, buf: &mut String) -> Result<usize> {
    let before = buf.len();
    let mut limited = io::Read::take(&mut *reader, (MAX_LINE_BYTES + 1) as u64);
    let _n = limited.read_line(buf)?;
    if buf.len() > MAX_LINE_BYTES {
        return Err(Error::Protocol(format!(
            "line exceeds maximum length of {MAX_LINE_BYTES} bytes"
        )));
    }
    Ok(buf.len() - before)
}

/// Reads one complete line from a blocking reader.
///
/// Returns `None` on EOF (including EOF caused by `SubscriptionHandle::cancel`
/// shutting the socket down) with no buffered partial line. A partial line at
/// EOF is returned once, mirroring the previous `read_line` behaviour.
fn read_line_blocking<R: BufRead>(
    reader: &mut R,
    pending: &mut String,
    handle: &SubscriptionHandle,
) -> Result<Option<String>> {
    loop {
        if handle.is_cancelled() {
            return Ok(None);
        }
        match read_line_limited(reader, pending) {
            Ok(0) => {
                if pending.is_empty() {
                    return Ok(None);
                }
                let line = std::mem::take(pending);
                return Ok(Some(line.trim_end_matches(['\r', '\n']).to_string()));
            }
            Ok(_) => {
                if pending.ends_with('\n') || pending.ends_with('\r') {
                    let line = std::mem::take(pending);
                    return Ok(Some(line.trim_end_matches(['\r', '\n']).to_string()));
                }
                // Partial line without terminator can only happen at EOF.
                let line = std::mem::take(pending);
                return Ok(Some(line));
            }
            Err(Error::Io(err)) if err.kind() == io::ErrorKind::Interrupted => {
                continue;
            }
            Err(err) => {
                if handle.is_cancelled() {
                    return Ok(None);
                }
                return Err(err);
            }
        }
    }
}

/// Sends a single command to the `reer` daemon and returns its parsed response.
pub fn send_command(socket_path: &Path, command: &Command) -> Result<Response> {
    let mut stream = connect(socket_path)?;
    let timeout = command_timeout(command);
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;

    let wire = format!("{}\n", command.to_wire());
    stream.write_all(wire.as_bytes())?;
    stream.flush()?;

    read_response(BufReader::new(stream))
}

/// Subscribes to live state snapshots from the daemon, invoking `on_event` for each line.
pub fn subscribe<F>(socket_path: &Path, mut on_event: F) -> Result<()>
where
    F: FnMut(&str),
{
    let handle = SubscriptionHandle::new();
    subscribe_cancellable(socket_path, &handle, &mut on_event)
}

/// Subscribes to live state snapshots, returning promptly when `handle` is
/// cancelled via [`SubscriptionHandle::cancel`].
///
/// The socket blocks without a read timeout (zero periodic wakeups); cancelling
/// shuts the registered socket clone down, waking the reader immediately.
pub fn subscribe_cancellable(
    socket_path: &Path,
    handle: &SubscriptionHandle,
    on_event: &mut dyn FnMut(&str),
) -> Result<()> {
    if handle.is_cancelled() {
        return Ok(());
    }
    let stream = connect(socket_path)?;
    stream.set_write_timeout(Some(COMMAND_TIMEOUT))?;
    if !handle.register_stream(stream.try_clone()?) {
        return Ok(());
    }

    let result = subscribe_inner(stream, handle, on_event);
    handle.unregister_stream();
    result
}

fn subscribe_inner(
    mut stream: UnixStream,
    handle: &SubscriptionHandle,
    on_event: &mut dyn FnMut(&str),
) -> Result<()> {
    stream.write_all(b"subscribe\n")?;
    stream.flush()?;

    let mut reader = BufReader::new(stream);
    let mut pending = String::new();
    let Some(header) = read_line_blocking(&mut reader, &mut pending, handle)? else {
        return Ok(());
    };
    if let Some(msg) = header.strip_prefix("ERR ") {
        return Err(Error::Protocol(msg.to_string()));
    }
    if header != "OK" {
        return Err(Error::Protocol(format!(
            "unexpected subscribe header: {header}"
        )));
    }

    while let Some(line) = read_line_blocking(&mut reader, &mut pending, handle)? {
        if handle.is_cancelled() {
            break;
        }
        on_event(&line);
    }
    Ok(())
}

/// Reads the initial state snapshot from the daemon via `subscribe` and returns immediately.
pub fn subscribe_once<F>(socket_path: &Path, mut on_event: F) -> Result<()>
where
    F: FnMut(&str),
{
    let mut stream = connect(socket_path)?;
    stream.set_read_timeout(Some(COMMAND_TIMEOUT))?;
    stream.set_write_timeout(Some(COMMAND_TIMEOUT))?;

    stream.write_all(b"subscribe\n")?;
    stream.flush()?;

    let mut reader = BufReader::new(stream);
    let mut header = String::new();
    let bytes = read_line_limited(&mut reader, &mut header)?;
    if bytes == 0 {
        return Err(Error::Protocol(
            "daemon closed connection unexpectedly".into(),
        ));
    }
    let header = header.trim_end_matches(['\r', '\n']);
    if let Some(msg) = header.strip_prefix("ERR ") {
        return Err(Error::Protocol(msg.to_string()));
    }
    if header != "OK" {
        return Err(Error::Protocol(format!(
            "unexpected subscribe header: {header}"
        )));
    }

    let mut line = String::new();
    let n = read_line_limited(&mut reader, &mut line)?;
    if n == 0 {
        return Err(Error::Protocol(
            "daemon closed connection unexpectedly".into(),
        ));
    }
    on_event(line.trim_end_matches(['\r', '\n']));
    Ok(())
}

fn read_response<R: BufRead>(mut reader: R) -> Result<Response> {
    let mut header = String::new();
    let bytes = read_line_limited(&mut reader, &mut header)?;
    if bytes == 0 {
        return Err(Error::Protocol(
            "daemon closed connection unexpectedly".into(),
        ));
    }

    let header = header.trim_end_matches(['\r', '\n']);
    if header == "OK" {
        let mut lines = Vec::new();
        let mut total_bytes = header.len() + 1;
        loop {
            let mut line = String::new();
            let n = read_line_limited(&mut reader, &mut line)?;
            if n == 0 {
                return Err(Error::Protocol("truncated OK response from daemon".into()));
            }
            total_bytes += line.len();
            if total_bytes > MAX_RESPONSE_BYTES || lines.len() >= MAX_RESPONSE_LINES {
                return Err(Error::Protocol(format!(
                    "response exceeds limits ({MAX_RESPONSE_BYTES} bytes / {MAX_RESPONSE_LINES} lines)"
                )));
            }
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if trimmed == "END" {
                return Ok(Response::Ok(lines));
            }
            if let Some(body) = trimmed.strip_prefix("| ") {
                lines.push(body.to_string());
            } else {
                return Err(Error::Protocol(format!(
                    "malformed response line: {trimmed}"
                )));
            }
        }
    } else if let Some(msg) = header.strip_prefix("ERR ") {
        Ok(Response::Err(msg.to_string()))
    } else {
        Err(Error::Protocol(format!(
            "unexpected response header: {header}"
        )))
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Cursor, Read as _};
    use std::os::unix::net::UnixListener;
    use std::thread;
    use std::time::{Duration, Instant};

    use super::*;

    fn temp_socket(name: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "reer-client-{name}-{}-{nanos}.sock",
            std::process::id()
        ))
    }

    #[test]
    fn parses_ok_and_err_responses() {
        let ok = read_response(Cursor::new("OK\n| line 1\n| line 2\nEND\n")).unwrap();
        assert_eq!(ok, Response::Ok(vec!["line 1".into(), "line 2".into()]));

        let empty_ok = read_response(Cursor::new("OK\nEND\n")).unwrap();
        assert_eq!(empty_ok, Response::Ok(vec![]));

        let err = read_response(Cursor::new("ERR queue is empty\n")).unwrap();
        assert_eq!(err, Response::Err("queue is empty".into()));
    }

    #[test]
    fn rejects_oversized_line_without_unbounded_allocation() {
        let mut data = vec![b'A'; MAX_LINE_BYTES + 1024];
        data.push(b'\n');
        let mut buf = String::new();
        let mut reader = Cursor::new(data);
        let err = read_line_limited(&mut reader, &mut buf).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)), "{err:?}");
        assert!(buf.len() <= MAX_LINE_BYTES + 1);
    }

    #[test]
    fn send_command_times_out_on_hung_server() {
        let socket = temp_socket("hung");
        let listener = UnixListener::bind(&socket).unwrap();
        let server_socket = socket.clone();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 64];
            let _ = stream.read(&mut buf);
            thread::sleep(Duration::from_secs(5));
        });

        let started = Instant::now();
        let result = send_command(&socket, &Command::Ping);
        let elapsed = started.elapsed();
        assert!(result.is_err(), "hung server must not block forever");
        assert!(
            elapsed < COMMAND_TIMEOUT + Duration::from_millis(1500),
            "{elapsed:?}"
        );
        drop(server_socket);
        server.join().unwrap();
        let _ = std::fs::remove_file(&socket);
    }

    #[test]
    fn client_read_response_enforces_total_size_limit() {
        let socket = temp_socket("toolarge");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 64];
            let _ = stream.read(&mut buf);
            let mut payload = String::from("OK\n");
            for _ in 0..200_000 {
                payload.push_str("| track.mp3\n");
            }
            payload.push_str("END\n");
            let _ = stream.write_all(payload.as_bytes());
            let _ = stream.flush();
            thread::sleep(Duration::from_millis(200));
        });

        let started = Instant::now();
        let result = send_command(&socket, &Command::List);
        assert!(result.is_err(), "oversized response must be rejected");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
        server.join().unwrap();
        let _ = std::fs::remove_file(&socket);
    }

    #[test]
    fn subscribe_cancellable_exits_immediately_on_shutdown() {
        let socket = temp_socket("cancel");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            let _ = reader.read_line(&mut line);
            let _ = stream.write_all(b"OK\nstopped\t80\t-\t0\t\n");
            let _ = stream.flush();
            thread::sleep(Duration::from_secs(5));
        });

        let handle = SubscriptionHandle::new();
        let thread_handle = handle.clone();
        let client_socket = socket.clone();
        let client = thread::spawn(move || {
            subscribe_cancellable(&client_socket, &thread_handle, &mut |_| {})
        });

        thread::sleep(Duration::from_millis(100));
        let started = Instant::now();
        handle.cancel();
        client.join().unwrap().unwrap();
        assert!(
            started.elapsed() < Duration::from_millis(50),
            "cancel took {:?}",
            started.elapsed()
        );
        server.join().unwrap();
        let _ = std::fs::remove_file(&socket);
    }
}
