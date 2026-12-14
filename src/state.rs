//! Shared, thread safe application state used by both the daemon and the GUI.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};

use chrono::{DateTime, Local};
use tracing::Level;

use crate::config::Config;
use crate::models::NtfyMessage;

/// Maximum number of log lines kept in memory for the GUI.
const MAX_LOGS: usize = 2000;

/// Maximum number of recent message IDs kept for duplicate suppression.
const MAX_SEEN_IDS: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ConnectionStatus {
    #[default]
    Disconnected,
    Connecting,
    Connected,
    Error,
}

impl ConnectionStatus {
    pub fn label(self) -> &'static str {
        match self {
            ConnectionStatus::Disconnected => "已断开",
            ConnectionStatus::Connecting => "连接中",
            ConnectionStatus::Connected => "已连接",
            ConnectionStatus::Error => "错误",
        }
    }
}

/// Commands sent from the GUI to the daemon.
#[derive(Debug, Clone)]
pub enum Command {
    /// Drop the current stream and reconnect immediately.
    Reconnect,
    /// Apply a new configuration and restart the subscription.
    UpdateConfig(Box<Config>),
    /// Emit a synthetic notification to verify the pipeline.
    TestNotification,
    /// Shut the daemon down.
    Shutdown,
}

/// A notification that has already been received, persisted for the GUI.
///
/// The full ntfy message is the single source of truth for the id / topic /
/// title / message / priority / tags (see the accessors below), so those are
/// not stored twice.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct HistoryEntry {
    /// The original ntfy message (also preserved verbatim in exports).
    #[serde(default)]
    pub raw: NtfyMessage,
    pub received_at: DateTime<Local>,
    /// Path of the archived image, if the notification had an image attachment.
    #[serde(default)]
    pub image_path: Option<String>,
    /// Path of the archived (non-image) attachment, if any.
    #[serde(default)]
    pub file_path: Option<String>,
    /// Name of the extra subscription source (empty for the primary server).
    #[serde(default)]
    pub source: String,
}

impl HistoryEntry {
    pub fn from_message(
        msg: &NtfyMessage,
        image_path: Option<&Path>,
        file_path: Option<&Path>,
        source: &str,
    ) -> Self {
        Self {
            raw: msg.clone(),
            received_at: msg.received_at(),
            image_path: image_path.map(|p| p.to_string_lossy().into_owned()),
            file_path: file_path.map(|p| p.to_string_lossy().into_owned()),
            source: source.to_string(),
        }
    }

    pub fn topic(&self) -> &str {
        &self.raw.topic
    }

    pub fn message(&self) -> &str {
        self.raw.message.as_deref().unwrap_or("")
    }

    pub fn priority(&self) -> i32 {
        self.raw.priority()
    }

    pub fn tags(&self) -> &[String] {
        &self.raw.tags
    }

    /// Display title (falls back to the topic). Borrowed when possible.
    pub fn title(&self) -> std::borrow::Cow<'_, str> {
        match &self.raw.title {
            Some(title) if !title.trim().is_empty() => std::borrow::Cow::Borrowed(title.as_str()),
            _ if !self.raw.topic.is_empty() => {
                std::borrow::Cow::Owned(format!("ntfy · {}", self.raw.topic))
            }
            _ => std::borrow::Cow::Borrowed("ntfy"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct LogEntry {
    pub time: DateTime<Local>,
    pub level: Level,
    pub target: &'static str,
    pub message: String,
}

/// Log ring buffer plus a lazily rebuilt, immutable snapshot for cheap reads.
///
/// `logs()` used to clone the whole buffer on every call (once per frame while
/// the Logs tab is open). The snapshot is now rebuilt only when the buffer
/// actually changes, so readers can cheaply clone an `Arc` instead.
#[derive(Default)]
struct LogBuffer {
    entries: VecDeque<LogEntry>,
    /// Cached snapshot of `entries`, rebuilt only when `dirty` is set.
    snapshot: Option<Arc<Vec<LogEntry>>>,
    dirty: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Stats {
    pub received: u64,
    pub shown: u64,
    pub errors: u64,
    pub reconnects: u64,
    /// Total number of failed connection attempts.
    pub failures: u64,
    /// Failed attempts since the last successful data-carrying connection.
    pub consecutive_failures: u32,
}

/// Persisted `?since=` catch-up cursor for a subscription source.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct CursorEntry {
    #[serde(default)]
    pub last_id: String,
    #[serde(default)]
    pub last_time: i64,
}

/// Live connection state of one subscription source.
#[derive(Debug, Clone)]
pub struct SourceStatus {
    pub key: String,
    pub label: String,
    pub status: ConnectionStatus,
    pub detail: String,
}

/// The mutable part of the application state.
pub struct AppState {
    pub config: Config,
    pub status: ConnectionStatus,
    pub status_detail: String,
    pub source_statuses: Vec<SourceStatus>,
    pub connected_since: Option<DateTime<Local>>,
    pub history: VecDeque<HistoryEntry>,
    pub stats: Stats,
    pub last_error: Option<String>,
    /// Whether the history has unsaved changes.
    pub dirty: bool,
    /// Per-source catch-up cursors (`cursor_key` -> last message id/time).
    pub cursors: HashMap<String, CursorEntry>,
    pub cursors_dirty: bool,
    /// Bounded recent message ID cache to suppress duplicates after `?since=` catch-up.
    seen_ids: HashSet<String>,
    seen_order: VecDeque<String>,
}

type CallbackSlot = Arc<Mutex<Option<Arc<dyn Fn() + Send + Sync>>>>;

/// Cheap cloneable handle to the shared state.
#[derive(Clone)]
pub struct SharedState {
    inner: Arc<Mutex<AppState>>,
    logs: Arc<Mutex<LogBuffer>>,
    waker: CallbackSlot,
    show_window: CallbackSlot,
}

impl SharedState {
    pub fn new(config: Config) -> Self {
        let state = AppState {
            config,
            status: ConnectionStatus::Disconnected,
            status_detail: "未连接".to_string(),
            source_statuses: Vec::new(),
            connected_since: None,
            history: VecDeque::new(),
            stats: Stats::default(),
            last_error: None,
            dirty: false,
            cursors: HashMap::new(),
            cursors_dirty: false,
            seen_ids: HashSet::new(),
            seen_order: VecDeque::new(),
        };
        Self {
            inner: Arc::new(Mutex::new(state)),
            logs: Arc::new(Mutex::new(LogBuffer::default())),
            waker: Arc::new(Mutex::new(None)),
            show_window: Arc::new(Mutex::new(None)),
        }
    }

    /// Lock the primary state. Recovers from a poisoned mutex instead of panicking.
    pub fn lock(&self) -> MutexGuard<'_, AppState> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Register a callback invoked whenever the state changes. Used by the GUI
    /// to repaint on demand instead of polling continuously.
    pub fn set_waker<F: Fn() + Send + Sync + 'static>(&self, f: F) {
        *self.waker.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(f));
    }

    /// Register a callback that restores and focuses the GUI window when a
    /// duplicate launch chooses to open the UI.
    pub fn set_show_window<F: Fn() + Send + Sync + 'static>(&self, f: F) {
        *self.show_window.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(f));
    }

    /// Invoke the registered show-window callback, if running in GUI mode.
    pub fn trigger_show_window(&self) -> bool {
        let guard = self.show_window.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(f) = guard.as_ref() {
            f();
            true
        } else {
            false
        }
    }

    /// Wake the registered waker, if any.
    fn wake(&self) {
        let guard = self.waker.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(f) = guard.as_ref() {
            f();
        }
    }

    /// Snapshot of the current log buffer (oldest first).
    ///
    /// The snapshot is cached and only rebuilt when the buffer changed, so
    /// callers can cheaply clone the returned `Arc` on every frame instead of
    /// copying the whole buffer each time.
    pub fn logs(&self) -> Arc<Vec<LogEntry>> {
        let mut guard = self.logs.lock().unwrap_or_else(|e| e.into_inner());
        if guard.dirty || guard.snapshot.is_none() {
            let snapshot: Arc<Vec<LogEntry>> = Arc::new(guard.entries.iter().cloned().collect());
            guard.snapshot = Some(snapshot);
            guard.dirty = false;
        }
        guard.snapshot.clone().unwrap_or_default()
    }

    /// `(count, approximate bytes)` of the current log buffer. Used by the
    /// `--mem-debug` diagnostics.
    pub fn log_stats(&self) -> (usize, usize) {
        let guard = self.logs.lock().unwrap_or_else(|e| e.into_inner());
        let bytes = guard
            .entries
            .iter()
            .map(|e| e.target.len() + e.message.len())
            .sum();
        (guard.entries.len(), bytes)
    }

    /// Append a log line. Uses a dedicated mutex to avoid deadlocks with `lock()`.
    pub fn push_log(&self, level: Level, target: &'static str, message: &str) {
        let mut guard = self.logs.lock().unwrap_or_else(|e| e.into_inner());
        guard.entries.push_back(LogEntry {
            time: Local::now(),
            level,
            target,
            message: message.to_string(),
        });
        while guard.entries.len() > MAX_LOGS {
            guard.entries.pop_front();
        }
        guard.dirty = true;
    }

    pub fn clear_logs(&self) {
        let mut guard = self.logs.lock().unwrap_or_else(|e| e.into_inner());
        guard.entries.clear();
        guard.entries.shrink_to_fit();
        guard.snapshot = Some(Arc::new(Vec::new()));
        guard.dirty = false;
    }

    /// Returns `true` (and clears the flag) if the history or cursors changed
    /// since the last save.
    pub fn take_dirty(&self) -> (bool, bool) {
        let mut s = self.lock();
        (
            std::mem::take(&mut s.dirty),
            std::mem::take(&mut s.cursors_dirty),
        )
    }

    /// Reset per-source status rows when the active source list changes.
    pub fn reset_sources(&self, entries: Vec<(String, String)>) {
        {
            let mut s = self.lock();
            s.source_statuses = entries
                .into_iter()
                .map(|(key, label)| SourceStatus {
                    key,
                    label,
                    status: ConnectionStatus::Disconnected,
                    detail: crate::i18n::tr("未连接").to_string(),
                })
                .collect();
            if s.source_statuses.is_empty() {
                s.status = ConnectionStatus::Disconnected;
                s.status_detail = crate::i18n::tr("尚未配置订阅主题").to_string();
                s.connected_since = None;
            }
        }
        self.wake();
    }

    /// Update the connection status of one source and recompute aggregate status.
    pub fn set_source_status(
        &self,
        key: &str,
        label: &str,
        status: ConnectionStatus,
        detail: impl Into<String>,
    ) {
        let detail = detail.into();
        {
            let mut s = self.lock();
            if let Some(entry) = s.source_statuses.iter_mut().find(|e| e.key == key) {
                entry.status = status;
                entry.detail = detail.clone();
            } else {
                s.source_statuses.push(SourceStatus {
                    key: key.to_string(),
                    label: label.to_string(),
                    status,
                    detail: detail.clone(),
                });
            }

            if s.source_statuses.len() <= 1 {
                s.status = status;
                s.status_detail = detail;
            } else {
                let total = s.source_statuses.len();
                let connected = s
                    .source_statuses
                    .iter()
                    .filter(|e| e.status == ConnectionStatus::Connected)
                    .count();
                let connecting = s
                    .source_statuses
                    .iter()
                    .filter(|e| e.status == ConnectionStatus::Connecting)
                    .count();
                let errored = s
                    .source_statuses
                    .iter()
                    .filter(|e| e.status == ConnectionStatus::Error)
                    .count();
                let c_str = connected.to_string();
                let t_str = total.to_string();
                if connected == total {
                    s.status = ConnectionStatus::Connected;
                    s.status_detail = crate::i18n::tr_args(
                        "已连接 ({ok}/{total} 个订阅源)",
                        &[("ok", c_str.as_str()), ("total", t_str.as_str())],
                    );
                } else if connected > 0 {
                    s.status = ConnectionStatus::Connected;
                    s.status_detail = crate::i18n::tr_args(
                        "部分连接 ({ok}/{total} 个订阅源)",
                        &[("ok", c_str.as_str()), ("total", t_str.as_str())],
                    );
                } else if connecting > 0 {
                    s.status = ConnectionStatus::Connecting;
                    s.status_detail = crate::i18n::tr_args(
                        "正在连接 ({ok}/{total} 个订阅源)...",
                        &[("ok", c_str.as_str()), ("total", t_str.as_str())],
                    );
                } else if errored > 0 {
                    s.status = ConnectionStatus::Error;
                    s.status_detail = detail;
                } else {
                    s.status = ConnectionStatus::Disconnected;
                    s.status_detail = detail;
                }
            }

            if s.status == ConnectionStatus::Connected {
                if s.connected_since.is_none() {
                    s.connected_since = Some(Local::now());
                }
            } else {
                s.connected_since = None;
            }
        }
        self.wake();
    }

    /// Record a message ID as seen. Returns `true` if the ID is new (or empty),
    /// `false` if this ID was already processed and should be skipped.
    pub fn mark_seen(&self, id: &str) -> bool {
        if id.is_empty() {
            return true;
        }
        let mut s = self.lock();
        if s.seen_ids.contains(id) {
            return false;
        }
        let owned = id.to_string();
        s.seen_ids.insert(owned.clone());
        s.seen_order.push_back(owned);
        while s.seen_order.len() > MAX_SEEN_IDS {
            if let Some(old) = s.seen_order.pop_front() {
                s.seen_ids.remove(&old);
            }
        }
        true
    }

    /// Advance the persisted `?since=` cursor for `source_key`.
    pub fn record_cursor(&self, source_key: &str, id: &str, time: i64) {
        if id.is_empty() && time <= 0 {
            return;
        }
        let mut s = self.lock();
        let entry = s.cursors.entry(source_key.to_string()).or_default();
        let newer = time >= entry.last_time || entry.last_id.is_empty();
        if newer {
            if !id.is_empty() {
                entry.last_id = id.to_string();
            }
            if time > entry.last_time {
                entry.last_time = time;
            }
            s.cursors_dirty = true;
        }
    }

    /// Return the `?since=` query value (`last_id` preferred, else unix timestamp)
    /// for `source_key`, if any previous message has been seen on that source.
    pub fn cursor_since(&self, source_key: &str) -> Option<String> {
        let s = self.lock();
        let entry = s.cursors.get(source_key)?;
        if !entry.last_id.is_empty() {
            Some(entry.last_id.clone())
        } else if entry.last_time > 0 {
            Some(entry.last_time.to_string())
        } else {
            None
        }
    }

    /// Return the last known unix timestamp for `source_key` (used by poll mode).
    pub fn cursor_timestamp(&self, source_key: &str) -> Option<i64> {
        let s = self.lock();
        s.cursors
            .get(source_key)
            .map(|e| e.last_time)
            .filter(|&t| t > 0)
    }

    pub fn set_error(&self, message: String) {
        {
            let mut s = self.lock();
            s.last_error = Some(message);
            s.stats.errors += 1;
        }
        self.wake();
    }

    /// Record a failed connection attempt (accepted then closed, or an error).
    pub fn record_failure(&self, message: impl Into<String>) {
        {
            let mut s = self.lock();
            s.stats.failures += 1;
            s.stats.consecutive_failures = s.stats.consecutive_failures.saturating_add(1);
            s.last_error = Some(message.into());
        }
        self.wake();
    }

    /// Reset the consecutive failure counter after a healthy connection.
    pub fn record_success(&self) {
        self.lock().stats.consecutive_failures = 0;
        self.wake();
    }

    pub fn add_history(&self, entry: HistoryEntry) {
        {
            let mut s = self.lock();
            s.stats.received += 1;
            s.history.push_front(entry);
            let limit = s.config.ui.history_limit.max(1);
            while s.history.len() > limit {
                s.history.pop_back();
            }
            s.dirty = true;
        }
        self.wake();
    }

    pub fn clear_history(&self) {
        {
            let mut s = self.lock();
            s.history.clear();
            s.history.shrink_to_fit();
            s.dirty = true;
        }
        self.wake();
    }

    pub fn inc_shown(&self) {
        self.lock().stats.shown += 1;
        self.wake();
    }

    pub fn inc_reconnect(&self) {
        self.lock().stats.reconnects += 1;
        self.wake();
    }

    // -- persistence --------------------------------------------------------

    pub fn save_history(&self) {
        let entries: Vec<HistoryEntry> = {
            let mut s = self.lock();
            s.dirty = false;
            s.history.iter().cloned().collect()
        };
        let path = crate::config::history_path();
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(file) = std::fs::File::create(path) {
            use std::io::Write as _;
            let mut writer = std::io::BufWriter::new(file);
            if serde_json::to_writer(&mut writer, &entries).is_ok() {
                let _ = writer.flush();
            }
        }
    }

    pub fn load_history(&self) {
        let path = crate::config::history_path();
        let Ok(file) = std::fs::File::open(path) else {
            return;
        };
        let reader = std::io::BufReader::new(file);
        let Ok(entries) = serde_json::from_reader::<_, Vec<HistoryEntry>>(reader) else {
            return;
        };
        let mut s = self.lock();
        s.history = VecDeque::from(entries);
        let limit = s.config.ui.history_limit.max(1);
        while s.history.len() > limit {
            s.history.pop_back();
        }
        s.history.shrink_to_fit();

        // Seed the deduplication cache from loaded history so an immediate
        // `?since=` catch-up after restart never replays already-archived items.
        let ids: Vec<String> = s
            .history
            .iter()
            .rev()
            .map(|h| h.raw.id.clone())
            .filter(|id| !id.is_empty())
            .collect();
        for id in ids {
            if s.seen_ids.insert(id.clone()) {
                s.seen_order.push_back(id);
                while s.seen_order.len() > MAX_SEEN_IDS {
                    if let Some(old) = s.seen_order.pop_front() {
                        s.seen_ids.remove(&old);
                    }
                }
            }
        }
    }

    pub fn save_cursors(&self) {
        let cursors: HashMap<String, CursorEntry> = {
            let mut s = self.lock();
            s.cursors_dirty = false;
            s.cursors.clone()
        };
        let path = crate::config::cursors_path();
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(file) = std::fs::File::create(path) {
            use std::io::Write as _;
            let mut writer = std::io::BufWriter::new(file);
            if serde_json::to_writer(&mut writer, &cursors).is_ok() {
                let _ = writer.flush();
            }
        }
    }

    pub fn load_cursors(&self) {
        let path = crate::config::cursors_path();
        let Ok(file) = std::fs::File::open(path) else {
            return;
        };
        let reader = std::io::BufReader::new(file);
        let Ok(cursors) = serde_json::from_reader::<_, HashMap<String, CursorEntry>>(reader) else {
            return;
        };
        self.lock().cursors = cursors;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dedup_and_cursor_tracking_work() {
        let state = SharedState::new(Config::default());
        assert!(state.mark_seen("msg1"));
        assert!(!state.mark_seen("msg1"));
        assert!(state.mark_seen("msg2"));
        assert!(state.mark_seen("")); // empty id never blocks

        assert_eq!(state.cursor_since("src1"), None);
        state.record_cursor("src1", "msg1", 100);
        assert_eq!(state.cursor_since("src1").as_deref(), Some("msg1"));
        // Older message should not move cursor backwards.
        state.record_cursor("src1", "msg0", 50);
        assert_eq!(state.cursor_since("src1").as_deref(), Some("msg1"));
        // Newer message advances cursor.
        state.record_cursor("src1", "msg2", 200);
        assert_eq!(state.cursor_since("src1").as_deref(), Some("msg2"));
        assert_eq!(state.cursor_timestamp("src1"), Some(200));
    }

    #[test]
    fn multi_source_status_aggregates_correctly() {
        let state = SharedState::new(Config::default());
        state.reset_sources(vec![
            ("s1".into(), "Primary".into()),
            ("s2".into(), "Work".into()),
        ]);
        state.set_source_status("s1", "Primary", ConnectionStatus::Connected, "ok");
        assert_eq!(state.lock().status, ConnectionStatus::Connected);
        state.set_source_status("s2", "Work", ConnectionStatus::Error, "boom");
        // Still partially connected.
        assert_eq!(state.lock().status, ConnectionStatus::Connected);
        state.set_source_status("s1", "Primary", ConnectionStatus::Error, "down");
        assert_eq!(state.lock().status, ConnectionStatus::Error);
    }
}
