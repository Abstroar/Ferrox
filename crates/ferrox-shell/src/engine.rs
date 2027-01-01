//! The page engine: everything ferrox asks of the thing that renders pages.
//!
//! The rest of the shell holds a `Box<dyn PageView>` per tab and one
//! `Box<dyn Engine>` per profile, and never names `wry` or WebView2. Swapping
//! the engine — CEF, a Chrome driven over the DevTools protocol, WebKit on
//! another platform — means a second implementation of these two traits, not
//! a change to tabs, MCP, the audit log or the chrome.
//!
//! The contract every implementation must keep:
//!
//! - **Main thread only.** Views are created and called on the winit thread.
//! - **Callbacks run later, on that thread.** `run_script_with_result` and
//!   `capture_png` never call `done` before returning; callers route results
//!   through channels drained in `poll()`.
//! - **Page events go to the channel given at creation**, never to UI state
//!   directly.
//!
//! Today's one implementation is [`WebView2`]: `wry` 0.40 for the view, and
//! WebView2's own COM API (through `webview2-com`) for what `wry` does not
//! wrap — native back/forward/reload, the URL and history-state events here,
//! and capture in `capture.rs`.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use tokio::sync::mpsc::UnboundedSender;
use wry::{
    dpi::{LogicalPosition, LogicalSize},
    Rect, WebViewBuilder,
};

use crate::PageEvent;

/// The arguments WebView2's browser process starts with, in place of wry's.
///
/// wry 0.40 leaves out a space in its own, which joins the autoplay flag onto
/// `msSmartScreenProtection`. So SmartScreen, which it means to turn off,
/// stays on, and autoplay without a click, which it means to allow, stays
/// blocked. Both are right for ferrox, so they are kept here on purpose, and
/// a wry upgrade that adds the space changes neither. The two features turned
/// off are Edge's pop-up menus over selected text. wry ignores
/// `with_proxy_config` when it is given arguments.
#[cfg(windows)]
const BROWSER_ARGS: &str = "--disable-features=msWebOOUI,msPdfOOUI";

/// Where a view sits in the window, in logical pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Bounds {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// What the shell asks of the window it lives in, apart from drawing. The
/// engine is what needs the real window, to put page views in; everything else
/// needs only this, so a test can stand in for it.
pub(crate) trait HostWindow {
    /// Width and height of the contents, in logical pixels.
    fn logical_size(&self) -> (u32, u32);
    /// Tell the user the window wants them, if it is not in front.
    fn request_attention(&self);
}

impl HostWindow for winit::window::Window {
    fn logical_size(&self) -> (u32, u32) {
        let size = self.inner_size().to_logical::<u32>(self.scale_factor());
        (size.width, size.height)
    }

    fn request_attention(&self) {
        self.request_user_attention(Some(winit::window::UserAttentionType::Informational));
    }
}

/// Called with a script's result, JSON-encoded as the engine returns it.
/// `Fn + Send` because that is what `wry` takes; it is still called once.
pub(crate) type ScriptDone = Box<dyn Fn(String) + Send + 'static>;
/// Called with a PNG of the viewport, or why there is none.
pub(crate) type CaptureDone = Box<dyn FnOnce(Result<Vec<u8>, String>) + 'static>;

/// Makes page views for one profile, in the window it was made for. Owns
/// whatever the engine keeps per profile — for WebView2, the user-data
/// directory with its cookies and cache.
pub(crate) trait Engine {
    fn new_view(
        &mut self,
        bounds: Bounds,
        events: UnboundedSender<PageEvent>,
    ) -> anyhow::Result<Box<dyn PageView>>;
    /// Stop a download that is still running. `false` if there is no such
    /// download running.
    fn cancel_download(&self, id: u64) -> bool;
    /// Where new downloads are saved; `None` leaves it to the engine.
    fn set_download_dir(&mut self, dir: Option<PathBuf>);
}

/// What happens to a download. Downloads belong to the profile, not to the
/// tab that started one, so these go to one channel given to the engine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DownloadEvent {
    Started {
        id: u64,
        url: String,
        path: PathBuf,
        total: Option<u64>,
    },
    Progress {
        id: u64,
        received: u64,
        total: Option<u64>,
    },
    Finished {
        id: u64,
        path: PathBuf,
        outcome: DownloadOutcome,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DownloadOutcome {
    Completed,
    Cancelled,
    /// Why, in words.
    Failed(String),
}

/// `dir/name`, or `dir/name (1).ext`, `(2)`… — the first that `exists` says
/// is free, so a download never overwrites a file.
pub(crate) fn unique_path(dir: &Path, name: &str, exists: impl Fn(&Path) -> bool) -> PathBuf {
    let first = dir.join(name);
    if !exists(&first) {
        return first;
    }
    let (stem, ext) = match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => (stem, format!(".{ext}")),
        _ => (name, String::new()),
    };
    (1..)
        .map(|n| dir.join(format!("{stem} ({n}){ext}")))
        .find(|p| !exists(p))
        .unwrap_or(first)
}

/// One page: what a tab shows.
pub(crate) trait PageView {
    fn load_url(&self, url: &str);
    /// The URL the page is at now, including same-document changes. `None`
    /// before the first navigation.
    fn url(&self) -> Option<String>;
    /// Run a script for its effect.
    fn run_script(&self, js: &str);
    /// Run a script and receive its result later, through `done`. `Err` means
    /// the script was not started and `done` will never be called.
    fn run_script_with_result(&self, js: &str, done: ScriptDone) -> Result<(), String>;
    fn go_back(&self);
    fn go_forward(&self);
    fn reload(&self);
    fn set_bounds(&self, bounds: Bounds);
    fn set_visible(&self, visible: bool);
    fn focus(&self);
    /// Capture the viewport as PNG. `done` is called exactly once.
    fn capture_png(&self, done: CaptureDone);
    /// Capture the top `width` × `height` CSS pixels of the document, beyond
    /// the viewport, as PNG. `done` is called exactly once.
    fn capture_page_png(&self, width: u32, height: u32, done: CaptureDone);
    /// Ask the engine to suspend a hidden page: its scripts stop and most of
    /// its memory is freed. The engine may refuse (a page playing sound, for
    /// one); nothing changes then.
    fn suspend(&self);
    /// Undo `suspend`. Harmless on a page that is not suspended.
    fn resume(&self);
    /// Answer a `PageEvent::PermissionAsked`. An id already answered, or
    /// unknown, is ignored.
    fn answer_permission(&self, id: u64, allow: bool);
    /// Report the page's requests as `PageEvent::Net` until
    /// `unwatch_network`. Without it a wait does not see them.
    fn watch_network(&self);
    /// Stop reporting requests, and let the engine drop what it keeps for it.
    fn unwatch_network(&self);
}

// ── WebView2 ──────────────────────────────────────────────────────────────────

/// WebView2 through `wry`, one user-data directory per profile.
pub(crate) struct WebView2 {
    /// Where the views go, as native child windows.
    window: Arc<winit::window::Window>,
    context: wry::WebContext,
    downloads: Downloads,
}

/// What every view's download handler shares.
#[derive(Clone)]
struct Downloads {
    events: UnboundedSender<DownloadEvent>,
    /// Where to save, when the profile names a folder. Shared, so a change
    /// in settings reaches views made before it.
    dir: Rc<RefCell<Option<PathBuf>>>,
    next_id: Rc<Cell<u64>>,
    /// Downloads still running, kept to cancel them.
    #[cfg(windows)]
    running: Rc<
        RefCell<
            HashMap<
                u64,
                webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2DownloadOperation,
            >,
        >,
    >,
    #[cfg(not(windows))]
    running: Rc<RefCell<HashMap<u64, ()>>>,
}

impl WebView2 {
    /// `data_dir` is the profile's directory; WebView2 keeps cookies, storage
    /// and cache under it, which is what isolates profiles from each other.
    /// Downloads are saved in `download_dir` when given, and reported to
    /// `downloads`.
    pub(crate) fn new(
        window: Arc<winit::window::Window>,
        data_dir: Option<PathBuf>,
        download_dir: Option<PathBuf>,
        downloads: UnboundedSender<DownloadEvent>,
    ) -> Self {
        Self {
            window,
            context: wry::WebContext::new(data_dir),
            downloads: Downloads {
                events: downloads,
                // Rebuilt from its parts, so `C:/x/y` becomes `C:\x\y`:
                // WebView2 will not save to a path with mixed separators.
                dir: Rc::new(RefCell::new(download_dir.map(|d| d.components().collect()))),
                next_id: Rc::new(Cell::new(1)),
                running: Rc::new(RefCell::new(HashMap::new())),
            },
        }
    }
}

fn rect(b: Bounds) -> Rect {
    Rect {
        position: LogicalPosition::new(b.x, b.y).into(),
        size: LogicalSize::new(b.width, b.height).into(),
    }
}

impl Engine for WebView2 {
    fn new_view(
        &mut self,
        bounds: Bounds,
        events: UnboundedSender<PageEvent>,
    ) -> anyhow::Result<Box<dyn PageView>> {
        let tx_title = events.clone();
        let tx_nav = events.clone();
        // Set when this view hands a navigation to the download manager, so
        // the aborted navigation that ends it is not reported as a failure.
        // Cleared when the next navigation starts: a download that began after
        // its navigation ended must not be pinned on the next one.
        let became_download = Rc::new(Cell::new(false));
        let cleared = became_download.clone();

        let builder = WebViewBuilder::new_as_child(&*self.window)
            .with_bounds(rect(bounds))
            .with_url("about:blank")
            .with_web_context(&mut self.context)
            .with_document_title_changed_handler(move |title: String| {
                let _ = tx_title.send(PageEvent::TitleChanged(title));
            })
            .with_navigation_handler(move |url: String| {
                cleared.set(false);
                let _ = tx_nav.send(PageEvent::NavStarted(url));
                true
            });
        // On Windows, `watch_completion` reports the end of a load with how
        // it ended; wry's page-load handler says only that it ended.
        #[cfg(not(windows))]
        let builder = {
            let tx_load = events.clone();
            builder.with_on_page_load_handler(move |event, url: String| {
                if let wry::PageLoadEvent::Finished = event {
                    let _ = tx_load.send(PageEvent::NavFinished {
                        url,
                        outcome: crate::LoadOutcome::Loaded,
                    });
                }
            })
        };
        #[cfg(windows)]
        let builder = {
            use wry::WebViewBuilderExtWindows;
            builder.with_additional_browser_args(BROWSER_ARGS)
        };
        let webview = builder
            .build()
            .map_err(|e| anyhow::anyhow!("WebView build failed: {e}"))?;
        #[cfg(windows)]
        watch_completion(&webview, events.clone(), became_download.clone())
            .map_err(|e| anyhow::anyhow!("WebView2 load events unavailable: {e}"))?;
        #[cfg(windows)]
        if let Err(e) = watch_downloads(&webview, self.downloads.clone(), became_download) {
            // WebView2's own download flyout still works without it.
            tracing::warn!("WebView2 download events unavailable: {e}");
        }
        // Not fatal: without them the address bar misses same-document
        // changes and back/forward stay enabled, as before.
        #[cfg(windows)]
        let events_for_permissions = events.clone();
        #[cfg(windows)]
        let events_for_network = events.clone();
        #[cfg(windows)]
        if let Err(e) = watch_url_and_history(&webview, events) {
            tracing::warn!("WebView2 URL/history events unavailable: {e}");
        }
        // wry turns WebView2's status bubble off; it is what shows the link
        // under the pointer, now that the status bar is not always there.
        #[cfg(windows)]
        if let Err(e) = show_link_bubble(&webview) {
            tracing::warn!("WebView2 status bubble unavailable: {e}");
        }
        #[cfg(windows)]
        let permissions = PendingPermissions::default();
        // Not fatal: without it WebView2 decides alone, and refuses a second
        // download from the same page.
        #[cfg(windows)]
        if let Err(e) = watch_permissions(&webview, events_for_permissions, permissions.clone()) {
            tracing::warn!("WebView2 permission requests unavailable: {e}");
        }
        Ok(Box::new(WebView2View {
            webview,
            #[cfg(windows)]
            permissions,
            #[cfg(windows)]
            network_events: events_for_network,
            #[cfg(windows)]
            network_subscribed: Cell::new(false),
        }))
    }

    fn set_download_dir(&mut self, dir: Option<PathBuf>) {
        *self.downloads.dir.borrow_mut() = dir.map(|d| d.components().collect());
    }

    fn cancel_download(&self, id: u64) -> bool {
        let Some(op) = self.downloads.running.borrow().get(&id).cloned() else {
            return false;
        };
        #[cfg(windows)]
        // SAFETY: a COM call on the thread the operation was created on.
        return unsafe { op.Cancel() }.is_ok();
        #[cfg(not(windows))]
        {
            let () = op;
            false
        }
    }
}

/// Turn WebView2's status bubble back on: the link under the pointer, at
/// the page's bottom corner, as in Edge.
#[cfg(windows)]
fn show_link_bubble(webview: &wry::WebView) -> windows::core::Result<()> {
    use windows::Win32::Foundation::BOOL;
    use wry::WebViewExtWindows;
    let core = unsafe { webview.controller().CoreWebView2()? };
    let settings = unsafe { core.Settings()? };
    unsafe { settings.SetIsStatusBarEnabled(BOOL::from(true)) }
}

/// Take over WebView2's downloads: save them where the profile says, hide
/// WebView2's own flyout (the shelf replaces it), and report each one's
/// progress and end to `downloads.events`.
#[cfg(windows)]
fn watch_downloads(
    webview: &wry::WebView,
    downloads: Downloads,
    became_download: Rc<Cell<bool>>,
) -> windows::core::Result<()> {
    use webview2_com::Microsoft::Web::WebView2::Win32::*;
    use webview2_com::{
        take_pwstr, BytesReceivedChangedEventHandler, DownloadStartingEventHandler,
        StateChangedEventHandler,
    };
    use windows::core::{Interface, HSTRING, PWSTR};
    use windows::Win32::System::WinRT::EventRegistrationToken;
    use wry::WebViewExtWindows;

    fn total(op: &ICoreWebView2DownloadOperation) -> windows::core::Result<Option<u64>> {
        let mut total = 0i64;
        unsafe { op.TotalBytesToReceive(&mut total)? };
        Ok((total > 0).then_some(total as u64))
    }

    fn reason(r: COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON) -> String {
        let why = match r {
            COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_FILE_NO_SPACE => "the disk is full",
            COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_FILE_ACCESS_DENIED
            | COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_FILE_FAILED
            | COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_FILE_NAME_TOO_LONG => {
                "the file could not be written"
            }
            COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_FILE_MALICIOUS
            | COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_FILE_BLOCKED_BY_POLICY
            | COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_FILE_SECURITY_CHECK_FAILED => {
                "blocked as unsafe"
            }
            COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_NETWORK_FAILED
            | COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_NETWORK_TIMEOUT
            | COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_NETWORK_DISCONNECTED
            | COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_NETWORK_SERVER_DOWN => "network error",
            COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_SERVER_UNAUTHORIZED
            | COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_SERVER_FORBIDDEN => "the server refused it",
            COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_USER_SHUTDOWN => "the browser closed",
            _ => return format!("interrupted (WebView2 reason {})", r.0),
        };
        why.to_string()
    }

    let core: ICoreWebView2_4 = unsafe { webview.controller().CoreWebView2()? }.cast()?;
    let mut token = EventRegistrationToken::default();
    unsafe {
        core.add_DownloadStarting(
            &DownloadStartingEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else {
                    return Ok(());
                };
                let op = args.DownloadOperation()?;
                let mut uri = PWSTR::null();
                op.Uri(&mut uri)?;
                let url = take_pwstr(uri);
                let mut suggested = PWSTR::null();
                args.ResultFilePath(&mut suggested)?;
                let mut path = PathBuf::from(take_pwstr(suggested));
                let dir = downloads.dir.borrow().clone();
                if let (Some(dir), Some(name)) = (&dir, path.file_name()) {
                    path = unique_path(dir, &name.to_string_lossy(), Path::exists);
                    args.SetResultFilePath(&HSTRING::from(path.as_path()))?;
                }
                args.SetHandled(true)?;
                became_download.set(true);

                let id = downloads.next_id.get();
                downloads.next_id.set(id + 1);
                let _ = downloads.events.send(DownloadEvent::Started {
                    id,
                    url,
                    path,
                    total: total(&op)?,
                });

                let mut op_token = EventRegistrationToken::default();
                let events = downloads.events.clone();
                op.add_BytesReceivedChanged(
                    &BytesReceivedChangedEventHandler::create(Box::new(move |op, _| {
                        let Some(op) = op else {
                            return Ok(());
                        };
                        let mut received = 0i64;
                        op.BytesReceived(&mut received)?;
                        let _ = events.send(DownloadEvent::Progress {
                            id,
                            received: received.max(0) as u64,
                            total: total(&op)?,
                        });
                        Ok(())
                    })),
                    &mut op_token,
                )?;
                let events = downloads.events.clone();
                let running = downloads.running.clone();
                op.add_StateChanged(
                    &StateChangedEventHandler::create(Box::new(move |op, _| {
                        let Some(op) = op else {
                            return Ok(());
                        };
                        let mut state = COREWEBVIEW2_DOWNLOAD_STATE::default();
                        op.State(&mut state)?;
                        if state == COREWEBVIEW2_DOWNLOAD_STATE_IN_PROGRESS {
                            return Ok(());
                        }
                        let outcome = if state == COREWEBVIEW2_DOWNLOAD_STATE_COMPLETED {
                            DownloadOutcome::Completed
                        } else {
                            let mut why = COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON::default();
                            op.InterruptReason(&mut why)?;
                            if why == COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_USER_CANCELED {
                                DownloadOutcome::Cancelled
                            } else {
                                DownloadOutcome::Failed(reason(why))
                            }
                        };
                        let mut path = PWSTR::null();
                        op.ResultFilePath(&mut path)?;
                        running.borrow_mut().remove(&id);
                        let _ = events.send(DownloadEvent::Finished {
                            id,
                            path: PathBuf::from(take_pwstr(path)),
                            outcome,
                        });
                        Ok(())
                    })),
                    &mut op_token,
                )?;
                downloads.running.borrow_mut().insert(id, op);
                Ok(())
            })),
            &mut token,
        )?;
    }
    Ok(())
}

/// Subscribe to `NavigationCompleted` and send `NavFinished` with how the load
/// ended. Without this a tab would never leave its loading state, so a failure
/// to subscribe fails the view.
#[cfg(windows)]
fn watch_completion(
    webview: &wry::WebView,
    tx: UnboundedSender<PageEvent>,
    became_download: Rc<Cell<bool>>,
) -> windows::core::Result<()> {
    use webview2_com::Microsoft::Web::WebView2::Win32::COREWEBVIEW2_WEB_ERROR_STATUS;
    use webview2_com::{take_pwstr, NavigationCompletedEventHandler};
    use windows::core::PWSTR;
    use windows::Win32::Foundation::BOOL;
    use windows::Win32::System::WinRT::EventRegistrationToken;
    use wry::WebViewExtWindows;

    let core = unsafe { webview.controller().CoreWebView2()? };
    let mut token = EventRegistrationToken::default();
    unsafe {
        core.add_NavigationCompleted(
            &NavigationCompletedEventHandler::create(Box::new(move |sender, args| {
                let Some(sender) = sender else {
                    return Ok(());
                };
                let mut uri = PWSTR::null();
                sender.Source(&mut uri)?;
                let url = take_pwstr(uri);
                let mut ok = BOOL::from(true);
                let mut status = COREWEBVIEW2_WEB_ERROR_STATUS::default();
                if let Some(args) = args {
                    args.IsSuccess(&mut ok)?;
                    if !ok.as_bool() {
                        args.WebErrorStatus(&mut status)?;
                    }
                }
                let outcome = if became_download.take() {
                    crate::LoadOutcome::Download
                } else if ok.as_bool() {
                    crate::LoadOutcome::Loaded
                } else {
                    crate::LoadOutcome::from_web_error(status.0)
                };
                let _ = tx.send(PageEvent::NavFinished { url, outcome });
                Ok(())
            })),
            &mut token,
        )?;
    }
    Ok(())
}

/// Subscribe to WebView2's `SourceChanged` and `HistoryChanged`, which `wry`
/// does not wrap. `SourceChanged` is the only signal for a same-document
/// navigation (`#hash`, `pushState`); `HistoryChanged` is the only way to know
/// whether back and forward can do anything.
#[cfg(windows)]
fn watch_url_and_history(
    webview: &wry::WebView,
    tx: UnboundedSender<PageEvent>,
) -> windows::core::Result<()> {
    use webview2_com::{take_pwstr, HistoryChangedEventHandler, SourceChangedEventHandler};
    use windows::core::PWSTR;
    use windows::Win32::Foundation::BOOL;
    use windows::Win32::System::WinRT::EventRegistrationToken;
    use wry::WebViewExtWindows;

    let core = unsafe { webview.controller().CoreWebView2()? };
    let tx_source = tx.clone();
    let mut token = EventRegistrationToken::default();
    unsafe {
        core.add_SourceChanged(
            &SourceChangedEventHandler::create(Box::new(move |sender, args| {
                let Some(sender) = sender else {
                    return Ok(());
                };
                let mut uri = PWSTR::null();
                sender.Source(&mut uri)?;
                let url = take_pwstr(uri);
                let mut new_document = BOOL::from(true);
                if let Some(args) = args {
                    args.IsNewDocument(&mut new_document)?;
                }
                let _ = tx_source.send(PageEvent::UrlChanged {
                    url,
                    same_document: !new_document.as_bool(),
                });
                Ok(())
            })),
            &mut token,
        )?;
        core.add_HistoryChanged(
            &HistoryChangedEventHandler::create(Box::new(move |sender, _| {
                let Some(sender) = sender else {
                    return Ok(());
                };
                let (mut back, mut forward) = (BOOL::default(), BOOL::default());
                sender.CanGoBack(&mut back)?;
                sender.CanGoForward(&mut forward)?;
                let _ = tx.send(PageEvent::HistoryChanged {
                    back: back.as_bool(),
                    forward: forward.as_bool(),
                });
                Ok(())
            })),
            &mut token,
        )?;
    }
    Ok(())
}

struct WebView2View {
    webview: wry::WebView,
    /// Permission requests the user has not answered yet.
    #[cfg(windows)]
    permissions: PendingPermissions,
    /// Where `watch_network` sends requests: the view's own event channel, so
    /// they stay in order with its navigations.
    #[cfg(windows)]
    network_events: UnboundedSender<PageEvent>,
    /// Whether the handlers are in place; they stay when reporting stops.
    #[cfg(windows)]
    network_subscribed: Cell<bool>,
}

/// Pass the DevTools protocol's request events to `tx`. Nothing arrives until
/// `Network.enable`.
#[cfg(windows)]
fn subscribe_network(
    webview: &wry::WebView,
    tx: UnboundedSender<PageEvent>,
) -> windows::core::Result<()> {
    use webview2_com::{take_pwstr, DevToolsProtocolEventReceivedEventHandler};
    use windows::core::{HSTRING, PCWSTR, PWSTR};
    use windows::Win32::System::WinRT::EventRegistrationToken;
    use wry::WebViewExtWindows;

    let core = unsafe { webview.controller().CoreWebView2()? };
    for method in [
        "Network.requestWillBeSent",
        "Network.loadingFinished",
        "Network.loadingFailed",
    ] {
        let name = HSTRING::from(method);
        let tx = tx.clone();
        let mut token = EventRegistrationToken::default();
        unsafe {
            core.GetDevToolsProtocolEventReceiver(PCWSTR(name.as_ptr()))?
                .add_DevToolsProtocolEventReceived(
                    &DevToolsProtocolEventReceivedEventHandler::create(Box::new(move |_, args| {
                        let Some(args) = args else {
                            return Ok(());
                        };
                        let mut json = PWSTR::null();
                        args.ParameterObjectAsJson(&mut json)?;
                        if let Some(event) = crate::netidle::parse_cdp(method, &take_pwstr(json)) {
                            let _ = tx.send(PageEvent::Net(event));
                        }
                        Ok(())
                    })),
                    &mut token,
                )?;
        }
    }
    Ok(())
}

/// A DevTools protocol call whose reply is not needed.
#[cfg(windows)]
fn devtools_call(webview: &wry::WebView, method: &str, params: &str) {
    use webview2_com::CallDevToolsProtocolMethodCompletedHandler;
    use windows::core::{HSTRING, PCWSTR};
    use wry::WebViewExtWindows;

    let name = method.to_string();
    let handler =
        CallDevToolsProtocolMethodCompletedHandler::create(Box::new(move |outcome, _| {
            if let Err(e) = outcome {
                tracing::debug!("{name} failed: {e}");
            }
            Ok(())
        }));
    let (wide, params) = (HSTRING::from(method), HSTRING::from(params));
    let sent = unsafe { webview.controller().CoreWebView2() }.and_then(|core| unsafe {
        core.CallDevToolsProtocolMethod(PCWSTR(wide.as_ptr()), PCWSTR(params.as_ptr()), &handler)
    });
    if let Err(e) = sent {
        tracing::debug!("{method} was not sent: {e}");
    }
}

/// A page's permission requests, held open with a deferral until the user
/// answers in the permission bar. Only the main thread touches them.
#[cfg(windows)]
type PendingPermissions = std::rc::Rc<
    std::cell::RefCell<
        HashMap<
            u64,
            (
                webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2PermissionRequestedEventArgs,
                webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2Deferral,
            ),
        >,
    >,
>;

/// Ask the user about every permission a page requests — a second download
/// from one page, the camera, location, notifications — instead of letting
/// WebView2 decide alone. The request is held with a deferral and answered
/// by `answer_permission`.
#[cfg(windows)]
fn watch_permissions(
    webview: &wry::WebView,
    tx: UnboundedSender<PageEvent>,
    pending: PendingPermissions,
) -> windows::core::Result<()> {
    use std::sync::atomic::{AtomicU64, Ordering};
    use webview2_com::Microsoft::Web::WebView2::Win32::COREWEBVIEW2_PERMISSION_KIND;
    use webview2_com::{take_pwstr, PermissionRequestedEventHandler};
    use windows::core::PWSTR;
    use windows::Win32::System::WinRT::EventRegistrationToken;
    use wry::WebViewExtWindows;
    static NEXT_ID: AtomicU64 = AtomicU64::new(1);

    let core = unsafe { webview.controller().CoreWebView2()? };
    let mut token = EventRegistrationToken::default();
    unsafe {
        core.add_PermissionRequested(
            &PermissionRequestedEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else {
                    return Ok(());
                };
                let mut uri = PWSTR::null();
                args.Uri(&mut uri)?;
                let uri = take_pwstr(uri);
                let mut kind = COREWEBVIEW2_PERMISSION_KIND(0);
                args.PermissionKind(&mut kind)?;
                let deferral = args.GetDeferral()?;
                let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
                pending.borrow_mut().insert(id, (args, deferral));
                let _ = tx.send(PageEvent::PermissionAsked {
                    id,
                    kind: kind.0,
                    uri,
                });
                Ok(())
            })),
            &mut token,
        )?;
    }
    Ok(())
}

/// A navigation `wry` 0.40 has no call for.
#[derive(Clone, Copy)]
enum Nav {
    Back,
    Forward,
    Reload,
}

impl WebView2View {
    /// Navigate natively through WebView2, so a page's CSP or a replaced
    /// `history` object cannot defeat it; fall back to the page's own script
    /// only when there is no WebView2 core to call.
    fn navigate(&self, nav: Nav) {
        #[cfg(windows)]
        {
            use wry::WebViewExtWindows;
            if let Ok(core) = unsafe { self.webview.controller().CoreWebView2() } {
                let done = unsafe {
                    match nav {
                        Nav::Back => core.GoBack(),
                        Nav::Forward => core.GoForward(),
                        Nav::Reload => core.Reload(),
                    }
                };
                if let Err(e) = done {
                    tracing::warn!("WebView2 navigation failed: {e}");
                }
                return;
            }
        }
        self.run_script(match nav {
            Nav::Back => "history.back()",
            Nav::Forward => "history.forward()",
            Nav::Reload => "location.reload()",
        });
    }
}

impl PageView for WebView2View {
    fn load_url(&self, url: &str) {
        let _ = self.webview.load_url(url);
    }

    fn url(&self) -> Option<String> {
        self.webview.url().ok().filter(|u| !u.is_empty())
    }

    fn run_script(&self, js: &str) {
        let _ = self.webview.evaluate_script(js);
    }

    fn run_script_with_result(&self, js: &str, done: ScriptDone) -> Result<(), String> {
        self.webview
            .evaluate_script_with_callback(js, done)
            .map_err(|e| format!("script evaluation failed: {e}"))
    }

    fn go_back(&self) {
        self.navigate(Nav::Back);
    }

    fn go_forward(&self) {
        self.navigate(Nav::Forward);
    }

    fn reload(&self) {
        self.navigate(Nav::Reload);
    }

    fn set_bounds(&self, bounds: Bounds) {
        let _ = self.webview.set_bounds(rect(bounds));
    }

    fn set_visible(&self, visible: bool) {
        let _ = self.webview.set_visible(visible);
    }

    fn suspend(&self) {
        #[cfg(windows)]
        {
            use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2_3;
            use webview2_com::TrySuspendCompletedHandler;
            use windows::core::Interface;
            use wry::WebViewExtWindows;
            let core: windows::core::Result<ICoreWebView2_3> =
                unsafe { self.webview.controller().CoreWebView2() }.and_then(|c| c.cast());
            let started = match core {
                Ok(core) => unsafe {
                    core.TrySuspend(&TrySuspendCompletedHandler::create(Box::new(
                        |outcome, suspended| {
                            match outcome {
                                Ok(()) if suspended => tracing::debug!("tab suspended"),
                                Ok(()) => tracing::debug!("tab not suspended: WebView2 declined"),
                                Err(e) => tracing::debug!("tab not suspended: {e}"),
                            }
                            Ok(())
                        },
                    )))
                },
                Err(e) => Err(e),
            };
            if let Err(e) = started {
                tracing::debug!("could not ask to suspend a tab: {e}");
            }
        }
    }

    fn answer_permission(&self, id: u64, allow: bool) {
        #[cfg(windows)]
        {
            use webview2_com::Microsoft::Web::WebView2::Win32::{
                COREWEBVIEW2_PERMISSION_STATE_ALLOW, COREWEBVIEW2_PERMISSION_STATE_DENY,
            };
            let Some((args, deferral)) = self.permissions.borrow_mut().remove(&id) else {
                return;
            };
            let state = if allow {
                COREWEBVIEW2_PERMISSION_STATE_ALLOW
            } else {
                COREWEBVIEW2_PERMISSION_STATE_DENY
            };
            if let Err(e) = unsafe { args.SetState(state).and_then(|()| deferral.Complete()) } {
                tracing::debug!("could not answer a permission request: {e}");
            }
        }
        #[cfg(not(windows))]
        let _ = (id, allow);
    }

    fn watch_network(&self) {
        #[cfg(windows)]
        {
            if !self.network_subscribed.get() {
                match subscribe_network(&self.webview, self.network_events.clone()) {
                    Ok(()) => self.network_subscribed.set(true),
                    Err(e) => tracing::debug!("cannot watch a page's requests: {e}"),
                }
            }
            // No bodies are kept: only that a request began and ended.
            devtools_call(
                &self.webview,
                "Network.enable",
                r#"{"maxTotalBufferSize":0,"maxResourceBufferSize":0,"maxPostDataSize":0}"#,
            );
        }
    }

    fn unwatch_network(&self) {
        #[cfg(windows)]
        devtools_call(&self.webview, "Network.disable", "{}");
    }

    fn resume(&self) {
        #[cfg(windows)]
        {
            use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2_3;
            use windows::core::Interface;
            use wry::WebViewExtWindows;
            let core: windows::core::Result<ICoreWebView2_3> =
                unsafe { self.webview.controller().CoreWebView2() }.and_then(|c| c.cast());
            if let Err(e) = core.and_then(|core| unsafe { core.Resume() }) {
                tracing::debug!("could not resume a tab: {e}");
            }
        }
    }

    fn focus(&self) {
        let _ = self.webview.focus();
    }

    fn capture_png(&self, done: CaptureDone) {
        crate::capture::capture_png(&self.webview, None, done);
    }

    fn capture_page_png(&self, width: u32, height: u32, done: CaptureDone) {
        crate::capture::capture_png(&self.webview, Some((width, height)), done);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(windows)]
    fn browser_arguments_are_separate_flags_and_leave_protections_on() {
        for arg in BROWSER_ARGS.split(' ') {
            assert_eq!(arg.rfind("--"), Some(0), "one flag, not two joined: {arg}");
        }
        for unwanted in [
            "msSmartScreenProtection",
            "--disable-component-update",
            "--autoplay-policy",
        ] {
            assert!(!BROWSER_ARGS.contains(unwanted), "{unwanted}");
        }
    }

    #[test]
    fn a_download_never_takes_an_existing_name() {
        let dir = Path::new("D:/dl");
        let taken =
            |names: &'static [&'static str]| move |p: &Path| names.iter().any(|n| p == dir.join(n));
        assert_eq!(unique_path(dir, "a.zip", taken(&[])), dir.join("a.zip"));
        assert_eq!(
            unique_path(dir, "a.zip", taken(&["a.zip", "a (1).zip"])),
            dir.join("a (2).zip")
        );
        assert_eq!(
            unique_path(dir, "README", taken(&["README"])),
            dir.join("README (1)")
        );
        assert_eq!(
            unique_path(dir, ".env", taken(&[".env"])),
            dir.join(".env (1)")
        );
        assert_eq!(
            unique_path(dir, "x.tar.gz", taken(&["x.tar.gz"])),
            dir.join("x.tar (1).gz")
        );
    }
}
