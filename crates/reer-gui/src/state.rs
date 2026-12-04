use std::path::PathBuf;
use std::thread;
use std::time::Duration;

use async_channel::{Receiver, Sender};
use gpui;

use reer_core::status::StatusSnapshot;

/// Events produced by the daemon connection thread.
#[derive(Debug, Clone)]
pub enum PlayerEvent {
    /// A fresh playback snapshot received from `reerd`.
    Snapshot(StatusSnapshot),
    /// The connection was lost or could not be established.
    Disconnected(String),
}

pub fn send_command<T>(
    socket_path: PathBuf,
    cmd: &str,
    cx: &mut gpui::Context<'_, T>,
) -> anyhow::Result<()> {
    let command = reer_core::protocol::Command::parse(cmd)
        .map_err(|e| anyhow::anyhow!("invalid command: {e}"))?;

    cx.background_executor()
        .spawn(async move {
            if let Err(err) = reer_core::client::send_command(&socket_path, &command) {
                eprintln!("failed to send command: {err}");
            }
        })
        .detach();

    Ok(())
}

/// Starts a background thread that subscribes to the daemon at the default socket path.
pub fn spawn_socket_listener() -> Receiver<PlayerEvent> {
    spawn_socket_listener_at(reer_core::socket::default_socket_path())
}

/// Starts a background thread that subscribes to the daemon at `socket_path`.
///
/// The thread reconnects every second while the daemon is unavailable.
pub fn spawn_socket_listener_at(socket_path: PathBuf) -> Receiver<PlayerEvent> {
    let (event_tx, event_rx) = async_channel::unbounded();
    thread::spawn(move || listen(socket_path, event_tx));
    event_rx
}

fn listen(socket_path: PathBuf, event_tx: Sender<PlayerEvent>) {
    loop {
        let result = reer_core::client::subscribe(&socket_path, |line| {
            if let Some(snapshot) = reer_core::status::StatusSnapshot::from_wire(line) {
                let _ = event_tx.send_blocking(PlayerEvent::Snapshot(snapshot));
            }
        });

        let reason = match result {
            Ok(()) => "reerd closed the connection".to_string(),
            Err(err) => err.to_string(),
        };

        if event_tx
            .send_blocking(PlayerEvent::Disconnected(reason))
            .is_err()
        {
            // The UI has gone away, so stop reconnecting.
            break;
        }

        thread::sleep(Duration::from_secs(1));
    }
}
