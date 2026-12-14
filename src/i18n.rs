//! Minimal i18n with independent language files.
//!
//! The **source strings (Chinese) are used as keys**, so `zh-CN` works even
//! with no file at all: `tr()` falls back to the key itself. Other languages
//! are simple TOML files mapping the source string to the translation, e.g.
//!
//! ```toml
//! "设置" = "Settings"
//! "已导出到 {path}" = "Exported to {path}"
//! ```
//!
//! Built-in languages (`lang/en-US.toml`, `lang/zh-CN.toml`) are embedded in
//! the binary. A file under `<exe dir>/lang/<code>.toml` overrides/extends it,
//! so new languages can be added **without recompiling**.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock, RwLock};

const EN_US: &str = include_str!("../lang/en-US.toml");
const ZH_CN: &str = include_str!("../lang/zh-CN.toml");

static HAS_TRANSLATIONS: AtomicBool = AtomicBool::new(false);

fn current() -> &'static RwLock<HashMap<String, &'static str>> {
    static CURRENT: OnceLock<RwLock<HashMap<String, &'static str>>> = OnceLock::new();
    CURRENT.get_or_init(|| RwLock::new(HashMap::new()))
}

/// Deduplicated string interner for loaded translations so `tr()` can return
/// `&'static str` with zero per-call heap allocations and switching languages
/// repeatedly never leaks duplicates.
fn intern(s: String) -> &'static str {
    static POOL: OnceLock<Mutex<HashSet<&'static str>>> = OnceLock::new();
    let pool = POOL.get_or_init(|| Mutex::new(HashSet::new()));
    let mut guard = pool.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(&existing) = guard.get(s.as_str()) {
        return existing;
    }
    let leaked: &'static str = Box::leak(s.into_boxed_str());
    guard.insert(leaked);
    leaked
}

fn parse(text: &str) -> HashMap<String, &'static str> {
    match toml::from_str::<HashMap<String, String>>(text) {
        Ok(map) => map.into_iter().map(|(k, v)| (k, intern(v))).collect(),
        Err(e) => {
            tracing::warn!("语言文件解析失败（将回退到中文/英文）: {e}");
            HashMap::new()
        }
    }
}

/// Resolve `"system"` (or empty) to a concrete language code.
pub fn resolve(language: &str) -> String {
    let language = language.trim();
    if !language.is_empty() && !language.eq_ignore_ascii_case("system") {
        return language.to_string();
    }
    let locale = sys_locale::get_locale().unwrap_or_default().to_ascii_lowercase();
    if locale.starts_with("zh") {
        "zh-CN".to_string()
    } else {
        "en-US".to_string()
    }
}

/// Load the embedded + external language files for `language`.
pub fn set_language(language: &str) {
    let resolved = resolve(language);
    let mut map = HashMap::new();
    match resolved.as_str() {
        "zh-CN" | "zh" => map.extend(parse(ZH_CN)),
        _ => map.extend(parse(EN_US)),
    }

    // Optional external override: <exe dir>/lang/<code>.toml
    let path = crate::config::exe_dir()
        .join("lang")
        .join(format!("{resolved}.toml"));
    if let Ok(text) = std::fs::read_to_string(&path) {
        map.extend(parse(&text));
    }

    let has_entries = !map.is_empty();
    *current().write().unwrap_or_else(|e| e.into_inner()) = map;
    HAS_TRANSLATIONS.store(has_entries, Ordering::Release);
}

/// Translate a source string without allocating.
///
/// The Chinese source string is the fallback, so `zh-CN` hits the lock-free
/// fast path and returns `key` directly.
pub fn tr(key: &'static str) -> &'static str {
    if !HAS_TRANSLATIONS.load(Ordering::Acquire) {
        return key;
    }
    if let Ok(map) = current().read() {
        if let Some(&value) = map.get(key) {
            return value;
        }
    }
    key
}

/// Translate with `{name}` placeholders replaced by `args` in a single pass.
pub fn tr_args(key: &'static str, args: &[(&str, &str)]) -> String {
    let template = tr(key);
    let mut out = String::with_capacity(template.len() + 32);
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after_open = &rest[open + 1..];
        if let Some(close) = after_open.find('}') {
            let name = &after_open[..close];
            if let Some((_, val)) = args.iter().find(|(k, _)| *k == name) {
                out.push_str(val);
            } else {
                out.push_str(&rest[open..open + 1 + close + 1]);
            }
            rest = &after_open[close + 1..];
        } else {
            out.push_str(&rest[open..]);
            rest = "";
            break;
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tr_and_tr_args_work_for_zh_and_en() {
        set_language("zh-CN");
        assert_eq!(tr("设置"), "设置");
        assert_eq!(
            tr_args("已导出到 {path}", &[("path", "C:\\a.json")]),
            "已导出到 C:\\a.json"
        );

        set_language("en-US");
        assert_eq!(tr("设置"), "Settings");
        assert_eq!(tr("本地命令触发（Hooks）"), "Local command hooks");
        assert_eq!(tr("额外订阅源（多服务器）"), "Additional sources (multi-server)");
        assert_eq!(
            tr("后台静默模式运行中（双击程序可打开界面）"),
            "Running silently in background (launch exe to open GUI)"
        );
        assert_eq!(
            tr_args("已导出到 {path}", &[("path", "C:\\a.json")]),
            "Exported to C:\\a.json"
        );
        // Unknown placeholders stay intact.
        assert_eq!(tr_args("hello {unknown}", &[("other", "x")]), "hello {unknown}");
    }
}
