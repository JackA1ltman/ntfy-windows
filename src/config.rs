//! Configuration model plus load/save helpers.
//!
//! The configuration lives in `config.json`, next to the executable, so the
//! program can be used as a portable application. If that directory is not
//! writable (e.g. installed under `Program Files`), saving transparently falls
//! back to `%APPDATA%\ntfy-windows\config.json`.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// Root configuration, persisted as JSON.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub topics: Vec<String>,
    pub autostart: bool,
    pub server: ServerConfig,
    pub auth: AuthConfig,
    /// Additional ntfy server sources subscribed in parallel with the primary
    /// `server` / `auth` / `topics`.
    pub sources: Vec<SubscriptionSource>,
    /// Per-topic notification overrides (mute, history-only, priority, icon).
    pub topic_rules: Vec<TopicRule>,
    pub connection: ConnectionConfig,
    pub notification: NotificationConfig,
    /// Optional local command hooks triggered by matching notifications (disabled by default).
    pub hooks: HooksConfig,
    pub ui: UiConfig,
    pub logging: LoggingConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            topics: Vec::new(),
            autostart: false,
            server: ServerConfig::default(),
            auth: AuthConfig::default(),
            sources: Vec::new(),
            topic_rules: Vec::new(),
            connection: ConnectionConfig::default(),
            notification: NotificationConfig::default(),
            hooks: HooksConfig::default(),
            ui: UiConfig::default(),
            logging: LoggingConfig::default(),
        }
    }
}

/// Configuration for local command/script hooks triggered on matching messages.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct HooksConfig {
    /// Master switch. Disabled by default for safety.
    pub enabled: bool,
    /// Allowlisted local command rules.
    pub rules: Vec<CommandHook>,
}

/// A single allowlisted local command/script hook.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CommandHook {
    /// Friendly name shown in logs and the GUI.
    pub name: String,
    pub enabled: bool,
    /// Topic filter: empty = any topic, `"topic"`, or `"source/topic"`.
    pub topic: String,
    /// Optional required tag (case-insensitive match; empty = any).
    pub tag: String,
    /// Optional case-insensitive substring required in title or message (empty = any).
    pub keyword: String,
    /// Minimum priority (`1..=5`) required to trigger.
    pub min_priority: i32,
    /// Executable path or name (never interpolated with untrusted message data).
    pub program: String,
    /// Static command-line arguments.
    pub args: Vec<String>,
    /// Optional working directory (empty = inherit current directory).
    pub working_dir: String,
    /// Maximum runtime in seconds before the child process is killed (`1..=600`).
    pub timeout_secs: u64,
    /// Suppress creating a console window on Windows (`CREATE_NO_WINDOW`).
    pub hide_window: bool,
    /// Skip triggering when the message timestamp is older than 120 seconds
    /// (prevents stale offline `?since=` catch-up commands from firing on boot).
    pub skip_stale: bool,
}

impl Default for CommandHook {
    fn default() -> Self {
        Self {
            name: String::new(),
            enabled: true,
            topic: String::new(),
            tag: String::new(),
            keyword: String::new(),
            min_priority: 1,
            program: String::new(),
            args: Vec::new(),
            working_dir: String::new(),
            timeout_secs: 30,
            hide_window: true,
            skip_stale: true,
        }
    }
}

/// An additional ntfy server source with its own URL, credentials and topics.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SubscriptionSource {
    pub name: String,
    pub enabled: bool,
    pub base_url: String,
    pub insecure_tls: bool,
    pub auth: AuthConfig,
    pub topics: Vec<String>,
}

impl Default for SubscriptionSource {
    fn default() -> Self {
        Self {
            name: String::new(),
            enabled: true,
            base_url: "https://ntfy.sh".to_string(),
            insecure_tls: false,
            auth: AuthConfig::default(),
            topics: Vec::new(),
        }
    }
}

/// Per-topic notification policy override.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TopicRule {
    /// Topic name, or `source_name/topic` to scope to a specific source.
    pub topic: String,
    /// Suppress toast sound for this topic.
    pub muted: bool,
    /// Record in history only without showing a Windows toast.
    pub history_only: bool,
    /// Override minimum toast priority (`0` = inherit global `min_priority`).
    pub min_priority: i32,
    /// Override sticky threshold (`-1` = inherit global, `0` = never sticky, `1..=5` = sticky).
    pub sticky_min_priority: i32,
    /// Optional custom icon path for toasts from this topic.
    pub app_icon: String,
}

impl Default for TopicRule {
    fn default() -> Self {
        Self {
            topic: String::new(),
            muted: false,
            history_only: false,
            min_priority: 0,
            sticky_min_priority: -1,
            app_icon: String::new(),
        }
    }
}

/// Normalized subscription source ready to be spawned by the daemon.
#[derive(Debug, Clone)]
pub struct EffectiveSource {
    /// Stable key used for persisting the `?since=` catch-up cursor.
    pub cursor_key: String,
    /// Display name (empty for the primary server).
    pub name: String,
    pub base_url: String,
    pub insecure_tls: bool,
    pub auth: AuthConfig,
    pub topics: Vec<String>,
}

impl Config {
    /// Collect all enabled subscription sources (primary + extra `sources`).
    pub fn effective_sources(&self) -> Vec<EffectiveSource> {
        let mut out = Vec::new();
        let primary_topics: Vec<String> = self
            .topics
            .iter()
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
            .collect();
        if !primary_topics.is_empty() {
            let base = normalized_base_url(&self.server.base_url);
            out.push(EffectiveSource {
                cursor_key: format!("primary:{base}"),
                name: String::new(),
                base_url: base,
                insecure_tls: self.server.insecure_tls,
                auth: self.auth.clone(),
                topics: primary_topics,
            });
        }
        for (idx, src) in self.sources.iter().enumerate() {
            if !src.enabled {
                continue;
            }
            let topics: Vec<String> = src
                .topics
                .iter()
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty())
                .collect();
            if topics.is_empty() {
                continue;
            }
            let base = normalized_base_url(&src.base_url);
            let name = if src.name.trim().is_empty() {
                format!("source-{}", idx + 1)
            } else {
                src.name.trim().to_string()
            };
            out.push(EffectiveSource {
                cursor_key: format!("source:{name}:{base}"),
                name,
                base_url: base,
                insecure_tls: src.insecure_tls,
                auth: src.auth.clone(),
                topics,
            });
        }
        out
    }

    /// Total number of configured topics across primary and enabled extra sources.
    pub fn total_topic_count(&self) -> usize {
        let primary = self.topics.iter().filter(|t| !t.trim().is_empty()).count();
        let extra: usize = self
            .sources
            .iter()
            .filter(|s| s.enabled)
            .map(|s| s.topics.iter().filter(|t| !t.trim().is_empty()).count())
            .sum();
        primary + extra
    }

    /// Look up the most specific per-topic rule (`source/topic` first, then `topic`).
    pub fn topic_rule(&self, source_name: &str, topic: &str) -> Option<&TopicRule> {
        let topic = topic.trim();
        if !source_name.is_empty() {
            let qualified = format!("{source_name}/{topic}");
            if let Some(rule) = self
                .topic_rules
                .iter()
                .find(|r| r.topic.trim() == qualified)
            {
                return Some(rule);
            }
        }
        self.topic_rules.iter().find(|r| r.topic.trim() == topic)
    }
}

pub fn normalized_base_url(url: &str) -> String {
    let trimmed = url.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        "https://ntfy.sh".to_string()
    } else {
        trimmed.to_string()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    pub base_url: String,
    pub insecure_tls: bool,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            base_url: "https://ntfy.sh".to_string(),
            insecure_tls: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AuthMethod {
    None,
    Basic,
    Token,
}

impl Default for AuthMethod {
    fn default() -> Self {
        AuthMethod::None
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AuthConfig {
    pub method: AuthMethod,
    pub username: String,
    pub password: String,
    pub token: String,
}

impl Default for AuthConfig {
    fn default() -> Self {
        Self {
            method: AuthMethod::None,
            username: String::new(),
            password: String::new(),
            token: String::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct NotificationConfig {
    pub enabled: bool,
    pub min_priority: i32,
    pub sound: bool,
    pub show_attachments: bool,
    pub download_images: bool,
    pub max_image_mb: u64,
    pub app_name: String,
    pub app_id: String,
    pub app_icon: String,
    pub ignore_topics: String,
    /// Save received attachment images to the images folder.
    pub save_images: bool,
    /// Directory for saved images. Empty = default (`%LOCALAPPDATA%\ntfy-windows\images`).
    pub image_dir: String,
    /// Save received non-image attachments to the files folder.
    pub save_files: bool,
    /// Directory for saved files. Empty = default (`%LOCALAPPDATA%\ntfy-windows\files`).
    pub files_dir: String,
    /// Maximum size of a saved file attachment, in MB.
    pub max_file_mb: u64,
    /// Notifications with a priority >= this value stay on screen until the
    /// user handles them (`scenario="reminder"`/`"alarm"`). `0` disables it.
    pub sticky_min_priority: i32,
    /// Scenario used for sticky notifications: `"reminder"` or `"alarm"`.
    pub sticky_scenario: String,
    /// Automatically delete archived images/files older than this many days (`0` = unlimited).
    pub archive_retention_days: u32,
    /// Maximum total size (in MB) of archived images + files (`0` = unlimited).
    pub max_archive_mb: u64,
}

impl Default for NotificationConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            min_priority: 1,
            sound: true,
            show_attachments: true,
            download_images: true,
            max_image_mb: 10,
            app_name: "ntfy-windows".to_string(),
            app_id: "com.ntfy.windows".to_string(),
            app_icon: String::new(),
            ignore_topics: String::new(),
            save_images: true,
            image_dir: String::new(),
            save_files: true,
            files_dir: String::new(),
            max_file_mb: 20,
            sticky_min_priority: 5,
            sticky_scenario: "reminder".to_string(),
            archive_retention_days: 30,
            max_archive_mb: 500,
        }
    }
}

impl NotificationConfig {
    /// Split the comma separated `ignore_topics` field.
    pub fn ignored(&self) -> Vec<String> {
        self.ignore_topics
            .split(',')
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .collect()
    }

    /// Directory where received images are archived.
    pub fn image_dir_path(&self) -> PathBuf {
        let custom = self.image_dir.trim();
        if custom.is_empty() {
            images_dir()
        } else {
            PathBuf::from(custom)
        }
    }

    /// Directory where received (non-image) files are archived.
    pub fn files_dir_path(&self) -> PathBuf {
        let custom = self.files_dir.trim();
        if custom.is_empty() {
            files_dir()
        } else {
            PathBuf::from(custom)
        }
    }
}

/// Reconnection / retry policy for the ntfy stream.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ConnectionConfig {
    /// Wire transport: `auto`, `json` or `sse`.
    /// `auto` tries the JSON stream and falls back to SSE if the JSON stream is
    /// closed immediately (common behind Cloudflare / buffering proxies).
    pub transport: Transport,
    /// Delay before the first retry, in seconds.
    pub retry_initial_secs: u64,
    /// Upper bound of the exponential backoff, in seconds.
    pub retry_max_secs: u64,
    /// Maximum consecutive failed attempts before giving up.
    /// `0` means retry forever.
    pub retry_max_attempts: u32,
    /// Interval between HTTP polls when `transport = "poll"`, in seconds.
    pub poll_interval_secs: u64,
    /// Pass `?since=<last_id>` on connect/reconnect to catch up missed offline messages.
    pub catch_up: bool,
}

impl Default for ConnectionConfig {
    fn default() -> Self {
        Self {
            transport: Transport::Auto,
            retry_initial_secs: 2,
            retry_max_secs: 120,
            retry_max_attempts: 0,
            poll_interval_secs: 15,
            catch_up: true,
        }
    }
}

/// How notification messages are received from the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Transport {
    /// Try JSON stream, then SSE, then WebSocket, then polling.
    Auto,
    /// `/json` newline delimited JSON stream.
    Json,
    /// `/sse` Server-Sent Events stream (more proxy friendly).
    Sse,
    /// `/ws` WebSocket stream.
    Ws,
    /// Repeated `/json?poll=1&since=...` requests (works without streaming).
    Poll,
}

impl Default for Transport {
    fn default() -> Self {
        Transport::Auto
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct UiConfig {
    /// `dark` or `light`.
    pub theme: String,
    pub history_limit: usize,
    /// Optional path to a `.ttf`/`.ttc` font used for CJK glyphs.
    /// Empty means "auto detect a system CJK font".
    pub font_path: String,
    /// Minimize to the system tray instead of exiting when the window closes.
    pub close_to_tray: bool,
    /// UI language: `system`, `zh-CN`, `en-US`, or any `lang/<code>.toml`.
    pub language: String,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            theme: "dark".to_string(),
            history_limit: 500,
            font_path: String::new(),
            close_to_tray: true,
            language: "system".to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct LoggingConfig {
    pub level: String,
    /// Keep at most this many daily log files (`0` = unlimited). Older files are
    /// deleted on startup and on every rotation.
    pub max_log_files: usize,
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            level: "info".to_string(),
            max_log_files: 30,
        }
    }
}

impl Config {
    /// Load from the executable directory, falling back to `%APPDATA%`.
    pub fn load() -> Result<Config> {
        let primary = config_path();
        if primary.exists() {
            return Self::load_from(&primary);
        }
        let fallback = appdata_dir().join("config.json");
        if fallback.exists() {
            return Self::load_from(&fallback);
        }
        Self::load_from(&primary)
    }

    pub fn load_from(path: &Path) -> Result<Config> {
        if path.exists() {
            let text = std::fs::read_to_string(path)
                .with_context(|| format!("读取配置失败: {}", path.display()))?;
            let is_toml = path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.eq_ignore_ascii_case("toml"))
                .unwrap_or(false);
            let cfg: Config = if is_toml {
                toml::from_str(&text)
                    .with_context(|| format!("解析 TOML 配置失败: {}", path.display()))?
            } else {
                serde_json::from_str(&text)
                    .with_context(|| format!("解析 JSON 配置失败: {}", path.display()))?
            };
            return Ok(cfg);
        }

        // Migrate an old TOML config if one exists.
        if let Some(cfg) = load_legacy_config() {
            if let Err(e) = cfg.save_to(path) {
                tracing::warn!("迁移旧配置失败: {e:#}");
            }
            return Ok(cfg);
        }

        let cfg = Config::default();
        if let Err(e) = cfg.save_to(path) {
            tracing::warn!("创建默认配置失败: {e:#}");
        }
        Ok(cfg)
    }

    /// Save to the executable directory, falling back to `%APPDATA%` on error.
    pub fn save(&self) -> Result<()> {
        match self.save_to(&config_path()) {
            Ok(()) => Ok(()),
            Err(e) => {
                let fallback = appdata_dir().join("config.json");
                tracing::warn!(
                    "无法写入程序目录配置 ({e:#})，改用 {}",
                    fallback.display()
                );
                self.save_to(&fallback)
            }
        }
    }

    pub fn save_to(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("创建配置目录失败: {}", parent.display()))?;
        }
        let text = serde_json::to_string_pretty(self).context("序列化配置失败")?;
        std::fs::write(path, text)
            .with_context(|| format!("写入配置失败: {}", path.display()))?;
        Ok(())
    }
}

/// Load a legacy `config.toml` (from the exe dir or `%APPDATA%`) if present.
fn load_legacy_config() -> Option<Config> {
    for path in [
        exe_dir().join("config.toml"),
        appdata_dir().join("config.toml"),
    ] {
        if let Ok(text) = std::fs::read_to_string(&path) {
            if let Ok(cfg) = toml::from_str::<Config>(&text) {
                return Some(cfg);
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Well known paths
// ---------------------------------------------------------------------------

/// Directory containing the running executable.
pub fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// `config.json` next to the executable.
pub fn config_path() -> PathBuf {
    exe_dir().join("config.json")
}

/// `%APPDATA%\ntfy-windows`
pub fn appdata_dir() -> PathBuf {
    std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
        .join("ntfy-windows")
}

/// `%LOCALAPPDATA%\ntfy-windows`
pub fn localappdata_dir() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("ntfy-windows")
}

pub fn history_path() -> PathBuf {
    appdata_dir().join("history.json")
}

pub fn cursors_path() -> PathBuf {
    appdata_dir().join("cursors.json")
}

pub fn log_dir() -> PathBuf {
    localappdata_dir().join("logs")
}

/// Default directory for archived notification images.
pub fn images_dir() -> PathBuf {
    localappdata_dir().join("images")
}

/// Default directory for archived (non-image) attachment files.
pub fn files_dir() -> PathBuf {
    localappdata_dir().join("files")
}

/// Ensure the data directories (logs, images, files) exist.
///
/// Called at startup so that the "open folder" actions always have a target
/// (opening a non-existent folder otherwise silently does nothing).
pub fn ensure_data_dirs(config: &Config) {
    let dirs = [
        log_dir(),
        config.notification.image_dir_path(),
        config.notification.files_dir_path(),
    ];
    for dir in dirs {
        if let Err(e) = std::fs::create_dir_all(&dir) {
            let err = e.to_string();
            let path = dir.display().to_string();
            tracing::warn!(
                "{}",
                crate::i18n::tr_args(
                    "创建目录失败 {path}: {err}",
                    &[("path", path.as_str()), ("err", err.as_str())]
                )
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effective_sources_and_topic_rules_resolve_correctly() {
        let mut cfg = Config::default();
        cfg.topics = vec!["alerts".into()];
        cfg.sources.push(SubscriptionSource {
            name: "work".into(),
            enabled: true,
            base_url: "https://ntfy.example.com/".into(),
            topics: vec!["alerts".into(), "deploys".into()],
            ..Default::default()
        });
        cfg.sources.push(SubscriptionSource {
            name: "disabled".into(),
            enabled: false,
            base_url: "https://off.example.com".into(),
            topics: vec!["x".into()],
            ..Default::default()
        });
        cfg.topic_rules.push(TopicRule {
            topic: "alerts".into(),
            muted: true,
            ..Default::default()
        });
        cfg.topic_rules.push(TopicRule {
            topic: "work/alerts".into(),
            muted: false,
            min_priority: 4,
            ..Default::default()
        });

        let sources = cfg.effective_sources();
        assert_eq!(sources.len(), 2);
        assert_eq!(sources[0].base_url, "https://ntfy.sh");
        assert_eq!(sources[1].base_url, "https://ntfy.example.com");
        assert_eq!(cfg.total_topic_count(), 3);

        // Primary falls back to unscoped "alerts".
        let r_primary = cfg.topic_rule("", "alerts").expect("primary rule");
        assert!(r_primary.muted);
        // Scoped "work/alerts" wins over unscoped "alerts".
        let r_work = cfg.topic_rule("work", "alerts").expect("work rule");
        assert!(!r_work.muted);
        assert_eq!(r_work.min_priority, 4);
    }
}
