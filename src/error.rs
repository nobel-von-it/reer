use std::fmt;
use std::io;

/// Unified error type for `reer`.
#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    InvalidCommand(String),
    InvalidArgument(String),
    QueueEmpty,
    IndexOutOfBounds { index: usize, len: usize },
    Audio(String),
    Protocol(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "I/O error: {err}"),
            Self::InvalidCommand(cmd) => write!(f, "invalid command: {cmd}"),
            Self::InvalidArgument(msg) => write!(f, "invalid argument: {msg}"),
            Self::QueueEmpty => write!(f, "queue is empty"),
            Self::IndexOutOfBounds { index, len } => {
                write!(f, "index {index} out of bounds (queue length is {len})")
            }
            Self::Audio(msg) => write!(f, "audio error: {msg}"),
            Self::Protocol(msg) => write!(f, "protocol error: {msg}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

pub type Result<T> = std::result::Result<T, Error>;
