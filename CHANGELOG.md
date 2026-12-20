# Changelog

All notable changes to this project are documented here.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- Local command hooks (`hooks`, disabled by default): trigger allowlisted local programs or
  scripts on matching topic (`topic` or `source/topic`), tag, keyword, and priority. Message
  metadata is passed strictly through `NTFY_*` environment variables (never interpolated into
  the command line), with hidden console windows (`CREATE_NO_WINDOW`), concurrency capping
  (max 4), execution timeouts, and `skip_stale` (default `true`, skips catch-up replays
  older than 2 minutes).
- Offline message catch-up (`connection.catch_up`, default `true`): persist per-source
  message cursors (`%APPDATA%\ntfy-windows\cursors.json`) and pass `?since=<last_id>` on
  connect/reconnect across JSON, SSE, WebSocket, and poll transports, with bounded
  `message.id` deduplication to prevent duplicate toasts.
- Toast `http` action buttons: clicking an ntfy `http` action button on a Windows toast now
  executes the configured HTTP request (`method`, `url`, `headers`, `body`) in the background
  via WinRT `ToastNotification::Activated`.
- Multi-server subscription sources (`sources`) and per-topic notification rules
  (`topic_rules`: mute, history-only, min priority override, sticky threshold override, and
  custom icon), both editable in the GUI Topics tab.
- Automatic archive retention pruning for `images/` and `files/`: delete files older than
  `notification.archive_retention_days` (default `30`, `0` = unlimited) and evict oldest
  files when total size exceeds `notification.max_archive_mb` (default `500` MB, `0` =
  unlimited).
- Duplicate launch prompt & headless tray hint: `--no-gui` tray menu displays a silent-mode
  reminder, and launching the GUI while an instance is already running opens a native dialog
  asking whether to open the GUI (waking or switching from `--no-gui`) or keep running
  silently in the background.
- `--mem-debug`: log process working set / commit size and the in-memory history / log
  buffer sizes every 10 s (useful to tell GUI memory apart from buffer growth).
- Log files are now pruned to the most recent `logging.max_log_files` (default 30; `0` =
  unlimited) on startup and on every rotation, so the logs folder no longer grows forever.
- Sticky notifications: events at or above `notification.sticky_min_priority`
  (default `5`, `0` = off) now use a toast `scenario` so they stay on screen until handled —
  `"reminder"` (stays) or `"alarm"` (stays + loops the alarm sound), selectable via
  `notification.sticky_scenario`. Both options are exposed in the GUI.

### Changed

- Shrink the release binary by ~73% (~10.1 MB → ~2.8 MB): enable `opt-level = "z"` and
  `panic = "abort"`, strip unused `eframe`/`reqwest`/`tracing-subscriber`/`tokio`/`toml`
  features, and replace the pure-Rust `image` and `winreg` crates with native Windows WIC
  (`Windows.Graphics.Imaging`) and Win32 registry APIs.
- Map system UI/CJK/symbol/emoji fonts read-only via `CreateFileMappingW` / `MapViewOfFile`
  instead of reading the whole font files (~21 MB) into private heap memory, and use system
  fonts in place of `eframe`'s embedded default fonts.
- Write rolling log files directly (dropping `tracing_appender::non_blocking`'s 128k-slot
  ring buffer and worker thread), skip the in-memory GUI log buffer in `--no-gui` mode, run
  the daemon on a single-threaded `tokio` runtime, virtualize the GUI Logs view with
  `ScrollArea::show_rows`, and make `i18n::tr` zero-allocation.
- Stream non-image file attachments directly to disk instead of buffering and copying them in
  memory, and box `NtfyMessage::attachment` so history entries without attachments stay
  compact.
- History entries no longer store the id/topic/title/message/priority/tags twice; they are
  read from the stored `raw` message via accessors.

### Fixed

- Respect `connection.catch_up = false` in `poll` mode (preventing subsequent empty polls from
  falling back to an older saved cursor) and move the offline historical-message toggle to
  Settings → Notifications with clearer wording.
- Disable OpenGL WGL `vsync` (`NativeOptions::vsync = false`) so Windows DWM handles
  windowed presentation without triggering whole-window flicker on mouse movement under AMD
  Radeon OpenGL drivers.
- Share `NtfyClient`'s `reqwest::Client` for attachment and icon downloads instead of
  maintaining a second client that ignored `server.insecure_tls`.

- Bound the notification queue (64 toasts) and the NDJSON / SSE line buffer (1 MiB), so a
  burst or a runaway line drops/disconnects instead of growing memory without limit.
- Bound image decoding (max 8192 px per side, 64 MiB decode allocation) and the poll
  response body (8 MiB), so an oversized image or poll response cannot exhaust memory.
- Loading the CJK font no longer keeps two copies in memory (see above).
- The release (GUI-subsystem) binary now attaches to the parent console for the
  console-only flags, so `--help` / `--version` / auto-start output is visible; it
  detaches (`FreeConsole`) before exiting so the shell is not left waiting.
- `--help` is now localised (system language).

## [0.1.1] - 2026-10-11

### Added

- Non-image attachments (ntfy can send arbitrary files) are now stored verbatim in
  `%LOCALAPPDATA%\ntfy-windows\files` (`time_topic_name.ext`) and can be opened from the history.
- Data folders (logs / images / files) are created automatically at startup and whenever the
  configuration is saved; the GUI also creates them right before opening, so the "open folder"
  buttons always work.
- "Open files folder" button on the dashboard, plus file / folder buttons on history entries.
- New `notification` options: `save_files`, `files_dir` and `max_file_mb`.
- About page: link to the project repository.

### Changed

- Images are now written **directly** into the images folder; the separate `cache` folder was
  removed. Toast icons are cached under `images\icons\` and reused by URL hash.
- "Export history" / "Export logs" now open a **native save dialog** so you choose the destination;
  the fixed `exports` folder was removed. The "open log folder" button is kept.
- Log files now use a `.log` suffix: `ntfy-windows.YYYY-MM-DD.log`
  (previously `ntfy-windows.log.YYYY-MM-DD`).
- GUI log view **and** the log file now follow the selected UI language.

### Fixed

- Clicking "Open files folder" (or any data folder) did nothing when the folder did not exist yet.

## [0.1.0] - 2026-10-10

### Added

- ntfy subscription daemon (tokio) with automatic reconnect and exponential backoff.
- Transport fallback: JSON stream (`/{topic}/json`) → SSE (`/{topic}/sse`) →
  WebSocket (`/{topic}/ws`) → polling (`/{topic}/json?poll=1`).
- Multiple topics per subscription (`/{topic1,topic2}/json`).
- Basic Auth and Bearer token authentication.
- Native Windows toast notifications (WinRT) with a registered `AppUserModelID`.
- Priority mapping (silent / default / IM / looping alarm, long duration).
- Tags/emoji, click URL and `view` action buttons forwarded to the toast.
- Attachment image preview: downloaded, re-encoded (PNG/JPEG) and shown in the toast.
- Persistent image archive with `time_topic_name` file names.
- egui GUI: status, stats, topics, settings, filterable history, live logs, export.
- System tray: GUI close-to-tray, and a headless tray mode (`--no-gui`).
- Portable `config.json` next to the executable, with legacy `config.toml` migration.
- Automatic CJK font detection, plus Segoe UI Symbol fallback.
- Daily rolling file logging mirrored into the GUI.
- Auto-start via the `HKCU\...\Run` registry key.
- Single-instance guard (loopback port).
- CPU / repaint diagnostics (`--cpu-debug`).
- i18n with independent language files; Chinese and English built in.

[Unreleased]: https://github.com/JackA1ltman/ntfy-windows/compare/v0.1.1...HEAD
[0.1.1]: https://github.com/JackA1ltman/ntfy-windows/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/JackA1ltman/ntfy-windows/releases/tag/v0.1.0
