# TASKS.md — Дорожная карта и спринты проекта `reer`

Задачи разделены на два трека:
- **Трек D (Daemon & Audio):** устранение пролагиваний музыки и укрепление архитектуры `reerd`.
- **Трек G (GUI):** развитие `crates/reer-gui` на `gpui` от read-only монитора до полноценного плеера.
- **Трек X (Cross-crate):** опциональные фичи, затрагивающие протокол `reer-core`, `reerd` и `reer-gui`.

Рекомендуемый порядок: **D1 → D2 → D3 → D4** (стабильный звук и демон), параллельно или сразу после — **G1 → G2 → G3** (полноценный GUI), затем по желанию **D5** и **X1**.

---

## Трек D: Демон и аудио-движок (`reerd`)

### Спринт D1. Изоляция декодирования от аудио-потока (фикс пролагиваний)
**Цель:** убрать дисковый I/O и декодирование из real-time коллбэка `rodio`/`cpal`, вынеся их в отдельный поток с lock-free кольцевым буфером.

**Файлы:** `crates/reerd/Cargo.toml`, `crates/reerd/src/player.rs`, `crates/reerd/src/buffered_source.rs` (новый).

**Задачи:**
1. Добавить `rtrb` в `crates/reerd/Cargo.toml`.
2. В `RodioBackend::play_file` оборачивать `File` в `BufReader::with_capacity(64 * 1024, file)` перед передачей в `Decoder::try_from`.
3. Реализовать `BufferedSource` (`rodio::Source`, `Item = f32`):
   - Вычислять `channels` и `sample_rate` декодера, создавать `rtrb::RingBuffer<f32>` на ~2 секунды аудио (`sample_rate * channels * 2`).
   - Запускать поток-декодер (Producer), пишущий сэмплы в `rtrb::Producer`; при заполнении буфера спать короткой паузой без 100% загрузки CPU.
   - В `Iterator::next()` (Consumer) читать только из `rtrb::Consumer` — ноль мьютексов, аллокаций и системных вызовов.
   - При временном опустошении буфера (когда `finished == false`) возвращать `Some(0.0)` и увеличивать `underruns: Arc<AtomicU64>`. Когда `finished == true` и буфер пуст — возвращать `None`.
4. Реализовать отмену потока-декодера (`cancel: Arc<AtomicBool>` + `JoinHandle`) при `stop()`, новом `play_file()` и `Drop`.

**Критерии приёмки:**
- `cargo test --workspace` проходит.
- При быстром переключении треков число потоков `reerd` не растёт.
- В `BufferedSource::next` отсутствуют блокировки и I/O.

---

### Спринт D2. Защита сокетов от зависания демона
**Цель:** исключить полную блокировку `reerd` из-за зависшего клиента или переполненного сокета подписчика.

**Файлы:** `crates/reerd/src/daemon.rs`, `crates/reerd/tests/daemon_ipc.rs`.

**Задачи:**
1. В `handle_client` задавать `set_read_timeout` и `set_write_timeout` (1–2 сек) для обычных клиентских соединений.
2. После отправки начального снапшота на `Subscribe` переводить сокет подписчика в `set_nonblocking(true)`.
3. В `broadcast_line`:
   - При `WouldBlock` не блокировать цикл: пропускать отправку и вести счётчик пропусков подряд; после N (например, 5) пропусков удалять подписчика.
   - При `BrokenPipe` / `ConnectionReset` удалять подписчика сразу.
4. Добавить негативные интеграционные тесты в `daemon_ipc.rs` (зависший клиент и нечитающий подписчик).

**Критерии приёмки:**
- `cargo test --workspace` проходит, включая новые негативные тесты.
- Зависший клиент не мешает другим командам и не вешает `broadcast_line`.

---

### Спринт D3. Неблокирующий `add` и устойчивость к битым трекам
**Цель:** убрать рекурсивный обход директорий из-под блокировки движка и пропускать битые/удалённые файлы при воспроизведении.

**Файлы:** `crates/reerd/src/player.rs`, `crates/reerd/src/daemon.rs`.

**Задачи:**
1. Вынести `collect_audio_files(dir)` из `PlayerEngine::add` на уровень обработки команды до захвата движка; добавить `PlayerEngine::add_paths(Vec<PathBuf>)`.
2. В `PlayerEngine::next_track()` и `tick()` при ошибке `backend.play_file(path)` логировать ошибку и переходить к следующему треку.
3. Ограничить число последовательных ошибок (максимум `queue.len()`), после чего переводить плеер в `Stopped`, чтобы избежать бесконечного цикла.
4. Расширить `MockBackend` поддержкой имитации ошибок для заданных путей и покрыть тестами пропуск битого трека и остановку при полностью нечитаемой очереди.

**Критерии приёмки:**
- `cargo test --workspace` проходит.
- `PlayerEngine` не блокируется на время обхода директорий.

---

### Спринт D4. Переход на акторную модель (уход от polling и `Mutex`)
**Цель:** убрать `Arc<Mutex<PlayerEngine>>`, `sleep(25ms)` в accept-цикле и `sleep(100ms)` в watcher-потоке.

**Файлы:** `crates/reerd/src/player.rs`, `crates/reerd/src/daemon.rs`, `crates/reerd/tests/daemon_ipc.rs`.

**Задачи:**
1. Ввести `DaemonEvent`: `Command { cmd, reply }`, `Subscribe { stream }`, `TrackFinished { generation }`, `Shutdown`.
2. Перевести `daemon::run_with_backend` на единый акторный цикл, единолично владеющий `PlayerEngine` и списком подписчиков без `Mutex`.
3. Вынести `listener.accept()` в отдельный поток в **блокирующем** режиме; при `Shutdown` будить его фиктивным подключением к сокету.
4. Заменить watcher-поток (`tick()` каждые 100 мс) на событие `TrackFinished` от бэкенда с защитой от устаревших событий через `track_generation: u64`.
5. Поддержать отправку `TrackFinished` в `MockBackend` для интеграционных тестов.

**Критерии приёмки:**
- `cargo test --workspace` проходит (включая автопереход и live-events).
- В `daemon.rs` нет `Arc<Mutex<PlayerEngine>>` и нет циклов со `sleep`.
- При `Shutdown` сокет удаляется, все потоки корректно завершаются.

---

### Спринт D5 (опциональный). Телеметрия `underruns` и тюнинг вывода
**Цель:** диагностика микро-лагов на уровне PipeWire/ALSA, если они останутся после D1.

**Задачи:**
1. Выводить счётчик `underruns` из `BufferedSource` в `status` или `--verbose`-логи `reerd`.
2. Добавить пример `reerd.service` (systemd user unit) с `Nice=-10`.
3. При необходимости (если `underruns == 0`, а щелчки есть) рассмотреть замену `RodioBackend` на `SymphoniaCpalBackend` с явным `BufferSize::Fixed(2048)`.

---

## Трек G: Графический клиент (`reer-gui` на `gpui`)

*Текущее состояние:* окно 800×480, тёмная палитра Melancholy, автоподключение и реконнект к `reerd`, отображение `StatusSnapshot` в статус-баре, зарегистрированные (но не обработанные) хоткеи.

### Спринт G1. Отправка команд, панель управления и глобальные хоткеи
**Цель:** превратить `reer-gui` из read-only монитора в рабочий пульт управления.

**Файлы:** `crates/reer-gui/src/state.rs`, `crates/reer-gui/src/keybindings.rs`, `crates/reer-gui/src/ui/controls.rs`, `crates/reer-gui/src/main.rs`.

**Задачи:**
1. Добавить в store `send_command(cmd: Command, cx)` через `cx.background_executor().spawn(...)`; ошибки писать в `last_error`, успешный ответ очищает `last_error`.
2. Навесить `FocusHandle` на корневой view и обработчики `on_action` для:
   - `Space` (`Toggle`), `n` (`NextTrack`), `p` (`PrevTrack`), `s` (`Shuffle`), `=`/`-` (`VolumeUp(5)`/`VolumeDown(5)`), `q` (`cx.quit()`), `StopPlayback` (`Stop`).
3. Сверстать `ControlsBar` с использованием `Spacing`:
   - Кнопки `Prev`, `Play/Pause`, `Stop`, `Next`, `Shuffle` с hover-эффектами.
   - Шкала громкости: клик → `SetVolume(v)`, скролл → `VolumeUp(5)` / `VolumeDown(5)`.
4. В статус-баре показывать имя файла (stem) крупно, полный путь — приглушённо с `truncate`; добавить закрываемый баннер `last_error`.

**Критерии приёмки:**
- Все кнопки, громкость и глобальные хоткеи управляют `reerd`.
- Ошибки демона отображаются в UI без зависания окна.

---

### Спринт G2. Виртуализированная очередь треков и навигация
**Цель:** отображать и редактировать плейлист любого размера с клавиатуры и мыши.

**Файлы:** `crates/reer-gui/src/state.rs`, `crates/reer-gui/src/ui/queue.rs`, `crates/reer-gui/src/main.rs`.

**Задачи:**
1. Добавить в store `queue: Vec<QueueRow>` и `selected_index: Option<usize>`.
2. Реализовать `refresh_queue` (`Command::List` через `background_executor`, парсинг строк и маркера `>`). Вызывать при подключении и при изменении `total`/`index`/`track` в `StatusSnapshot`.
3. Сверстать `QueueView` на `gpui::uniform_list` + `UniformListScrollHandle`:
   - Шапка: счётчик `Queue (N)` и кнопка `Clear`.
   - Строка: 1-based номер, stem, подсветка `is_current` и `selected_index`.
   - Мышь: клик выделяет, двойной клик → `Play(Some(i))`, кнопка `×` по hover → `Remove(i)`.
4. Подключить хоткеи: `j`/`k` (движение курсора + `scroll_to_item`), `Enter` (`PlaySelected`), `d` (`RemoveSelected`).

**Критерии приёмки:**
- Очередь синхронизируется при изменениях из GUI и CLI.
- Плавный скролл на 1000+ треках, автоскролл при `j`/`k`.

---

### Спринт G3. Фильтр по очереди, добавление файлов и Drag & Drop
**Цель:** полноценная работа с медиатекой без терминала.

**Файлы:** `crates/reer-gui/src/keybindings.rs`, `crates/reer-gui/src/ui/filter.rs`, `crates/reer-gui/src/ui/queue.rs`, `crates/reer-gui/src/main.rs`, `HOW.md`.

**Задачи:**
1. Реализовать in-memory фильтр (`filter_query`, `filtered_indices: Vec<usize>`). Все команды (`Play`, `Remove`) обязаны использовать исходный индекс трека в очереди `reerd`.
2. Развести `key_context`: `/` фокусирует поле фильтра (отключая односимвольные хоткеи `Space`, `j`, `k`, `q`, `n`, `p`, `s`, `d`), `Escape` очищает фильтр и возвращает фокус на список.
3. Добавить кнопку `Add...` через `cx.prompt_for_paths` (файлы + директории) → `Command::Add(path)`.
4. Поддержать Drag & Drop (`ExternalPaths`) на окно с визуальной подсветкой рамки.
5. Добавить пустое состояние очереди и динамический заголовок окна (`reer — <track>`). Обновить `HOW.md`.

**Критерии приёмки:**
- Ввод текста в фильтр не триггерит глобальные хоткеи.
- Файлы и папки добавляются через диалог и Drag & Drop.

---

## Трек X: Расширение протокола и метаданные (опционально)

### Спринт X1. Прогресс-бар, перемотка (`seek`) и теги
**Цель:** добавить отображение `elapsed/duration`, перемотку и `Artist — Title`.

**Файлы:** `crates/reer-core/src/protocol.rs`, `crates/reer-core/src/status.rs`, `crates/reerd/src/player.rs`, `crates/reer-gui/src/ui/controls.rs`.

**Задачи:**
1. В `reer-core`: добавить `Command::Seek(u64)` и опциональные поля `elapsed_ms`, `duration_ms`, `title`, `artist` в `StatusSnapshot` с обратной совместимостью `from_wire`.
2. В `reerd`: поддержать `seek` и `elapsed`/`duration` в `AudioBackend`, добавить чтение тегов (например, `lofty`) с фолбэком на имя файла, рассылать обновления прогресса раз в ~500–1000 мс при `Playing`.
3. В `reer-gui`: отрисовать кликабельный прогресс-бар и `Artist — Title`.

---

## Фаза 4. Стабилизация и исправление багов аудита (Hardening)

### Спринт H1. Инварианты `PlayerEngine`, `BufferedSource` и аудио-вывод

**Цель:** устранить риск зависания актора на PulseAudio/диске, починить рассогласование состояния при битых треках и убрать паразитные пробуждения декодера.

**Затрагиваемые файлы:** `crates/reerd/src/buffered_source.rs`, `crates/reerd/src/player.rs`, `crates/reerd/src/daemon.rs`.

**Архитектура и задачи:**
1. **Атомарный `PlayerEngine::play()` и `prev_track()` (фикс #2):**
   - Не мутировать `queue.current`, `track_generation`, `metadata` и `PlaybackState` до успешного `backend.play_file(&path)`.
   - Подготовить `next_generation = self.track_generation.wrapping_add(1)` и передать его в `play_file` (или устанавливать callback с новым поколением только после успешного открытия источника).
   - При ошибке `play_file`: старый трек и его поколение остаются валидными (либо состояние консистентно откатывается), автопереход не ломается.
   - В `prev_track()` реализовать пропуск битых треков с ограничением числа попыток (`<= queue.len()`), аналогично `next_track()`.
2. **Оптимизация `BufferedSource` (фикс #12):**
   - Писать сэмплы из producer-потока батчами (`rtrb::Producer::write_chunk_uninit` по 1024–2048 сэмплов) вместо поштучного `push`.
   - При заполнении буфера >75% спать 15–25 мс вместо `sleep(100µs)` (снижение пробуждений с ~10 000/с до ~40/с).
   - Добавить флаг/сигнал паузы (`Condvar` или `thread::park` / `unpark`): когда плеер на `Paused`, producer-поток полностью засыпает (**0 пробуждений/с**).
   - Перед возвратом из `play_file()` (до `player.play()`) выполнять короткое предзаполнение буфера (например, до 50–100 мс аудио или до EOF/таймаута 100 мс), чтобы исключить стартовый underrun.
   - Считать `underruns` по **эпизодам** (переход из состояния «данные есть» в «буфер пуст»), а не инкрементировать счётчик на каждом отдельном нулевом сэмпле.
3. **Неблокирующая остановка декодера и валидация путей (фикс #13):**
   - При `add`/`insert` и в `play_file` проверять `fs::metadata(path)?.is_file()` — отклонять FIFO, сокеты и спецфайлы устройств.
   - В `DecoderHandle::stop()` выставлять `cancel.store(true, Ordering::Release)` и будить поток (если он на паузе), но **не вызывать `thread.join()` в потоке актора** (отпускать поток завершаться самостоятельно или передавать handle в фоновый reaper).
4. **Убрать секундный polling `refresh_output()` и добавить восстановление `Host` (фиксы #1, #4, #18):**
   - Удалить периодический вызов `engine.refresh_output()` (раз в секунду) из акторного цикла `daemon.rs` — в PipeWire переключение устройств работает автоматически на уровне звукового сервера.
   - Проверять/переоткрывать вывод лениво: при старте воспроизведения (`play` / `resume`) или при ошибке вывода.
   - Если `host.default_output_device()` возвращает `None` или открытие стрима падает из-за разрыва транспорта (например, после `systemctl --user restart pipewire-pulse.service`), логировать обрыв и пересоздавать `cpal::Host` с backoff (не чаще раза в 1–2 сек), а не оставлять мёртвый `Host` навсегда.

**Критерии приёмки:**
* Ошибка открытия файла при `play(Some(i))` не ломает воспроизведение и автопереход текущего трека.
* На паузе поток декодера даёт 0 пробуждений в секунду; при воспроизведении — не более ~50/с.
* В акторном цикле нет периодического опроса PulseAudio.
* Перезапуск `pipewire-pulse` восстанавливает звук на следующем `play`/`resume` без перезапуска `reerd`.

---

### Спринт H2. Событийный MPRIS, жёсткие лимиты IPC и исправления Waybar

**Цель:** убрать последний polling в демоне (MPRIS), защитить клиентский и серверный IPC от зависаний и битых кадров, исправить обход директорий и `waybar`.

**Затрагиваемые файлы:** `crates/reer-core/src/client.rs`, `crates/reerd/src/daemon.rs`, `crates/reerd/src/mpris.rs`, `crates/reerd/src/player.rs`, `crates/reer/src/waybar.rs`, `crates/reer-gui/src/state.rs`.

**Архитектура и задачи:**
1. **Событийный MPRIS без `sleep(250ms)` (фикс #3):**
   - Убрать цикл `while running { controller.snapshot(); sleep(250ms); }` из `mpris.rs`.
   - Передать в актор `mpsc::SyncSender<StatusSnapshot>` (или `Sender`) для MPRIS-потока.
   - Актор отправляет снапшот в MPRIS-канал только при реальном изменении состояния (через `try_send`, чтобы медленный D-Bus не блокировал актор). В простое поток MPRIS заблокирован на `recv()` (0% CPU).
   - Убрать все `.expect()` / `.unwrap()` в `mpris.rs` (фикс #17) — при ошибке спавна потока или конвертации D-Bus логировать ошибку и продолжать работу демона без паники.
2. **Таймауты, лимит строки и отмена в `reer-core::client` (фиксы #5, #15):**
   - В `send_command` и `subscribe_once` задавать `set_read_timeout(Some(2s))` и `set_write_timeout(Some(2s))`.
   - Заменить неограниченный `read_line` на чтение с жёстким лимитом длины строки (например, 64 КиБ через `BufRead::take(MAX_LINE_BYTES)`), возвращая `Error::Protocol` при превышении.
   - Добавить `subscribe_cancellable(socket, cancel: Arc<AtomicBool>, on_event)` с периодическим `read_timeout` (200–500 мс): при `WouldBlock`/`TimedOut` проверять `cancel.load(Ordering::Relaxed)` и выходить без ошибки.
   - В `crates/reer-gui/src/state.rs` использовать `subscribe_cancellable` и возвращать guard (с `Arc<AtomicBool>` + `JoinHandle`), который корректно завершает фоновый поток при закрытии окна.
3. **Атомарный broadcast подписчикам и лимиты клиентских потоков (фиксы #6, #7):**
   - В `daemon.rs::broadcast_line` отказаться от счётчика `missed` поверх `write_all`: при **любой** ошибке записи (включая `WouldBlock`, где возможен partial write) немедленно удалять подписчика, чтобы не портить фрейминг строк (Waybar и GUI автоматически переподключатся).
   - Ограничить число одновременных клиентских потоков через `Arc<AtomicUsize>` (лимит, например, 32). При превышении отправлять `ERR server busy\n` и закрывать соединение.
   - В клиентском потоке ограничить длину входящей строки (64 КиБ) и использовать `reply_rx.recv_timeout(Duration::from_secs(5))` вместо вечного `recv()`.
   - При `Shutdown` не ждать бесконечно `join()` зависших клиентских потоков (ограниченный дедлайн или detach после сигнала остановки).
4. **Устойчивый обход директорий (фикс #8):**
   - В `collect_dir_recursive` (`player.rs`) при ошибке чтения отдельной записи или подкаталога (`PermissionDenied`, битый симлинк) логировать предупреждение в `stderr` и продолжать обход.
   - Возвращать `Err` только если недоступна сама корневая директория или по итогам обхода найдено 0 аудиофайлов.
5. **Исправления `waybar.rs` (фикс #16):**
   - Отображать `Artist — Title` из `StatusSnapshot`, если теги присутствуют, с фолбэком на `track_display_name()` (stem файла).
   - Проверять результат записи в `stdout` в `run_stream`: при `BrokenPipe` завершать процесс чисто с кодом 0, а не крутить бесконечный цикл.

**Критерии приёмки:**
* В простое (`Stopped`) `reerd` потребляет 0% CPU — ни одного активного таймера/polling в MPRIS и акторе.
* Зависший сокет не вешает `reer`, `reer waybar --once` и `reer-gui`.
* Закрытие окна `reer-gui` гарантированно завершает поток подписки.
* `reer add` на папку с одним закрытым подкаталогом успешно добавляет все доступные треки.

---

### Спринт H3. `queue_version` в протоколе и оптимизация `reer-gui`

**Цель:** убрать лишние запросы `Command::List`, устранить гонку обновлений очереди, перестать клонировать очередь на каждый рендер и починить баннер ошибок.

**Затрагиваемые файлы:** `crates/reer-core/src/queue.rs`, `crates/reer-core/src/status.rs`, `crates/reer-gui/src/main.rs`, `crates/reer-gui/src/ui/queue.rs`, `crates/reer-gui/src/ui/filter.rs`.

**Архитектура и задачи:**
1. **Счётчик `queue_version: u64` в `reer-core`:**
   - Добавить поле `version: u64` в `Queue`. Инкрементировать его **только** при мутации состава/порядка очереди (`add`, `insert`, `remove`, `clear`, `shuffle`).
   - Добавить опциональное поле `queue_version: Option<u64>` в `StatusSnapshot` (с обратной совместимостью `from_wire`, чтобы старые тесты и формат не ломались).
2. **Устранение гонки `refresh_queue` и лишних `Command::List` (фиксы #10, #14):**
   - В `reer-gui` хранить `last_queue_version: Option<u64>` и `queue_request_generation: u64`.
   - Вызывать `refresh_queue()` только при первом подключении или когда изменился `snapshot.queue_version` (не дёргать `List` на каждый `next`/`prev` или progress-снапшот).
   - При каждом запуске `refresh_queue()` инкрементировать `queue_request_generation`; при получении ответа от `Command::List` игнорировать его, если поколение уже устарело.
   - Активный трек (`is_current`) определять локально при отрисовке по `snapshot.index`, не перезагружая весь список.
3. **Отвязка `last_error` от progress-снапшотов (фикс #9):**
   - Не очищать `window.last_error` при получении `PlayerEvent::Snapshot`.
   - Ввести явную очистку ошибки только при: успешном выполнении команды пользователя (`CommandSucceeded`), восстановлении подключения (`Connected`) или ручном закрытии баннера.
4. **Оптимизация рендера очереди и фильтра (фикс #11):**
   - Хранить очередь в `Arc<[QueueEntry]>`, а внутри `QueueEntry` заранее вычислять `search_key: String` (lowercase `display_name` + `raw_path`).
   - Кэшировать `filtered_indices: Arc<[usize]>` в состоянии окна и пересчитывать **только** при изменении очереди или `filter_query`, а не внутри `render()`.
   - Передавать в `QueueView` `Arc<[QueueEntry]>` и `Arc<[usize]>` (O(1) клон указателя вместо копирования всех строк 2 раза в секунду).
5. **Убрать паники в `reer-gui` (фикс #17):**
   - Заменить `.unwrap()` в `crates/reer-gui/src/ui/filter.rs` на безопасную обработку (`if let Some(...)` / логирование).
   - Заменить `.expect("failed to open the player window")` в `crates/reer-gui/src/main.rs` на вывод ошибки в `stderr` и `std::process::exit(1)`.

**Критерии приёмки:**
* Баннер ошибки (например, после `Play` на битом треке) остаётся на экране во время воспроизведения и не исчезает через 500 мс.
* `reer shuffle` мгновенно обновляет порядок в GUI даже если `total` и текущий трек не изменились.
* Переключение треков (`next`/`prev`) не вызывает повторный `Command::List`.
* На очереди из 5000 треков с активным фильтром `render()` не делает аллокаций под строки и не клонирует вектор треков.

---

### Спринт H4. Реальный `Seek`, устойчивость вывода, MPRIS и лимиты IPC

**Цель:** починить перемотку на реальном `RodioBackend`, добавить восстановление при `cpal` `OutputError`, обновить `MPRIS Position` без спама D-Bus и закрыть найденные дыры в безопасности/таймаутах IPC.

**Затрагиваемые файлы:** `crates/reerd/src/buffered_source.rs`, `crates/reerd/src/player.rs`, `crates/reerd/src/daemon.rs`, `crates/reerd/src/mpris.rs`, `crates/reer-core/src/client.rs`, `crates/reer-core/src/status.rs`.

**Архитектура и задачи:**
1. **Рабочий `Seek` на `RodioBackend` и восстановление позиции (фикс P0.1):**
   - Реализовать `restart-seek` в `RodioBackend`: переоткрыть файл, вызвать `decoder.try_seek(target_pos)` в producer-потоке (быстрый пакетный seek `symphonia`); откатываться на пропуск сэмплов только если конкретный формат возвращает `SeekError::NotSupported`.
   - Заменить `BufferedSource` в микшере с сохранением состояния паузы и текущего `track_generation`.
   - Хранить `position_offset: Duration` в `RodioBackend` и возвращать `position_offset + player.get_pos()` в `elapsed()`.
   - Клампить целевую позицию в `0..=duration` (если длительность известна).
   - Использовать тот же механизм для восстановления позиции при смене аудиоустройства (`player.rs`).
2. **Восстановление при `OutputError` от `cpal` (фикс P0.3):**
   - Подключить `with_error_callback` в `DeviceSinkBuilder`, отправляющий `DaemonEvent::OutputError { generation }` в актор.
   - В акторе переоткрывать sink на текущем/дефолтном устройстве с восстановлением позиции через `restart-seek`.
   - Добавить лимит последовательных попыток восстановления (максимум 2 попытки с backoff 1–2 с): при исчерпании честно переводить плеер в `Stopped` и отдавать ошибку в UI, чтобы исключить бесконечный цикл реконнекта при упавшем PipeWire.
3. **Чистка `refresh_default_output` и сохранение фолбэка на ALSA (фиксы P1.1–P1.3):**
   - Убрать дублирующий запрос дефолтного устройства в `refresh_default_output` (кэшировать результат первого lookup).
   - При пересоздании хоста использовать `cpal::default_host()` (сохраняя фолбэк на ALSA), а не жёсткий `HostId::PulseAudio`.
   - В `open_output_from_host` возвращать `output_id` реально открытого устройства (включая fallback-device), чтобы дальнейшие проверки смены устройства были корректными.
4. **Актуальный `MPRIS Position` без D-Bus спама и `recv_timeout` (фиксы P0.2, P0.5):**
   - В progress-ветке `daemon.rs` обновлять кэш MPRIS (`publish_mpris`), чтобы свойство `Position` и относительный `Seek(offset)` всегда работали от свежего `elapsed_ms`.
   - Обновлять кэш позиции тихо, **не** отправляя D-Bus сигнал `PropertiesChanged` каждые 500 мс (сигналы слать только при реальном изменении `MediaState` или явном `Seeked`).
   - В `ActorMprisController::execute` и `seek_to` заменить вечный `reply_rx.recv()` на `recv_timeout(Duration::from_secs(2))`.
5. **Безопасность тегов, `lofty` без обложек и права сокета (фиксы P0.5, P0.6, P0.7):**
   - В `read_track_metadata` передавать `lofty::config::ParseOptions::new().read_cover_art(false)`, чтобы не парсить многомегабайтные встроенные обложки в акторе.
   - Обрезать `title` и `artist` по границам `char` (до 256 символов) и в `StatusSnapshot::to_wire()` гарантировать итоговую длину строки строго `<= MAX_LINE_BYTES` (даже при аномально длинном пути).
   - После `UnixListener::bind` выставлять права `0600` на файл сокета (защита фолбэка `/tmp/reer.sock`).
6. **Лимиты IPC, обход ФС и `Condvar` для prefill (фиксы P0.4, P1.4, P1.9, P1.10, P1.11):**
   - В `reer-core::client::send_command` задавать таймаут по типу команды: `2s` для быстрых команд, `30s` для `Add` и `List`.
   - В `read_response` добавить лимит суммарного размера ответа (например, `16 МБ` или `100_000` строк).
   - Перенести проверку `fs::metadata(path)?.is_file()` для `Add`/`Insert` в клиентский поток (до актора); для батча из сканера директории доверять `DirEntry::file_type()`.
   - Переписать `collect_dir_recursive` на итеративный обход с явным `Vec<PathBuf>` стеком.
   - В `BufferedSource`: заменить 1-мс поллинг при prefill на `Condvar` и сделать размер чанка адаптивным (~20 мс от `sample_rate * channels`).

**Критерии приёмки:**
* `reer seek`, клик по прогресс-бару в GUI и MPRIS `Seek`/`SetPosition` реально перематывают аудио на `RodioBackend`.
* `playerctl position` показывает актуальное время во время воспроизведения без D-Bus спама.
* Длинные UTF-8 теги (> 64 КиБ) не рвут подписки GUI/Waybar; права сокета строго `0600`.
* `cargo fmt --check`, `cargo clippy --workspace --all-targets -- -D warnings` и `cargo test --workspace` проходят чисто.

---

### Спринт H5. Очередь команд GUI, single-flight `List`, отмена `subscribe` и чистка долга

**Цель:** устранить гонки команд и шторм `Command::List` в `reer-gui`, убрать пробуждения в простое у `subscribe`, оптимизировать навигацию и удалить мёртвый код.

**Затрагиваемые файлы:** `crates/reer-core/src/client.rs`, `crates/reer-core/src/status.rs`, `crates/reer-gui/src/main.rs`, `crates/reer-gui/src/state.rs`, `crates/reer-gui/src/ui/queue.rs`, `crates/reer-gui/src/ui/filter.rs`, `crates/reerd/src/mpris.rs`.

**Архитектура и задачи:**
1. **Последовательная очередь команд в `reer-gui` (фикс P1.5):**
   - Заменить спавн отдельных detached-задач на единую очередь команд (`async_channel` + одна фоновая задача-воркер), которая отправляет команды в `reerd` строго в порядке FIFO.
   - Использовать ту же очередь при батч-добавлении нескольких файлов через Drag & Drop или диалог `Add...` (вместо N параллельных соединений).
2. **Single-flight для `refresh_queue` (фикс P1.6):**
   - Хранить флаги `queue_refresh_in_flight: bool` и `queue_refresh_pending: bool`.
   - Если `refresh_queue()` вызывается во время активного `Command::List`, выставлять `pending = true` вместо запуска нового запроса; после завершения текущего запускать ровно один повторный запрос, если `pending == true`.
3. **Bounded/coalescing канал снапшотов (фикс P1.7):**
   - Заменить `async_channel::unbounded` для снапшотов на bounded-канал (или `Mutex<Option<StatusSnapshot>>` + уведомление) с политикой «последний побеждает», чтобы при лаге UI не копилась бездонная очередь устаревших снапшотов.
4. **Мгновенная отмена `subscribe` с 0 пробуждений в простое (фикс P2):**
   - В `reer-core::client::subscribe_cancellable` убрать периодический 250-мс `read_timeout` (4 wakeup/с в простое).
   - Клонировать `UnixStream` через `try_clone()` и сохранять клон в `CancelGuard`: при отмене или `Drop` вызывать `stream.shutdown(Shutdown::Both)`, мгновенно пробуждая блокирующий `read_line`.
5. **Оптимизация рендера и чистка технического долга (фиксы P2):**
   - Кэшировать последний заголовок окна в `PlayerWindow` и вызывать `update_window_title` только при изменении строки.
   - В `move_selection` и `ensure_selection_visible` заменить линейный поиск по отсортированному `filtered` на `binary_search` (`O(log n)`).
   - Для пустого фильтра ввести `FilterMapping::Identity { len }` вместо аллокации `Vec<usize>` всех индексов (`FilterMapping::Filtered(Arc<[usize]>)` только при непустом запросе).
   - В `status.rs::sanitize_field` возвращать `Cow<'_, str>` без аллокаций, если в строке нет `\t`, `\r`, `\n`.
   - Удалить мёртвый код: неиспользуемый хелпер `state::send_command` в `reer-gui` и старую реализацию `MprisController for Arc<Mutex<PlayerEngine<B>>>` в `reerd/src/mpris.rs`.

**Критерии приёмки:**
* Серия быстрых нажатий (`vol+`, `next`, `pause`) всегда доходит до `reerd` в точном порядке нажатий.
* При медленном ответе `List` GUI не создаёт параллельный шторм запросов.
* В простое поток подписки `reer-gui` имеет 0 пробуждений/с, а при закрытии окна завершается мгновенно.
* `cargo fmt --check`, `cargo clippy --workspace --all-targets -- -D warnings` и `cargo test --workspace` проходят чисто.
