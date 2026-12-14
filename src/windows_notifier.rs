//! Windows toast notification backend.
//!
//! The notification is rendered through the WinRT toast APIs. Because WinRT
//! requires COM to be initialized and `ToastNotification` objects are not
//! guaranteed to be agile, all WinRT work happens on a dedicated thread that is
//! initialized as an MTA. The async part of the application only builds an XML
//! payload and pushes it into a channel.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::Result;
use tokio::sync::mpsc;

/// An HTTP request bound to a toast action button (`action == "http"`).
#[derive(Debug, Clone)]
pub struct HttpActionSpec {
    pub label: String,
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<String>,
    pub insecure_tls: bool,
}

/// Action behavior attached to a toast button.
#[derive(Debug, Clone)]
pub enum ToastActionKind {
    /// Open a URL with the OS protocol handler (`activationType="protocol"`).
    View { url: String },
    /// Execute an HTTP request in-process when the button is clicked.
    Http(HttpActionSpec),
}

/// A button shown on the toast.
#[derive(Debug, Clone)]
pub struct ToastAction {
    pub label: String,
    pub kind: ToastActionKind,
}

/// Everything required to render one toast notification.
#[derive(Debug, Clone, Default)]
pub struct ToastContent {
    pub title: Option<String>,
    pub body: String,
    pub priority: i32,
    pub silent: bool,
    pub long_duration: bool,
    pub app_logo: Option<PathBuf>,
    pub hero_image: Option<PathBuf>,
    pub inline_images: Vec<PathBuf>,
    /// Optional toast `scenario` attribute (`reminder` / `alarm`), which keeps
    /// the notification on screen until the user handles it.
    pub scenario: Option<String>,
    pub click_url: Option<String>,
    pub actions: Vec<ToastAction>,
}

/// Maximum number of toasts queued for the notifier thread. A burst can never
/// grow memory without bound; excess notifications are dropped and logged.
const TOAST_QUEUE_CAPACITY: usize = 64;

/// Maximum number of HTTP action specs kept in memory for interactive clicks.
const MAX_PENDING_HTTP_ACTIONS: usize = 128;

/// Maximum number of interactive `ToastNotification` COM handles retained on
/// the notifier thread so Action Center clicks still fire `Activated`.
#[cfg(windows)]
const MAX_RETAINED_TOASTS: usize = 32;

#[derive(Default)]
struct PendingHttpActions {
    next_id: u64,
    specs: HashMap<String, HttpActionSpec>,
    order: VecDeque<String>,
}

impl PendingHttpActions {
    fn insert(&mut self, spec: HttpActionSpec) -> String {
        self.next_id = self.next_id.wrapping_add(1);
        let key = format!("http:{}", self.next_id);
        self.specs.insert(key.clone(), spec);
        self.order.push_back(key.clone());
        while self.order.len() > MAX_PENDING_HTTP_ACTIONS {
            if let Some(old) = self.order.pop_front() {
                self.specs.remove(&old);
            }
        }
        key
    }

    fn get(&self, key: &str) -> Option<HttpActionSpec> {
        self.specs.get(key).cloned()
    }
}

struct QueuedToast {
    xml: String,
    has_http_actions: bool,
}

/// Handle used to submit notifications. Cheap to clone and `Send + Sync`.
pub struct WindowsNotifier {
    tx: mpsc::Sender<QueuedToast>,
    pending_http: Arc<Mutex<PendingHttpActions>>,
}

impl WindowsNotifier {
    pub fn new(app_id: &str, http_action_tx: mpsc::UnboundedSender<HttpActionSpec>) -> Self {
        let (tx, mut rx) = mpsc::channel::<QueuedToast>(TOAST_QUEUE_CAPACITY);
        let pending_http = Arc::new(Mutex::new(PendingHttpActions::default()));
        let thread_pending = pending_http.clone();
        let app_id = app_id.to_string();
        std::thread::Builder::new()
            .name("ntfy-toast".to_string())
            .spawn(move || {
                #[cfg(windows)]
                let mut retained: VecDeque<windows::UI::Notifications::ToastNotification> =
                    VecDeque::new();
                #[cfg(windows)]
                {
                    // SAFETY: we are on a dedicated thread; CoInitializeEx is safe
                    // to call here and the result is intentionally ignored.
                    unsafe {
                        use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
                        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                    }
                }
                while let Some(item) = rx.blocking_recv() {
                    #[cfg(windows)]
                    let result = show_toast(
                        &app_id,
                        &item.xml,
                        item.has_http_actions,
                        &thread_pending,
                        &http_action_tx,
                        &mut retained,
                    );
                    #[cfg(not(windows))]
                    let result = {
                        let _ = (&item, &thread_pending, &http_action_tx);
                        show_toast(&app_id, &item.xml)
                    };
                    if let Err(e) = result {
                        let err = format!("{e:#}");
                        tracing::warn!(
                            "{}",
                            crate::i18n::tr_args(
                                "显示 Windows 通知失败: {err}",
                                &[("err", err.as_str())]
                            )
                        );
                    }
                }
            })
            .expect("无法启动通知线程");
        Self { tx, pending_http }
    }

    /// Build the toast XML and enqueue it for the notification thread.
    ///
    /// The queue is bounded: when it is full the notification is dropped so a
    /// burst cannot grow memory without bound.
    pub fn show(&self, content: ToastContent) -> Result<()> {
        let (xml, has_http_actions) = {
            let mut pending = self.pending_http.lock().unwrap_or_else(|e| e.into_inner());
            build_xml(&content, &mut pending)
        };
        match self.tx.try_send(QueuedToast {
            xml,
            has_http_actions,
        }) {
            Ok(()) => Ok(()),
            Err(mpsc::error::TrySendError::Full(_)) => Err(anyhow::anyhow!(
                "{}",
                crate::i18n::tr("通知队列已满，已丢弃一条通知")
            )),
            Err(mpsc::error::TrySendError::Closed(_)) => Err(anyhow::anyhow!(
                "{}",
                crate::i18n::tr("通知线程不可用")
            )),
        }
    }
}

/// Register the AppUserModelID and set the process AUMID so that toasts are
/// attributed to this application even though it is not an MSIX package.
#[cfg(windows)]
pub fn prepare(app_id: &str, app_name: &str, icon: Option<&str>) -> Result<()> {
    set_process_aumid(app_id)?;
    register_aumid(app_id, app_name, icon)?;
    Ok(())
}

#[cfg(not(windows))]
pub fn prepare(_app_id: &str, _app_name: &str, _icon: Option<&str>) -> Result<()> {
    Ok(())
}

#[cfg(windows)]
fn set_process_aumid(app_id: &str) -> Result<()> {
    use windows::core::{HSTRING, PCWSTR};
    use windows::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID;
    let id = HSTRING::from(app_id);
    // SAFETY: `id` outlives the call and contains a valid wide string.
    unsafe {
        SetCurrentProcessExplicitAppUserModelID(PCWSTR(id.as_ptr()))?;
    }
    Ok(())
}

#[cfg(windows)]
fn register_aumid(app_id: &str, app_name: &str, icon: Option<&str>) -> Result<()> {
    use windows::core::HSTRING;
    use windows::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE,
        REG_OPTION_NON_VOLATILE, REG_SZ,
    };

    fn set_reg_sz(hkey: HKEY, name: &str, value: &str) -> Result<()> {
        let name = HSTRING::from(name);
        let wide: Vec<u16> = value.encode_utf16().chain(std::iter::once(0)).collect();
        let bytes =
            unsafe { std::slice::from_raw_parts(wide.as_ptr() as *const u8, wide.len() * 2) };
        unsafe { RegSetValueExW(hkey, &name, 0, REG_SZ, Some(bytes)).ok()? };
        Ok(())
    }

    let path = HSTRING::from(format!("Software\\Classes\\AppUserModelId\\{app_id}"));
    let mut hkey = HKEY::default();
    unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            &path,
            0,
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut hkey,
            None,
        )
        .ok()?;
    }

    let res = (|| {
        set_reg_sz(hkey, "DisplayName", app_name)?;
        if let Some(icon) = icon {
            if !icon.is_empty() {
                set_reg_sz(hkey, "IconUri", icon)?;
            }
        }
        Ok(())
    })();

    unsafe {
        let _ = RegCloseKey(hkey);
    }
    res
}

#[cfg(windows)]
fn show_toast(
    app_id: &str,
    xml: &str,
    has_http_actions: bool,
    pending_http: &Arc<Mutex<PendingHttpActions>>,
    http_action_tx: &mpsc::UnboundedSender<HttpActionSpec>,
    retained: &mut VecDeque<windows::UI::Notifications::ToastNotification>,
) -> Result<()> {
    use windows::core::{IInspectable, Interface, HSTRING};
    use windows::Data::Xml::Dom::XmlDocument;
    use windows::Foundation::TypedEventHandler;
    use windows::UI::Notifications::{
        ToastActivatedEventArgs, ToastNotification, ToastNotificationManager,
    };

    let doc = XmlDocument::new()?;
    doc.LoadXml(&HSTRING::from(xml))?;
    let toast = ToastNotification::CreateToastNotification(&doc)?;

    if has_http_actions {
        let pending = pending_http.clone();
        let tx = http_action_tx.clone();
        let handler = TypedEventHandler::<ToastNotification, IInspectable>::new(
            move |_sender, args| {
                if let Some(insp) = args.as_ref() {
                    if let Ok(event_args) = insp.cast::<ToastActivatedEventArgs>() {
                        if let Ok(arg) = event_args.Arguments() {
                            let key = arg.to_string();
                            if key.starts_with("http:") {
                                let spec = pending
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .get(&key);
                                if let Some(spec) = spec {
                                    let _ = tx.send(spec);
                                }
                            }
                        }
                    }
                }
                Ok(())
            },
        );
        let _ = toast.Activated(&handler);
    }

    let notifier = ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(app_id))?;
    notifier.Show(&toast)?;

    if has_http_actions {
        retained.push_back(toast);
        while retained.len() > MAX_RETAINED_TOASTS {
            retained.pop_front();
        }
    }
    Ok(())
}

#[cfg(not(windows))]
fn show_toast(_app_id: &str, _xml: &str) -> Result<()> {
    anyhow::bail!("Windows 通知仅可在 Windows 平台显示")
}

// ---------------------------------------------------------------------------
// XML generation
// ---------------------------------------------------------------------------

fn build_xml(c: &ToastContent, pending_http: &mut PendingHttpActions) -> (String, bool) {
    let mut out = String::with_capacity(768);
    let mut has_http_actions = false;
    let click = c.click_url.as_deref().unwrap_or("");
    let has_launch = !click.is_empty();

    out.push_str("<toast");
    if c.long_duration {
        out.push_str(" duration=\"long\"");
    }
    if let Some(scenario) = c.scenario.as_deref() {
        if !scenario.is_empty() {
            out.push_str(" scenario=\"");
            out.push_str(&escape_attr(scenario));
            out.push('"');
        }
    }
    if has_launch {
        out.push_str(" activationType=\"protocol\" launch=\"");
        out.push_str(&escape_attr(click));
        out.push('"');
    }
    out.push('>');

    // Visual
    out.push_str("<visual><binding template=\"ToastGeneric\">");
    if let Some(title) = &c.title {
        if !title.is_empty() {
            out.push_str("<text>");
            out.push_str(&escape_xml(title));
            out.push_str("</text>");
        }
    }
    out.push_str("<text>");
    out.push_str(&escape_xml(&c.body));
    out.push_str("</text>");
    if let Some(logo) = &c.app_logo {
        out.push_str("<image placement=\"appLogoOverride\" hint-crop=\"circle\" src=\"");
        out.push_str(&escape_attr(&file_uri(logo)));
        out.push_str("\"/>");
    }
    if let Some(hero) = &c.hero_image {
        out.push_str("<image placement=\"hero\" src=\"");
        out.push_str(&escape_attr(&file_uri(hero)));
        out.push_str("\"/>");
    }
    for img in &c.inline_images {
        out.push_str("<image src=\"");
        out.push_str(&escape_attr(&file_uri(img)));
        out.push_str("\"/>");
    }
    out.push_str("</binding></visual>");

    // Audio
    if c.silent {
        out.push_str("<audio silent=\"true\"/>");
    } else {
        let src = match c.priority {
            5 => "ms-winsoundevent:Notification.Looping.Alarm",
            4 => "ms-winsoundevent:Notification.IM",
            _ => "ms-winsoundevent:Notification.Default",
        };
        out.push_str("<audio");
        // The alarm scenario requires the audio to loop.
        if c.scenario.as_deref() == Some("alarm") {
            out.push_str(" loop=\"true\"");
        }
        out.push_str(" src=\"");
        out.push_str(src);
        out.push_str("\"/>");
    }

    // Actions. Windows allows at most 5, so sticky scenarios reserve room for
    // the system snooze (alarm) / dismiss buttons.
    let scenario = c.scenario.as_deref().unwrap_or("");
    let max_custom = if scenario == "alarm" { 3 } else { 4 };
    let mut actions = String::new();
    for action in c.actions.iter().take(max_custom) {
        match &action.kind {
            ToastActionKind::View { url } => {
                if url.is_empty() {
                    continue;
                }
                actions.push_str("<action content=\"");
                actions.push_str(&escape_attr(&action.label));
                actions.push_str("\" activationType=\"protocol\" arguments=\"");
                actions.push_str(&escape_attr(url));
                actions.push_str("\"/>");
            }
            ToastActionKind::Http(spec) => {
                if spec.url.is_empty() {
                    continue;
                }
                let key = pending_http.insert(spec.clone());
                has_http_actions = true;
                actions.push_str("<action content=\"");
                actions.push_str(&escape_attr(&action.label));
                actions.push_str("\" activationType=\"foreground\" arguments=\"");
                actions.push_str(&escape_attr(&key));
                actions.push_str("\"/>");
            }
        }
    }
    if scenario == "alarm" {
        actions.push_str("<action content=\"");
        actions.push_str(&escape_attr(crate::i18n::tr("稍后提醒")));
        actions.push_str("\" activationType=\"system\" arguments=\"snooze\"/>");
    }
    if scenario == "reminder" || scenario == "alarm" || !actions.is_empty() {
        actions.push_str("<action content=\"");
        actions.push_str(&escape_attr(crate::i18n::tr("忽略")));
        actions.push_str("\" activationType=\"system\" arguments=\"dismiss\"/>");
    }
    if !actions.is_empty() {
        out.push_str("<actions>");
        out.push_str(&actions);
        out.push_str("</actions>");
    }

    out.push_str("</toast>");
    (out, has_http_actions)
}

fn escape_xml(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 16);
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\n' => out.push_str("&#10;"),
            '\r' => {}
            _ => out.push(ch),
        }
    }
    out
}

fn escape_attr(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 16);
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Convert a local path into a `file:///` URI usable by the toast renderer.
fn file_uri(path: &Path) -> String {
    let s = path.to_string_lossy().replace('\\', "/");
    let s = s.replace(' ', "%20");
    if s.starts_with("//") {
        format!("file:{s}")
    } else {
        format!("file:///{s}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_xml_emits_view_and_http_actions() {
        let mut pending = PendingHttpActions::default();
        let content = ToastContent {
            title: Some("Deploy".into()),
            body: "Approve release?".into(),
            priority: 4,
            actions: vec![
                ToastAction {
                    label: "Open".into(),
                    kind: ToastActionKind::View {
                        url: "https://example.com/ci".into(),
                    },
                },
                ToastAction {
                    label: "Approve".into(),
                    kind: ToastActionKind::Http(HttpActionSpec {
                        label: "Approve".into(),
                        method: "POST".into(),
                        url: "https://example.com/approve".into(),
                        headers: vec![("X-Token".into(), "abc".into())],
                        body: Some("{\"ok\":true}".into()),
                        insecure_tls: false,
                    }),
                },
            ],
            ..Default::default()
        };

        let (xml, has_http) = build_xml(&content, &mut pending);
        assert!(has_http);
        assert!(xml.contains("activationType=\"protocol\" arguments=\"https://example.com/ci\""));
        assert!(xml.contains("activationType=\"foreground\" arguments=\"http:1\""));
        let spec = pending.get("http:1").expect("http action registered");
        assert_eq!(spec.method, "POST");
        assert_eq!(spec.url, "https://example.com/approve");
    }
}
