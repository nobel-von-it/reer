# reer

Лёгкий музыкальный сервер (по мотивам MPD) и CLI-клиент (по мотивам `mpc`) на Rust с минимумом зависимостей (`rodio` для декодирования и вывода звука + `std` для всего остального).

## Быстрый старт

Сборка и запуск демона в отдельном терминале (или в фоне через `&`):

```bash
cargo run -- daemon
```

Управление из другого терминала:

```bash
# Очередь
cargo run -- add ./music/track1.mp3
cargo run -- add ./music/track2.flac
cargo run -- insert 1 ./music/intro.ogg
cargo run -- list
cargo run -- shuffle
cargo run -- rm 1
cargo run -- clear

# Воспроизведение и громкость
cargo run -- play
cargo run -- pause
cargo run -- resume
cargo run -- next-track
cargo run -- prev-track
cargo run -- vol+
cargo run -- vol- 10
cargo run -- status
cargo run -- stop
cargo run -- shutdown
```

По умолчанию используется Unix-сокет `$XDG_RUNTIME_DIR/reer.sock` (или `/tmp/reer.sock`), переопределяется через `--socket <PATH>` или `REER_SOCKET`.

## Архитектура

- `src/error.rs` — единый тип ошибок `reer::Error`
- `src/queue.rs` — state-machine очереди (`Queue`, `PlaybackState`)
- `src/player.rs` — трейт `AudioBackend`, реализация `RodioBackend` и движок `PlayerEngine<B>`
- `src/protocol.rs` — простой текстовый строчный протокол (`Command`, `Response`)
- `src/daemon.rs` — Unix-socket сервер с авто-переключением треков
- `src/client.rs` — клиент поверх `UnixStream`
- `src/cli.rs` — разбор аргументов командной строки

## Тесты

```bash
cargo test
```
