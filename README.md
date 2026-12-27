# reer

A lightweight music server (inspired by MPD) consisting of the `reerd` daemon, the `reer` CLI client (inspired by `mpc`), a Waybar module, and the `reer-gui` graphical client, written in Rust (`rodio`/`cpal` for audio decoding and output in the daemon, `rtrb` for lock-free decoding hand-off, `lofty` for tag reading, `zbus` for MPRIS in the daemon, `gpui` for the GUI, plus `std` for everything else).

The project is a Cargo workspace of four crates: the shared `reer-core` library, the `reerd` daemon, the `reer` CLI client, and `reer-gui`.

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
cargo run -p reer -- seek 84
cargo run -p reer -- vol+
cargo run -p reer -- vol- 10
cargo run -p reer -- vol 50
cargo run -p reer -- status
cargo run -p reer -- stop
cargo run -p reer -- shutdown
```

You can also launch the graphical client:

```bash
cargo run -p reer-gui
```

After `cargo build --release`, the binaries are located in the Cargo target directory (`~/.cargo-build/release/` in this repo's configured setup, otherwise `target/release/`): `reerd`, `reer`, and `reer-gui`.

By default, the Unix socket `$XDG_RUNTIME_DIR/reer.sock` is used (or `/tmp/reer.sock`). Override with `--socket <PATH>` (for all binaries) or `REER_SOCKET`. The daemon socket is created with owner-only (`0600`) permissions.

The Waybar module (`reer waybar [--once] [--max-len N]`, example config via `reer waybar --print-config`) connects to the same socket.

## Installation (Arch Linux package)

Build and install with the bundled PKGBUILD:

```bash
cd packaging
makepkg -si
systemctl --user daemon-reload
systemctl --user restart reerd.service
```

This installs `reerd`, `reer`, and `reer-gui` to `/usr/bin`, the user unit to `/usr/lib/systemd/user/reerd.service` (with `Nice=-10`), the `reer-gui` desktop entry, and the application icon. After upgrading the package, reload and restart the user service as shown above so the running daemon picks up the new binary.

> Note: if you previously installed binaries into `~/.local/bin` (e.g. via `cargo install`), those copies take precedence over `/usr/bin` in `PATH` and will shadow the packaged versions — including when launching `reer-gui` from the desktop entry. Remove or update them (`rm ~/.local/bin/reer*`) so the system package is used.

## GUI

`reer-gui` is a full gpui client: transport controls, seek bar, clickable/scrollable volume slider, a virtualized queue (`uniform_list`) with mouse and keyboard navigation (`j`/`k`, `Enter`, `d`), an in-memory filter (`/`, `Escape`), `Add...` file dialog, and drag & drop of files and folders. The daemon queue is reloaded only when its structural version changes, the window title shows the current track (`reer — <track>`), and errors stay visible until a command succeeds or the banner is dismissed.

## Desktop Integration (MPRIS / Noctalia)

`reerd` automatically publishes the MPRIS player `org.mpris.MediaPlayer2.reer` on object `/org/mpris/MediaPlayer2`, if a session D-Bus bus is available. No additional configuration is required: the daemon exports title, artist, duration, position, playback state, and volume, and forwards commands `Play`/`Pause`/`Stop`/`Next`/`Previous`/`Seek`/`SetPosition`/`Volume` to the regular `reer` engine. MPRIS updates are event-driven (no polling), including live `Position` updates during playback.

This allows using built-in desktop media widgets, particularly **Noctalia v5+**:

1. Start `reerd` as usual.
2. In the Noctalia configuration, add the `media` widget to the bar, control center, or desktop.
3. The widget will find `reer` via MPRIS itself, display the current track, and its buttons and seek bar will control the daemon.

If the session bus is unavailable (headless/CI), the service simply does not start, and `reerd` continues working through the Unix socket.

## Architecture

- `crates/reer-core` — shared library, independent of audio and GUI dependencies:
  - `error.rs` — unified `reer_core::Error` type
  - `protocol.rs` — text line protocol (`Command`, `Response`)
  - `queue.rs` — queue state machine (`Queue`, `PlaybackState`) with a structural `version` counter
  - `status.rs` — wire format of status snapshots for subscribers (progress, tags, `queue_version`; backward compatible)
  - `client.rs` — client over `UnixStream` (command timeouts, line/response size limits, instantly cancellable subscriptions)
  - `socket.rs` — default socket path resolution
- `crates/reerd` — daemon (binary `reerd` + library for tests):
  - `buffered_source.rs` — `BufferedSource`: decoding on a dedicated producer thread into a lock-free `rtrb` ring buffer (~2 s), prefill, episode-based underrun counting, pause parking, restart-seek support
  - `player.rs` — `AudioBackend` trait, `RodioBackend` (single persistent `cpal` host, restart-seek with position offset, output-error recovery, following the system default output device), and the `PlayerEngine<B>` engine (atomic play, broken-track skipping, metadata without cover art)
  - `daemon.rs` — single-threaded actor owning the engine and subscribers (no engine `Mutex`, no polling): command/subscribe/track-finished/output-error events, bounded client threads, non-blocking subscribers, directory scans on client threads
  - `mpris.rs` — event-driven MPRIS D-Bus service for desktop integration (Noctalia and others)
- `crates/reer` — CLI frontend (binary `reer`):
  - `cli.rs` — command-line argument parsing
  - `waybar.rs` — Waybar JSON rendering from status snapshots (`Artist — Title` when tagged)
- `crates/reer-gui` — graphical client (binary `reer-gui`, depends only on `reer-core` and `gpui`):
  - `state.rs` — background subscription thread with coalescing snapshots, sequential FIFO command worker, single-flight queue refresh
  - `ui/queue.rs` — virtualized queue list and in-memory filtering with cached mappings
  - `ui/controls.rs` — transport controls, seek bar, volume slider
  - `ui/filter.rs` — queue filter input with its own key context

The daemon and clients communicate only via the protocol from `reer-core`, so the CLI and GUI do not pull in `rodio`, and the daemon knows nothing about CLI arguments.

## Tests

```bash
cargo fmt --check
cargo clippy --workspace --all-targets
cargo test --workspace
cargo build --release --workspace
```
