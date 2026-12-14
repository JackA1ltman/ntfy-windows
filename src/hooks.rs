//! Local command/script hooks triggered by matching ntfy notifications.
//!
//! Security model:
//! - Disabled by default (`hooks.enabled = false`).
//! - Only executes pre-configured `program` + static `args` from `config.json`.
//!   Untrusted message fields are **never** interpolated into the command line;
//!   they are passed exclusively through `NTFY_*` environment variables.
//! - Concurrency is bounded (`MAX_CONCURRENT_HOOKS`), every process runs with a
//!   strict timeout (`kill_on_drop(true)`), and stale offline catch-up messages
//!   (> 120 s old) are skipped by default (`skip_stale = true`).

use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use tokio::sync::Semaphore;
use tracing::{debug, info, warn};

use crate::config::{CommandHook, HooksConfig};
use crate::models::NtfyMessage;
use crate::state::SharedState;

/// Maximum number of hook child processes allowed to run simultaneously.
const MAX_CONCURRENT_HOOKS: usize = 4;

/// Messages older than this (in seconds) are considered stale catch-up replays
/// when a hook has `skip_stale = true`.
const STALE_THRESHOLD_SECS: i64 = 120;

/// Maximum stderr/stdout snippet length logged when a hook fails.
const MAX_OUTPUT_LOG_BYTES: usize = 256;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn hook_semaphore() -> &'static Arc<Semaphore> {
    static SEM: OnceLock<Arc<Semaphore>> = OnceLock::new();
    SEM.get_or_init(|| Arc::new(Semaphore::new(MAX_CONCURRENT_HOOKS)))
}

/// Snapshot of environment variables passed to a triggered hook process.
#[derive(Debug, Clone)]
pub struct HookEnv {
    pairs: Vec<(&'static str, String)>,
}

impl HookEnv {
    pub fn from_message(
        message: &NtfyMessage,
        source_name: &str,
        image_path: Option<&Path>,
        file_path: Option<&Path>,
    ) -> Self {
        let pairs = vec![
            ("NTFY_ID", message.id.clone()),
            ("NTFY_SOURCE", source_name.to_string()),
            ("NTFY_TOPIC", message.topic.clone()),
            (
                "NTFY_TITLE",
                message.title.clone().unwrap_or_default(),
            ),
            (
                "NTFY_MESSAGE",
                message.message.clone().unwrap_or_default(),
            ),
            ("NTFY_PRIORITY", message.priority().to_string()),
            ("NTFY_TAGS", message.tags.join(",")),
            (
                "NTFY_CLICK",
                message.click.clone().unwrap_or_default(),
            ),
            (
                "NTFY_IMAGE_PATH",
                image_path
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default(),
            ),
            (
                "NTFY_FILE_PATH",
                file_path
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default(),
            ),
            ("NTFY_TIME", message.time.to_string()),
        ];
        Self { pairs }
    }
}

/// Check whether `hook` matches the incoming message at unix timestamp `now_unix`.
pub fn matches_hook(
    hook: &CommandHook,
    source_name: &str,
    message: &NtfyMessage,
    now_unix: i64,
) -> bool {
    if !hook.enabled || hook.program.trim().is_empty() {
        return false;
    }

    if hook.skip_stale && message.time > 0 && now_unix.saturating_sub(message.time) > STALE_THRESHOLD_SECS {
        return false;
    }

    if message.priority() < hook.min_priority.clamp(1, 5) {
        return false;
    }

    let topic_filter = hook.topic.trim();
    if !topic_filter.is_empty() {
        if let Some((src, top)) = topic_filter.split_once('/') {
            if source_name != src.trim() || message.topic != top.trim() {
                return false;
            }
        } else if message.topic != topic_filter {
            return false;
        }
    }

    let tag_filter = hook.tag.trim();
    if !tag_filter.is_empty()
        && !message
            .tags
            .iter()
            .any(|t| t.eq_ignore_ascii_case(tag_filter))
    {
        return false;
    }

    let kw = hook.keyword.trim();
    if !kw.is_empty() {
        let kw_lower = kw.to_lowercase();
        let title_hit = message
            .title
            .as_deref()
            .map(|t| t.to_lowercase().contains(&kw_lower))
            .unwrap_or(false);
        let msg_hit = message
            .message
            .as_deref()
            .map(|m| m.to_lowercase().contains(&kw_lower))
            .unwrap_or(false);
        if !title_hit && !msg_hit {
            return false;
        }
    }

    true
}

/// Evaluate all configured hooks and spawn matching ones asynchronously.
pub fn dispatch_hooks(
    hooks: &HooksConfig,
    state: &SharedState,
    source_name: &str,
    message: &NtfyMessage,
    image_path: Option<&Path>,
    file_path: Option<&Path>,
) {
    if !hooks.enabled || hooks.rules.is_empty() {
        return;
    }

    let now_unix = chrono::Utc::now().timestamp();
    let matched: Vec<CommandHook> = hooks
        .rules
        .iter()
        .filter(|rule| matches_hook(rule, source_name, message, now_unix))
        .cloned()
        .collect();

    if matched.is_empty() {
        return;
    }

    let env = Arc::new(HookEnv::from_message(
        message,
        source_name,
        image_path,
        file_path,
    ));

    for hook in matched {
        let permit = match hook_semaphore().clone().try_acquire_owned() {
            Ok(p) => p,
            Err(_) => {
                let name = hook_display_name(&hook);
                warn!(
                    "{}",
                    crate::i18n::tr_args(
                        "命令钩子「{name}」已达到并发上限，本次跳过",
                        &[("name", name.as_str())]
                    )
                );
                continue;
            }
        };
        let state = state.clone();
        let env = env.clone();
        tokio::spawn(async move {
            let _permit = permit;
            run_hook(hook, env, state).await;
        });
    }
}

fn hook_display_name(hook: &CommandHook) -> String {
    let trimmed = hook.name.trim();
    if trimmed.is_empty() {
        hook.program.trim().to_string()
    } else {
        trimmed.to_string()
    }
}

async fn run_hook(hook: CommandHook, env: Arc<HookEnv>, state: SharedState) {
    let name = hook_display_name(&hook);
    let program = hook.program.trim().to_string();
    let timeout = Duration::from_secs(hook.timeout_secs.clamp(1, 600));

    let mut cmd = tokio::process::Command::new(&program);
    cmd.args(&hook.args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let workdir = hook.working_dir.trim();
    if !workdir.is_empty() {
        cmd.current_dir(workdir);
    }

    for (k, v) in &env.pairs {
        cmd.env(k, v);
    }

    #[cfg(windows)]
    if hook.hide_window {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    debug!(
        hook = %name,
        program = %program,
        "spawning command hook"
    );

    let child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let err = e.to_string();
            warn!(
                "{}",
                crate::i18n::tr_args(
                    "命令钩子「{name}」启动失败 ({program}): {err}",
                    &[
                        ("name", name.as_str()),
                        ("program", program.as_str()),
                        ("err", err.as_str()),
                    ]
                )
            );
            state.set_error(format!("hook {name}: {err}"));
            return;
        }
    };

    match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(Ok(output)) if output.status.success() => {
            info!(
                "{}",
                crate::i18n::tr_args(
                    "命令钩子「{name}」执行成功 ({program})",
                    &[("name", name.as_str()), ("program", program.as_str())]
                )
            );
        }
        Ok(Ok(output)) => {
            let code = output
                .status
                .code()
                .map(|c| c.to_string())
                .unwrap_or_else(|| "?".to_string());
            let detail = snippet(&output.stderr, &output.stdout);
            warn!(
                "{}",
                crate::i18n::tr_args(
                    "命令钩子「{name}」执行失败（退出码 {code}）: {detail}",
                    &[
                        ("name", name.as_str()),
                        ("code", code.as_str()),
                        ("detail", detail.as_str()),
                    ]
                )
            );
            state.set_error(format!("hook {name}: exit {code}"));
        }
        Ok(Err(e)) => {
            let err = e.to_string();
            warn!(
                "{}",
                crate::i18n::tr_args(
                    "命令钩子「{name}」等待结果失败: {err}",
                    &[("name", name.as_str()), ("err", err.as_str())]
                )
            );
            state.set_error(format!("hook {name}: {err}"));
        }
        Err(_) => {
            let secs = timeout.as_secs().to_string();
            warn!(
                "{}",
                crate::i18n::tr_args(
                    "命令钩子「{name}」执行超时（{secs} 秒），已终止",
                    &[("name", name.as_str()), ("secs", secs.as_str())]
                )
            );
            state.set_error(format!("hook {name}: timeout ({secs}s)"));
        }
    }
}

fn snippet(stderr: &[u8], stdout: &[u8]) -> String {
    let raw = if !stderr.is_empty() { stderr } else { stdout };
    let text = String::from_utf8_lossy(raw);
    let trimmed = text.trim();
    if trimmed.len() <= MAX_OUTPUT_LOG_BYTES {
        trimmed.to_string()
    } else {
        let mut end = MAX_OUTPUT_LOG_BYTES;
        while !trimmed.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}…", &trimmed[..end])
    }
}

/// Split a GUI command-line arguments string into `Vec<String>`, respecting
/// double quotes (`"..."`) and single quotes (`'...'`).
pub fn split_args(input: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut in_token = false;

    for ch in input.chars() {
        match quote {
            Some(q) => {
                if ch == q {
                    quote = None;
                } else {
                    current.push(ch);
                }
            }
            None => match ch {
                '"' | '\'' => {
                    quote = Some(ch);
                    in_token = true;
                }
                c if c.is_whitespace() => {
                    if in_token {
                        out.push(std::mem::take(&mut current));
                        in_token = false;
                    }
                }
                _ => {
                    current.push(ch);
                    in_token = true;
                }
            },
        }
    }
    if in_token {
        out.push(current);
    }
    out
}

/// Format `args` back into a single-line editable string for the GUI.
pub fn join_args(args: &[String]) -> String {
    args.iter()
        .map(|arg| {
            if arg.is_empty() || arg.chars().any(char::is_whitespace) {
                format!("\"{arg}\"")
            } else {
                arg.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_and_join_args_preserve_quoted_paths() {
        let args = split_args(r#"-NoProfile -File "C:\My Scripts\lock.ps1" --silent"#);
        assert_eq!(
            args,
            vec![
                "-NoProfile",
                "-File",
                r"C:\My Scripts\lock.ps1",
                "--silent",
            ]
        );
        assert_eq!(
            join_args(&args),
            r#"-NoProfile -File "C:\My Scripts\lock.ps1" --silent"#
        );
    }

    #[test]
    fn matches_hook_checks_topic_tag_keyword_priority_and_staleness() {
        let now = 1_700_000_000i64;
        let hook = CommandHook {
            name: "Lock PC".into(),
            enabled: true,
            topic: "work/pc-cmd".into(),
            tag: "lock".into(),
            keyword: "screen".into(),
            min_priority: 4,
            program: "rundll32.exe".into(),
            args: vec!["user32.dll,LockWorkStation".into()],
            skip_stale: true,
            ..Default::default()
        };

        let mut msg = NtfyMessage {
            id: "abc123456789".into(),
            time: now - 10,
            event: "message".into(),
            topic: "pc-cmd".into(),
            title: Some("Remote action".into()),
            message: Some("Lock SCREEN now".into()),
            priority: Some(4),
            tags: vec!["Lock".into()],
            ..Default::default()
        };

        assert!(matches_hook(&hook, "work", &msg, now));
        // Wrong source
        assert!(!matches_hook(&hook, "", &msg, now));
        // Priority too low
        msg.priority = Some(3);
        assert!(!matches_hook(&hook, "work", &msg, now));
        msg.priority = Some(4);
        // Missing tag
        msg.tags = vec!["other".into()];
        assert!(!matches_hook(&hook, "work", &msg, now));
        msg.tags = vec!["lock".into()];
        // Stale catch-up message (> 120s old) skipped when skip_stale = true
        msg.time = now - 300;
        assert!(!matches_hook(&hook, "work", &msg, now));
        let mut allow_stale = hook.clone();
        allow_stale.skip_stale = false;
        assert!(matches_hook(&allow_stale, "work", &msg, now));
    }

    #[cfg(windows)]
    #[test]
    fn run_hook_passes_ntfy_env_vars_safely() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let out_file = std::env::temp_dir().join(format!(
                "ntfy_hook_test_{}.txt",
                chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
            ));
            let script = format!(
                "[System.IO.File]::WriteAllText('{}', ($env:NTFY_TOPIC + ':' + $env:NTFY_PRIORITY + ':' + $env:NTFY_SOURCE))",
                out_file.display()
            );
            let hook = CommandHook {
                name: "env-test".into(),
                enabled: true,
                program: "powershell.exe".into(),
                args: vec!["-NoProfile".into(), "-Command".into(), script],
                timeout_secs: 15,
                hide_window: true,
                ..Default::default()
            };
            let msg = NtfyMessage {
                id: "id1".into(),
                time: chrono::Utc::now().timestamp(),
                event: "message".into(),
                topic: "ops".into(),
                priority: Some(5),
                ..Default::default()
            };
            let env = Arc::new(HookEnv::from_message(&msg, "work", None, None));
            let state = SharedState::new(crate::config::Config::default());
            run_hook(hook, env, state).await;

            let content = std::fs::read_to_string(&out_file).expect("hook should write output");
            assert_eq!(content.trim(), "ops:5:work");
            let _ = std::fs::remove_file(&out_file);
        });
    }
}
