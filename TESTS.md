# TESTS.md — Полный план тестирования `reer`

Этот документ описывает все уровни проверки работоспособности проекта: от быстрых юнит-тестов до нагрузочных и ручных проверок звука и GUI на Linux/Wayland.

---

## 1. Базовая автоматическая проверка (обязательно перед каждым коммитом)

```bash
cargo fmt --check
cargo clippy --workspace --all-targets
cargo test --workspace
cargo build --release --workspace
```

---

## 2. Юнит-тесты (`reer-core`)

Расположение: `crates/reer-core/src/*.rs`.

- **Протокол (`protocol.rs`):**
  - Round-trip `Command::parse` ↔ `to_wire` для всех команд и алиасов (`next`/`next-track`, `prev`/`prev-track`, `vol+`, `vol-`, `vol`).
  - Корректная обработка путей с пробелами и спецсимволами в `add` и `insert`.
  - Отклонение невалидных команд, отрицательных индексов, громкости > 100 (или корректное зажатие).
  - Флаг `is_mutating()` возвращает `false` ровно для `List`, `Status`, `Subscribe`, `Ping`.
- **Очередь (`queue.rs`):**
  - `add`, `insert` до/на/после `current` (проверка сдвига `current`).
  - `remove` до/на/после `current`; удаление последнего трека; удаление из пустой очереди.
  - `advance_next` на конце очереди переводит в `Stopped` и возвращает `None`.
  - `move_prev` на индексе 0 не паникует и остаётся на 0.
  - `shuffle_with_seed` детерминирован и сохраняет `current` на текущем играющем треке.
- **Снапшоты (`status.rs`):**
  - Round-trip `StatusSnapshot::to_wire` ↔ `from_wire` (включая `None` для `index`/`track`).
  - Санитизация `\t`, `\n`, `\r` в имени трека.
  - Обратная совместимость `from_wire` при добавлении новых опциональных полей (Спринт X1).

---

## 3. Юнит-тесты аудио-движка (`reerd`)

Расположение: `crates/reerd/src/player.rs`, `crates/reerd/src/buffered_source.rs`.

- **Жизненный цикл `PlayerEngine` с `MockBackend`:**
  - `play` на пустой очереди → `QueueEmpty`.
  - `toggle`: `Stopped → Playing → Paused → Playing`.
  - `remove` текущего трека вызывает `backend.stop()`.
  - `clear` очищает очередь и останавливает бэкенд.
  - Рекурсивный `collect_audio_files` фильтрует только поддерживаемые расширения (case-insensitive) и сортирует пути.
- **Устойчивость к ошибкам (Спринт D3):**
  - Если трек `N` возвращает `Err` при `play_file`, `next_track` / `tick` пропускает его и запускает трек `N+1`.
  - Если все треки в очереди нечитаемы, цикл прерывается за `<= queue.len()` попыток, состояние становится `Stopped`.
- **Кольцевой буфер `BufferedSource` (Спринт D1):**
  - Корректная передача всех сэмплов от Producer к Consumer без потерь (проверка на синтетическом `Source` из N сэмплов).
  - При `cancel = true` поток-декодер завершается за короткое время (< 100 мс) без зависания.
  - При медленном Producer Consumer возвращает `0.0` и инкрементирует счётчик `underruns`, не блокируясь.

---

## 4. Интеграционные тесты IPC (`crates/reerd/tests/daemon_ipc.rs`)

Гоняются поверх реального временного `UnixListener` с `MockBackend`.

- **Базовый сценарий:** запуск демона → `ping`, `add`, `play`, `pause`, `resume`, `next`, `prev`, `vol+`, `vol-`, `vol`, `shuffle`, `rm`, `clear`, `status`, `shutdown` → проверка удаления файла сокета.
- **Защита от повторного запуска:** попытка поднять второй демон на том же сокете возвращает `AddrInUse`; stale-сокет от убитого процесса корректно перезаписывается.
- **Live-подписка (`subscribe`):** получение начального снапшота сразу после подключения и мгновенных обновлений при мутирующих командах и автопереходе (`TrackFinished`).
- **Негативный тест — зависший клиент (Спринт D2):**
  - Клиент А открывает `UnixStream` к сокету и ничего не пишет.
  - Клиент Б сразу отправляет `ping` и получает `OK` (демон не заблокирован).
- **Негативный тест — нечитающий подписчик (Спринт D2):**
  - Подписчик отправляет `subscribe` и перестаёт вычитывать сокет.
  - Выполняется серия из 200+ команд `vol+`/`vol-` (чтобы переполнить ядерный буфер сокета).
  - Демон продолжает мгновенно отвечать на `status`, а «залипший» подписчик корректно выкидывается без паники.
- **Защита от устаревших `TrackFinished` (Спринт D4):**
  - При ручном `next` событие `TrackFinished` от предыдущего `generation` игнорируется и не перескакивает трек дважды.

---

## 5. Тесты GUI (`reer-gui`)

Чистая логика (парсинг ответа `Command::List`, фильтрация очереди и маппинг индексов `filtered_indices → orig_idx`, извлечение stem из пути, вычисление процента громкости по координате клика) выносится в чистые функции и покрывается юнит-тестами в `crates/reer-gui`:

- Парсинг строк `list` с маркером `>` и без него, с пробелами в пути.
- Фильтрация по подстроке (case-insensitive) сохраняет корректные исходные индексы очереди.
- Навигация `SelectNext`/`SelectPrev` на пустой очереди, на первом и последнем элементе не вызывает переполнений/паник.

---

## 6. Стресс- и нагрузочные проверки (ручные, на реальном аудио)

Выполнять строго в релизной сборке (`cargo build --release --workspace`).

1. **Тест на отсутствие пролагиваний под нагрузкой (после Спринта D1):**
   - Запустить `target/release/reerd`, включить FLAC или 320 kbps MP3.
   - Параллельно запустить тяжёлую нагрузку на CPU и диск (например, `cargo build --release` другого проекта или `stress-ng --cpu 0 --io 4`).
   - **Ожидаемый результат:** звук идёт ровно, без щелчков, заиканий и выпадений; `underruns == 0`.
2. **Тест на утечку потоков при быстром переключении:**
   - В цикле 30 раз подряд выполнить `reer next` с паузой 50 мс.
   - Проверить число потоков процесса (`ps -o nlwp= -p $(pgrep reerd)`).
   - **Ожидаемый результат:** число потоков возвращается к стабильному базовому значению, память не растёт.
3. **Тест на большую директорию (после Спринта D3):**
   - Выполнить `reer add /path/to/large/music/library` (1000+ файлов).
   - Во время добавления выполнить `reer status` и `reer pause`.
   - **Ожидаемый результат:** демон отвечает без заметных фризов, музыка не заикается.
4. **Тест простоя CPU (после Спринта D4):**
   - Оставить `reerd` в состоянии `Stopped` на 30 секунд.
   - Проверить загрузку CPU в `htop` / `top`.
   - **Ожидаемый результат:** ~0.0% CPU (отсутствуют лишние пробуждения от polling).

---

## 7. Ручной чек-лист для `reer-gui` (Wayland / X11)

- [ ] **Офлайн-режим:** запуск `reer-gui` без `reerd` показывает `reerd is offline`; после запуска `reerd` окно само подключается в течение 1–2 сек и подгружает очередь.
- [ ] **Синхронизация с CLI:** команды `reer play`, `reer vol 50`, `reer add`, `reer shuffle`, `reer clear` из терминала мгновенно отражаются в GUI.
- [ ] **Управление мышью:** все кнопки (`Prev`, `Play/Pause`, `Stop`, `Next`, `Shuffle`, `Clear`, `×` на строке), клик и скролл по громкости, двойной клик по треку.
- [ ] **Управление клавиатурой:** `Space`, `j`/`k` (с автоскроллом), `Enter`, `d`, `n`/`p`, `s`, `=`/`-`, `q`.
- [ ] **Фильтр:** `/` открывает поиск; ввод букв `j`, `k`, `q` и пробела печатает текст, а не управляет плеером; `Enter`/`d` действуют на правильный трек в `reerd`; `Escape` сбрасывает фильтр и возвращает фокус.
- [ ] **Добавление файлов:** кнопка `Add...` (файлы и папки) и Drag & Drop из файлового менеджера добавляют треки в очередь.
- [ ] **Большой плейлист:** загрузка 1000+ треков не фризит окно, скролл плавный.
- [ ] **Корректное закрытие:** при закрытии окна (`q` или крестик) процесс `reer-gui` завершается чисто, в логах `reerd` нет ошибок.
- [ ] **Waybar:** `reer waybar` продолжает корректно обновляться параллельно с открытым `reer-gui`.

---

## 6. Глубокие тесты стабилизации (Hardening: H1–H3)

### 6.1. `PlayerEngine` — атомарность и инварианты при ошибках (Спринт H1)

Размещать в `crates/reerd/src/player.rs` (`#[cfg(test)]`):

- **`play_broken_track_preserves_running_state`**:
  - В очереди 3 трека: `[ok_1, broken, ok_2]`. Запущен `ok_1` (`Playing`, `current == Some(0)`, `gen == G1`).
  - Вызывается `play(Some(1))` (битый трек, `MockBackend` возвращает `Err`).
  - **Проверка:** возвращается `Err`, но `queue.current() == Some(0)`, `queue.state() == Playing`, `track_generation == G1`, `snapshot()` всё ещё указывает на `ok_1`.
  - Затем эмулируется `TrackFinished` с поколением `G1` — движок **не залипает**, пропускает `broken` (индекс 1) и запускает `ok_2` (индекс 2).
- **`prev_track_skips_broken_files_and_stops_if_all_broken`**:
  - Очередь `[ok_0, broken_1, ok_2]`, играет индекс 2. Вызов `prev_track()` пропускает индекс 1 и запускает `ok_0`.
  - Очередь `[broken_0, broken_1]`, вызов `prev_track()` не уходит в бесконечный цикл, делает ограниченное число попыток и переводит состояние в `Stopped`.
- **`add_rejects_non_regular_files`**:
  - На Linux создать временный FIFO (`mkfifo` или через `libc::mkfifo`) в tempdir.
  - Попытка `add(fifo_path)` возвращает `Err`, очередь остаётся пустой.

### 6.2. `BufferedSource` — буферизация, пауза и underruns (Спринт H1)

Размещать в `crates/reerd/src/buffered_source.rs` (`#[cfg(test)]`):

- **`prefill_prevents_startup_underrun`**:
  - Создать `BufferedSource` поверх синтетического источника (синусоида / последовательность `1.0, 2.0, ...`).
  - Сразу после создания прочитать первые 100 сэмплов из consumer.
  - **Проверка:** первый же сэмпл не `0.0`, `underrun_episodes() == 0`.
- **`underruns_counted_by_episodes_not_samples`**:
  - Передать медленный тестовый источник (задержка > буфера в середине потока), чтобы consumer получил серию из 500 нулевых сэмплов подряд, затем снова реальные данные, затем ещё один провал.
  - **Проверка:** `underrun_episodes() == 2` (а не `~1000`).
- **`pause_parks_producer_with_zero_wakeups`**:
  - Запустить `BufferedSource` с большим источником, дождаться заполнения буфера, перевести в режим паузы.
  - Замерить счётчик итераций producer-цикла за 200 мс на паузе.
  - **Проверка:** счётчик итераций на паузе равен `0` (или `<= 1` на момент засыпания). После снятия паузы чтение продолжается без потери сэмплов.
- **`stop_does_not_block_caller_on_slow_source`**:
  - Создать источник, у которого `next()` спит 3 секунды.
  - Вызвать `DecoderHandle::stop()` и замерить время возврата.
  - **Проверка:** `stop()` возвращается менее чем за `50 ms` (не ждёт `join()`).

### 6.3. IPC, таймауты, отмена и обход ФС (Спринт H2)

Размещать в `crates/reer-core/src/client.rs` и `crates/reerd/tests/daemon_ipc.rs`:

- **`client_send_command_times_out_on_hung_server`**:
  - Поднять локальный `UnixListener`, который принимает соединение и ничего не отвечает.
  - Вызвать `client::send_command(sock, &Command::Ping)`.
  - **Проверка:** вызов завершается с ошибкой таймаута (не зависает вечно) в пределах `read_timeout + 500ms`.
- **`client_rejects_oversized_line`**:
  - Фейковый сервер шлёт 128 КиБ символов `'A'` без `\n`.
  - **Проверка:** `send_command` / `subscribe_once` возвращает `Err` и не аллоцирует неограниченную память.
- **`subscribe_cancellable_exits_promptly_on_cancel`**:
  - Подключиться к работающему демону через `subscribe_cancellable(sock, cancel_flag, ...)`.
  - Через 100 мс выставить `cancel_flag.store(true)` (при отсутствии событий от демона).
  - **Проверка:** поток завершается в пределах `1s`.
- **`broadcast_drops_slow_subscriber_without_framing_corruption`**:
  - Подключить подписчика #1 (перестаёт читать после initial snapshot) и подписчика #2 (активно читает).
  - Забить ядерный буфер подписчика #1 серией мутирующих команд (`vol+` / `vol-` с длинными именами треков).
  - **Проверка:** подписчик #2 получает строго валидные, непорванные строки `StatusSnapshot` (каждая парсится `from_wire`), а подписчик #1 удаляется демоном без зависания актора.
- **`daemon_enforces_max_concurrent_clients`**:
  - Открыть 35 одновременных клиентских соединений, которые молчат (до срабатывания таймаута).
  - **Проверка:** соединения сверх лимита (32) получают `ERR` и закрываются, демон не падает и не плодит бесконечные потоки.
- **`collect_audio_files_skips_unreadable_subdir`**:
  - В tempdir создать `good/a.mp3` и `locked/b.mp3`, выставить `chmod 000 locked` (если тест запущен не от root).
  - Вызвать `collect_audio_files(root)`.
  - **Проверка:** возвращает `Ok(vec![good/a.mp3])`, не падает с `PermissionDenied`. *(В конце теста вернуть права `0755` для чистки tempdir).*
- **`mpris_zero_polling_when_idle`** (интеграционный / юнит):
  - Проверить через счётчик обработанных событий актора: при запущенном демоне с MPRIS в состоянии `Stopped` за 600 мс число обработанных `DaemonEvent::Snapshot` равно `0`.

### 6.4. `queue_version` и логика `reer-gui` (Спринт H3)

Размещать в `crates/reer-core/src/queue.rs`, `crates/reer-core/src/status.rs` и `crates/reer-gui/src/` (`#[cfg(test)]`):

- **`queue_version_increments_only_on_structural_mutations`**:
  - Создать `Queue` (`version == 0`).
  - `add` → `1`, `insert` → `2`, `shuffle` → `3`, `remove` → `4`, `clear` → `5`.
  - Вызовы `select`, `advance_next`, `move_prev`, `set_volume` **не меняют** `version`.
- **`status_snapshot_wire_backward_compatibility`**:
  - Проверить round-trip `StatusSnapshot` с `queue_version: Some(42)`.
  - Проверить, что `StatusSnapshot::from_wire` корректно парсит старую строку без поля `queue_version` (возвращает `queue_version: None`).
- **`gui_stale_list_response_is_ignored`**:
  - Юнит-тест логики стора/окна: запустить запрос `List` с `generation = 1`, затем с `generation = 2`.
  - Сначала применить ответ от `generation = 2` (очередь `[B, C]`), затем запоздавший ответ от `generation = 1` (очередь `[A]`).
  - **Проверка:** актуальная очередь остаётся `[B, C]`, откат не происходит.
- **`gui_progress_snapshot_does_not_clear_last_error`**:
  - Выставить `last_error = Some("failed to decode")`.
  - Подать `PlayerEvent::Snapshot` (очередной progress update).
  - **Проверка:** `last_error` всё ещё `Some("failed to decode")`.
  - Подать `PlayerEvent::CommandSucceeded` — `last_error` становится `None`.
- **`gui_filter_cache_and_original_index_mapping`**:
  - Загрузить 1000 треков в `Arc<[QueueEntry]>`, выставить `filter_query = "track_042"`.
  - **Проверка:** `filtered_indices` содержит ровно исходный индекс `42`; повторный вызов без смены `queue_version`/`filter_query` возвращает тот же `Arc` (проверка через `Arc::ptr_eq`).

### 6.5. Ручной системный чек-лист после Hardening

- [ ] Запустить `reerd` в `--release`, поставить трек на паузу, проверить `strace -f -e futex,clock_nanosleep -p $(pidof reerd)` или `powertop` — в простое/на паузе нет частых пробуждений (0 wakeups/s в MPRIS и декодере).
- [ ] Во время воспроизведения выполнить `systemctl --user restart pipewire-pulse.service`, затем нажать `reer pause && reer play` — демон не зависает, звук восстанавливается без перезапуска `reerd`.
- [ ] Запустить `reer waybar | head -n 1` — процесс `reer` немедленно завершается после закрытия pipe (`BrokenPipe`), не остаётся висеть в `ps`.
- [ ] Открыть `reer-gui`, запустить битый трек, убедиться, что баннер ошибки висит дольше 5 секунд и не стирается прогресс-баром.
- [ ] Выполнить `reer shuffle` в терминале — список в `reer-gui` мгновенно перестраивается.

---

## 7. Глубокие тесты после повторного аудита (Спринты H4–H5)

### 7.1. Реальный `Decoder` + `BufferedSource` + `Seek` на сгенерированном WAV (Спринт H4)

Размещать в `crates/reerd/src/buffered_source.rs` (`#[cfg(test)]`):

- **Хелпер `write_stepped_wav(path, sample_rate, channels, seconds)`**:
  - Генерирует валидный 44-байтный RIFF/WAVE файл в `tempdir`, где каждая секунда имеет отличимую амплитуду PCM (например, `0..1s → 0.25`, `1..2s → 0.50`, `2..3s → 0.75`). Позволяет тестировать реальный `rodio::Decoder` без звуковой карты и `cpal`.
- **`real_wav_seek_forward_and_backward`**:
  - Открыть сгенерированный 3-секундный WAV через `Decoder::try_from`, обернуть в `BufferedSource`.
  - Прочитать сэмплы в начале — убедиться, что амплитуда ~`0.25`.
  - Выполнить `restart-seek` на `2.0s` — убедиться, что `position_offset == 2s`, а первые прочитанные сэмплы сразу имеют амплитуду ~`0.75`.
  - Выполнить `restart-seek` назад на `1.0s` — убедиться, что сэмплы имеют амплитуду ~`0.50`.
- **`real_wav_seek_clamps_beyond_duration`**:
  - Выполнить seek на `999s` для 2-секундного WAV.
  - **Проверка:** позиция клампится к `duration`, нет паники, нет бесконечного цикла чтения.
- **`prefill_wakes_via_condvar_promptly`**:
  - Замерить время завершения prefill на быстром синтетическом источнике.
  - **Проверка:** завершается быстрее `20 ms`, `underrun_episodes() == 0`.

### 7.2. `OutputError`, `MPRIS`, теги, права сокета и лимиты IPC (Спринт H4)

Размещать в `crates/reerd/src/player.rs`, `crates/reerd/src/mpris.rs`, `crates/reer-core/src/status.rs`, `crates/reer-core/src/client.rs` и `crates/reerd/tests/daemon_ipc.rs`:

- **`actor_recovers_output_error_and_stops_after_retry_limit`**:
  - На `MockBackend` во время `Playing` (на позиции `elapsed = 15s`) отправить в актор `DaemonEvent::OutputError { generation }`.
  - **Проверка (успешное восстановление):** актор переоткрывает вывод и восстанавливает позицию (`seek` на `15s`), состояние остаётся `Playing`.
  - Настроить `MockBackend` так, чтобы повторное открытие всегда падало, и отправить серию `OutputError`.
  - **Проверка (лимит ретраев):** после 2 неудачных попыток актор переводит плеер в `Stopped` и прекращает реконнект.
- **`mpris_progress_updates_cache_without_properties_changed_spam`**:
  - Подать в MPRIS-слой серию из 5 progress-снапшотов с растущим `elapsed_ms` (при неизменном `Playing` и том же треке).
  - **Проверка:** кэшированный `Position` равен последнему `elapsed_ms`, относительный `Seek(+5s)` вычисляет цель от актуального `elapsed_ms`, но количество отправленных `PropertiesChanged` равно `0`.
- **`mpris_controller_times_out_when_actor_is_unresponsive`**:
  - Создать `ActorMprisController` с каналом, из которого никто не читает (но receiver жив).
  - Вызвать `execute` / `seek_to`.
  - **Проверка:** возвращается ошибка по `recv_timeout` (в пределах `2.5s`), поток не зависает.
- **`long_utf8_tags_truncated_safely_within_wire_limit`**:
  - Подать `title` и `artist` длиной по 100 КиБ из многобайтовых UTF-8 символов (кириллица + японские иероглифы), а также путь длиной 4 КиБ.
  - **Проверка:** обрезка не паникует на границах байт, а `StatusSnapshot::to_wire().len() <= MAX_LINE_BYTES` и успешно парсится обратно через `from_wire`.
- **`daemon_socket_permissions_are_0600`**:
  - После запуска `reerd` проверить `fs::metadata(&socket_path).permissions().mode() & 0o777 == 0o600`.
- **`client_read_response_enforces_total_size_limit`**:
  - Фейковый сервер отвечает `OK\n`, затем шлёт 200_000 валидных строк `| track.mp3\n`.
  - **Проверка:** `client::send_command` прерывается с `Err` по лимиту суммарного размера/строк, не потребляя гигабайты RAM.
- **`collect_audio_files_iterative_handles_deep_directory_tree`**:
  - Создать в `tempdir` вложенную цепочку из 60 подкаталогов с файлом `leaf.mp3` в самом низу.
  - **Проверка:** итеративный обход возвращает `Ok(vec![.../leaf.mp3])`.

### 7.3. `reer-gui` и отмена `subscribe` (Спринт H5)

Размещать в `crates/reer-core/src/client.rs` и `crates/reer-gui/src/` (`#[cfg(test)]`):

- **`subscribe_cancellable_exits_immediately_on_shutdown`**:
  - Подключиться через `subscribe_cancellable` к mock-серверу, который не шлёт события после initial snapshot.
  - Вызвать `cancel()` (или `drop(guard)`) и замерить время завершения потока подписки.
  - **Проверка:** поток завершается менее чем за `50 ms` (мгновенное пробуждение через `shutdown(Shutdown::Both)`).
- **`gui_command_queue_preserves_strict_fifo_order`**:
  - Отправить 20 команд (`vol+`, `vol-`, `next`, `pause`, ...) подряд в воркер очереди команд GUI против mock-сокета с переменной задержкой.
  - **Проверка:** сервер фиксирует команды в строго исходном порядке.
- **`gui_refresh_queue_single_flight_prevents_list_storm`**:
  - Настроить mock-сервер с задержкой `200 ms` на `Command::List`.
  - Триггернуть `refresh_queue()` 5 раз за `50 ms`.
  - **Проверка:** на сервер пришло ровно 2 запроса `List` (первый + один повторный по флагу `pending`), итоговая очередь актуальна.
- **`gui_snapshot_channel_coalesces_under_backpressure`**:
  - Запушить 50 снапшотов с `elapsed_ms = 1..=50` в канал до того, как UI начнёт их читать.
  - **Проверка:** UI получает последний снапшот (`elapsed_ms == 50`), промежуточные не копятся в памяти.
- **`gui_filter_identity_and_binary_search_navigation`**:
  - При пустом фильтре `FilterMapping` имеет вариант `Identity { len }` (без выделения `Vec<usize>`).
  - При активном фильтре на 5000 треков `move_selection` корректно перемещается к следующему/предыдущему видимому индексу через `binary_search`, включая граничные случаи (первый/последний элемент, отсутствующий в фильтре `selected_index`).

### 7.4. Ручной чек-лист после H4–H5

- [ ] На реальном `reerd` запустить MP3 и FLAC: проверить `reer seek 60`, клик по прогресс-бару в `reer-gui` и `playerctl position 30+` — звук перематывается без фриза, таймер синхронен.
- [ ] Проверить `playerctl position` несколько раз подряд во время воспроизведения — значение растёт в реальном времени.
- [ ] Запустить `reerd --socket /tmp/reer-test.sock` и проверить `ls -la /tmp/reer-test.sock` — права `srw-------` (`0600`).
- [ ] Выполнить `reer add` на большую папку с музыкой (> 5000 треков) — команда не отваливается по 2-секундному таймауту.
- [ ] Запустить `reer-gui` в простое, проверить `strace -f -e read,poll,ppoll,clock_nanosleep -p $(pidof reer-gui)` на потоке подписки — 0 пробуждений/с; при закрытии окна процесс завершается мгновенно.
