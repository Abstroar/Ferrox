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

use std::path::PathBuf;

use tokio::sync::mpsc::UnboundedSender;
use wry::{
    dpi::{LogicalPosition, LogicalSize},
    Rect, WebViewBuilder,
};

use crate::PageEvent;

/// Where a view sits in the window, in logical pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Bounds {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// Called with a script's result, JSON-encoded as the engine returns it.
/// `Fn + Send` because that is what `wry` takes; it is still called once.
pub(crate) type ScriptDone = Box<dyn Fn(String) + Send + 'static>;
/// Called with a PNG of the viewport, or why there is none.
pub(crate) type CaptureDone = Box<dyn FnOnce(Result<Vec<u8>, String>) + 'static>;

/// Makes page views for one profile. Owns whatever the engine keeps per
/// profile — for WebView2, the user-data directory with its cookies and cache.
pub(crate) trait Engine {
    fn new_view(
        &mut self,
        window: &winit::window::Window,
        bounds: Bounds,
        events: UnboundedSender<PageEvent>,
    ) -> anyhow::Result<Box<dyn PageView>>;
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
}

// ── WebView2 ──────────────────────────────────────────────────────────────────

/// WebView2 through `wry`, one user-data directory per profile.
pub(crate) struct WebView2 {
    context: wry::WebContext,
}

impl WebView2 {
    /// `data_dir` is the profile's directory; WebView2 keeps cookies, storage
    /// and cache under it, which is what isolates profiles from each other.
    pub(crate) fn new(data_dir: Option<PathBuf>) -> Self {
        Self {
            context: wry::WebContext::new(data_dir),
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
        window: &winit::window::Window,
        bounds: Bounds,
        events: UnboundedSender<PageEvent>,
    ) -> anyhow::Result<Box<dyn PageView>> {
        let tx_title = events.clone();
        let tx_nav = events.clone();

        let builder = WebViewBuilder::new_as_child(window)
            .with_bounds(rect(bounds))
            .with_url("about:blank")
            .with_web_context(&mut self.context)
            .with_document_title_changed_handler(move |title: String| {
                let _ = tx_title.send(PageEvent::TitleChanged(title));
            })
            .with_navigation_handler(move |url: String| {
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
        let webview = builder
            .build()
            .map_err(|e| anyhow::anyhow!("WebView build failed: {e}"))?;
        #[cfg(windows)]
        watch_completion(&webview, events.clone())
            .map_err(|e| anyhow::anyhow!("WebView2 load events unavailable: {e}"))?;
        // Not fatal: without them the address bar misses same-document
        // changes and back/forward stay enabled, as before.
        #[cfg(windows)]
        if let Err(e) = watch_url_and_history(&webview, events) {
            tracing::warn!("WebView2 URL/history events unavailable: {e}");
        }
        Ok(Box::new(WebView2View { webview }))
    }
}

/// Subscribe to `NavigationCompleted` and send `NavFinished` with how the load
/// ended. Without this a tab would never leave its loading state, so a failure
/// to subscribe fails the view.
#[cfg(windows)]
fn watch_completion(
    webview: &wry::WebView,
    tx: UnboundedSender<PageEvent>,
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
                let outcome = if ok.as_bool() {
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

    fn focus(&self) {
        let _ = self.webview.focus();
    }

    fn capture_png(&self, done: CaptureDone) {
        crate::capture::capture_png(&self.webview, done);
    }
}
