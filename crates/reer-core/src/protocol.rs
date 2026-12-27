use std::fmt;
use std::path::PathBuf;

use crate::error::{Error, Result};

pub const DEFAULT_VOLUME_STEP: u8 = 5;

/// Commands sent from the CLI client to the `reer` daemon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Play(Option<usize>),
    Stop,
    Pause,
    Resume,
    Toggle,
    NextTrack,
    PrevTrack,
    Seek(u64),
    VolumeUp(u8),
    VolumeDown(u8),
    SetVolume(u8),
    Add(PathBuf),
    Insert { index: usize, path: PathBuf },
    Remove(usize),
    Clear,
    Shuffle,
    List,
    Status,
    Subscribe,
    Ping,
    Shutdown,
}

impl Command {
    /// Parses a single-line protocol command.
    pub fn parse(line: &str) -> Result<Self> {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return Err(Error::InvalidCommand("empty command".into()));
        }

        let (cmd, rest) = match trimmed.split_once(char::is_whitespace) {
            Some((c, r)) => (c, r.trim_start()),
            None => (trimmed, ""),
        };

        match cmd {
            "play" => {
                if rest.is_empty() {
                    Ok(Self::Play(None))
                } else {
                    Ok(Self::Play(Some(parse_usize(rest, "index")?)))
                }
            }
            "stop" => ensure_no_args(rest, Self::Stop),
            "pause" => ensure_no_args(rest, Self::Pause),
            "resume" => ensure_no_args(rest, Self::Resume),
            "toggle" => ensure_no_args(rest, Self::Toggle),
            "next-track" | "next" => ensure_no_args(rest, Self::NextTrack),
            "prev-track" | "prev" => ensure_no_args(rest, Self::PrevTrack),
            "seek" => {
                if rest.is_empty() {
                    return Err(Error::InvalidArgument(
                        "missing position in seconds (e.g. seek 84)".into(),
                    ));
                }
                Ok(Self::Seek(parse_u64(rest, "position")?))
            }
            "vol+" => {
                let step = if rest.is_empty() {
                    DEFAULT_VOLUME_STEP
                } else {
                    parse_u8(rest, "step")?
                };
                Ok(Self::VolumeUp(step))
            }
            "vol-" => {
                let step = if rest.is_empty() {
                    DEFAULT_VOLUME_STEP
                } else {
                    parse_u8(rest, "step")?
                };
                Ok(Self::VolumeDown(step))
            }
            "vol" => {
                if rest.is_empty() {
                    return Err(Error::InvalidArgument("missing volume (0..=100)".into()));
                }
                Ok(Self::SetVolume(parse_u8(rest, "volume")?))
            }
            "add" => {
                if rest.is_empty() {
                    return Err(Error::InvalidArgument("missing track path".into()));
                }
                validate_single_line(rest)?;
                Ok(Self::Add(PathBuf::from(rest)))
            }
            "insert" => {
                let (idx_str, path_str) = rest
                    .split_once(char::is_whitespace)
                    .ok_or_else(|| Error::InvalidArgument("usage: insert <index> <path>".into()))?;
                let index = parse_usize(idx_str, "index")?;
                let path_str = path_str.trim_start();
                if path_str.is_empty() {
                    return Err(Error::InvalidArgument("missing track path".into()));
                }
                validate_single_line(path_str)?;
                Ok(Self::Insert {
                    index,
                    path: PathBuf::from(path_str),
                })
            }
            "rm" => {
                if rest.is_empty() {
                    return Err(Error::InvalidArgument("missing track index".into()));
                }
                Ok(Self::Remove(parse_usize(rest, "index")?))
            }
            "clear" => ensure_no_args(rest, Self::Clear),
            "shuffle" => ensure_no_args(rest, Self::Shuffle),
            "list" => ensure_no_args(rest, Self::List),
            "status" => ensure_no_args(rest, Self::Status),
            "subscribe" => ensure_no_args(rest, Self::Subscribe),
            "ping" => ensure_no_args(rest, Self::Ping),
            "shutdown" => ensure_no_args(rest, Self::Shutdown),
            other => Err(Error::InvalidCommand(other.to_string())),
        }
    }

    /// Serializes the command to a single protocol line (without trailing newline).
    pub fn to_wire(&self) -> String {
        match self {
            Self::Play(None) => "play".into(),
            Self::Play(Some(idx)) => format!("play {idx}"),
            Self::Stop => "stop".into(),
            Self::Pause => "pause".into(),
            Self::Resume => "resume".into(),
            Self::Toggle => "toggle".into(),
            Self::NextTrack => "next-track".into(),
            Self::PrevTrack => "prev-track".into(),
            Self::Seek(secs) => format!("seek {secs}"),
            Self::VolumeUp(step) => format!("vol+ {step}"),
            Self::VolumeDown(step) => format!("vol- {step}"),
            Self::SetVolume(v) => format!("vol {v}"),
            Self::Add(path) => format!("add {}", path.display()),
            Self::Insert { index, path } => format!("insert {index} {}", path.display()),
            Self::Remove(idx) => format!("rm {idx}"),
            Self::Clear => "clear".into(),
            Self::Shuffle => "shuffle".into(),
            Self::List => "list".into(),
            Self::Status => "status".into(),
            Self::Subscribe => "subscribe".into(),
            Self::Ping => "ping".into(),
            Self::Shutdown => "shutdown".into(),
        }
    }

    /// Returns `true` if this command may change playback or queue state.
    pub fn is_mutating(&self) -> bool {
        !matches!(
            self,
            Self::List | Self::Status | Self::Subscribe | Self::Ping
        )
    }
}

impl fmt::Display for Command {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_wire())
    }
}

/// Response returned by the daemon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Response {
    Ok(Vec<String>),
    Err(String),
}

impl Response {
    pub fn ok() -> Self {
        Self::Ok(Vec::new())
    }

    pub fn ok_lines(lines: Vec<String>) -> Self {
        Self::Ok(lines)
    }

    pub fn ok_msg(msg: impl Into<String>) -> Self {
        Self::Ok(vec![msg.into()])
    }

    pub fn err(msg: impl Into<String>) -> Self {
        Self::Err(msg.into())
    }

    /// Encodes the response into wire format:
    /// - `OK\n| line1\n| line2\nEND\n`
    /// - `ERR message\n`
    pub fn to_wire(&self) -> String {
        match self {
            Self::Ok(lines) => {
                let mut out = String::from("OK\n");
                for line in lines {
                    out.push_str("| ");
                    out.push_str(&line.replace(['\r', '\n'], " "));
                    out.push('\n');
                }
                out.push_str("END\n");
                out
            }
            Self::Err(msg) => {
                let sanitized = msg.replace(['\r', '\n'], " ");
                format!("ERR {sanitized}\n")
            }
        }
    }
}

fn ensure_no_args(rest: &str, cmd: Command) -> Result<Command> {
    if rest.is_empty() {
        Ok(cmd)
    } else {
        Err(Error::InvalidArgument(format!(
            "unexpected argument(s): {rest}"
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

fn validate_single_line(s: &str) -> Result<()> {
    if s.contains('\n') || s.contains('\r') {
        return Err(Error::InvalidArgument(
            "argument must not contain newlines".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_roundtrip_commands() {
        let cases = [
            "play",
            "play 3",
            "stop",
            "pause",
            "resume",
            "next-track",
            "prev-track",
            "seek 84",
            "vol+ 10",
            "vol- 5",
            "vol 75",
            "add /music/My Song.mp3",
            "insert 2 /music/Track 01.flac",
            "rm 1",
            "clear",
            "shuffle",
            "list",
            "status",
            "ping",
            "shutdown",
        ];

        for raw in cases {
            let cmd = Command::parse(raw).unwrap();
            assert_eq!(cmd.to_wire(), raw);
        }
    }

    #[test]
    fn parse_aliases_and_defaults() {
        assert_eq!(Command::parse("next").unwrap(), Command::NextTrack);
        assert_eq!(Command::parse("prev").unwrap(), Command::PrevTrack);
        assert_eq!(
            Command::parse("vol+").unwrap(),
            Command::VolumeUp(DEFAULT_VOLUME_STEP)
        );
        assert_eq!(
            Command::parse("vol-").unwrap(),
            Command::VolumeDown(DEFAULT_VOLUME_STEP)
        );
    }

    #[test]
    fn reject_invalid_commands() {
        assert!(Command::parse("").is_err());
        assert!(Command::parse("unknown").is_err());
        assert!(Command::parse("play abc").is_err());
        assert!(Command::parse("play -1").is_err());
        assert!(Command::parse("rm -2").is_err());
        assert!(Command::parse("insert 0").is_err());
        assert!(Command::parse("stop extra").is_err());
    }

    #[test]
    fn volume_is_clamped_in_the_engine_and_parsed_as_u8() {
        assert_eq!(Command::parse("vol 101").unwrap(), Command::SetVolume(101));
        assert!(Command::parse("vol 999").is_err());
    }

    #[test]
    fn is_mutating_is_false_only_for_read_commands() {
        for raw in ["list", "status", "subscribe", "ping"] {
            assert!(!Command::parse(raw).unwrap().is_mutating(), "{raw}");
        }
        for raw in ["play", "stop", "vol 50", "add /a.mp3", "rm 0", "shutdown"] {
            assert!(Command::parse(raw).unwrap().is_mutating(), "{raw}");
        }
    }

    #[test]
    fn response_wire_format() {
        assert_eq!(Response::ok().to_wire(), "OK\nEND\n");
        assert_eq!(
            Response::ok_lines(vec!["a".into(), "b".into()]).to_wire(),
            "OK\n| a\n| b\nEND\n"
        );
        assert_eq!(Response::err("boom").to_wire(), "ERR boom\n");
    }
}
