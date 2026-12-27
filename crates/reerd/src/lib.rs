//! `reerd` — the reer audio daemon library.
//!
//! The `reerd` binary is a thin wrapper around [`daemon`].
//! Keeping the daemon logic in a library makes it testable with mock audio backends.

pub mod buffered_source;
pub mod daemon;
pub mod mpris;
pub mod player;
