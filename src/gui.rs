//! egui based control panel.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui;

use crate::config::{AuthMethod, CommandHook, Config, SubscriptionSource, TopicRule, Transport};
use crate::state::{Command, ConnectionStatus, SharedState};

#[derive(PartialEq, Eq, Clone, Copy)]
enum Tab {
    Dashboard,
    Topics,
    Settings,
    History,
    Logs,
    About,
}

/// Identifiers of the tray menu entries we react to.
#[derive(Clone)]
struct TrayMenuIds {
    show: tray_icon::menu::MenuId,
    reconnect: tray_icon::menu::MenuId,
    test: tray_icon::menu::MenuId,
    quit: tray_icon::menu::MenuId,
}

pub struct GuiApp {
    state: SharedState,
    cmd_tx: tokio::sync::mpsc::UnboundedSender<Command>,
    ctx: egui::Context,
    draft: Config,
    /// Font path currently applied to `ctx`. Used to avoid re-reading the font
    /// file and rebuilding the font atlas when nothing changed.
    applied_font_path: String,
    tab: Tab,
    new_topic: String,
    /// Raw comma-separated editing buffers for `draft.sources[i].topics`, kept
    /// separate so typing `, ` does not get stripped mid-keystroke.
    source_topics_input: Vec<String>,
    /// Raw space/quote-separated editing buffers for `draft.hooks.rules[i].args`.
    hook_args_input: Vec<String>,
    history_search: String,
    history_topic: Option<String>,
    toast: Option<(String, Instant)>,
    tray: Option<tray_icon::TrayIcon>,
    tray_failed: bool,
    force_hide: Arc<AtomicBool>,
    focused: Arc<AtomicBool>,
    hwnd: isize,
    hide_pending: bool,
    quit: bool,
}

/// Entry point used by `main.rs`.
pub fn run(
    state: SharedState,
    cmd_tx: tokio::sync::mpsc::UnboundedSender<Command>,
    _config: Config,
    start_minimized: bool,
) -> anyhow::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1120.0, 740.0])
            .with_min_inner_size([880.0, 560.0])
            .with_title("ntfy-windows")
            .with_visible(!start_minimized),
        // Avoid WGL vsync (wglSwapIntervalEXT(1)) on Windows: DWM already
        // composites windowed apps tear-free, while WGL vsync on event-driven
        // (0 FPS idle) OpenGL windows triggers whole-window VRR/MPO flicker on
        // AMD Radeon drivers whenever the mouse moves.
        vsync: false,
        ..Default::default()
    };
    tracing::info!(
        "{}",
        crate::i18n::tr_args(
            "图形界面启动 (start_minimized={minimized})",
            &[("minimized", if start_minimized { "true" } else { "false" })]
        )
    );
    eframe::run_native(
        "ntfy-windows",
        options,
        Box::new(move |cc| Box::new(GuiApp::new(cc, state, cmd_tx, start_minimized))),
    )
    .map_err(|e| anyhow::anyhow!("运行图形界面失败: {e}"))?;
    Ok(())
}

impl GuiApp {
    fn new(
        cc: &eframe::CreationContext<'_>,
        state: SharedState,
        cmd_tx: tokio::sync::mpsc::UnboundedSender<Command>,
        start_minimized: bool,
    ) -> Self {
        let mut draft = state.lock().config.clone();
        // Keep the UI in sync with the actual auto-start registry value.
        draft.autostart = crate::autostart::is_autostart_enabled();
        setup_fonts(&cc.egui_ctx, &draft.ui.font_path);
        apply_theme(&cc.egui_ctx, &draft.ui.theme);
        let applied_font_path = draft.ui.font_path.clone();
        // egui by default requests a repaint whenever any widget rect differs
        // from the previous frame. For a mostly-static UI that can turn into a
        // permanent repaint loop (continuous rendering, and a ControlFlow::Poll
        // spin when the window is occluded). We repaint on demand instead.
        cc.egui_ctx
            .options_mut(|o| o.repaint_on_widget_change = false);

        let hwnd = window_handle_of(cc);
        let (tray, tray_ids, tray_failed) = match build_tray() {
            Ok((tray, ids)) => (Some(tray), Some(ids), false),
            Err(e) => {
                let err = format!("{e:#}");
                tracing::warn!(
                    "{}",
                    crate::i18n::tr_args("创建系统托盘失败: {err}", &[("err", err.as_str())])
                );
                (None, None, true)
            }
        };
        // Only keep the window hidden if we actually have a tray to restore it.
        let hide = start_minimized && !tray_failed;
        let force_hide = Arc::new(AtomicBool::new(hide));
        let focused = Arc::new(AtomicBool::new(false));
        // Repaint on demand, but only while the window is visible AND focused.
        // Requesting a repaint for a hidden or occluded window leaves a repaint
        // entry that can never be consumed, which makes eframe spin in Poll.
        {
            let ctx = cc.egui_ctx.clone();
            let force = force_hide.clone();
            let foc = focused.clone();
            state.set_waker(move || {
                if !force.load(Ordering::SeqCst) && foc.load(Ordering::SeqCst) {
                    crate::cpu_debug::note_wake();
                    ctx.request_repaint();
                }
            });
        }
        {
            let ctx = cc.egui_ctx.clone();
            let force = force_hide.clone();
            state.set_show_window(move || {
                force.store(false, Ordering::SeqCst);
                show_window_native(hwnd, &ctx);
            });
        }
        if hide {
            hide_window_native(hwnd);
            spawn_hide_watchdog(hwnd, force_hide.clone());
        }
        if let Some(ids) = tray_ids {
            tracing::info!("{}", crate::i18n::tr("系统托盘已创建"));
            install_tray_handlers(
                cc.egui_ctx.clone(),
                hwnd,
                cmd_tx.clone(),
                state.clone(),
                ids,
                force_hide.clone(),
            );
        }

        let source_topics_input = draft
            .sources
            .iter()
            .map(|s| s.topics.join(", "))
            .collect();
        let hook_args_input = draft
            .hooks
            .rules
            .iter()
            .map(|h| crate::hooks::join_args(&h.args))
            .collect();

        Self {
            state,
            cmd_tx,
            ctx: cc.egui_ctx.clone(),
            draft,
            applied_font_path,
            tab: Tab::Dashboard,
            new_topic: String::new(),
            source_topics_input,
            hook_args_input,
            history_search: String::new(),
            history_topic: None,
            toast: None,
            tray,
            tray_failed,
            force_hide,
            focused,
            hwnd,
            hide_pending: false,
            quit: false,
        }
    }

    fn toast(&mut self, message: impl Into<String>) {
        self.toast = Some((message.into(), Instant::now()));
        self.ctx.request_repaint();
    }

    fn save(&mut self) {
        for (idx, src) in self.draft.sources.iter_mut().enumerate() {
            if let Some(raw) = self.source_topics_input.get(idx) {
                src.topics = parse_topics_csv(raw);
            }
        }
        for (idx, hook) in self.draft.hooks.rules.iter_mut().enumerate() {
            if let Some(raw) = self.hook_args_input.get(idx) {
                hook.args = crate::hooks::split_args(raw);
            }
        }
        if let Err(e) = self.draft.save() {
            let err = format!("{e:#}");
            let message = crate::i18n::tr_args("保存配置失败: {err}", &[("err", err.as_str())]);
            self.toast(message);
            return;
        }
        if let Ok(exe) = std::env::current_exe() {
            if let Err(e) = crate::autostart::set_autostart(self.draft.autostart, &exe, true) {
                let err = format!("{e:#}");
                let message = crate::i18n::tr_args("设置开机自启失败: {err}", &[("err", err.as_str())]);
                self.toast(message);
            }
        }
        apply_theme(&self.ctx, &self.draft.ui.theme);
        // Only reload fonts (which reads the file again and rebuilds the glyph
        // atlas) when the configured font actually changed.
        if self.draft.ui.font_path != self.applied_font_path {
            setup_fonts(&self.ctx, &self.draft.ui.font_path);
            self.applied_font_path = self.draft.ui.font_path.clone();
        }
        crate::i18n::set_language(&self.draft.ui.language);
        crate::config::ensure_data_dirs(&self.draft);
        self.state.lock().config = self.draft.clone();
        let _ = self
            .cmd_tx
            .send(Command::UpdateConfig(Box::new(self.draft.clone())));
        let message = crate::i18n::tr("配置已保存并应用");
        self.toast(message);
    }

    /// Create `path` (if needed) and open it in the file manager.
    fn open_dir(&mut self, path: std::path::PathBuf) {
        if let Err(e) = std::fs::create_dir_all(&path) {
            let err = e.to_string();
            let p = path.display().to_string();
            let message = crate::i18n::tr_args(
                "创建目录失败 {path}: {err}",
                &[("path", p.as_str()), ("err", err.as_str())],
            );
            self.toast(message);
            return;
        }
        if let Err(e) = open::that(&path) {
            let err = e.to_string();
            let p = path.display().to_string();
            let message = crate::i18n::tr_args(
                "打开目录失败 {path}: {err}",
                &[("path", p.as_str()), ("err", err.as_str())],
            );
            self.toast(message);
        }
    }

    /// Export the notification history to a file chosen by the user.
    fn export_history(&mut self) {
        let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
        let Some(path) = rfd::FileDialog::new()
            .set_title(crate::i18n::tr("导出历史"))
            .set_file_name(format!("history-{stamp}.json"))
            .add_filter("JSON", &["json"])
            .save_file()
        else {
            return;
        };
        let entries: Vec<_> = self.state.lock().history.iter().cloned().collect();
        let text = match serde_json::to_string_pretty(&entries) {
            Ok(text) => text,
            Err(e) => {
                let err = e.to_string();
                let message =
                    crate::i18n::tr_args("导出历史失败: {err}", &[("err", err.as_str())]);
                self.toast(message);
                return;
            }
        };
        match std::fs::write(&path, text) {
            Ok(()) => {
                let path_str = path.display().to_string();
                let message =
                    crate::i18n::tr_args("已导出到 {path}", &[("path", path_str.as_str())]);
                self.toast(message);
            }
            Err(e) => {
                let err = e.to_string();
                let message =
                    crate::i18n::tr_args("导出历史失败: {err}", &[("err", err.as_str())]);
                self.toast(message);
            }
        }
    }

    /// Export the in-memory logs to a file chosen by the user.
    fn export_logs(&mut self) {
        let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
        let Some(path) = rfd::FileDialog::new()
            .set_title(crate::i18n::tr("导出日志"))
            .set_file_name(format!("logs-{stamp}.log"))
            .add_filter(crate::i18n::tr("日志"), &["log", "txt"])
            .save_file()
        else {
            return;
        };
        let logs = self
            .state
            .logs()
            .iter()
            .map(|l| {
                format!(
                    "{} [{}] {}: {}",
                    l.time.format("%Y-%m-%d %H:%M:%S%.3f"),
                    l.level,
                    l.target,
                    l.message
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        match std::fs::write(&path, logs) {
            Ok(()) => {
                let path_str = path.display().to_string();
                let message =
                    crate::i18n::tr_args("已导出到 {path}", &[("path", path_str.as_str())]);
                self.toast(message);
            }
            Err(e) => {
                let err = e.to_string();
                let message =
                    crate::i18n::tr_args("导出日志失败: {err}", &[("err", err.as_str())]);
                self.toast(message);
            }
        }
    }

    fn render_toast(&mut self, ctx: &egui::Context) {
        let expired = match &self.toast {
            Some((_, at)) => at.elapsed() >= Duration::from_secs(4),
            None => true,
        };
        if expired {
            self.toast = None;
            return;
        }
        if let Some((message, _)) = &self.toast {
            let message = message.clone();
            egui::Area::new(egui::Id::new("toast"))
                .anchor(egui::Align2::CENTER_BOTTOM, egui::vec2(0.0, -24.0))
                .show(ctx, |ui| {
                    egui::Frame::popup(&ctx.style()).show(ui, |ui| {
                        ui.label(message);
                    });
                });
        }
    }
}

impl eframe::App for GuiApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        crate::cpu_debug::note_frame();
        if crate::mem_debug::enabled() {
            let (width, height, galleys) = ctx.fonts(|fonts| {
                let [w, h] = fonts.font_image_size();
                (w, h, fonts.num_galleys_in_cache())
            });
            crate::mem_debug::note_fonts(width, height, galleys);
        }
        if crate::cpu_debug::enabled() {
            let causes: Vec<String> = ctx
                .repaint_causes()
                .iter()
                .map(|cause| format!("{cause:?}"))
                .collect();
            crate::cpu_debug::note_causes(&causes);
            let events: Vec<String> = ctx.input(|i| {
                i.events
                    .iter()
                    .map(|event| {
                        let text = format!("{event:?}");
                        text.split(['(', '{', ' '])
                            .next()
                            .unwrap_or("?")
                            .to_string()
                    })
                    .collect()
            });
            crate::cpu_debug::note_events(&events);
        }
        self.focused
            .store(ctx.input(|i| i.focused), Ordering::SeqCst);
        // Hide one frame after a close request so the repaint that scheduled
        // this frame is consumed while the window is still visible.
        if self.hide_pending {
            self.hide_pending = false;
            hide_window_native(self.hwnd);
        } else if self.force_hide.load(Ordering::SeqCst) && is_window_visible(self.hwnd) {
            hide_window_native(self.hwnd);
        }
        self.handle_close(ctx);
        // Event-driven only: repaint on state changes (waker) and user input.
        if self.toast.is_some() {
            ctx.request_repaint_after(Duration::from_millis(300));
        }
        self.top_panel(ctx);
        self.nav_panel(ctx);
        egui::CentralPanel::default().show(ctx, |ui| match self.tab {
            Tab::Dashboard => self.dashboard(ui),
            Tab::Topics => self.topics(ui),
            Tab::Settings => self.settings(ui),
            Tab::History => self.history(ui),
            Tab::Logs => self.logs(ui),
            Tab::About => self.about(ui),
        });
        self.render_toast(ctx);
    }
}

impl GuiApp {
    fn top_panel(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::top("top_panel").show(ctx, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.heading("📨 ntfy-windows");
                ui.separator();
                let (status, detail) = {
                    let s = self.state.lock();
                    (s.status, s.status_detail.clone())
                };
                ui.colored_label(
                    status_color(status),
                    format!("● {}", crate::i18n::tr(status.label())),
                );
                ui.label(egui::RichText::new(detail).weak());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .button(format!("⏻ {}", crate::i18n::tr("退出")))
                        .clicked()
                    {
                        self.request_quit(ctx);
                    }
                    if ui
                        .button(format!("💾 {}", crate::i18n::tr("保存并应用")))
                        .clicked()
                    {
                        self.save();
                    }
                    if ui
                        .button(format!("🔔 {}", crate::i18n::tr("测试通知")))
                        .clicked()
                    {
                        let _ = self.cmd_tx.send(Command::TestNotification);
                    }
                    if ui
                        .button(format!("🔄 {}", crate::i18n::tr("重连")))
                        .clicked()
                    {
                        let _ = self.cmd_tx.send(Command::Reconnect);
                    }
                });
            });
            ui.add_space(4.0);
        });
    }

    fn nav_panel(&mut self, ctx: &egui::Context) {
        egui::SidePanel::left("nav")
            .resizable(false)
            .exact_width(170.0)
            .show(ctx, |ui| {
                ui.add_space(10.0);
                let items = [
                    (Tab::Dashboard, "🏠", "状态面板"),
                    (Tab::Topics, "📡", "订阅主题"),
                    (Tab::Settings, "⚙", "设置"),
                    (Tab::History, "🕘", "通知历史"),
                    (Tab::Logs, "📄", "运行日志"),
                    (Tab::About, "ℹ", "关于"),
                ];
                for (tab, icon, key) in items {
                    let label = format!("{icon}  {}", crate::i18n::tr(key));
                    if ui.selectable_label(self.tab == tab, label).clicked() {
                        self.tab = tab;
                    }
                    ui.add_space(2.0);
                }
            });
    }

    fn dashboard(&mut self, ui: &mut egui::Ui) {
        let (status, detail, since, stats, topic_count, last_error, hist_len, source_statuses) = {
            let s = self.state.lock();
            (
                s.status,
                s.status_detail.clone(),
                s.connected_since,
                s.stats.clone(),
                s.config.total_topic_count(),
                s.last_error.clone(),
                s.history.len(),
                s.source_statuses.clone(),
            )
        };

        ui.heading(crate::i18n::tr("状态面板"));
        ui.separator();
        egui::Grid::new("stats_grid")
            .num_columns(2)
            .spacing([24.0, 8.0])
            .show(ui, |ui| {
                ui.label(crate::i18n::tr("连接状态"));
                ui.colored_label(status_color(status), crate::i18n::tr(status.label()));
                ui.end_row();
                ui.label(crate::i18n::tr("详细信息"));
                ui.label(detail.as_str());
                ui.end_row();
                ui.label(crate::i18n::tr("订阅主题数"));
                ui.label(topic_count.to_string());
                ui.end_row();
                ui.label(crate::i18n::tr("已接收通知"));
                ui.label(stats.received.to_string());
                ui.end_row();
                ui.label(crate::i18n::tr("已弹出系统通知"));
                ui.label(stats.shown.to_string());
                ui.end_row();
                ui.label(crate::i18n::tr("重连次数"));
                ui.label(stats.reconnects.to_string());
                ui.end_row();
                ui.label(crate::i18n::tr("错误次数"));
                ui.label(stats.errors.to_string());
                ui.end_row();
                ui.label(crate::i18n::tr("连续失败"));
                ui.label(stats.consecutive_failures.to_string());
                ui.end_row();
                ui.label(crate::i18n::tr("累计失败"));
                ui.label(stats.failures.to_string());
                ui.end_row();
                if let Some(since) = since {
                    ui.label(crate::i18n::tr("连接起始时间"));
                    ui.label(since.format("%Y-%m-%d %H:%M:%S").to_string());
                    ui.end_row();
                }
                ui.label(crate::i18n::tr("历史记录数"));
                ui.label(hist_len.to_string());
                ui.end_row();
            });

        if let Some(err) = last_error {
            ui.add_space(8.0);
            ui.colored_label(
                egui::Color32::from_rgb(0xe0, 0x4f, 0x4f),
                crate::i18n::tr_args("最近错误: {msg}", &[("msg", err.as_str())]),
            );
        }

        ui.add_space(12.0);
        ui.horizontal(|ui| {
            if ui
                .button(format!("🔄 {}", crate::i18n::tr("立即重连")))
                .clicked()
            {
                let _ = self.cmd_tx.send(Command::Reconnect);
            }
            if ui
                .button(format!("✖ {}", crate::i18n::tr("清空历史")))
                .clicked()
            {
                self.state.clear_history();
                let message = crate::i18n::tr("历史已清空");
                self.toast(message);
            }
            if ui
                .button(format!("📤 {}", crate::i18n::tr("导出历史")))
                .clicked()
            {
                self.export_history();
            }
            if ui
                .button(format!("📂 {}", crate::i18n::tr("打开数据目录")))
                .clicked()
            {
                self.open_dir(crate::config::localappdata_dir());
            }
            if ui
                .button(format!("🖼 {}", crate::i18n::tr("打开图片目录")))
                .clicked()
            {
                self.open_dir(self.draft.notification.image_dir_path());
            }
            if ui
                .button(format!("📎 {}", crate::i18n::tr("打开文件目录")))
                .clicked()
            {
                self.open_dir(self.draft.notification.files_dir_path());
            }
        });

        ui.add_space(12.0);
        if source_statuses.len() > 1 {
            ui.heading(crate::i18n::tr("订阅源状态"));
            for src in &source_statuses {
                ui.horizontal(|ui| {
                    ui.colored_label(
                        status_color(src.status),
                        format!("● {}", crate::i18n::tr(src.status.label())),
                    );
                    ui.label(egui::RichText::new(src.label.as_str()).strong());
                    ui.weak(src.detail.as_str());
                });
            }
            ui.add_space(8.0);
        }

        ui.heading(crate::i18n::tr("当前订阅"));
        let (topics, extra_sources) = {
            let s = self.state.lock();
            (s.config.topics.clone(), s.config.sources.clone())
        };
        let has_extra = extra_sources
            .iter()
            .any(|s| s.enabled && s.topics.iter().any(|t| !t.trim().is_empty()));
        if topics.is_empty() && !has_extra {
            ui.weak(crate::i18n::tr("尚未订阅任何主题，请到“订阅主题”页面添加。"));
        } else {
            for topic in topics {
                ui.label(format!("• {topic}"));
            }
            for src in extra_sources.iter().filter(|s| s.enabled) {
                let list: Vec<&str> = src
                    .topics
                    .iter()
                    .map(|t| t.trim())
                    .filter(|t| !t.is_empty())
                    .collect();
                if !list.is_empty() {
                    let name = if src.name.trim().is_empty() {
                        src.base_url.as_str()
                    } else {
                        src.name.trim()
                    };
                    ui.label(format!("• [{name}] {}", list.join(", ")));
                }
            }
        }
    }

    fn topics(&mut self, ui: &mut egui::Ui) {
        ui.heading(crate::i18n::tr("订阅主题"));
        ui.label(crate::i18n::tr("可同时订阅多个主题；它们会复用同一个长连接。"));
        ui.separator();

        ui.horizontal(|ui| {
            ui.label(crate::i18n::tr("新主题:"));
            let response = ui.text_edit_singleline(&mut self.new_topic);
            let enter = response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if ui.button(crate::i18n::tr("添加")).clicked() || enter {
                let topic = self.new_topic.trim().to_string();
                if !topic.is_empty() && !self.draft.topics.contains(&topic) {
                    self.draft.topics.push(topic);
                    self.new_topic.clear();
                    let message = crate::i18n::tr("已添加主题，点击“保存并应用”生效");
                    self.toast(message);
                }
            }
        });

        ui.add_space(8.0);
        let mut remove: Option<usize> = None;
        let mut remove_source: Option<usize> = None;
        let mut remove_rule: Option<usize> = None;
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for (index, topic) in self.draft.topics.iter().enumerate() {
                    ui.horizontal(|ui| {
                        ui.label("📡");
                        ui.label(topic.as_str());
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .button(format!("❌ {}", crate::i18n::tr("移除")))
                                .clicked()
                            {
                                remove = Some(index);
                            }
                        });
                    });
                }
                if self.draft.topics.is_empty() {
                    ui.weak(crate::i18n::tr("还没有主题。"));
                }

                ui.add_space(12.0);
                ui.separator();
                ui.collapsing(crate::i18n::tr("额外订阅源（多服务器）"), |ui| {
                    ui.weak(crate::i18n::tr(
                        "可额外添加其他 ntfy 服务器（如同时订阅自建私有服与公开 ntfy.sh），修改后点击“保存并应用”生效。",
                    ));
                    if ui.button(crate::i18n::tr("添加订阅源")).clicked() {
                        self.draft.sources.push(SubscriptionSource {
                            name: format!("server-{}", self.draft.sources.len() + 1),
                            ..Default::default()
                        });
                        self.source_topics_input.push(String::new());
                    }
                    if self.source_topics_input.len() < self.draft.sources.len() {
                        for i in self.source_topics_input.len()..self.draft.sources.len() {
                            self.source_topics_input
                                .push(self.draft.sources[i].topics.join(", "));
                        }
                    }
                    ui.add_space(6.0);
                    for (idx, src) in self.draft.sources.iter_mut().enumerate() {
                        let raw_csv = &mut self.source_topics_input[idx];
                        ui.push_id(("source", idx), |ui| {
                            egui::Frame::group(ui.style()).show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.checkbox(&mut src.enabled, crate::i18n::tr("启用"));
                                    ui.label(crate::i18n::tr("名称:"));
                                    ui.add(
                                        egui::TextEdit::singleline(&mut src.name)
                                            .desired_width(140.0),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if ui
                                                .small_button(format!(
                                                    "❌ {}",
                                                    crate::i18n::tr("移除")
                                                ))
                                                .clicked()
                                            {
                                                remove_source = Some(idx);
                                            }
                                        },
                                    );
                                });
                                ui.horizontal(|ui| {
                                    ui.label(crate::i18n::tr("服务器地址:"));
                                    ui.text_edit_singleline(&mut src.base_url);
                                });
                                ui.horizontal(|ui| {
                                    ui.label(crate::i18n::tr("主题列表（逗号分隔）:"));
                                    if ui.text_edit_singleline(raw_csv).changed() {
                                        src.topics = parse_topics_csv(raw_csv);
                                    }
                                });
                                ui.checkbox(
                                    &mut src.insecure_tls,
                                    crate::i18n::tr("跳过 TLS 证书校验（不安全）"),
                                );
                                egui::ComboBox::from_id_source(("src_auth", idx))
                                    .selected_text(crate::i18n::tr(auth_label(src.auth.method)))
                                    .show_ui(ui, |ui| {
                                        ui.selectable_value(
                                            &mut src.auth.method,
                                            AuthMethod::None,
                                            crate::i18n::tr("无"),
                                        );
                                        ui.selectable_value(
                                            &mut src.auth.method,
                                            AuthMethod::Basic,
                                            crate::i18n::tr("账户密码 (Basic)"),
                                        );
                                        ui.selectable_value(
                                            &mut src.auth.method,
                                            AuthMethod::Token,
                                            crate::i18n::tr("令牌 (Bearer)"),
                                        );
                                    });
                                match src.auth.method {
                                    AuthMethod::Basic => {
                                        ui.horizontal(|ui| {
                                            ui.label(crate::i18n::tr("用户名:"));
                                            ui.text_edit_singleline(&mut src.auth.username);
                                            ui.label(crate::i18n::tr("密码:"));
                                            ui.add(
                                                egui::TextEdit::singleline(&mut src.auth.password)
                                                    .password(true),
                                            );
                                        });
                                    }
                                    AuthMethod::Token => {
                                        ui.horizontal(|ui| {
                                            ui.label(crate::i18n::tr("令牌:"));
                                            ui.add(
                                                egui::TextEdit::singleline(&mut src.auth.token)
                                                    .password(true)
                                                    .desired_width(280.0),
                                            );
                                        });
                                    }
                                    AuthMethod::None => {}
                                }
                            });
                        });
                        ui.add_space(4.0);
                    }
                });

                ui.add_space(8.0);
                ui.collapsing(crate::i18n::tr("分主题通知策略"), |ui| {
                    ui.weak(crate::i18n::tr(
                        "为单个主题覆盖静音、仅记录历史、优先级或图标；多服务器时可写成“订阅源名/主题名”。",
                    ));
                    if ui.button(crate::i18n::tr("添加主题策略")).clicked() {
                        self.draft.topic_rules.push(TopicRule::default());
                    }
                    ui.add_space(6.0);
                    for (idx, rule) in self.draft.topic_rules.iter_mut().enumerate() {
                        ui.push_id(("rule", idx), |ui| {
                            egui::Frame::group(ui.style()).show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.label(crate::i18n::tr("主题:"));
                                    ui.add(
                                        egui::TextEdit::singleline(&mut rule.topic)
                                            .desired_width(180.0),
                                    );
                                    ui.checkbox(&mut rule.muted, crate::i18n::tr("静音"));
                                    ui.checkbox(
                                        &mut rule.history_only,
                                        crate::i18n::tr("仅记录历史（不弹窗）"),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if ui
                                                .small_button(format!(
                                                    "❌ {}",
                                                    crate::i18n::tr("移除")
                                                ))
                                                .clicked()
                                            {
                                                remove_rule = Some(idx);
                                            }
                                        },
                                    );
                                });
                                ui.add(
                                    egui::Slider::new(&mut rule.min_priority, 0..=5)
                                        .text(crate::i18n::tr("最低优先级（0 = 继承全局）")),
                                );
                                ui.add(
                                    egui::Slider::new(&mut rule.sticky_min_priority, -1..=5).text(
                                        crate::i18n::tr("常驻最低优先级（-1 = 继承，0 = 关闭）"),
                                    ),
                                );
                                ui.horizontal(|ui| {
                                    ui.label(crate::i18n::tr("独立图标路径:"));
                                    ui.text_edit_singleline(&mut rule.app_icon);
                                });
                            });
                        });
                        ui.add_space(4.0);
                    }
                });
            });
        if let Some(index) = remove {
            self.draft.topics.remove(index);
            let message = crate::i18n::tr("已移除主题，点击“保存并应用”生效");
            self.toast(message);
        }
        if let Some(index) = remove_source {
            self.draft.sources.remove(index);
            if index < self.source_topics_input.len() {
                self.source_topics_input.remove(index);
            }
        }
        if let Some(index) = remove_rule {
            self.draft.topic_rules.remove(index);
        }
    }

    fn settings(&mut self, ui: &mut egui::Ui) {
        ui.heading(crate::i18n::tr("设置"));
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.collapsing(crate::i18n::tr("服务器"), |ui| {
                    ui.horizontal(|ui| {
                        ui.label(crate::i18n::tr("服务器地址:"));
                        ui.text_edit_singleline(&mut self.draft.server.base_url);
                    });
                    ui.weak(crate::i18n::tr("例如 https://ntfy.sh 或自建服务器地址"));
                    ui.checkbox(
                        &mut self.draft.server.insecure_tls,
                        crate::i18n::tr("跳过 TLS 证书校验（不安全）"),
                    );
                    ui.separator();
                    egui::ComboBox::from_label(crate::i18n::tr("传输方式"))
                        .selected_text(crate::i18n::tr(transport_label(
                            self.draft.connection.transport,
                        )))
                        .show_ui(ui, |ui| {
                            ui.selectable_value(
                                &mut self.draft.connection.transport,
                                Transport::Auto,
                                crate::i18n::tr("自动（JSON → SSE → WS → 轮询）"),
                            );
                            ui.selectable_value(
                                &mut self.draft.connection.transport,
                                Transport::Json,
                                crate::i18n::tr("JSON 流"),
                            );
                            ui.selectable_value(
                                &mut self.draft.connection.transport,
                                Transport::Sse,
                                "SSE",
                            );
                            ui.selectable_value(
                                &mut self.draft.connection.transport,
                                Transport::Ws,
                                "WebSocket",
                            );
                            ui.selectable_value(
                                &mut self.draft.connection.transport,
                                Transport::Poll,
                                crate::i18n::tr("轮询（poll）"),
                            );
                        });
                    ui.add(
                        egui::Slider::new(&mut self.draft.connection.poll_interval_secs, 1..=300)
                            .text(crate::i18n::tr("轮询间隔（秒）")),
                    );
                    ui.label(crate::i18n::tr("重连策略"));
                    ui.add(
                        egui::Slider::new(&mut self.draft.connection.retry_initial_secs, 1..=60)
                            .text(crate::i18n::tr("初始重试间隔（秒）")),
                    );
                    ui.add(
                        egui::Slider::new(&mut self.draft.connection.retry_max_secs, 1..=600)
                            .text(crate::i18n::tr("最大重试间隔（秒）")),
                    );
                    ui.add(
                        egui::Slider::new(&mut self.draft.connection.retry_max_attempts, 0..=100)
                            .text(crate::i18n::tr("最大重试次数（0 = 无限）")),
                    );
                });

                ui.collapsing(crate::i18n::tr("认证"), |ui| {
                    egui::ComboBox::from_label(crate::i18n::tr("认证方式"))
                        .selected_text(crate::i18n::tr(auth_label(self.draft.auth.method)))
                        .show_ui(ui, |ui| {
                            ui.selectable_value(
                                &mut self.draft.auth.method,
                                AuthMethod::None,
                                crate::i18n::tr("无"),
                            );
                            ui.selectable_value(
                                &mut self.draft.auth.method,
                                AuthMethod::Basic,
                                crate::i18n::tr("账户密码 (Basic)"),
                            );
                            ui.selectable_value(
                                &mut self.draft.auth.method,
                                AuthMethod::Token,
                                crate::i18n::tr("令牌 (Bearer)"),
                            );
                        });
                    match self.draft.auth.method {
                        AuthMethod::Basic => {
                            ui.horizontal(|ui| {
                                ui.label(crate::i18n::tr("用户名:"));
                                ui.text_edit_singleline(&mut self.draft.auth.username);
                            });
                            ui.horizontal(|ui| {
                                ui.label(crate::i18n::tr("密码:"));
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.draft.auth.password)
                                        .password(true),
                                );
                            });
                        }
                        AuthMethod::Token => {
                            ui.horizontal(|ui| {
                                ui.label(crate::i18n::tr("令牌:"));
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.draft.auth.token)
                                        .password(true)
                                        .desired_width(320.0),
                                );
                            });
                        }
                        AuthMethod::None => {
                            ui.weak(crate::i18n::tr("未启用认证，仅适用于公开主题。"));
                        }
                    }
                });

                ui.collapsing(crate::i18n::tr("通知"), |ui| {
                    ui.checkbox(
                        &mut self.draft.notification.enabled,
                        crate::i18n::tr("启用 Windows 通知"),
                    );
                    ui.checkbox(
                        &mut self.draft.connection.catch_up,
                        crate::i18n::tr("接收离线期间未收到的历史消息"),
                    );
                    ui.weak(crate::i18n::tr(
                        "开启后断线重连或重启时自动补收未读消息（?since=）；关闭后仅接收上线后的新消息。",
                    ));
                    ui.add(
                        egui::Slider::new(&mut self.draft.notification.min_priority, 1..=5)
                            .text(crate::i18n::tr("最低显示优先级")),
                    );
                    ui.checkbox(
                        &mut self.draft.notification.sound,
                        crate::i18n::tr("播放提示音"),
                    );
                    ui.add(
                        egui::Slider::new(&mut self.draft.notification.sticky_min_priority, 0..=5)
                            .text(crate::i18n::tr("常驻屏幕最低优先级（0 = 关闭）")),
                    );
                    egui::ComboBox::from_label(crate::i18n::tr("常驻通知类型"))
                        .selected_text(scenario_label(&self.draft.notification.sticky_scenario))
                        .show_ui(ui, |ui| {
                            ui.selectable_value(
                                &mut self.draft.notification.sticky_scenario,
                                "reminder".to_string(),
                                crate::i18n::tr("提醒（留屏直到处理）"),
                            );
                            ui.selectable_value(
                                &mut self.draft.notification.sticky_scenario,
                                "alarm".to_string(),
                                crate::i18n::tr("闹钟（留屏 + 循环提示音）"),
                            );
                        });
                    ui.checkbox(
                        &mut self.draft.notification.show_attachments,
                        crate::i18n::tr("显示附件图片"),
                    );
                    ui.checkbox(
                        &mut self.draft.notification.download_images,
                        crate::i18n::tr("下载并显示图标"),
                    );
                    ui.add(
                        egui::Slider::new(&mut self.draft.notification.max_image_mb, 1..=50)
                            .text(crate::i18n::tr("最大图片大小 (MB)")),
                    );
                    ui.horizontal(|ui| {
                        ui.label(crate::i18n::tr("应用名称:"));
                        ui.text_edit_singleline(&mut self.draft.notification.app_name);
                    });
                    ui.horizontal(|ui| {
                        ui.label(crate::i18n::tr("应用 ID:"));
                        ui.text_edit_singleline(&mut self.draft.notification.app_id);
                    });
                    ui.horizontal(|ui| {
                        ui.label(crate::i18n::tr("应用图标:"));
                        ui.text_edit_singleline(&mut self.draft.notification.app_icon);
                    });
                    ui.horizontal(|ui| {
                        ui.label(crate::i18n::tr("忽略主题:"));
                        ui.text_edit_singleline(&mut self.draft.notification.ignore_topics);
                    });
                    ui.weak(crate::i18n::tr("忽略主题使用英文逗号分隔。"));
                    ui.checkbox(
                        &mut self.draft.notification.save_images,
                        crate::i18n::tr("保存收到的图片到本地目录"),
                    );
                    ui.horizontal(|ui| {
                        ui.label(crate::i18n::tr("图片保存目录:"));
                        ui.text_edit_singleline(&mut self.draft.notification.image_dir);
                    });
                    ui.weak(crate::i18n::tr(
                        "留空则使用默认目录 %LOCALAPPDATA%\\ntfy-windows\\images。文件名格式：时间_主题_原始名。",
                    ));
                    ui.checkbox(
                        &mut self.draft.notification.save_files,
                        crate::i18n::tr("保存收到的其他文件到本地目录"),
                    );
                    ui.horizontal(|ui| {
                        ui.label(crate::i18n::tr("文件保存目录:"));
                        ui.text_edit_singleline(&mut self.draft.notification.files_dir);
                    });
                    ui.weak(crate::i18n::tr(
                        "留空则使用默认目录 %LOCALAPPDATA%\\ntfy-windows\\files。",
                    ));
                    ui.add(
                        egui::Slider::new(&mut self.draft.notification.max_file_mb, 1..=200)
                            .text(crate::i18n::tr("最大文件大小 (MB)")),
                    );
                    ui.separator();
                    ui.add(
                        egui::Slider::new(
                            &mut self.draft.notification.archive_retention_days,
                            0..=365,
                        )
                        .text(crate::i18n::tr("图片/文件归档保留天数（0 = 不限制）")),
                    );
                    ui.add(
                        egui::Slider::new(&mut self.draft.notification.max_archive_mb, 0..=5000)
                            .text(crate::i18n::tr("图片/文件归档容量上限 MB（0 = 不限制）")),
                    );
                });

                ui.collapsing(crate::i18n::tr("界面与日志"), |ui| {
                    egui::ComboBox::from_label(crate::i18n::tr("界面语言"))
                        .selected_text(language_label(&self.draft.ui.language))
                        .show_ui(ui, |ui| {
                            ui.selectable_value(
                                &mut self.draft.ui.language,
                                "system".to_string(),
                                crate::i18n::tr("跟随系统"),
                            );
                            ui.selectable_value(
                                &mut self.draft.ui.language,
                                "zh-CN".to_string(),
                                "简体中文",
                            );
                            ui.selectable_value(
                                &mut self.draft.ui.language,
                                "en-US".to_string(),
                                "English",
                            );
                        });
                    egui::ComboBox::from_label(crate::i18n::tr("界面主题"))
                        .selected_text(theme_label(&self.draft.ui.theme))
                        .show_ui(ui, |ui| {
                            ui.selectable_value(
                                &mut self.draft.ui.theme,
                                "dark".to_string(),
                                crate::i18n::tr("深色"),
                            );
                            ui.selectable_value(
                                &mut self.draft.ui.theme,
                                "light".to_string(),
                                crate::i18n::tr("浅色"),
                            );
                        });
                    ui.add(
                        egui::Slider::new(&mut self.draft.ui.history_limit, 50..=10000)
                            .text(crate::i18n::tr("历史条数上限")),
                    );
                    ui.horizontal(|ui| {
                        ui.label(crate::i18n::tr("日志级别:"));
                        ui.text_edit_singleline(&mut self.draft.logging.level);
                    });
                    ui.weak(crate::i18n::tr("日志级别: trace / debug / info / warn / error"));
                    ui.add(
                        egui::Slider::new(&mut self.draft.logging.max_log_files, 0..=365)
                            .text(crate::i18n::tr("保留日志文件数（0 = 不限制）")),
                    );
                    ui.horizontal(|ui| {
                        ui.label(crate::i18n::tr("中文字体:"));
                        ui.text_edit_singleline(&mut self.draft.ui.font_path);
                    });
                    ui.weak(crate::i18n::tr(
                        "留空则自动检测系统字体（微软雅黑 / 黑体等）；也可填入 ttf/ttc 绝对路径。",
                    ));
                    ui.checkbox(
                        &mut self.draft.ui.close_to_tray,
                        crate::i18n::tr("关闭窗口时最小化到系统托盘"),
                    );
                });

                ui.collapsing(crate::i18n::tr("本地命令触发（Hooks）"), |ui| {
                    ui.colored_label(
                        egui::Color32::from_rgb(0xe6, 0xb4, 0x00),
                        crate::i18n::tr(
                            "安全提示：默认关闭。仅执行下方白名单预定义的本地程序与固定参数，消息内容仅通过 NTFY_* 环境变量传入。",
                        ),
                    );
                    ui.checkbox(
                        &mut self.draft.hooks.enabled,
                        crate::i18n::tr("启用本地命令触发（收到匹配消息时自动执行本地脚本）"),
                    );
                    if ui.button(crate::i18n::tr("添加命令规则")).clicked() {
                        self.draft.hooks.rules.push(CommandHook {
                            name: format!("hook-{}", self.draft.hooks.rules.len() + 1),
                            ..Default::default()
                        });
                        self.hook_args_input.push(String::new());
                    }
                    if self.hook_args_input.len() < self.draft.hooks.rules.len() {
                        for i in self.hook_args_input.len()..self.draft.hooks.rules.len() {
                            self.hook_args_input
                                .push(crate::hooks::join_args(&self.draft.hooks.rules[i].args));
                        }
                    }
                    ui.add_space(6.0);
                    let mut remove_hook: Option<usize> = None;
                    for (idx, hook) in self.draft.hooks.rules.iter_mut().enumerate() {
                        let raw_args = &mut self.hook_args_input[idx];
                        ui.push_id(("hook", idx), |ui| {
                            egui::Frame::group(ui.style()).show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.checkbox(&mut hook.enabled, crate::i18n::tr("启用"));
                                    ui.label(crate::i18n::tr("名称:"));
                                    ui.add(
                                        egui::TextEdit::singleline(&mut hook.name)
                                            .desired_width(140.0),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if ui
                                                .small_button(format!(
                                                    "❌ {}",
                                                    crate::i18n::tr("移除")
                                                ))
                                                .clicked()
                                            {
                                                remove_hook = Some(idx);
                                            }
                                        },
                                    );
                                });
                                ui.horizontal(|ui| {
                                    ui.label(crate::i18n::tr("主题过滤:"));
                                    ui.add(
                                        egui::TextEdit::singleline(&mut hook.topic)
                                            .desired_width(140.0),
                                    );
                                    ui.label(crate::i18n::tr("标签过滤:"));
                                    ui.add(
                                        egui::TextEdit::singleline(&mut hook.tag)
                                            .desired_width(100.0),
                                    );
                                    ui.label(crate::i18n::tr("关键字:"));
                                    ui.add(
                                        egui::TextEdit::singleline(&mut hook.keyword)
                                            .desired_width(120.0),
                                    );
                                });
                                ui.weak(crate::i18n::tr(
                                    "过滤项留空表示不限；主题可写“主题名”或“订阅源名/主题名”。",
                                ));
                                ui.add(
                                    egui::Slider::new(&mut hook.min_priority, 1..=5)
                                        .text(crate::i18n::tr("最低触发优先级")),
                                );
                                ui.horizontal(|ui| {
                                    ui.label(crate::i18n::tr("程序/脚本:"));
                                    ui.text_edit_singleline(&mut hook.program);
                                });
                                ui.horizontal(|ui| {
                                    ui.label(crate::i18n::tr("固定参数:"));
                                    if ui.text_edit_singleline(raw_args).changed() {
                                        hook.args = crate::hooks::split_args(raw_args);
                                    }
                                });
                                ui.horizontal(|ui| {
                                    ui.label(crate::i18n::tr("工作目录:"));
                                    ui.text_edit_singleline(&mut hook.working_dir);
                                });
                                ui.add(
                                    egui::Slider::new(&mut hook.timeout_secs, 1..=300)
                                        .text(crate::i18n::tr("超时强杀时间（秒）")),
                                );
                                ui.horizontal(|ui| {
                                    ui.checkbox(
                                        &mut hook.hide_window,
                                        crate::i18n::tr("隐藏控制台窗口"),
                                    );
                                    ui.checkbox(
                                        &mut hook.skip_stale,
                                        crate::i18n::tr("跳过超过 2 分钟的历史/补收消息"),
                                    );
                                });
                            });
                        });
                        ui.add_space(4.0);
                    }
                    if let Some(index) = remove_hook {
                        self.draft.hooks.rules.remove(index);
                        if index < self.hook_args_input.len() {
                            self.hook_args_input.remove(index);
                        }
                    }
                });

                ui.collapsing(crate::i18n::tr("开机自启"), |ui| {
                    ui.checkbox(
                        &mut self.draft.autostart,
                        crate::i18n::tr("开机自动启动（后台无界面运行）"),
                    );
                    ui.weak(crate::i18n::tr(
                        "勾选后点击右上角“保存并应用”写入注册表 HKCU\\...\\Run。",
                    ));
                });

                ui.add_space(8.0);
            });
    }

    fn history(&mut self, ui: &mut egui::Ui) {
        ui.heading(crate::i18n::tr("通知历史"));
        ui.horizontal(|ui| {
            ui.label(crate::i18n::tr("搜索:"));
            ui.text_edit_singleline(&mut self.history_search);
            if ui
                .button(format!("✖ {}", crate::i18n::tr("清空")))
                .clicked()
            {
                self.state.clear_history();
                let message = crate::i18n::tr("历史已清空");
                self.toast(message);
            }
            if ui
                .button(format!("📤 {}", crate::i18n::tr("导出")))
                .clicked()
            {
                self.export_history();
            }
        });

        let topics = {
            let s = self.state.lock();
            let mut topics: Vec<String> = s.history.iter().map(|h| h.topic().to_string()).collect();
            topics.sort();
            topics.dedup();
            topics
        };
        ui.horizontal_wrapped(|ui| {
            ui.label(crate::i18n::tr("主题:"));
            if ui
                .selectable_label(self.history_topic.is_none(), crate::i18n::tr("全部"))
                .clicked()
            {
                self.history_topic = None;
            }
            for topic in &topics {
                let selected = self.history_topic.as_deref() == Some(topic.as_str());
                if ui.selectable_label(selected, topic.as_str()).clicked() {
                    self.history_topic = Some(topic.clone());
                }
            }
        });
        ui.separator();

        let query = self.history_search.to_lowercase();
        let topic_filter = self.history_topic.clone();
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let s = self.state.lock();
                let mut shown = 0usize;
                for entry in s.history.iter() {
                    if let Some(filter) = &topic_filter {
                        if entry.topic() != filter.as_str() {
                            continue;
                        }
                    }
                    if !query.is_empty() {
                        let title = entry.title();
                        let matched = contains_ignore_case(entry.topic(), &query)
                            || contains_ignore_case(title.as_ref(), &query)
                            || contains_ignore_case(entry.message(), &query);
                        if !matched {
                            continue;
                        }
                    }
                    shown += 1;
                    egui::Frame::group(ui.style()).show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.colored_label(
                                priority_color(entry.priority()),
                                format!("P{}", entry.priority()),
                            );
                            ui.label(egui::RichText::new(entry.topic()).strong());
                            if !entry.source.is_empty() {
                                ui.weak(format!("[{}]", entry.source));
                            }
                            ui.weak(entry.received_at.format("%Y-%m-%d %H:%M:%S").to_string());
                        });
                        let title = entry.title();
                        if !title.is_empty() {
                            ui.label(egui::RichText::new(title.as_ref()).strong());
                        }
                        let message = entry.message();
                        if !message.is_empty() {
                            ui.label(message);
                        }
                        if let Some(path) = &entry.image_path {
                            ui.horizontal(|ui| {
                                if ui
                                    .small_button(format!("🖼 {}", crate::i18n::tr("打开图片")))
                                    .clicked()
                                {
                                    let _ = open::that(path);
                                }
                                if ui
                                    .small_button(format!("📂 {}", crate::i18n::tr("打开所在文件夹")))
                                    .clicked()
                                {
                                    if let Some(parent) = std::path::Path::new(path).parent() {
                                        let _ = open::that(parent);
                                    }
                                }
                            });
                        }
                        if let Some(path) = &entry.file_path {
                            ui.horizontal(|ui| {
                                if ui
                                    .small_button(format!("📎 {}", crate::i18n::tr("打开文件")))
                                    .clicked()
                                {
                                    let _ = open::that(path);
                                }
                                if ui
                                    .small_button(format!("📂 {}", crate::i18n::tr("打开所在文件夹")))
                                    .clicked()
                                {
                                    if let Some(parent) = std::path::Path::new(path).parent() {
                                        let _ = open::that(parent);
                                    }
                                }
                            });
                        }
                        let tags = entry.tags();
                        if !tags.is_empty() {
                            ui.weak(
                                tags.iter()
                                    .map(|t| format!("#{t}"))
                                    .collect::<Vec<_>>()
                                    .join(" "),
                            );
                        }
                    });
                    ui.add_space(4.0);
                }
                if shown == 0 {
                    ui.weak(crate::i18n::tr("没有匹配的通知记录。"));
                }
            });
    }

    fn logs(&mut self, ui: &mut egui::Ui) {
        ui.heading(crate::i18n::tr("运行日志"));
        ui.horizontal(|ui| {
            if ui
                .button(format!("✖ {}", crate::i18n::tr("清空显示")))
                .clicked()
            {
                self.state.clear_logs();
            }
            if ui
                .button(format!("📤 {}", crate::i18n::tr("导出日志")))
                .clicked()
            {
                self.export_logs();
            }
            if ui
                .button(format!("📂 {}", crate::i18n::tr("打开日志目录")))
                .clicked()
            {
                self.open_dir(crate::config::log_dir());
            }
        });
        let log_dir = crate::config::log_dir().display().to_string();
        ui.weak(crate::i18n::tr_args("日志目录: {path}", &[("path", log_dir.as_str())]));
        ui.separator();

        let logs = self.state.logs();
        if logs.is_empty() {
            ui.weak(crate::i18n::tr("暂无日志。"));
        } else {
            let row_height =
                ui.text_style_height(&egui::TextStyle::Body) + ui.spacing().item_spacing.y;
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show_rows(ui, row_height, logs.len(), |ui, row_range| {
                    let len = logs.len();
                    for row in row_range {
                        let entry = &logs[len - 1 - row];
                        ui.horizontal(|ui| {
                            ui.weak(entry.time.format("%H:%M:%S").to_string());
                            ui.colored_label(
                                level_color(entry.level),
                                format!("{:<5}", entry.level),
                            );
                            ui.label(entry.message.as_str());
                        });
                    }
                });
        }
    }

    fn about(&mut self, ui: &mut egui::Ui) {
        ui.heading(crate::i18n::tr("关于 ntfy-windows"));
        ui.separator();
        let config_file = crate::config::config_path().display().to_string();
        let program_dir = crate::config::exe_dir().display().to_string();
        let data_dir = crate::config::localappdata_dir().display().to_string();
        let log_dir = crate::config::log_dir().display().to_string();
        ui.label(crate::i18n::tr_args(
            "版本: {version}",
            &[("version", env!("CARGO_PKG_VERSION"))],
        ));
        ui.label(crate::i18n::tr_args(
            "配置文件: {path}",
            &[("path", config_file.as_str())],
        ));
        ui.label(crate::i18n::tr_args(
            "程序目录: {path}",
            &[("path", program_dir.as_str())],
        ));
        ui.label(crate::i18n::tr_args(
            "数据目录: {path}",
            &[("path", data_dir.as_str())],
        ));
        ui.label(crate::i18n::tr_args(
            "日志目录: {path}",
            &[("path", log_dir.as_str())],
        ));
        ui.add_space(8.0);
        ui.hyperlink_to(
            crate::i18n::tr("项目 GitHub"),
            "https://github.com/JackA1ltman/ntfy-windows",
        );
        ui.hyperlink_to(crate::i18n::tr("ntfy 官方文档"), "https://docs.ntfy.sh/");
        ui.hyperlink_to(
            crate::i18n::tr("ntfy GitHub"),
            "https://github.com/binwiederhier/ntfy",
        );
        ui.add_space(8.0);
        ui.weak(crate::i18n::tr(
            "使用 Rust + tokio + reqwest + egui + Windows Toast API 构建。",
        ));
    }

    /// Quit for real. Sends a close request but also guarantees the process
    /// terminates even if the GUI event loop does not exit on its own.
    fn request_quit(&mut self, ctx: &egui::Context) {
        if self.quit {
            return;
        }
        self.quit = true;
        self.state.save_history();
        self.state.save_cursors();
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        std::thread::spawn(|| {
            std::thread::sleep(Duration::from_millis(1500));
            std::process::exit(0);
        });
    }

    /// Intercept a window close and hide to tray instead of exiting.
    fn handle_close(&mut self, ctx: &egui::Context) {
        if self.quit {
            return;
        }
        if !ctx.input(|i| i.viewport().close_requested()) {
            return;
        }
        if self.tray.is_some() && !self.tray_failed && self.draft.ui.close_to_tray {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.force_hide.store(true, Ordering::SeqCst);
            self.hide_pending = true;
            // Ensure a next frame runs so the deferred hide is executed.
            ctx.request_repaint();
        }
    }
}

/// Register synchronous tray/menu handlers.
///
/// These run on the main thread while the always-running win32 message loop
/// dispatches messages, so they keep working even when the window is hidden
/// and `egui::App::update` is no longer being called.
fn install_tray_handlers(
    ctx: egui::Context,
    hwnd: isize,
    cmd_tx: tokio::sync::mpsc::UnboundedSender<Command>,
    state: SharedState,
    ids: TrayMenuIds,
    force_hide: Arc<AtomicBool>,
) {
    let ctx_menu = ctx.clone();
    let force_menu = force_hide.clone();
    tray_icon::menu::MenuEvent::set_event_handler(Some(
        move |event: tray_icon::menu::MenuEvent| {
            let id = format!("{:?}", event.id);
            tracing::info!(
                "{}",
                crate::i18n::tr_args("托盘菜单: {id}", &[("id", id.as_str())])
            );
            if event.id == ids.show {
                force_menu.store(false, Ordering::SeqCst);
                show_window_native(hwnd, &ctx_menu);
            } else if event.id == ids.reconnect {
                let _ = cmd_tx.send(Command::Reconnect);
            } else if event.id == ids.test {
                let _ = cmd_tx.send(Command::TestNotification);
            } else if event.id == ids.quit {
                state.save_history();
                state.save_cursors();
                std::process::exit(0);
            }
        },
    ));

    let ctx_tray = ctx;
    let force_tray = force_hide;
    tray_icon::TrayIconEvent::set_event_handler(Some(
        move |event: tray_icon::TrayIconEvent| {
            if let tray_icon::TrayIconEvent::Click {
                button: tray_icon::MouseButton::Left,
                button_state: tray_icon::MouseButtonState::Up,
                ..
            } = event
            {
                force_tray.store(false, Ordering::SeqCst);
                show_window_native(hwnd, &ctx_tray);
            }
        },
    ));
}

/// Briefly counter eframe's first-frame `set_visible(true)` when launched with
/// `--minimized`, then exit so no background watchdog thread stays alive.
fn spawn_hide_watchdog(hwnd: isize, force_hide: Arc<AtomicBool>) {
    if hwnd == 0 {
        return;
    }
    std::thread::Builder::new()
        .name("hide-watchdog".to_string())
        .spawn(move || {
            for _ in 0..8 {
                std::thread::sleep(Duration::from_millis(250));
                if !force_hide.load(Ordering::SeqCst) {
                    break;
                }
                if is_window_visible(hwnd) {
                    hide_window_native(hwnd);
                }
            }
        })
        .ok();
}

/// Whether the given window is currently visible (Win32 `IsWindowVisible`).
fn is_window_visible(hwnd: isize) -> bool {
    #[cfg(windows)]
    if hwnd != 0 {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::WindowsAndMessaging::IsWindowVisible;
        return unsafe { IsWindowVisible(HWND(hwnd as *mut core::ffi::c_void)).as_bool() };
    }
    false
}

/// Extract the raw Win32 window handle from the eframe creation context.
fn window_handle_of(cc: &eframe::CreationContext<'_>) -> isize {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match cc.window_handle() {
        Ok(handle) => match handle.as_raw() {
            RawWindowHandle::Win32(h) => h.hwnd.get(),
            _ => 0,
        },
        Err(_) => 0,
    }
}

/// Show and focus the main window directly via Win32 (reliable while hidden).
fn show_window_native(hwnd: isize, ctx: &egui::Context) {
    tracing::info!("{}", crate::i18n::tr("显示主窗口"));
    #[cfg(windows)]
    if hwnd != 0 {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::WindowsAndMessaging::{
            SetForegroundWindow, ShowWindow, SW_RESTORE, SW_SHOW,
        };
        let handle = HWND(hwnd as *mut core::ffi::c_void);
        unsafe {
            let _ = ShowWindow(handle, SW_RESTORE);
            let _ = ShowWindow(handle, SW_SHOW);
            let _ = SetForegroundWindow(handle);
        }
    }
    ctx.request_repaint();
}

/// Hide the main window directly via Win32 and ask Windows to trim idle pages.
///
/// We minimize *before* hiding: eframe drops pending repaint entries for
/// minimized windows, which prevents the `ControlFlow::Poll` spin that happens
/// when a hidden/occluded window keeps a repaint request that can never be
/// consumed.
fn hide_window_native(hwnd: isize) {
    #[cfg(windows)]
    if hwnd != 0 {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::System::ProcessStatus::EmptyWorkingSet;
        use windows::Win32::System::Threading::GetCurrentProcess;
        use windows::Win32::UI::WindowsAndMessaging::{ShowWindow, SW_HIDE, SW_MINIMIZE};
        let handle = HWND(hwnd as *mut core::ffi::c_void);
        unsafe {
            let _ = ShowWindow(handle, SW_MINIMIZE);
            let _ = ShowWindow(handle, SW_HIDE);
            let _ = EmptyWorkingSet(GetCurrentProcess());
        }
    }
}

/// Build the tray icon and its context menu.
fn build_tray() -> anyhow::Result<(tray_icon::TrayIcon, TrayMenuIds)> {
    use tray_icon::menu::{Menu, MenuItem, PredefinedMenuItem};

    let show = MenuItem::new(crate::i18n::tr("显示窗口"), true, None);
    let reconnect = MenuItem::new(crate::i18n::tr("重新连接"), true, None);
    let test = MenuItem::new(crate::i18n::tr("测试通知"), true, None);
    let quit = MenuItem::new(crate::i18n::tr("退出"), true, None);
    let separator = PredefinedMenuItem::separator();

    let menu = Menu::new();
    let items: [&dyn tray_icon::menu::IsMenuItem; 5] =
        [&show, &reconnect, &test, &separator, &quit];
    for item in items {
        menu.append(item).map_err(|e| {
            let err = e.to_string();
            anyhow::anyhow!(
                "{}",
                crate::i18n::tr_args("菜单项添加失败: {err}", &[("err", err.as_str())])
            )
        })?;
    }

    let ids = TrayMenuIds {
        show: show.id().clone(),
        reconnect: reconnect.id().clone(),
        test: test.id().clone(),
        quit: quit.id().clone(),
    };

    let tray = tray_icon::TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip("ntfy-windows")
        .with_icon(crate::tray::make_icon()?)
        // Left click should return to the window; right click opens the menu.
        .with_menu_on_left_click(false)
        .build()
        .map_err(|e| {
            let err = e.to_string();
            anyhow::anyhow!(
                "{}",
                crate::i18n::tr_args("创建托盘图标失败: {err}", &[("err", err.as_str())])
            )
        })?;

    Ok((tray, ids))
}

fn apply_theme(ctx: &egui::Context, theme: &str) {
    if theme.eq_ignore_ascii_case("light") {
        ctx.set_visuals(egui::Visuals::light());
    } else {
        ctx.set_visuals(egui::Visuals::dark());
    }
}

/// Install system Latin, Monospace, CJK, emoji and symbol fonts via read-only
/// memory mapping so we neither embed egui's ~750 KB default fonts in the
/// binary nor hold ~21 MB of font bytes in private heap memory.
fn setup_fonts(ctx: &egui::Context, custom_path: &str) {
    let mut fonts = egui::FontDefinitions::default();
    let mut prop_order: Vec<String> = Vec::new();
    let mut mono_order: Vec<String> = Vec::new();

    let custom_path = custom_path.trim();
    if !custom_path.is_empty() {
        match font_bytes(std::path::Path::new(custom_path)) {
            Ok(bytes) if ab_glyph::FontRef::try_from_slice(bytes).is_ok() => {
                fonts
                    .font_data
                    .insert("custom".to_owned(), egui::FontData::from_static(bytes));
                prop_order.push("custom".to_owned());
                mono_order.push("custom".to_owned());
            }
            Ok(_) => tracing::warn!(
                "{}",
                crate::i18n::tr_args("自定义字体无法解析: {path}", &[("path", custom_path)])
            ),
            Err(e) => {
                let err = e.to_string();
                tracing::warn!(
                    "{}",
                    crate::i18n::tr_args(
                        "读取自定义字体失败 {path}: {err}",
                        &[("path", custom_path), ("err", err.as_str())]
                    )
                );
            }
        }
    }

    if let Some((path, bytes)) = load_first_font(LATIN_FONTS) {
        tracing::debug!(
            "{}",
            crate::i18n::tr_args("已加载字体: {path}", &[("path", path.as_str())])
        );
        fonts
            .font_data
            .insert("latin".to_owned(), egui::FontData::from_static(bytes));
        prop_order.push("latin".to_owned());
    }
    if let Some((path, bytes)) = load_first_font(MONO_FONTS) {
        tracing::debug!(
            "{}",
            crate::i18n::tr_args("已加载字体: {path}", &[("path", path.as_str())])
        );
        fonts
            .font_data
            .insert("mono".to_owned(), egui::FontData::from_static(bytes));
        mono_order.push("mono".to_owned());
    }

    for (name, candidates) in [
        ("cjk", CJK_FONTS),
        ("symbol", SYMBOL_FONTS),
        ("emoji", EMOJI_FONTS),
    ] {
        if let Some((path, bytes)) = load_first_font(candidates) {
            tracing::info!(
                "{}",
                crate::i18n::tr_args("已加载字体: {path}", &[("path", path.as_str())])
            );
            fonts
                .font_data
                .insert(name.to_owned(), egui::FontData::from_static(bytes));
            prop_order.push(name.to_owned());
            mono_order.push(name.to_owned());
        }
    }

    if fonts.font_data.is_empty() {
        tracing::warn!(
            "{}",
            crate::i18n::tr("未找到可用的中文字体/符号字体，界面中部分字符可能显示为方块")
        );
        return;
    }

    if prop_order.is_empty() {
        prop_order.extend(mono_order.iter().cloned());
    }
    if mono_order.is_empty() {
        mono_order.extend(prop_order.iter().cloned());
    }

    fonts
        .families
        .entry(egui::FontFamily::Proportional)
        .or_default()
        .extend(prop_order);
    fonts
        .families
        .entry(egui::FontFamily::Monospace)
        .or_default()
        .extend(mono_order);
    ctx.set_fonts(fonts);
}

/// Windows Latin UI fonts, in order of preference.
const LATIN_FONTS: &[&str] = &["segoeui.ttf", "arial.ttf", "tahoma.ttf"];

/// Windows monospace fonts, in order of preference.
const MONO_FONTS: &[&str] = &["consola.ttf", "lucon.ttf", "cour.ttf"];

/// Windows CJK fonts, in order of preference.
const CJK_FONTS: &[&str] = &[
    "msyh.ttc",    // 微软雅黑
    "msyh.ttf",
    "msyhbd.ttc",
    "simhei.ttf",  // 黑体
    "Deng.ttf",    // 等线
    "simsun.ttc",  // 宋体
    "msjh.ttc",    // 微软正黑
    "YuGothM.ttc", // 游ゴシック
    "NotoSansCJK-Regular.ttc",
    "SourceHanSansSC-Regular.otf",
];

/// Windows emoji fonts, in order of preference.
const EMOJI_FONTS: &[&str] = &["seguiemj.ttf"];

/// Windows symbol fonts, in order of preference.
const SYMBOL_FONTS: &[&str] = &[
    "seguisym.ttf", // Segoe UI Symbol
];

/// Return the first candidate font under `%WINDIR%\Fonts` that exists and can
/// be parsed (so a broken font never panics the app).
fn load_first_font(candidates: &[&str]) -> Option<(String, &'static [u8])> {
    let windir = std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".to_string());
    let fonts_dir = std::path::PathBuf::from(windir).join("Fonts");
    for name in candidates {
        let path = fonts_dir.join(name);
        if let Ok(bytes) = font_bytes(&path) {
            if ab_glyph::FontRef::try_from_slice(bytes).is_ok() {
                return Some((path.display().to_string(), bytes));
            }
            let path_str = path.display().to_string();
            tracing::warn!(
                "{}",
                crate::i18n::tr_args("字体解析失败，跳过: {path}", &[("path", path_str.as_str())])
            );
        }
    }
    None
}

/// Map a font file read-only into the process address space and cache the slice.
///
/// On Windows, `MapViewOfFile(FILE_MAP_READ)` shares the OS file cache across
/// processes and faults in only the glyph pages actually touched, avoiding
/// ~21 MB of private heap commit for `msyh.ttc` + `seguisym.ttf`.
fn font_bytes(path: &std::path::Path) -> std::io::Result<&'static [u8]> {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};

    static CACHE: OnceLock<Mutex<HashMap<std::path::PathBuf, &'static [u8]>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(bytes) = guard.get(path) {
        return Ok(bytes);
    }
    let mapped = map_file_readonly(path)?;
    guard.insert(path.to_path_buf(), mapped);
    Ok(mapped)
}

#[cfg(windows)]
fn map_file_readonly(path: &std::path::Path) -> std::io::Result<&'static [u8]> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, GetFileSizeEx, FILE_ATTRIBUTE_NORMAL, FILE_GENERIC_READ, FILE_SHARE_DELETE,
        FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows::Win32::System::Memory::{
        CreateFileMappingW, MapViewOfFile, FILE_MAP_READ, PAGE_READONLY,
    };

    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let file = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            FILE_GENERIC_READ.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
    }
    .map_err(|e| std::io::Error::from_raw_os_error(e.code().0))?;
    if file == INVALID_HANDLE_VALUE {
        return Err(std::io::Error::last_os_error());
    }

    let mut size: i64 = 0;
    if let Err(e) = unsafe { GetFileSizeEx(file, &mut size) } {
        unsafe {
            let _ = CloseHandle(file);
        }
        return Err(std::io::Error::from_raw_os_error(e.code().0));
    }
    if size <= 0 {
        unsafe {
            let _ = CloseHandle(file);
        }
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "empty font file",
        ));
    }

    let mapping = unsafe { CreateFileMappingW(file, None, PAGE_READONLY, 0, 0, PCWSTR::null()) };
    unsafe {
        let _ = CloseHandle(file);
    }
    let mapping = mapping.map_err(|e| std::io::Error::from_raw_os_error(e.code().0))?;

    let view = unsafe { MapViewOfFile(mapping, FILE_MAP_READ, 0, 0, 0) };
    unsafe {
        let _ = CloseHandle(mapping);
    }
    if view.Value.is_null() {
        return Err(std::io::Error::last_os_error());
    }

    // SAFETY: The read-only view remains valid for the lifetime of the process.
    Ok(unsafe { std::slice::from_raw_parts(view.Value as *const u8, size as usize) })
}

#[cfg(not(windows))]
fn map_file_readonly(path: &std::path::Path) -> std::io::Result<&'static [u8]> {
    let data = std::fs::read(path)?;
    Ok(Box::leak(data.into_boxed_slice()))
}

fn parse_topics_csv(csv: &str) -> Vec<String> {
    csv.split([',', '，'])
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .collect()
}

fn contains_ignore_case(haystack: &str, needle_lower: &str) -> bool {
    if haystack.is_ascii() && needle_lower.is_ascii() {
        let h = haystack.as_bytes();
        let n = needle_lower.as_bytes();
        if n.is_empty() {
            return true;
        }
        if n.len() > h.len() {
            return false;
        }
        return h
            .windows(n.len())
            .any(|w| w.iter().zip(n).all(|(&a, &b)| a.to_ascii_lowercase() == b));
    }
    haystack.to_lowercase().contains(needle_lower)
}

fn status_color(status: ConnectionStatus) -> egui::Color32 {
    match status {
        ConnectionStatus::Connected => egui::Color32::from_rgb(0x2e, 0xc4, 0x6b),
        ConnectionStatus::Connecting => egui::Color32::from_rgb(0xe6, 0xb4, 0x00),
        ConnectionStatus::Disconnected => egui::Color32::GRAY,
        ConnectionStatus::Error => egui::Color32::from_rgb(0xe0, 0x4f, 0x4f),
    }
}

fn priority_color(priority: i32) -> egui::Color32 {
    match priority {
        5 => egui::Color32::from_rgb(0xe0, 0x4f, 0x4f),
        4 => egui::Color32::from_rgb(0xe6, 0x8a, 0x00),
        3 => egui::Color32::from_rgb(0x4d, 0x9d, 0xe0),
        2 => egui::Color32::from_rgb(0x7a, 0x7a, 0x7a),
        _ => egui::Color32::from_rgb(0x55, 0x55, 0x55),
    }
}

fn level_color(level: tracing::Level) -> egui::Color32 {
    match level {
        tracing::Level::ERROR => egui::Color32::from_rgb(0xe0, 0x4f, 0x4f),
        tracing::Level::WARN => egui::Color32::from_rgb(0xe6, 0xb4, 0x00),
        tracing::Level::INFO => egui::Color32::from_rgb(0x4d, 0x9d, 0xe0),
        tracing::Level::DEBUG => egui::Color32::from_rgb(0x9a, 0x9a, 0x9a),
        tracing::Level::TRACE => egui::Color32::from_rgb(0x70, 0x70, 0x70),
    }
}

fn auth_label(method: AuthMethod) -> &'static str {
    match method {
        AuthMethod::None => "无",
        AuthMethod::Basic => "账户密码 (Basic)",
        AuthMethod::Token => "令牌 (Bearer)",
    }
}

fn transport_label(transport: Transport) -> &'static str {
    match transport {
        Transport::Auto => "自动（JSON → SSE → WS → 轮询）",
        Transport::Json => "JSON 流",
        Transport::Sse => "SSE",
        Transport::Ws => "WebSocket",
        Transport::Poll => "轮询（poll）",
    }
}

/// Human readable label for the configured UI language.
fn language_label(language: &str) -> &'static str {
    match language {
        "zh-CN" | "zh" => "简体中文",
        "en-US" | "en" => "English",
        _ => crate::i18n::tr("跟随系统"),
    }
}

/// Human readable label for the UI theme.
fn theme_label(theme: &str) -> &'static str {
    if theme.eq_ignore_ascii_case("light") {
        crate::i18n::tr("浅色")
    } else {
        crate::i18n::tr("深色")
    }
}

/// Human readable label for the sticky notification scenario.
fn scenario_label(scenario: &str) -> &'static str {
    match scenario.trim().to_ascii_lowercase().as_str() {
        "alarm" => crate::i18n::tr("闹钟（留屏 + 循环提示音）"),
        _ => crate::i18n::tr("提醒（留屏直到处理）"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contains_ignore_case_works() {
        assert!(contains_ignore_case("Hello World", "world"));
        assert!(!contains_ignore_case("Hello", "world"));
        assert!(contains_ignore_case("服务器告警 Alert", "alert"));
        assert!(contains_ignore_case("服务器告警", "告警"));
    }

    #[cfg(windows)]
    #[test]
    fn mmap_loads_system_fonts_cleanly() {
        use ab_glyph::{Font as _, ScaleFont as _};

        let (_, latin) = load_first_font(LATIN_FONTS).expect("should find a Windows Latin font");
        let (_, cjk) = load_first_font(CJK_FONTS).expect("should find a Windows CJK font");
        let (_, emoji) = load_first_font(EMOJI_FONTS).expect("should find a Windows Emoji font");
        let (_, symbol) = load_first_font(SYMBOL_FONTS).expect("should find a Windows Symbol font");

        let fonts = [
            ab_glyph::FontRef::try_from_slice(latin).expect("parse latin"),
            ab_glyph::FontRef::try_from_slice(cjk).expect("parse cjk"),
            ab_glyph::FontRef::try_from_slice(emoji).expect("parse emoji"),
            ab_glyph::FontRef::try_from_slice(symbol).expect("parse symbol"),
        ];

        let ui_icons = [
            '⏻', '●', '→', '✖', '❌', '•', '⚙', 'ℹ', '🏠', '💾', '📂', '📄', '📎', '📡', '📤',
            '📨', '🔄', '🔔', '🕘', '🖼',
        ];
        let mut missing = Vec::new();
        for ch in ui_icons {
            let has_outline = fonts.iter().any(|f| {
                let id = f.glyph_id(ch);
                if id.0 == 0 {
                    return false;
                }
                let scaled = f.as_scaled(18.0);
                scaled.outline_glyph(scaled.scaled_glyph(ch)).is_some()
            });
            if !has_outline {
                missing.push(format!("{ch} (U+{:04X})", ch as u32));
            }
        }
        assert!(
            missing.is_empty(),
            "UI icons missing rasterizable outlines: {missing:?}"
        );
    }
}
