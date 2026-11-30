use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;

use crate::error::{Error, Result};
use crate::protocol::{Command, Response};

/// Sends a single command to the `reer` daemon and returns its parsed response.
pub fn send_command(socket_path: &Path, command: &Command) -> Result<Response> {
    let mut stream = UnixStream::connect(socket_path).map_err(|err| {
        Error::Protocol(format!(
            "cannot connect to daemon at '{}': {err} (is `reerd` running?)",
            socket_path.display()
        ))
    })?;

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
    subscribe_impl(socket_path, false, &mut on_event)
}

/// Reads the initial state snapshot from the daemon via `subscribe` and returns immediately.
pub fn subscribe_once<F>(socket_path: &Path, mut on_event: F) -> Result<()>
where
    F: FnMut(&str),
{
    subscribe_impl(socket_path, true, &mut on_event)
}

fn subscribe_impl(socket_path: &Path, once: bool, on_event: &mut dyn FnMut(&str)) -> Result<()> {
    let mut stream = UnixStream::connect(socket_path).map_err(|err| {
        Error::Protocol(format!(
            "cannot connect to daemon at '{}': {err} (is `reerd` running?)",
            socket_path.display()
        ))
    })?;

    stream.write_all(b"subscribe\n")?;
    stream.flush()?;

    let mut reader = BufReader::new(stream);
    let mut header = String::new();
    if reader.read_line(&mut header)? == 0 {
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

    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            break;
        }
        on_event(line.trim_end_matches(['\r', '\n']));
        if once {
            break;
        }
    }
    Ok(())
}

fn read_response<R: BufRead>(mut reader: R) -> Result<Response> {
    let mut header = String::new();
    let bytes = reader.read_line(&mut header)?;
    if bytes == 0 {
        return Err(Error::Protocol(
            "daemon closed connection unexpectedly".into(),
        ));
    }

    let header = header.trim_end_matches(['\r', '\n']);
    if header == "OK" {
        let mut lines = Vec::new();
        loop {
            let mut line = String::new();
            let n = reader.read_line(&mut line)?;
            if n == 0 {
                return Err(Error::Protocol("truncated OK response from daemon".into()));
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
    use std::io::Cursor;

    use super::*;

    #[test]
    fn parses_ok_and_err_responses() {
        let ok = read_response(Cursor::new("OK\n| line 1\n| line 2\nEND\n")).unwrap();
        assert_eq!(ok, Response::Ok(vec!["line 1".into(), "line 2".into()]));

        let empty_ok = read_response(Cursor::new("OK\nEND\n")).unwrap();
        assert_eq!(empty_ok, Response::Ok(vec![]));

        let err = read_response(Cursor::new("ERR queue is empty\n")).unwrap();
        assert_eq!(err, Response::Err("queue is empty".into()));
    }
}
