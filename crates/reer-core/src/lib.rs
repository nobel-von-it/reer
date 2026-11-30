//! Shared building blocks for the `reerd` daemon and the `reer` CLI.
//!
//! - [`error`] — unified error type
//! - [`protocol`] — line-based text protocol for client/daemon IPC
//! - [`queue`] — in-memory playlist and playback state machine
//! - [`status`] — wire format for live playback snapshots
//! - [`client`] — Unix-socket client helper
//! - [`socket`] — default socket path resolution

pub mod client;
pub mod error;
pub mod protocol;
pub mod queue;
pub mod socket;
pub mod status;

pub use error::{Error, Result};
