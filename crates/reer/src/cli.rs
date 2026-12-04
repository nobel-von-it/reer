use std::env;
use std::path::PathBuf;

use reer_core::error::{Error, Result};
use reer_core::protocol::{Command, DEFAULT_VOLUME_STEP};
use reer_core::socket;

use crate::waybar;

/// Parsed CLI action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Help,
    Send {
        socket: PathBuf,
        command: Command,
    },
    Waybar {
        socket: PathBuf,
        once: bool,
        max_len: usize,
        print_config: bool,
    },
}

pub fn help_text() -> &'static str {
    "\
reer — lightweight MPD-like music server & mpc-like CLI

USAGE:
    reer [--socket <PATH>] <COMMAND> [ARGS...]

COMMANDS:
    play [INDEX]           Play current track or track at INDEX
    stop                   Stop playback
    pause                  Pause playback
    resume                 Resume playback
    toggle                 Toggle between play and pause
    next-track             Play next track in queue (alias: next)
    prev-track             Play previous track in queue (alias: prev)
    seek <SECONDS>         Seek to a position in the current track
    vol+ [STEP]            Increase volume (default step: 5)
    vol- [STEP]            Decrease volume (default step: 5)
    vol <0..100>           Set volume to exact percentage
    add <PATH>             Append track or directory of tracks to queue
    insert <INDEX> <PATH>  Insert track at INDEX (0-based)
    rm <INDEX>             Remove track at INDEX (0-based)
    clear                  Clear the queue
    shuffle                Shuffle the queue
    list                   List tracks in the queue
    status                 Show current playback status
    waybar [OPTIONS]       Stream JSON status for Waybar (--once, --max-len N, --print-config)
    ping                   Check if daemon is alive
    shutdown               Stop the running daemon
    help                   Show this help message

DAEMON:
    Start the audio daemon with `reerd [--socket <PATH>]`.

ENVIRONMENT:
    REER_SOCKET            Override default Unix socket path"
}

/// Parses CLI arguments (excluding `argv[0]`).
pub fn parse_args<I, S>(args: I) -> Result<Action>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let mut iter = args.into_iter().map(Into::into);
    let mut socket = socket::default_socket_path();

    let first = match iter.next() {
        Some(arg) => arg,
        None => return Ok(Action::Help),
    };

    let cmd = if first == "--socket" || first == "-s" {
        let path = iter
            .next()
            .ok_or_else(|| Error::InvalidArgument(format!("missing path after {first}")))?;
        socket = PathBuf::from(path);
        match iter.next() {
            Some(c) => c,
            None => return Ok(Action::Help),
        }
    } else {
        first
    };

    let rest: Vec<String> = iter.collect();
    match cmd.as_str() {
        "help" | "--help" | "-h" => Ok(Action::Help),
        "daemon" => Err(Error::InvalidArgument(
            "the daemon is a separate binary; run `reerd` instead".into(),
        )),
        "waybar" => parse_waybar_args(socket, &rest),
        _ => {
            let command = parse_client_command(&cmd, &rest)?;
            Ok(Action::Send { socket, command })
        }
    }
}

fn parse_client_command(cmd: &str, args: &[String]) -> Result<Command> {
    match cmd {
        "play" => match args {
            [] => Ok(Command::Play(None)),
            [idx] => Ok(Command::Play(Some(parse_usize(idx, "index")?))),
            _ => Err(Error::InvalidArgument("usage: play [index]".into())),
        },
        "stop" => no_args(args, Command::Stop),
        "pause" => no_args(args, Command::Pause),
        "resume" => no_args(args, Command::Resume),
        "toggle" => no_args(args, Command::Toggle),
        "next-track" | "next" => no_args(args, Command::NextTrack),
        "prev-track" | "prev" => no_args(args, Command::PrevTrack),
        "seek" => match args {
            [secs] => Ok(Command::Seek(parse_u64(secs, "position")?)),
            _ => Err(Error::InvalidArgument("usage: seek <seconds>".into())),
        },
        "vol+" => match args {
            [] => Ok(Command::VolumeUp(DEFAULT_VOLUME_STEP)),
            [step] => Ok(Command::VolumeUp(parse_u8(step, "step")?)),
            _ => Err(Error::InvalidArgument("usage: vol+ [step]".into())),
        },
        "vol-" => match args {
            [] => Ok(Command::VolumeDown(DEFAULT_VOLUME_STEP)),
            [step] => Ok(Command::VolumeDown(parse_u8(step, "step")?)),
            _ => Err(Error::InvalidArgument("usage: vol- [step]".into())),
        },
        "vol" => match args {
            [v] => Ok(Command::SetVolume(parse_u8(v, "volume")?)),
            _ => Err(Error::InvalidArgument("usage: vol <0..100>".into())),
        },
        "add" => match args {
            [path] => Ok(Command::Add(resolve_path(path)?)),
            _ => Err(Error::InvalidArgument("usage: add <path>".into())),
        },
        "insert" => match args {
            [idx, path] => Ok(Command::Insert {
                index: parse_usize(idx, "index")?,
                path: resolve_path(path)?,
            }),
            _ => Err(Error::InvalidArgument(
                "usage: insert <index> <path>".into(),
            )),
        },
        "rm" => match args {
            [idx] => Ok(Command::Remove(parse_usize(idx, "index")?)),
            _ => Err(Error::InvalidArgument("usage: rm <index>".into())),
        },
        "clear" => no_args(args, Command::Clear),
        "shuffle" => no_args(args, Command::Shuffle),
        "list" => no_args(args, Command::List),
        "status" => no_args(args, Command::Status),
        "ping" => no_args(args, Command::Ping),
        "shutdown" => no_args(args, Command::Shutdown),
        other => Err(Error::InvalidCommand(other.to_string())),
    }
}

fn parse_waybar_args(socket: PathBuf, args: &[String]) -> Result<Action> {
    let mut once = false;
    let mut max_len = waybar::DEFAULT_MAX_LEN;
    let mut print_config = false;
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "--once" => once = true,
            "--print-config" => print_config = true,
            "--max-len" => {
                i += 1;
                let val = args.get(i).ok_or_else(|| {
                    Error::InvalidArgument("missing value after --max-len".into())
                })?;
                max_len = parse_usize(val, "max-len")?;
            }
            other => {
                return Err(Error::InvalidArgument(format!(
                    "unknown waybar option: {other}"
                )));
            }
        }
        i += 1;
    }

    Ok(Action::Waybar {
        socket,
        once,
        max_len,
        print_config,
    })
}

fn no_args(args: &[String], cmd: Command) -> Result<Command> {
    if args.is_empty() {
        Ok(cmd)
    } else {
        Err(Error::InvalidArgument(format!(
            "unexpected argument(s): {}",
            args.join(" ")
        )))
    }
}

fn parse_usize(s: &str, name: &str) -> Result<usize> {
    s.parse::<usize>()
        .map_err(|_| Error::InvalidArgument(format!("invalid {name}: '{s}'")))
}

fn parse_u8(s: &str, name: &str) -> Result<u8> {
    s.parse::<u8>()
        .map_err(|_| Error::InvalidArgument(format!("invalid {name}: '{s}'")))
}

fn parse_u64(s: &str, name: &str) -> Result<u64> {
    s.parse::<u64>()
        .map_err(|_| Error::InvalidArgument(format!("invalid {name}: '{s}'")))
}

fn resolve_path(raw: &str) -> Result<PathBuf> {
    let path = PathBuf::from(raw);
    if path.is_absolute() {
        Ok(path)
    } else {
        Ok(env::current_dir()?.join(path))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_help_and_daemon_hint() {
        assert_eq!(parse_args::<_, String>([]).unwrap(), Action::Help);
        assert_eq!(parse_args(["--help"]).unwrap(), Action::Help);
        assert!(
            parse_args(["daemon"])
                .unwrap_err()
                .to_string()
                .contains("reerd")
        );
    }

    #[test]
    fn parse_socket_override() {
        assert_eq!(
            parse_args(["--socket", "/tmp/test.sock", "status"]).unwrap(),
            Action::Send {
                socket: PathBuf::from("/tmp/test.sock"),
                command: Command::Status,
            }
        );
    }

    #[test]
    fn parse_client_commands() {
        let action = parse_args(["-s", "/tmp/x.sock", "insert", "2", "/a/b.mp3"]).unwrap();
        assert_eq!(
            action,
            Action::Send {
                socket: PathBuf::from("/tmp/x.sock"),
                command: Command::Insert {
                    index: 2,
                    path: PathBuf::from("/a/b.mp3"),
                },
            }
        );

        let action = parse_args(["vol+"]).unwrap();
        assert!(matches!(
            action,
            Action::Send {
                command: Command::VolumeUp(DEFAULT_VOLUME_STEP),
                ..
            }
        ));

        assert_eq!(
            parse_args(["seek", "84"]).unwrap(),
            Action::Send {
                socket: reer_core::socket::default_socket_path(),
                command: Command::Seek(84),
            }
        );
    }
}
