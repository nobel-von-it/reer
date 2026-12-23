# reer

A lightweight music server (inspired by MPD) consisting of the `reerd` daemon and the `reer` CLI client (inspired by `mpc`), written in Rust with minimal dependencies (`rodio` for audio decoding and output in the daemon, `lofty` for tag reading, `zbus` for MPRIS in the daemon, plus `std` for everything else).

The project is a Cargo workspace of three independent crates: the shared `reer-core` library, the `reerd` daemon, and the `reer` CLI client.

## Quick Start

Build and start the daemon in a separate terminal (or in the background via `&`):

```bash
cargo run -p reerd
```

Control from another terminal:

```bash
# Queue
cargo run -p reer -- add ./music/track1.mp3
cargo run -p reer -- add ./music/track2.flac
cargo run -p reer -- insert 1 ./music/intro.ogg
cargo run -p reer -- list
cargo run -p reer -- shuffle
cargo run -p reer -- rm 1
cargo run -p reer -- clear

# Playback and volume
cargo run -p reer -- play
cargo run -p reer -- pause
cargo run -p reer -- resume
cargo run -p reer -- toggle
cargo run -p reer -- next-track
cargo run -p reer -- prev-track
cargo run -p reer -- vol+
cargo run -p reer -- vol- 10
cargo run -p reer -- status
cargo run -p reer -- stop
cargo run -p reer -- shutdown
```

After `cargo build --release`, the binaries are located at `target/release/reerd` and `target/release/reer`.

By default, the Unix socket `$XDG_RUNTIME_DIR/reer.sock` is used (or `/tmp/reer.sock`). Override with `--socket <PATH>` (for both binaries) or `REER_SOCKET`.

The Waybar module (`reer waybar [--once] [--max-len N]`, example config via `reer waybar --print-config`) connects to the same socket.

## Desktop Integration (MPRIS / Noctalia)

`reerd` automatically publishes the MPRIS player `org.mpris.MediaPlayer2.reer` on object `/org/mpris/MediaPlayer2`, if a session D-Bus bus is available. No additional configuration is required: the daemon exports title, artist, duration, position, playback state, and volume, and forwards commands `Play`/`Pause`/`Stop`/`Next`/`Previous`/`Seek`/`SetPosition`/`Volume` to the regular `reer` engine.

This allows using built-in desktop media widgets, particularly **Noctalia v5+**:

1. Start `reerd` as usual.
2. In the Noctalia configuration, add the `media` widget to the bar, control center, or desktop.
3. The widget will find `reer` via MPRIS itself, display the current track, and its buttons and seek bar will control the daemon.

If the session bus is unavailable (headless/CI), the service simply does not start, and `reerd` continues working through the Unix socket.

## Architecture

- `crates/reer-core` — shared library, independent of audio and CLI:
  - `error.rs` — unified `reer_core::Error` type
  - `protocol.rs` — text line protocol (`Command`, `Response`)
  - `queue.rs` — queue state machine (`Queue`, `PlaybackState`)
  - `status.rs` — wire format of status snapshots for subscribers
  - `client.rs` — client over `UnixStream`
  - `socket.rs` — default socket path resolution
- `crates/reerd` — daemon (binary `reerd` + library for tests):
  - `player.rs` — `AudioBackend` trait, `RodioBackend` implementation, and `PlayerEngine<B>` engine. The daemon follows the system default output device (PulseAudio/PipeWire default sink) and reopens the stream when it changes, so plugging in headphones moves playback automatically.
  - `daemon.rs` — Unix-socket server with automatic track switching and status broadcasting
  - `mpris.rs` — MPRIS D-Bus service for desktop integration (Noctalia and others)
- `crates/reer` — client frontend (binary `reer`):
  - `cli.rs` — command-line argument parsing
  - `waybar.rs` — Waybar JSON rendering from status snapshots

The daemon and client communicate only via the protocol from `reer-core`, so the CLI does not pull in `rodio`, and the daemon knows nothing about CLI arguments.

## Tests

```bash
cargo test --workspace
```
