//! Logging setup.
//!
//! Logs are written directly to a daily rolling file under
//! `%LOCALAPPDATA%\ntfy-windows\logs` and (in GUI mode) mirrored into the
//! shared state so the GUI can display them.

use std::fmt::Write as _;

use tracing::field::{Field, Visit};
use tracing::level_filters::LevelFilter;
use tracing::{Event, Subscriber};
use tracing_subscriber::filter::Targets;
use tracing_subscriber::layer::{Context, Layer};
use tracing_subscriber::prelude::*;

use crate::state::SharedState;

struct GuiLayer {
    state: SharedState,
}

impl GuiLayer {
    fn new(state: SharedState) -> Self {
        Self { state }
    }
}

#[derive(Default)]
struct MessageVisitor {
    message: String,
    fields: String,
}

impl Visit for MessageVisitor {
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message.clear();
            self.message.push_str(value);
        } else {
            if !self.fields.is_empty() {
                self.fields.push(' ');
            }
            let _ = write!(self.fields, "{}={value:?}", field.name());
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.message.clear();
            let _ = write!(self.message, "{value:?}");
        } else {
            if !self.fields.is_empty() {
                self.fields.push(' ');
            }
            let _ = write!(self.fields, "{}={value:?}", field.name());
        }
    }
}

impl<S> Layer<S> for GuiLayer
where
    S: Subscriber + 'static,
{
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let metadata = event.metadata();
        let mut visitor = MessageVisitor::default();
        event.record(&mut visitor);
        let text = match (visitor.message.is_empty(), visitor.fields.is_empty()) {
            (true, _) => visitor.fields,
            (false, true) => visitor.message,
            (false, false) => format!("{} {}", visitor.message, visitor.fields),
        };
        self.state.push_log(*metadata.level(), metadata.target(), &text);
    }
}

/// Initialise the global tracing subscriber.
///
/// Writes directly through `RollingFileAppender` (avoiding `non_blocking`'s
/// default 128k-slot ~4-5 MB ring buffer and extra OS thread), and skips the
/// in-memory `GuiLayer` when running headless (`--no-gui`).
pub fn init(state: SharedState, level: &str, max_log_files: usize, enable_gui_buffer: bool) {
    let dir = crate::config::log_dir();
    if let Err(e) = std::fs::create_dir_all(&dir) {
        eprintln!("创建日志目录失败: {e}");
        return;
    }

    let file_appender = match tracing_appender::rolling::RollingFileAppender::builder()
        .rotation(tracing_appender::rolling::Rotation::DAILY)
        .filename_prefix("ntfy-windows")
        .filename_suffix("log")
        .max_log_files(max_log_files)
        .build(&dir)
    {
        Ok(appender) => appender,
        Err(e) => {
            eprintln!("创建日志文件失败: {e}");
            return;
        }
    };

    let parsed_level = level
        .trim()
        .parse::<LevelFilter>()
        .unwrap_or(LevelFilter::INFO);
    let filter = std::env::var("RUST_LOG")
        .ok()
        .and_then(|spec| spec.parse::<Targets>().ok())
        .unwrap_or_else(|| {
            Targets::new()
                .with_default(LevelFilter::WARN)
                .with_target("ntfy_windows", parsed_level)
        });

    let file_layer = tracing_subscriber::fmt::layer()
        .with_writer(file_appender)
        .with_ansi(false)
        .with_target(true)
        .with_level(true);

    let gui_layer = enable_gui_buffer.then(|| GuiLayer::new(state));

    let subscriber = tracing_subscriber::registry()
        .with(filter)
        .with(file_layer)
        .with(gui_layer);

    if let Err(e) = tracing::subscriber::set_global_default(subscriber) {
        eprintln!("初始化日志失败: {e}");
    }
}
