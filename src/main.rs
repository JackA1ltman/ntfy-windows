//! ntfy-windows: a Windows notification daemon for ntfy.sh.
//!
//! Usage:
//!   ntfy-windows                     Start the GUI (daemon runs in-process)
//!   ntfy-windows --no-gui            Run headless (for auto-start / services)
//!   ntfy-windows --config PATH       Use an explicit configuration file
//!   ntfy-windows --install-autostart Register auto-start and exit
//!   ntfy-windows --uninstall-autostart Remove auto-start and exit

// Hide the console window for the release GUI build.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod autostart;
mod config;
mod cpu_debug;
mod daemon;
mod emoji;
mod gui;
mod hooks;
mod i18n;
mod logging;
mod mem_debug;
mod models;
mod ntfy_client;
mod state;
mod tray;
mod windows_notifier;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{error, info};

use crate::config::Config;
use crate::daemon::Daemon;
use crate::state::{Command, SharedState};
use crate::windows_notifier::WindowsNotifier;

#[derive(Debug, Default)]
struct CliOptions {
    no_gui: bool,
    minimized: bool,
    cpu_debug: bool,
    mem_debug: bool,
    config: Option<PathBuf>,
    install_autostart: bool,
    uninstall_autostart: bool,
    help: bool,
    version: bool,
}

impl CliOptions {
    fn parse(args: &[String]) -> Self {
        let mut options = CliOptions::default();
        let mut i = 1;
        while i < args.len() {
            match args[i].as_str() {
                "--no-gui" | "--headless" | "--daemon" => options.no_gui = true,
                "--minimized" | "--start-minimized" => options.minimized = true,
                "--cpu-debug" | "--debug-cpu" => options.cpu_debug = true,
                "--mem-debug" | "--debug-mem" => options.mem_debug = true,
                "--install-autostart" => options.install_autostart = true,
                "--uninstall-autostart" => options.uninstall_autostart = true,
                "--config" => {
                    i += 1;
                    if let Some(path) = args.get(i) {
                        options.config = Some(PathBuf::from(path));
                    }
                }
                "-h" | "--help" => options.help = true,
                "-V" | "--version" => options.version = true,
                _ => {}
            }
            i += 1;
        }
        options
    }
}

/// Loopback port used as single-instance lock and local wake/switch IPC.
const INSTANCE_PORT: u16 = 49723;

/// Result of the single instance check.
enum InstanceLock {
    /// We own the lock (or could not create one for a non-conflict reason).
    Acquired(Option<std::net::TcpListener>),
    /// Another instance already holds the lock.
    AlreadyRunning,
}

/// Use a loopback TCP port as a cross-platform single-instance lock.
///
/// The listener is kept alive for the whole process lifetime and released by
/// the OS automatically when the process exits (so stale locks are impossible).
fn single_instance() -> InstanceLock {
    match std::net::TcpListener::bind(("127.0.0.1", INSTANCE_PORT)) {
        Ok(listener) => InstanceLock::Acquired(Some(listener)),
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => InstanceLock::AlreadyRunning,
        Err(_) => InstanceLock::Acquired(None),
    }
}

/// Send a single-line IPC command to the already-running instance and return its
/// first response line (if any).
fn send_instance_ipc(cmd: &str) -> Option<String> {
    use std::io::{BufRead, BufReader, Write};
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], INSTANCE_PORT));
    let mut stream = std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(500)).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(800)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
    stream.write_all(cmd.as_bytes()).ok()?;
    stream.write_all(b"\n").ok()?;
    let _ = stream.flush();
    let mut line = String::new();
    let mut reader = BufReader::new(stream);
    reader.read_line(&mut line).ok()?;
    Some(line.trim().to_string())
}

/// Ask the user whether a duplicate GUI launch should open the GUI or keep the
/// existing background instance running silently.
#[cfg(windows)]
fn prompt_duplicate_open_gui() -> bool {
    use windows::core::HSTRING;
    use windows::Win32::UI::WindowsAndMessaging::{
        MessageBoxW, IDYES, MB_ICONINFORMATION, MB_SETFOREGROUND, MB_YESNO,
    };
    let title = HSTRING::from("ntfy-windows");
    let text = HSTRING::from(crate::i18n::tr(
        "检测到 ntfy-windows 已在后台运行。\n\n选择「是」打开图形界面（GUI）；\n选择「否」关闭提示并保持后台静默运行。",
    ));
    let ret = unsafe {
        MessageBoxW(
            None,
            &text,
            &title,
            MB_YESNO | MB_ICONINFORMATION | MB_SETFOREGROUND,
        )
    };
    if ret == IDYES {
        use windows::Win32::UI::WindowsAndMessaging::{AllowSetForegroundWindow, ASFW_ANY};
        unsafe {
            let _ = AllowSetForegroundWindow(ASFW_ANY);
        }
        true
    } else {
        false
    }
}

#[cfg(not(windows))]
fn prompt_duplicate_open_gui() -> bool {
    false
}

/// Serve tiny loopback IPC commands (`PING`, `SHOW`, `QUIT`) on the single-
/// instance listener inside the existing tokio runtime (zero extra OS threads).
async fn serve_instance_ipc(
    std_listener: std::net::TcpListener,
    is_gui: bool,
    state: SharedState,
    cmd_tx: mpsc::UnboundedSender<Command>,
    cancel: CancellationToken,
) {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    if std_listener.set_nonblocking(true).is_err() {
        return;
    }
    let Ok(listener) = tokio::net::TcpListener::from_std(std_listener) else {
        return;
    };
    loop {
        let stream = tokio::select! {
            _ = cancel.cancelled() => break,
            res = listener.accept() => match res {
                Ok((s, _)) => s,
                Err(_) => continue,
            }
        };
        let (read_half, mut write_half) = stream.into_split();
        let mut reader = BufReader::new(read_half);
        let mut line = String::new();
        if reader.read_line(&mut line).await.is_err() {
            continue;
        }
        match line.trim() {
            "PING" => {
                let reply = if is_gui { b"GUI\n".as_slice() } else { b"NOGUI\n".as_slice() };
                let _ = write_half.write_all(reply).await;
            }
            "SHOW" => {
                let shown = state.trigger_show_window();
                let reply = if shown { b"OK\n".as_slice() } else { b"NOGUI\n".as_slice() };
                let _ = write_half.write_all(reply).await;
            }
            "QUIT" => {
                let _ = write_half.write_all(b"OK\n").await;
                let _ = write_half.shutdown().await;
                drop(listener);
                let _ = cmd_tx.send(Command::Shutdown);
                cancel.cancel();
                state.save_history();
                state.save_cursors();
                std::process::exit(0);
            }
            _ => {}
        }
    }
}

fn print_help() {
    println!(
        "ntfy-windows {} - {}",
        env!("CARGO_PKG_VERSION"),
        crate::i18n::tr("将 ntfy.sh 通知转发为 Windows 系统通知")
    );
    println!();
    println!("{}: ntfy-windows [{}]", crate::i18n::tr("用法"), crate::i18n::tr("选项"));
    println!();
    println!("{}:", crate::i18n::tr("选项"));
    println!(
        "  --no-gui                {}",
        crate::i18n::tr("无界面后台运行（带系统托盘，无 GUI 窗口）")
    );
    println!(
        "  --minimized             {}",
        crate::i18n::tr("启动图形界面但隐藏到系统托盘")
    );
    println!(
        "  --cpu-debug             {}",
        crate::i18n::tr("定期输出 CPU 占用诊断日志")
    );
    println!(
        "  --mem-debug             {}",
        crate::i18n::tr("定期输出内存占用诊断日志")
    );
    println!(
        "  --config <{}>   {}",
        crate::i18n::tr("路径"),
        crate::i18n::tr("使用指定的配置文件")
    );
    println!(
        "  --install-autostart     {}",
        crate::i18n::tr("写入开机自启并退出")
    );
    println!(
        "  --uninstall-autostart   {}",
        crate::i18n::tr("取消开机自启并退出")
    );
    println!("  -h, --help              {}", crate::i18n::tr("显示帮助"));
    println!("  -V, --version           {}", crate::i18n::tr("显示版本"));
}

/// Re-attach to the console of the process that launched us, so CLI output
/// (`--help`, `--version`, auto-start messages) is visible in the originating
/// shell even though the release binary is a GUI (`windows`) subsystem app and
/// therefore has no console of its own.
#[cfg(windows)]
fn attach_parent_console() {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::Console::{
        AttachConsole, SetStdHandle, ATTACH_PARENT_PROCESS, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE,
    };

    unsafe {
        // Fails harmlessly when there is no parent console (e.g. launched by
        // double-clicking the executable).
        let _ = AttachConsole(ATTACH_PARENT_PROCESS);
    }
    // Rust's stdout/stderr still point at the (absent) GUI handles, so point
    // them at the attached console.
    if let Ok(file) = std::fs::OpenOptions::new().write(true).open("CONOUT$") {
        let handle = HANDLE(file.as_raw_handle());
        unsafe {
            let _ = SetStdHandle(STD_OUTPUT_HANDLE, handle);
            let _ = SetStdHandle(STD_ERROR_HANDLE, handle);
        }
        // Keep the console handle open for the lifetime of the process.
        std::mem::forget(file);
    }
}

#[cfg(not(windows))]
fn attach_parent_console() {}

/// Release the parent console (after `attach_parent_console`) before exiting,
/// so the launching shell regains its console instead of waiting for us.
#[cfg(windows)]
fn detach_parent_console() {
    use std::io::Write;
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    unsafe {
        let _ = windows::Win32::System::Console::FreeConsole();
    }
}

#[cfg(not(windows))]
fn detach_parent_console() {}

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let options = CliOptions::parse(&args);

    // Resolve the UI language as early as possible (the system language until
    // the config is known) so the console output below can be localised.
    i18n::set_language("system");

    // Console-only modes need the parent shell's console, otherwise their output
    // is silently discarded in the GUI-subsystem release build.
    if options.help || options.version || options.install_autostart || options.uninstall_autostart {
        attach_parent_console();
    }

    if options.help {
        print_help();
        detach_parent_console();
        return Ok(());
    }
    if options.version {
        println!("ntfy-windows {}", env!("CARGO_PKG_VERSION"));
        detach_parent_console();
        return Ok(());
    }

    let config = match &options.config {
        Some(path) => Config::load_from(path),
        None => Config::load(),
    }
    .unwrap_or_else(|e| {
        eprintln!("{}", crate::i18n::tr_args("加载配置失败，改用默认配置: {err}", &[("err", &format!("{e:#}"))]));
        Config::default()
    });

    i18n::set_language(&config.ui.language);

    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("ntfy-windows.exe"));

    if options.install_autostart {
        autostart::set_autostart(true, &exe, true)?;
        println!("{}", crate::i18n::tr_args("已设置开机自启（后台托盘，无界面）: {path}", &[("path", &exe.display().to_string())]));
        detach_parent_console();
        return Ok(());
    }
    if options.uninstall_autostart {
        autostart::set_autostart(false, &exe, true)?;
        println!("{}", crate::i18n::tr("已取消开机自启"));
        detach_parent_console();
        return Ok(());
    }

    let state = SharedState::new(config.clone());
    logging::init(
        state.clone(),
        &config.logging.level,
        config.logging.max_log_files,
        !options.no_gui,
    );
    config::ensure_data_dirs(&config);

    // Enforce a single running instance. When launched in GUI mode while an
    // instance is already running, prompt whether to open the GUI or keep the
    // background instance running silently.
    let instance_listener = match single_instance() {
        InstanceLock::Acquired(listener) => listener,
        InstanceLock::AlreadyRunning => {
            if options.no_gui {
                info!(
                    "{}",
                    crate::i18n::tr("检测到另一个 ntfy-windows 实例正在运行，本次启动已取消")
                );
                return Ok(());
            }
            if !prompt_duplicate_open_gui() {
                return Ok(());
            }
            let mode = send_instance_ipc("PING").unwrap_or_default();
            match mode.as_str() {
                "GUI" => {
                    let _ = send_instance_ipc("SHOW");
                    return Ok(());
                }
                "NOGUI" => {
                    // Existing instance is headless (`--no-gui`): ask it to exit
                    // so this process can take over in GUI mode.
                    let _ = send_instance_ipc("QUIT");
                    let mut acquired = None;
                    for _ in 0..30 {
                        std::thread::sleep(Duration::from_millis(100));
                        if let InstanceLock::Acquired(l) = single_instance() {
                            acquired = Some(l);
                            break;
                        }
                    }
                    match acquired {
                        Some(listener) => listener,
                        None => {
                            error!(
                                "{}",
                                crate::i18n::tr(
                                    "检测到另一个 ntfy-windows 实例正在运行，本次启动已取消"
                                )
                            );
                            return Ok(());
                        }
                    }
                }
                _ => {
                    error!(
                        "{}",
                        crate::i18n::tr("检测到另一个 ntfy-windows 实例正在运行，本次启动已取消")
                    );
                    return Ok(());
                }
            }
        }
    };

    info!(
        "{}",
        crate::i18n::tr_args(
            "ntfy-windows v{version} 启动",
            &[("version", env!("CARGO_PKG_VERSION"))]
        )
    );

    if options.cpu_debug {
        cpu_debug::start(10);
        info!("{}", crate::i18n::tr("已启用 CPU 监控（每 10 秒输出一次）"));
    }

    if options.mem_debug {
        mem_debug::start(state.clone(), 10);
        info!("{}", crate::i18n::tr("已启用内存监控（每 10 秒输出一次）"));
    }

    // Register the AppUserModelID so that toasts are attributed correctly.
    #[cfg(windows)]
    {
        let icon = if config.notification.app_icon.is_empty() {
            None
        } else {
            Some(config.notification.app_icon.as_str())
        };
        if let Err(e) = windows_notifier::prepare(
            &config.notification.app_id,
            &config.notification.app_name,
            icon,
        ) {
            let err = format!("{e:#}");
            error!(
                "{}",
                crate::i18n::tr_args("初始化 Windows 通知失败: {err}", &[("err", err.as_str())])
            );
        }
    }

    let (http_action_tx, http_action_rx) =
        mpsc::unbounded_channel::<windows_notifier::HttpActionSpec>();
    let notifier = Arc::new(WindowsNotifier::new(&config.notification.app_id, http_action_tx));

    // The daemon is I/O bound (long-lived subscription streams plus the
    // occasional attachment download), so a single-threaded tokio runtime on
    // one dedicated background thread is enough and avoids extra worker stacks.
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<Command>();
    let cancel = CancellationToken::new();

    state.load_history();
    state.load_cursors();

    let daemon = Daemon {
        state: state.clone(),
        notifier: notifier.clone(),
        cmd_rx,
        http_action_rx,
        cancel: cancel.clone(),
    };
    let rt_state = state.clone();
    let rt_cancel = cancel.clone();
    let rt_cmd_tx = cmd_tx.clone();
    let is_gui = !options.no_gui;
    let rt_thread = std::thread::Builder::new()
        .name("ntfy-rt".to_string())
        .stack_size(1024 * 1024)
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .max_blocking_threads(4)
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    error!("创建 tokio 运行时失败: {e}");
                    return;
                }
            };
            runtime.block_on(async move {
                let history_state = rt_state.clone();
                let history_cancel = rt_cancel.clone();
                let history_task = tokio::spawn(async move {
                    let mut ticker = tokio::time::interval(Duration::from_secs(30));
                    loop {
                        tokio::select! {
                            _ = history_cancel.cancelled() => break,
                            _ = ticker.tick() => {
                                let (hist_dirty, cur_dirty) = history_state.take_dirty();
                                if hist_dirty {
                                    history_state.save_history();
                                }
                                if cur_dirty {
                                    history_state.save_cursors();
                                }
                            }
                        }
                    }
                });
                let ipc_task = instance_listener.map(|listener| {
                    tokio::spawn(serve_instance_ipc(
                        listener,
                        is_gui,
                        rt_state,
                        rt_cmd_tx,
                        rt_cancel,
                    ))
                });
                daemon.run().await;
                let _ = history_task.await;
                if let Some(t) = ipc_task {
                    t.abort();
                    let _ = t.await;
                }
            });
        })
        .context("启动后台运行时线程失败")?;

    let wait_ctrl_c = || {
        if let Ok(rt) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            rt.block_on(async {
                let _ = tokio::signal::ctrl_c().await;
            });
        }
    };

    if options.no_gui {
        info!("{}", crate::i18n::tr("以无界面模式运行"));
        #[cfg(windows)]
        {
            if let Err(e) = tray::run_headless(cmd_tx.clone(), state.clone()) {
                let err = format!("{e:#}");
                error!(
                    "{}",
                    crate::i18n::tr_args(
                        "托盘模式启动失败，回退到无界面运行（Ctrl-C 退出）: {err}",
                        &[("err", err.as_str())]
                    )
                );
                wait_ctrl_c();
            }
        }
        #[cfg(not(windows))]
        {
            info!("{}", crate::i18n::tr("按 Ctrl-C 退出"));
            wait_ctrl_c();
        }
    } else {
        info!("{}", crate::i18n::tr("启动图形界面"));
        if let Err(e) = gui::run(state.clone(), cmd_tx.clone(), config.clone(), options.minimized) {
            let err = format!("{e:#}");
            error!(
                "{}",
                crate::i18n::tr_args("图形界面退出: {err}", &[("err", err.as_str())])
            );
        }
    }

    let _ = cmd_tx.send(Command::Shutdown);
    cancel.cancel();
    std::thread::sleep(Duration::from_millis(300));
    state.save_history();
    state.save_cursors();
    let _ = rt_thread;

    info!("{}", crate::i18n::tr("已退出"));
    Ok(())
}
