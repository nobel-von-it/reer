# reer

Лёгкий музыкальный сервер (по мотивам MPD) в виде демона `reerd` и CLI-клиента `reer` (по мотивам `mpc`) на Rust с минимумом зависимостей (`rodio` для декодирования и вывода звука в демоне + `std` для всего остального).

Проект — Cargo workspace из трёх независимых crate-ов: общей библиотеки `reer-core`, демона `reerd` и клиентского CLI `reer`.

## Быстрый старт

Сборка и запуск демона в отдельном терминале (или в фоне через `&`):

```bash
cargo run -p reerd
```

Управление из другого терминала:

```bash
# Очередь
cargo run -p reer -- add ./music/track1.mp3
cargo run -p reer -- add ./music/track2.flac
cargo run -p reer -- insert 1 ./music/intro.ogg
cargo run -p reer -- list
cargo run -p reer -- shuffle
cargo run -p reer -- rm 1
cargo run -p reer -- clear

# Воспроизведение и громкость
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

После `cargo build --release` бинарники находятся в `target/release/reerd` и `target/release/reer`.

По умолчанию используется Unix-сокет `$XDG_RUNTIME_DIR/reer.sock` (или `/tmp/reer.sock`). Переопределяется через `--socket <PATH>` (у обоих бинарников) или `REER_SOCKET`.

Waybar-модуль (`reer waybar [--once] [--max-len N]`, пример конфига — `reer waybar --print-config`) подключается к тому же сокету.

## Архитектура

- `crates/reer-core` — общая библиотека, не зависит от аудио и CLI:
  - `error.rs` — единый тип ошибок `reer_core::Error`
  - `protocol.rs` — текстовый строчный протокол (`Command`, `Response`)
  - `queue.rs` — state-machine очереди (`Queue`, `PlaybackState`)
  - `status.rs` — wire-формат снимков состояния для подписчиков
  - `client.rs` — клиент поверх `UnixStream`
  - `socket.rs` — разрешение пути сокета по умолчанию
- `crates/reerd` — демон (бинарник `reerd` + библиотека для тестов):
  - `player.rs` — трейт `AudioBackend`, реализация `RodioBackend` и движок `PlayerEngine<B>`
  - `daemon.rs` — Unix-socket сервер с авто-переключением треков и рассылкой статуса
- `crates/reer` — клиентский frontend (бинарник `reer`):
  - `cli.rs` — разбор аргументов командной строки
  - `waybar.rs` — рендеринг Waybar JSON из снимков состояния

Демон и клиент общаются только через протокол из `reer-core`, поэтому CLI не тянет за собой `rodio`, а демон не знает ничего про аргументы CLI.

## Тесты

```bash
cargo test --workspace
```
