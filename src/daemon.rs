//! Background daemon: subscription lifecycle, reconnection and forwarding of
//! ntfy messages to Windows toast notifications.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use crate::config::{Config, Transport};
use crate::models::NtfyMessage;
use crate::ntfy_client::NtfyClient;
use crate::state::{Command, ConnectionStatus, HistoryEntry, SharedState};
use crate::windows_notifier::{ToastAction, ToastContent, WindowsNotifier};

/// Upper bound on the decoded image dimensions. The image is downscaled to
/// 512 px anyway, so a larger source is unnecessary; this stops a small but
/// highly compressible image from expanding to hundreds of MB in memory.
const MAX_IMAGE_DIM: u32 = 8192;

pub struct Daemon {
    pub state: SharedState,
    pub notifier: Arc<WindowsNotifier>,
    pub cmd_rx: mpsc::UnboundedReceiver<Command>,
    pub cancel: CancellationToken,
}

impl Daemon {
    pub async fn run(mut self) {
        let mut config = Arc::new(self.state.lock().config.clone());

        'outer: loop {
            let cancel = self.cancel.child_token();

            let client = match NtfyClient::new(&config) {
                Ok(client) => client,
                Err(e) => {
                    let err = format!("{e:#}");
                    error!(
                        "{}",
                        crate::i18n::tr_args("创建 ntfy 客户端失败: {err}", &[("err", err.as_str())])
                    );
                    let err = format!("{e:#}");
                    self.state.set_status(
                        ConnectionStatus::Error,
                        crate::i18n::tr_args("客户端错误: {err}", &[("err", err.as_str())]),
                    );
                    self.state.set_error(format!("{e:#}"));
                    tokio::select! {
                        _ = self.cancel.cancelled() => break 'outer,
                        _ = tokio::time::sleep(Duration::from_secs(5)) => continue 'outer,
                    }
                }
            };

            let state = self.state.clone();
            let notifier = self.notifier.clone();
            let http = client.http().clone();
            let stream_http = http.clone();
            let topics = config.topics.clone();
            let cfg = config.clone();
            let stream_cancel = cancel.clone();

            let task = tokio::spawn(async move {
                stream_loop(state, notifier, client, cfg, topics, stream_cancel, stream_http).await;
            });

            loop {
                tokio::select! {
                    _ = self.cancel.cancelled() => {
                        info!("{}", crate::i18n::tr("守护进程退出"));
                        cancel.cancel();
                        task.abort();
                        let _ = task.await;
                        break 'outer;
                    }
                    maybe = self.cmd_rx.recv() => {
                        match maybe {
                            Some(Command::Reconnect) => {
                                info!("{}", crate::i18n::tr("收到手动重连请求"));
                                cancel.cancel();
                                task.abort();
                                let _ = task.await;
                                continue 'outer;
                            }
                            Some(Command::UpdateConfig(new_config)) => {
                                info!("{}", crate::i18n::tr("配置已更新，正在重新连接"));
                                config = Arc::from(new_config);
                                self.state.lock().config = (*config).clone();
                                cancel.cancel();
                                task.abort();
                                let _ = task.await;
                                continue 'outer;
                            }
                            Some(Command::TestNotification) => {
                                let message = test_message(&config);
                                let state = self.state.clone();
                                let notifier = self.notifier.clone();
                                let http = http.clone();
                                let cfg = config.clone();
                                tokio::spawn(async move {
                                    handle_message(state, notifier, &cfg, &http, message).await;
                                });
                            }
                            Some(Command::Shutdown) | None => {
                                info!("{}", crate::i18n::tr("收到退出指令"));
                                cancel.cancel();
                                task.abort();
                                let _ = task.await;
                                break 'outer;
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Maintain a single stream with exponential backoff and automatic reconnection.
///
/// The backoff is only reset once the stream actually delivered data (a message
/// or a keepalive). If a connection is accepted and then closed without any
/// payload (for example by a proxy or a mis-configured server), the failure
/// counter grows and the delay increases until `retry_max_attempts` is reached.
async fn stream_loop(
    state: SharedState,
    notifier: Arc<WindowsNotifier>,
    client: NtfyClient,
    config: Arc<Config>,
    topics: Vec<String>,
    cancel: CancellationToken,
    http: reqwest::Client,
) {
    let initial = Duration::from_secs(config.connection.retry_initial_secs.max(1));
    let max = Duration::from_secs(
        config
            .connection
            .retry_max_secs
            .max(config.connection.retry_initial_secs.max(1)),
    );
    let max_attempts = config.connection.retry_max_attempts;
    let mut backoff = initial;
    let mut consecutive: u32 = 0;

    // `auto` tries JSON stream, then SSE, then WebSocket, then polling.
    let mut transport = match config.connection.transport {
        Transport::Json => Transport::Json,
        Transport::Sse => Transport::Sse,
        Transport::Ws => Transport::Ws,
        Transport::Poll => Transport::Poll,
        Transport::Auto => Transport::Json,
    };
    let mut tried_sse = matches!(
        config.connection.transport,
        Transport::Sse | Transport::Ws | Transport::Poll
    );
    let mut tried_ws = matches!(config.connection.transport, Transport::Ws | Transport::Poll);
    let mut tried_poll = matches!(config.connection.transport, Transport::Poll);

    loop {
        if cancel.is_cancelled() {
            break;
        }

        if transport == Transport::Poll {
            poll_loop(
                state.clone(),
                notifier.clone(),
                &client,
                config.clone(),
                topics.clone(),
                cancel.clone(),
                http.clone(),
            )
            .await;
            return;
        }

        if topics.is_empty() {
            state.set_status(
                ConnectionStatus::Disconnected,
                crate::i18n::tr("尚未配置订阅主题"),
            );
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = tokio::time::sleep(Duration::from_secs(3600)) => continue,
            }
        }

        state.set_status(
            ConnectionStatus::Connecting,
            crate::i18n::tr("正在连接 ntfy..."),
        );

        let received = Arc::new(AtomicBool::new(false));
        let received_handler = received.clone();
        let open_state = state.clone();

        let msg_state = state.clone();
        let msg_notifier = notifier.clone();
        let msg_config = config.clone();
        let msg_http = http.clone();

        let on_open = move || {
            open_state.set_status(
                ConnectionStatus::Connected,
                crate::i18n::tr("已连接，等待通知"),
            );
        };
        let handler = move |message: NtfyMessage| {
            // `open` is only the handshake; require real traffic (a message or a
            // keepalive) before treating the connection as healthy.
            if message.event != "open" {
                received_handler.store(true, Ordering::SeqCst);
            }
            let state = msg_state.clone();
            let notifier = msg_notifier.clone();
            let config = msg_config.clone();
            let http = msg_http.clone();
            async move {
                handle_message(state, notifier, &config, &http, message).await;
            }
        };

        let result = if transport == Transport::Ws {
            client.run_ws(&topics, &cancel, on_open, handler).await
        } else {
            client
                .run_stream(&topics, transport, &cancel, on_open, handler)
                .await
        };

        if cancel.is_cancelled() {
            break;
        }

        let had_data = received.load(Ordering::SeqCst);
        if had_data {
            consecutive = 0;
            state.record_success();
        } else {
            consecutive = consecutive.saturating_add(1);
        }

        match &result {
            Ok(()) => {
                if had_data {
                    warn!("{}", crate::i18n::tr("与 ntfy 的连接已关闭，将自动重连"));
                } else {
                    let n = consecutive.to_string();
                    warn!(
                        "{}",
                        crate::i18n::tr_args(
                            "与 ntfy 的连接被立即关闭（连续失败 {n} 次）",
                            &[("n", n.as_str())]
                        )
                    );
                    let n = consecutive.to_string();
                    state.record_failure(crate::i18n::tr_args(
                        "连接被立即关闭（连续失败 {n} 次）",
                        &[("n", n.as_str())],
                    ));
                }
            }
            Err(e) => {
                let n = consecutive.to_string();
                let err = format!("{e:#}");
                error!(
                    "{}",
                    crate::i18n::tr_args(
                        "订阅出错（连续失败 {n} 次）: {err}",
                        &[("n", n.as_str()), ("err", err.as_str())]
                    )
                );
                state.record_failure(format!("{e:#}"));
            }
        }

        state.inc_reconnect();

        if !had_data && config.connection.transport == Transport::Auto {
            if !tried_sse {
                tried_sse = true;
                transport = Transport::Sse;
                info!("{}", crate::i18n::tr("JSON 流被立即关闭，改用 SSE 端点重试"));
            } else if !tried_ws {
                tried_ws = true;
                transport = Transport::Ws;
                info!("{}", crate::i18n::tr("SSE 也被关闭，改用 WebSocket 重试"));
            } else if !tried_poll {
                tried_poll = true;
                transport = Transport::Poll;
                info!("{}", crate::i18n::tr("WebSocket 也被关闭，改用轮询模式"));
            }
        }

        if max_attempts > 0 && consecutive >= max_attempts {
            let n = consecutive.to_string();
            let msg = crate::i18n::tr_args(
                "已连续失败 {n} 次，停止自动重试；请检查网络或配置后手动重连",
                &[("n", n.as_str())],
            );
            warn!("{msg}");
            state.set_status(ConnectionStatus::Error, msg);
            return;
        }

        let wait = if had_data { initial } else { backoff };
        if had_data {
            backoff = initial;
        } else {
            backoff = (backoff * 2).min(max);
        }
        let n = wait.as_secs().to_string();
        let c = consecutive.to_string();
        state.set_status(
            ConnectionStatus::Disconnected,
            crate::i18n::tr_args("{n} 秒后重连（连续失败 {c} 次）", &[("n", n.as_str()), ("c", c.as_str())]),
        );
        let n = wait.as_secs().to_string();
        debug!(
            "{}",
            crate::i18n::tr_args("{n} 秒后重新连接", &[("n", n.as_str())])
        );

        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = tokio::time::sleep(wait) => {}
        }
    }
}

/// Poll the server periodically. Used when streaming is not available.
async fn poll_loop(
    state: SharedState,
    notifier: Arc<WindowsNotifier>,
    client: &NtfyClient,
    config: Arc<Config>,
    topics: Vec<String>,
    cancel: CancellationToken,
    http: reqwest::Client,
) {
    let interval = Duration::from_secs(config.connection.poll_interval_secs.max(1));
    let mut since = chrono::Utc::now().timestamp();

    loop {
        if cancel.is_cancelled() {
            break;
        }
        if topics.is_empty() {
            state.set_status(
                ConnectionStatus::Disconnected,
                crate::i18n::tr("尚未配置订阅主题"),
            );
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = tokio::time::sleep(Duration::from_secs(3600)) => continue,
            }
        }

        let interval_secs = interval.as_secs().to_string();
        state.set_status(
            ConnectionStatus::Connecting,
            crate::i18n::tr_args(
                "正在轮询 ntfy（每 {n} 秒）...",
                &[("n", interval_secs.as_str())],
            ),
        );

        let st = state.clone();
        let nt = notifier.clone();
        let cfg = config.clone();
        let dl = http.clone();
        let result = client
            .poll(&topics, since, &cancel, move |message: NtfyMessage| {
                let st = st.clone();
                let nt = nt.clone();
                let cfg = cfg.clone();
                let dl = dl.clone();
                async move {
                    handle_message(st, nt, &cfg, &dl, message).await;
                }
            })
            .await;

        match result {
            Ok(newest) => {
                if newest > since {
                    since = newest;
                }
                state.record_success();
                state.set_status(
                    ConnectionStatus::Connected,
                    crate::i18n::tr_args("轮询中（每 {n} 秒）", &[("n", interval_secs.as_str())]),
                );
            }
            Err(e) => {
                let err = format!("{e:#}");
                error!(
                    "{}",
                    crate::i18n::tr_args("轮询出错: {err}", &[("err", err.as_str())])
                );
                state.record_failure(format!("{e:#}"));
                let err = e.to_string();
                state.set_status(
                    ConnectionStatus::Error,
                    crate::i18n::tr_args("轮询出错: {err}", &[("err", err.as_str())]),
                );
            }
        }

        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = tokio::time::sleep(interval) => {}
        }
    }
}

/// Filter, persist and forward a single message.
async fn handle_message(
    state: SharedState,
    notifier: Arc<WindowsNotifier>,
    config: &Config,
    http: &reqwest::Client,
    message: NtfyMessage,
) {
    if !message.is_message() || message.topic.is_empty() {
        return;
    }
    if config.notification.ignored().iter().any(|t| t == &message.topic) {
        debug!(
            "{}",
            crate::i18n::tr_args("忽略主题 {topic} 的消息", &[("topic", message.topic.as_str())])
        );
        return;
    }

    let n = &config.notification;

    info!(
        topic = %message.topic,
        id = %message.id,
        priority = message.priority(),
        "{}",
        crate::i18n::tr("收到 ntfy 通知")
    );

    let attachment = message.attachment.as_deref();
    let url = attachment
        .and_then(|a| a.url.as_deref())
        .filter(|u| !u.is_empty());
    let is_image = attachment.map(|a| a.is_image()).unwrap_or(false);

    let mut saved_image: Option<PathBuf> = None;
    let mut saved_file: Option<PathBuf> = None;

    if let Some(url) = url {
        if is_image {
            // Images are normalised and written straight into the images folder
            // (used as the toast hero image and/or kept as an archive).
            if n.save_images || (n.enabled && n.show_attachments) {
                let stem = attachment_stem(&message);
                saved_image =
                    fetch_image(http, &n.image_dir_path(), url, n.max_image_mb, &stem).await;
            }
        } else if n.save_files {
            // Non-image attachments are stored verbatim in the files folder.
            let name = attachment_file_name(&message);
            saved_file = fetch_file(http, &n.files_dir_path(), url, n.max_file_mb, &name).await;
        }
    }

    state.add_history(HistoryEntry::from_message(
        &message,
        saved_image.as_deref(),
        saved_file.as_deref(),
    ));

    if !n.enabled {
        return;
    }
    if message.priority() < n.min_priority {
        return;
    }

    let content = build_toast(config, http, &message, saved_image).await;
    match notifier.show(content) {
        Ok(()) => state.inc_shown(),
        Err(e) => {
            let err = format!("{e:#}");
            warn!(
                "{}",
                crate::i18n::tr_args("发送 Windows 通知失败: {err}", &[("err", err.as_str())])
            );
            state.set_error(format!("toast: {e:#}"));
        }
    }
}

/// Turn a message into toast content. The hero image is passed in already
/// downloaded (see `handle_message`); the icon is downloaded here.
async fn build_toast(
    config: &Config,
    http: &reqwest::Client,
    message: &NtfyMessage,
    hero_image: Option<PathBuf>,
) -> ToastContent {
    let priority = message.priority();
    let n = &config.notification;

    let silent = !n.sound || priority <= 1;
    // Sticky scenarios keep the toast on screen until the user handles it.
    // `alarm` additionally loops the sound, so fall back to `reminder` when
    // notifications are silent.
    let scenario = if n.sticky_min_priority >= 1 && priority >= n.sticky_min_priority {
        let requested = n.sticky_scenario.trim().to_ascii_lowercase();
        if requested == "alarm" && !silent {
            Some("alarm".to_string())
        } else {
            Some("reminder".to_string())
        }
    } else {
        None
    };

    let mut content = ToastContent {
        priority,
        silent,
        long_duration: priority >= 4,
        scenario,
        ..Default::default()
    };

    let emoji = crate::emoji::for_tags(&message.tags);
    let title = message.display_title();
    content.title = Some(if emoji.is_empty() {
        title
    } else {
        format!("{emoji} {title}")
    });

    let mut body = message.text();

    if let Some(attachment) = &message.attachment {
        let mime = format!("{:?}", attachment.mime);
        debug!(
            "{}",
            crate::i18n::tr_args(
                "通知附件: name={name} type={mime} is_image={image}",
                &[
                    ("name", attachment.name.as_str()),
                    ("mime", mime.as_str()),
                    ("image", if attachment.is_image() { "true" } else { "false" }),
                ]
            )
        );
        if attachment.is_image() && n.show_attachments {
            content.hero_image = hero_image;
        }
        if content.hero_image.is_none() && !attachment.name.is_empty() {
            if !body.is_empty() {
                body.push('\n');
            }
            body.push_str(&format!("📎 {}", attachment.name));
        }
    }

    if !message.tags.is_empty() {
        let tags = message
            .tags
            .iter()
            .map(|t| format!("#{t}"))
            .collect::<Vec<_>>()
            .join(" ");
        if !body.is_empty() {
            body.push('\n');
        }
        body.push_str(&tags);
    }
    content.body = body;

    if n.download_images {
        if let Some(icon) = message.icon.as_deref() {
            if !icon.is_empty() {
                let icon_dir = n.image_dir_path().join("icons");
                if let Some(path) = fetch_icon(http, &icon_dir, icon, n.max_image_mb).await {
                    content.app_logo = Some(path);
                }
            }
        }
    }
    if content.app_logo.is_none() && !n.app_icon.is_empty() {
        let path = PathBuf::from(&n.app_icon);
        if path.exists() {
            content.app_logo = Some(path);
        }
    }

    if let Some(click) = message.click.as_deref() {
        if !click.is_empty() {
            content.click_url = Some(click.to_string());
        }
    }

    for action in &message.actions {
        // Windows has no equivalent for Android broadcast intents, so only
        // `view` actions (open a URL) are forwarded.
        if action.action == "view" {
            if let Some(url) = action.url.as_deref() {
                if !url.is_empty() {
                    content.actions.push(ToastAction {
                        label: if action.label.is_empty() {
                            crate::i18n::tr("打开").to_string()
                        } else {
                            action.label.clone()
                        },
                        url: url.to_string(),
                    });
                }
            }
        }
    }

    content
}

/// Download an image, normalise it and write it into `dir` using `name_stem`
/// as the file name (the extension is derived from the encoded format).
/// Returns `None` on any failure so that a missing preview never blocks the
/// notification itself.
///
/// The image is decoded and re-encoded (PNG for transparent images, JPEG
/// otherwise) and downscaled so that Windows Toast always accepts it,
/// regardless of the source format or size.
async fn fetch_image(
    http: &reqwest::Client,
    dir: &Path,
    url: &str,
    max_mb: u64,
    name_stem: &str,
) -> Option<PathBuf> {
    let response = match http.get(url).send().await {
        Ok(r) => r,
        Err(e) => {
            let err = e.to_string();
            warn!(
                "{}",
                crate::i18n::tr_args("下载图片失败 {url}: {err}", &[("url", url), ("err", err.as_str())])
            );
            return None;
        }
    };
    if !response.status().is_success() {
        let status = response.status().to_string();
        warn!(
            "{}",
            crate::i18n::tr_args(
                "下载图片失败 {url}: HTTP {status}",
                &[("url", url), ("status", status.as_str())]
            )
        );
        return None;
    }

    let limit = max_mb.max(1) * 1024 * 1024;
    if let Some(len) = response.content_length() {
        if len > limit {
            let len = len.to_string();
            let limit = limit.to_string();
            warn!(
                "{}",
                crate::i18n::tr_args(
                    "图片超过大小限制（{len} > {limit} 字节），跳过: {url}",
                    &[("len", len.as_str()), ("limit", limit.as_str()), ("url", url)]
                )
            );
            return None;
        }
    }

    let mut bytes = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = match chunk {
            Ok(c) => c,
            Err(e) => {
                let err = e.to_string();
                warn!(
                    "{}",
                    crate::i18n::tr_args(
                        "读取图片数据失败 {url}: {err}",
                        &[("url", url), ("err", err.as_str())]
                    )
                );
                return None;
            }
        };
        if (bytes.len() + chunk.len()) as u64 > limit {
            warn!(
                "{}",
                crate::i18n::tr_args("图片超过大小限制，跳过: {url}", &[("url", url)])
            );
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }

    // Decode, downscale (<= 512 px) and re-encode via native Windows WIC on a
    // blocking thread so the async stream is never stalled and intermediate
    // buffers are dropped immediately.
    let (out, ext) = match tokio::task::spawn_blocking(move || transcode_image(bytes)).await {
        Ok(Ok(pair)) => pair,
        Ok(Err(e)) => {
            let err = format!("{e:#}");
            warn!(
                "{}",
                crate::i18n::tr_args("无法解析图片 {url}: {err}", &[("url", url), ("err", err.as_str())])
            );
            return None;
        }
        Err(e) => {
            let err = e.to_string();
            warn!(
                "{}",
                crate::i18n::tr_args("无法解析图片 {url}: {err}", &[("url", url), ("err", err.as_str())])
            );
            return None;
        }
    };

    if let Err(e) = tokio::fs::create_dir_all(dir).await {
        let err = e.to_string();
        let dir_str = dir.display().to_string();
        warn!(
            "{}",
            crate::i18n::tr_args(
                "创建图片保存目录失败 {path}: {err}",
                &[("path", dir_str.as_str()), ("err", err.as_str())]
            )
        );
        return None;
    }
    let path = unique_path(dir, &format!("{name_stem}.{ext}"));
    if let Err(e) = tokio::fs::write(&path, &out).await {
        let err = e.to_string();
        let path_str = path.display().to_string();
        warn!(
            "{}",
            crate::i18n::tr_args(
                "保存通知图片失败 {path}: {err}",
                &[("path", path_str.as_str()), ("err", err.as_str())]
            )
        );
        return None;
    }

    let bytes = out.len().to_string();
    let path_string = path.display().to_string();
    info!(
        "{}",
        crate::i18n::tr_args(
            "已保存通知图片（{bytes} 字节）: {path}",
            &[("bytes", bytes.as_str()), ("path", path_string.as_str())]
        )
    );
    Some(path)
}

/// Decode an image, downscale to at most 512 px and encode as PNG (when alpha
/// is present) or JPEG using Windows' native WinRT imaging codec (WIC).
#[cfg(windows)]
fn transcode_image(input: Vec<u8>) -> anyhow::Result<(Vec<u8>, &'static str)> {
    use windows::Graphics::Imaging::{
        BitmapAlphaMode, BitmapDecoder, BitmapEncoder, BitmapInterpolationMode, BitmapPixelFormat,
        BitmapTransform, ColorManagementMode, ExifOrientationMode,
    };
    use windows::Storage::Streams::{DataReader, DataWriter, InMemoryRandomAccessStream};
    use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};

    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }

    let in_stream = InMemoryRandomAccessStream::new()?;
    let writer = DataWriter::CreateDataWriter(&in_stream)?;
    writer.WriteBytes(&input)?;
    writer.StoreAsync()?.get()?;
    writer.FlushAsync()?.get()?;
    let _ = writer.DetachStream();
    drop(input);
    in_stream.Seek(0)?;

    let decoder = BitmapDecoder::CreateAsync(&in_stream)?.get()?;
    let raw_w = decoder.PixelWidth()?;
    let raw_h = decoder.PixelHeight()?;
    if raw_w == 0 || raw_h == 0 || raw_w > MAX_IMAGE_DIM || raw_h > MAX_IMAGE_DIM {
        anyhow::bail!("图片尺寸超出限制: {raw_w}x{raw_h}");
    }
    let orig_w = decoder.OrientedPixelWidth()?;
    let orig_h = decoder.OrientedPixelHeight()?;

    const MAX_DIM: u32 = 512;
    let (dst_w, dst_h) = if orig_w > MAX_DIM || orig_h > MAX_DIM {
        if orig_w >= orig_h {
            (
                MAX_DIM,
                ((orig_h as u64 * MAX_DIM as u64) / orig_w as u64).max(1) as u32,
            )
        } else {
            (
                ((orig_w as u64 * MAX_DIM as u64) / orig_h as u64).max(1) as u32,
                MAX_DIM,
            )
        }
    } else {
        (orig_w, orig_h)
    };

    let has_alpha = decoder.BitmapAlphaMode()? != BitmapAlphaMode::Ignore;

    let transform = BitmapTransform::new()?;
    if dst_w != orig_w || dst_h != orig_h {
        transform.SetScaledWidth(dst_w)?;
        transform.SetScaledHeight(dst_h)?;
        transform.SetInterpolationMode(BitmapInterpolationMode::Fant)?;
    }

    let bitmap = decoder
        .GetSoftwareBitmapTransformedAsync(
            BitmapPixelFormat::Bgra8,
            if has_alpha {
                BitmapAlphaMode::Straight
            } else {
                BitmapAlphaMode::Ignore
            },
            &transform,
            ExifOrientationMode::RespectExifOrientation,
            ColorManagementMode::ColorManageToSRgb,
        )?
        .get()?;
    drop(decoder);
    drop(in_stream);

    let out_stream = InMemoryRandomAccessStream::new()?;
    let (encoder_id, ext) = if has_alpha {
        (BitmapEncoder::PngEncoderId()?, "png")
    } else {
        (BitmapEncoder::JpegEncoderId()?, "jpg")
    };
    let encoder = BitmapEncoder::CreateAsync(encoder_id, &out_stream)?.get()?;
    encoder.SetSoftwareBitmap(&bitmap)?;
    encoder.FlushAsync()?.get()?;
    drop(bitmap);

    let size = out_stream.Size()? as usize;
    out_stream.Seek(0)?;
    let reader = DataReader::CreateDataReader(&out_stream)?;
    reader.LoadAsync(size as u32)?.get()?;
    let mut out = vec![0u8; size];
    reader.ReadBytes(&mut out)?;
    let _ = reader.DetachStream();

    Ok((out, ext))
}

#[cfg(not(windows))]
fn transcode_image(_input: Vec<u8>) -> anyhow::Result<(Vec<u8>, &'static str)> {
    anyhow::bail!("图片转码仅支持 Windows")
}

/// Download a non-image attachment by streaming directly to disk (constant RAM).
async fn fetch_file(
    http: &reqwest::Client,
    dir: &Path,
    url: &str,
    max_mb: u64,
    file_name: &str,
) -> Option<PathBuf> {
    let response = match http.get(url).send().await {
        Ok(r) => r,
        Err(e) => {
            let err = e.to_string();
            warn!(
                "{}",
                crate::i18n::tr_args(
                    "下载文件失败 {url}: {err}",
                    &[("url", url), ("err", err.as_str())]
                )
            );
            return None;
        }
    };
    if !response.status().is_success() {
        let status = response.status().to_string();
        warn!(
            "{}",
            crate::i18n::tr_args(
                "下载文件失败 {url}: HTTP {status}",
                &[("url", url), ("status", status.as_str())]
            )
        );
        return None;
    }

    let limit = max_mb.max(1) * 1024 * 1024;
    if let Some(len) = response.content_length() {
        if len > limit {
            let len = len.to_string();
            let limit = limit.to_string();
            warn!(
                "{}",
                crate::i18n::tr_args(
                    "文件超过大小限制（{len} > {limit} 字节），跳过: {url}",
                    &[("len", len.as_str()), ("limit", limit.as_str()), ("url", url)]
                )
            );
            return None;
        }
    }

    if let Err(e) = tokio::fs::create_dir_all(dir).await {
        let err = e.to_string();
        let dir_str = dir.display().to_string();
        warn!(
            "{}",
            crate::i18n::tr_args(
                "创建文件保存目录失败 {path}: {err}",
                &[("path", dir_str.as_str()), ("err", err.as_str())]
            )
        );
        return None;
    }

    let path = unique_path(dir, file_name);
    let mut file = match tokio::fs::File::create(&path).await {
        Ok(f) => f,
        Err(e) => {
            let err = e.to_string();
            let path_str = path.display().to_string();
            warn!(
                "{}",
                crate::i18n::tr_args(
                    "保存附件文件失败 {path}: {err}",
                    &[("path", path_str.as_str()), ("err", err.as_str())]
                )
            );
            return None;
        }
    };

    let mut total: u64 = 0;
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = match chunk {
            Ok(c) => c,
            Err(e) => {
                drop(file);
                let _ = tokio::fs::remove_file(&path).await;
                let err = e.to_string();
                warn!(
                    "{}",
                    crate::i18n::tr_args(
                        "读取文件数据失败 {url}: {err}",
                        &[("url", url), ("err", err.as_str())]
                    )
                );
                return None;
            }
        };
        total = total.saturating_add(chunk.len() as u64);
        if total > limit {
            drop(file);
            let _ = tokio::fs::remove_file(&path).await;
            let len = total.to_string();
            let limit = limit.to_string();
            warn!(
                "{}",
                crate::i18n::tr_args(
                    "文件超过大小限制（{len} > {limit} 字节），跳过: {url}",
                    &[("len", len.as_str()), ("limit", limit.as_str()), ("url", url)]
                )
            );
            return None;
        }
        if let Err(e) = file.write_all(&chunk).await {
            drop(file);
            let _ = tokio::fs::remove_file(&path).await;
            let err = e.to_string();
            let path_str = path.display().to_string();
            warn!(
                "{}",
                crate::i18n::tr_args(
                    "保存附件文件失败 {path}: {err}",
                    &[("path", path_str.as_str()), ("err", err.as_str())]
                )
            );
            return None;
        }
    }
    if let Err(e) = file.flush().await {
        drop(file);
        let _ = tokio::fs::remove_file(&path).await;
        let err = e.to_string();
        let path_str = path.display().to_string();
        warn!(
            "{}",
            crate::i18n::tr_args(
                "保存附件文件失败 {path}: {err}",
                &[("path", path_str.as_str()), ("err", err.as_str())]
            )
        );
        return None;
    }

    let size = total.to_string();
    let path_str = path.display().to_string();
    info!(
        "{}",
        crate::i18n::tr_args(
            "已保存附件文件（{bytes} 字节）: {path}",
            &[("bytes", size.as_str()), ("path", path_str.as_str())]
        )
    );
    Some(path)
}

/// Fetch (and cache) a small icon used as the toast logo. Icons live in `dir`
/// under a stable hash name, so repeated messages reuse the same file.
async fn fetch_icon(
    http: &reqwest::Client,
    dir: &Path,
    url: &str,
    max_mb: u64,
) -> Option<PathBuf> {
    use std::hash::{Hash, Hasher};

    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    url.hash(&mut hasher);
    let stem = format!("icon-{:016x}", hasher.finish());
    if let Some(existing) = find_by_stem(dir, &stem) {
        return Some(existing);
    }
    fetch_image(http, dir, url, max_mb, &stem).await
}

/// Find an existing file in `dir` whose file stem equals `stem`.
fn find_by_stem(dir: &Path, stem: &str) -> Option<PathBuf> {
    let entries = std::fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.file_stem().and_then(|s| s.to_str()) == Some(stem) {
            return Some(path);
        }
    }
    None
}

/// Descriptive file stem for an attachment: `YYYYmmdd-HHMMSS_topic_name`.
fn attachment_stem(message: &NtfyMessage) -> String {
    let timestamp = message.received_at().format("%Y%m%d-%H%M%S");
    let topic = sanitize_component(&message.topic);
    let stem = message
        .attachment
        .as_ref()
        .map(|a| a.name.as_str())
        .map(|name| {
            Path::new(name)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("")
        })
        .map(sanitize_component)
        .unwrap_or_default();
    if stem.is_empty() {
        format!("{timestamp}_{topic}")
    } else {
        format!("{timestamp}_{topic}_{stem}")
    }
}

/// Descriptive file name (with the original extension) for a non-image file.
fn attachment_file_name(message: &NtfyMessage) -> String {
    let stem = attachment_stem(message);
    let ext = message
        .attachment
        .as_ref()
        .map(|a| a.name.as_str())
        .map(|name| {
            Path::new(name)
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
        })
        .map(sanitize_component)
        .unwrap_or_default();
    if ext.is_empty() {
        stem
    } else {
        format!("{stem}.{ext}")
    }
}

/// Make a string safe to use as a single Windows file name component.
fn sanitize_component(input: &str) -> String {
    let mut out: String = input
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') {
                '_'
            } else {
                c
            }
        })
        .collect();
    out = out.trim().trim_matches('.').to_string();
    if out.chars().count() > 60 {
        out = out.chars().take(60).collect();
    }
    out
}

/// Return a path inside `dir` that does not exist yet.
fn unique_path(dir: &Path, file_name: &str) -> PathBuf {
    let first = dir.join(file_name);
    if !first.exists() {
        return first;
    }
    let path = Path::new(file_name);
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("file");
    match path.extension().and_then(|e| e.to_str()) {
        Some(ext) => {
            for i in 1..10_000 {
                let candidate = dir.join(format!("{stem}-{i}.{ext}"));
                if !candidate.exists() {
                    return candidate;
                }
            }
            dir.join(format!(
                "{stem}-{}.{ext}",
                chrono::Utc::now().timestamp_millis()
            ))
        }
        None => {
            for i in 1..10_000 {
                let candidate = dir.join(format!("{stem}-{i}"));
                if !candidate.exists() {
                    return candidate;
                }
            }
            dir.join(format!("{stem}-{}", chrono::Utc::now().timestamp_millis()))
        }
    }
}

fn test_message(config: &Config) -> NtfyMessage {
    NtfyMessage {
        id: format!("test-{}", chrono::Utc::now().timestamp_millis()),
        time: chrono::Utc::now().timestamp(),
        event: "message".to_string(),
        topic: config
            .topics
            .first()
            .cloned()
            .unwrap_or_else(|| "test".to_string()),
        title: Some("ntfy-windows 测试通知".to_string()),
        message: Some("如果你能看到这条 Windows 通知，说明通知转发链路工作正常。".to_string()),
        priority: Some(4),
        tags: vec!["test_tube".to_string(), "bell".to_string()],
        ..Default::default()
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    fn make_bmp_24(w: u32, h: u32) -> Vec<u8> {
        let row_stride = (w * 3 + 3) & !3;
        let pixel_bytes = row_stride * h;
        let file_size = 54 + pixel_bytes;
        let mut buf = Vec::with_capacity(file_size as usize);
        buf.extend_from_slice(b"BM");
        buf.extend_from_slice(&file_size.to_le_bytes());
        buf.extend_from_slice(&[0u8; 4]);
        buf.extend_from_slice(&54u32.to_le_bytes());
        buf.extend_from_slice(&40u32.to_le_bytes());
        buf.extend_from_slice(&(w as i32).to_le_bytes());
        buf.extend_from_slice(&(h as i32).to_le_bytes());
        buf.extend_from_slice(&1u16.to_le_bytes());
        buf.extend_from_slice(&24u16.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&pixel_bytes.to_le_bytes());
        buf.extend_from_slice(&2835i32.to_le_bytes());
        buf.extend_from_slice(&2835i32.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.resize(file_size as usize, 0x80);
        buf
    }

    #[test]
    fn wic_transcode_downscales_opaque_image_to_jpeg() {
        let bmp = make_bmp_24(600, 300);
        let (out, ext) = transcode_image(bmp).expect("WIC transcode should succeed");
        assert_eq!(ext, "jpg");
        assert!(out.len() > 100);
        assert_eq!(&out[..2], &[0xFF, 0xD8]); // JPEG SOI marker
    }

    #[test]
    fn wic_transcode_preserves_alpha_png() {
        // Minimal valid 1x1 RGBA PNG.
        let png: Vec<u8> = vec![
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x1F, 0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0B, 0x49, 0x44, 0x41, 0x54, 0x78,
            0x9C, 0x63, 0x60, 0x00, 0x02, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4,
            0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ];
        let (out, ext) = transcode_image(png).expect("WIC PNG transcode should succeed");
        assert_eq!(ext, "png");
        assert_eq!(&out[..8], b"\x89PNG\r\n\x1a\n");
    }

    #[test]
    fn wic_transcode_handles_transparent_gif() {
        // Minimal 1x1 transparent GIF89a.
        let gif: Vec<u8> = vec![
            0x47, 0x49, 0x46, 0x38, 0x39, 0x61, 0x01, 0x00, 0x01, 0x00, 0x80, 0x00, 0x00, 0x00,
            0x00, 0x00, 0xFF, 0xFF, 0xFF, 0x21, 0xF9, 0x04, 0x01, 0x00, 0x00, 0x00, 0x00, 0x2C,
            0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x02, 0x02, 0x44, 0x01, 0x00,
            0x3B,
        ];
        let (out, ext) = transcode_image(gif).expect("WIC GIF transcode should succeed");
        assert!(matches!(ext, "png" | "jpg"));
        assert!(!out.is_empty());
    }
}
