//! `reer` — a lightweight, idiomatic Rust music server and CLI.
//!
//! The crate is structured around a few small, composable modules:
//! - [`queue`] — in-memory playlist and playback state machine
//! - [`player`] — [`player::AudioBackend`] trait, [`player::RodioBackend`], and [`player::PlayerEngine`]
//! - [`protocol`] — line-based text protocol for client/daemon IPC
//! - [`daemon`] — Unix-socket server loop with automatic track advancement
//! - [`client`] — Unix-socket client helper

pub mod cli;
pub mod client;
pub mod daemon;
pub mod error;
pub mod player;
pub mod protocol;
pub mod queue;
pub mod waybar;

pub use error::{Error, Result};
