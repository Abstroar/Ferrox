//! ferrox-shell — window, event loop, and browser chrome
//!
//! This crate:
//!   - Creates a winit window and runs the event loop
//!   - Draws the egui browser chrome (tabs, address bar, AI sidebar)
//!   - Hosts one wry WebView2 child window per tab in the content area
//!   - Isolates profiles via per-profile wry WebContexts (cookies/cache/localStorage)
//!   - Hosts the MCP server thread and applies its commands on the main thread
//!
//! # Threading
//!
//! Everything that touches a `wry::WebView` runs on the main thread — this is a
//! hard WebView2 requirement, not a preference. Background work (Claude
//! requests, favicon fetches) happens on the tokio runtime owned by
//! [`BrowserState`], and results come back over mpsc channels that `poll()`
//! drains once per frame. The MCP server runs on its own OS thread and reaches
//! the browser only through `ferrox-api`'s command bus, which the event loop
//! services in `AboutToWait`.
//!
//! See `docs/modules/ferrox-shell.md` for the full map.

mod mcp;

use anyhow::Result;
use ferrox_api::{BrowserCommand, BrowserResponse, CommandReceiver};
use std::num::NonZeroU32;
use std::collections::VecDeque;
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot};
use winit::{
    event::{ElementState, Event, WindowEvent},
    event_loop::{ControlFlow, EventLoop},
    keyboard::{Key, NamedKey},
};
use wry::{
    dpi::{LogicalPosition, LogicalSize},
    PageLoadEvent, Rect, WebViewBuilder,
};

// ── Layout constants ─────────────────────────────────────────────────────────

const VIEWPORT_W:  u32 = 1280;
const VIEWPORT_H:  u32 = 800;
/// Height of the address-bar / toolbar egui panel.
const TOOLBAR_H:   u32 = 48;
/// Height of the tab-strip egui panel.
const TABSTRIP_H:  u32 = 28;
/// Height of the status-bar egui panel at the bottom.
const STATUSBAR_H: u32 = 20;
/// Y-coordinate where the wry content area begins (below top chrome panels).
const TOP_CHROME:  u32 = TOOLBAR_H + TABSTRIP_H;
/// Minimum AI sidebar width — WebView is narrowed by this when the sidebar is open.
const SIDEBAR_W:   u32 = 300;

// ── Sidebar tabs ──────────────────────────────────────────────────────────────

#[derive(PartialEq, Clone, Copy)]
enum SidebarTab { Ai, Bookmarks }

// ── MCP JS transformer ────────────────────────────────────────────────────────

/// Converts a raw JS callback string into the appropriate BrowserResponse variant.
enum JsTransformer { Text, Html, Exec }

impl JsTransformer {
    fn apply(self, raw: String) -> BrowserResponse {
        match self {
            Self::Text => BrowserResponse::Text(raw),
            Self::Html => BrowserResponse::Html(raw),
            Self::Exec => {
                let val = serde_json::from_str(&raw)
                    .unwrap_or_else(|_| serde_json::Value::String(raw));
                BrowserResponse::JsResult(val)
            }
        }
    }
}

// ── Tab groups ────────────────────────────────────────────────────────────────

struct TabGroup {
    id:        usize,
    name:      String,
    color:     [u8; 3],
    collapsed: bool,
}

const GROUP_COLORS: &[[u8; 3]] = &[
    [0xe8, 0x3a, 0x3a],
    [0xe8, 0x85, 0x1a],
    [0xe8, 0xd4, 0x1a],
    [0x1a, 0xe8, 0x5a],
    [0x1a, 0x8c, 0xe8],
    [0x8c, 0x1a, 0xe8],
    [0xe8, 0x1a, 0xa0],
];

// ── Events relayed from wry callbacks → main thread ──────────────────────────

enum PageEvent {
    TitleChanged(String),
    /// A navigation began (fires for link clicks and address-bar navigations).
    NavStarted(String),
    /// A page finished loading; String is the final URL.
    NavFinished(String),
}

/// Incremental events from the AI streaming task, relayed to the main thread.
enum AiStreamEvent {
    /// A text delta arrived — append to the in-progress response.
    Chunk(String),
    /// The stream finished successfully.
    Done,
    /// The stream failed; the string replaces the response as an error message.
    Error(String),
}

// ── Per-tab state ─────────────────────────────────────────────────────────────

struct TabState {
    /// The wry WebView2 child window for this tab's content area.
    webview:   wry::WebView,
    /// Receives `PageEvent`s from wry callbacks (title/nav changes).
    event_rx:  mpsc::UnboundedReceiver<PageEvent>,

    // AI pipeline — two stages:
    //   Stage 1: ask_ai() calls evaluate_script_with_callback(innerText), result → page_text_rx
    //   Stage 2: poll() spawns a tokio task; reply → ai_reply_rx
    page_text_tx: mpsc::UnboundedSender<(String, String)>,   // (page_text, question)
    page_text_rx: mpsc::UnboundedReceiver<(String, String)>,
    ai_reply_tx:  mpsc::UnboundedSender<AiStreamEvent>,
    ai_reply_rx:  mpsc::UnboundedReceiver<AiStreamEvent>,

    url_input:         String,
    current_url:       String,
    page_title:        String,

    ai_input:          String,
    ai_response:       String,
    ai_loading:        bool,
    /// Buffer for the "enter your API key" field, shown when no key is configured.
    api_key_input:     String,
    show_sidebar:      bool,
    sidebar_tab:       SidebarTab,
    is_bookmarked:     bool,

    nav_loading:       bool,
    focus_address_bar: bool,
    group_id:          Option<usize>,
    tab_id:            String,

    find_bar_open:     bool,
    find_query:        String,
    focus_find_bar:    bool,

    /// Origin (scheme + host[:port]) the current favicon was fetched for —
    /// avoids re-fetching on every navigation within the same site.
    favicon_origin:  Option<String>,
    /// Decoded favicon pixels, awaiting texture upload on the next redraw.
    favicon_pixels:  Option<(Vec<u8>, u32, u32)>,
    favicon_texture: Option<egui::TextureHandle>,
    favicon_tx:      mpsc::UnboundedSender<(Vec<u8>, u32, u32)>,
    favicon_rx:      mpsc::UnboundedReceiver<(Vec<u8>, u32, u32)>,
}

impl TabState {
    fn new(webview: wry::WebView, event_rx: mpsc::UnboundedReceiver<PageEvent>, tab_id: String) -> Self {
        let (page_text_tx, page_text_rx) = mpsc::unbounded_channel();
        let (ai_reply_tx,  ai_reply_rx)  = mpsc::unbounded_channel();
        let (favicon_tx,   favicon_rx)   = mpsc::unbounded_channel();
        Self {
            webview,
            event_rx,
            page_text_tx,
            page_text_rx,
            ai_reply_tx,
            ai_reply_rx,
            url_input:         String::new(),
            current_url:       String::new(),
            page_title:        String::new(),
            ai_input:          String::new(),
            ai_response:       String::new(),
            ai_loading:        false,
            api_key_input:     String::new(),
            show_sidebar:      false,
            sidebar_tab:       SidebarTab::Ai,
            is_bookmarked:     false,
            nav_loading:       false,
            focus_address_bar: false,
            group_id:          None,
            tab_id,

            find_bar_open:     false,
            find_query:        String::new(),
            focus_find_bar:    false,

            favicon_origin:  None,
            favicon_pixels:  None,
            favicon_texture: None,
            favicon_tx,
            favicon_rx,
        }
    }

    fn title_short(&self) -> &str {
        if self.page_title.is_empty() {
            if self.current_url.is_empty() { "New Tab" } else { &self.current_url }
        } else {
            &self.page_title
        }
    }

    fn navigate(&mut self, url: String) {
        self.url_input   = url.clone();
        self.nav_loading = true;
        let _ = self.webview.load_url(&url);
    }

    fn go_back(&mut self) {
        self.nav_loading = true;
        let _ = self.webview.evaluate_script("history.back()");
    }

    fn go_forward(&mut self) {
        self.nav_loading = true;
        let _ = self.webview.evaluate_script("history.forward()");
    }

    fn reload(&mut self) {
        if !self.current_url.is_empty() {
            self.nav_loading = true;
            let _ = self.webview.evaluate_script("location.reload()");
        }
    }

    /// Stage 1 of an AI query: ask the page for its text via JS. The callback
    /// pushes `(page_text, question)` onto `page_text_rx`, which `poll()` drains
    /// to spawn the actual Claude request.
    fn ask_ai(&mut self, question: String) {
        self.ai_loading  = true;
        self.ai_response = String::new();
        let tx = self.page_text_tx.clone();
        let q  = question.clone();
        let _ = self.webview.evaluate_script_with_callback(
            "JSON.stringify(document.body?.innerText ?? '')",
            move |result| {
                let text = serde_json::from_str::<String>(&result).unwrap_or(result);
                let _ = tx.send((text, q.clone()));
            },
        );
    }

    /// Drain all pending channels. Called each frame from BrowserState::poll().
    fn poll(&mut self, rt: &tokio::runtime::Runtime, store: &Option<ferrox_store::Store>) {
        // Page lifecycle events from wry
        while let Ok(evt) = self.event_rx.try_recv() {
            match evt {
                PageEvent::TitleChanged(title) => {
                    self.page_title = title.clone();
                    if let Some(s) = store {
                        let _ = s.add_history(&self.current_url, Some(&title));
                    }
                }
                PageEvent::NavStarted(url) => {
                    self.nav_loading = true;
                    self.url_input   = url;
                }
                PageEvent::NavFinished(url) => {
                    self.nav_loading = false;
                    self.current_url = url.clone();
                    self.url_input   = url.clone();
                    if let Some(s) = store {
                        let title = if self.page_title.is_empty() { None }
                                    else { Some(self.page_title.as_str()) };
                        let _ = s.add_history(&url, title);
                        self.is_bookmarked = s.is_bookmarked(&url).unwrap_or(false);
                    }

                    // Fetch the favicon once per origin — skip if we already have one.
                    if let Some(origin) = page_origin(&url) {
                        if self.favicon_origin.as_deref() != Some(origin.as_str()) {
                            self.favicon_origin  = Some(origin.clone());
                            self.favicon_pixels  = None;
                            self.favicon_texture = None;
                            let tx = self.favicon_tx.clone();
                            rt.spawn(async move {
                                let favicon_url = format!("{origin}/favicon.ico");
                                let Ok(net)  = ferrox_net::NetClient::new() else { return; };
                                let Ok(resp) = net.fetch(&favicon_url).await else { return; };
                                if !resp.status.is_success() { return; }
                                let Ok(img) = image::load_from_memory(&resp.body) else { return; };
                                let rgba = img.to_rgba8();
                                let (w, h) = rgba.dimensions();
                                let _ = tx.send((rgba.into_raw(), w, h));
                            });
                        }
                    }
                }
            }
        }

        // Favicon: decoded pixels arrived — texture is (re)created lazily on redraw
        while let Ok((rgba, w, h)) = self.favicon_rx.try_recv() {
            self.favicon_pixels  = Some((rgba, w, h));
            self.favicon_texture = None;
        }

        // Stage-1 AI: page text arrived → spawn a streaming Claude task
        while let Ok((page_text, question)) = self.page_text_rx.try_recv() {
            let reply_tx  = self.ai_reply_tx.clone();
            let stored_key = store.as_ref().and_then(|s| s.get_api_key().ok().flatten());
            rt.spawn(async move {
                let client = match stored_key {
                    Some(key) => ferrox_ai::AiClient::new(key),
                    None      => ferrox_ai::AiClient::from_env(),
                };
                match client {
                    Ok(client) => {
                        let chunk_tx = reply_tx.clone();
                        let result = client.ask_stream(&page_text, &question, |chunk| {
                            let _ = chunk_tx.send(AiStreamEvent::Chunk(chunk.to_string()));
                        }).await;
                        match result {
                            Ok(())  => { let _ = reply_tx.send(AiStreamEvent::Done); }
                            Err(e)  => { let _ = reply_tx.send(AiStreamEvent::Error(format!("Error: {e:#}"))); }
                        }
                    }
                    Err(e) => { let _ = reply_tx.send(AiStreamEvent::Error(format!("AI not available: {e:#}"))); }
                }
            });
        }

        // Stage-2 AI: streamed chunks arrive progressively; Done/Error end the turn
        while let Ok(evt) = self.ai_reply_rx.try_recv() {
            match evt {
                AiStreamEvent::Chunk(text) => self.ai_response.push_str(&text),
                AiStreamEvent::Done        => self.ai_loading = false,
                AiStreamEvent::Error(msg)  => { self.ai_response = msg; self.ai_loading = false; }
            }
        }
    }
}

// ── wry WebView construction ──────────────────────────────────────────────────

/// Build a child WebView with all lifecycle callbacks wired. Returns the WebView
/// and a receiver that delivers `PageEvent`s on the main thread.
fn build_webview(
    window:  &Arc<winit::window::Window>,
    web_ctx: &mut wry::WebContext,
) -> Result<(wry::WebView, mpsc::UnboundedReceiver<PageEvent>)> {
    let (event_tx, event_rx) = mpsc::unbounded_channel::<PageEvent>();

    let size      = window.inner_size().to_logical::<u32>(window.scale_factor());
    let content_h = size.height.saturating_sub(TOP_CHROME + STATUSBAR_H);

    let tx_title = event_tx.clone();
    let tx_nav   = event_tx.clone();
    let tx_load  = event_tx;

    let webview = WebViewBuilder::new_as_child(&**window)
        .with_bounds(Rect {
            position: LogicalPosition::new(0u32, TOP_CHROME).into(),
            size:     LogicalSize::new(size.width, content_h).into(),
        })
        .with_url("about:blank")
        .with_web_context(web_ctx)
        .with_document_title_changed_handler(move |title: String| {
            let _ = tx_title.send(PageEvent::TitleChanged(title));
        })
        .with_navigation_handler(move |url: String| {
            let _ = tx_nav.send(PageEvent::NavStarted(url));
            true
        })
        .with_on_page_load_handler(move |event, url: String| {
            if let PageLoadEvent::Finished = event {
                let _ = tx_load.send(PageEvent::NavFinished(url));
            }
        })
        .build()
        .map_err(|e| anyhow::anyhow!("WebView build failed: {e}"))?;

    Ok((webview, event_rx))
}

// ── Browser state ─────────────────────────────────────────────────────────────

struct BrowserState {
    rt:          tokio::runtime::Runtime,
    store:       Option<ferrox_store::Store>,
    profile:     ferrox_config::ProfileConfig,
    /// One WebContext per profile — provides isolated cookies/cache/localStorage.
    web_context: wry::WebContext,
    /// Kept so new_tab() can create WebView children.
    window:      Arc<winit::window::Window>,

    tabs:       Vec<TabState>,
    active_tab: usize,

    alt_held:  bool,
    ctrl_held: bool,
    shift_held: bool,

    groups:        Vec<TabGroup>,
    next_group_id: usize,
    group_input:   Option<String>,

    bookmarks_cache: Vec<ferrox_store::Bookmark>,
    bookmarks_dirty: bool,

    next_tab_id:      usize,
    mcp_js_result_tx: mpsc::UnboundedSender<String>,
    mcp_js_result_rx: mpsc::UnboundedReceiver<String>,
    mcp_pending_js:   VecDeque<(JsTransformer, oneshot::Sender<BrowserResponse>)>,
}

impl BrowserState {
    fn new(profile: ferrox_config::ProfileConfig, window: Arc<winit::window::Window>) -> Result<Self> {
        let rt    = tokio::runtime::Runtime::new()?;
        let store = open_store_for_profile(&profile.name);

        let data_dir    = ferrox_config::profile_dir(&profile.name).ok();
        let mut web_ctx = wry::WebContext::new(data_dir);

        let (webview, event_rx) = build_webview(&window, &mut web_ctx)?;
        let (mcp_js_tx, mcp_js_rx) = mpsc::unbounded_channel::<String>();
        let initial_tab = TabState::new(webview, event_rx, "tab-0".to_string());

        Ok(Self {
            rt,
            store,
            profile,
            web_context: web_ctx,
            window,
            tabs:          vec![initial_tab],
            active_tab:    0,
            alt_held:      false,
            ctrl_held:     false,
            shift_held:    false,
            groups:        Vec::new(),
            next_group_id: 0,
            group_input:   None,
            bookmarks_cache: Vec::new(),
            bookmarks_dirty: true,
            next_tab_id:      1,
            mcp_js_result_tx: mcp_js_tx,
            mcp_js_result_rx: mcp_js_rx,
            mcp_pending_js:   VecDeque::new(),
        })
    }

    fn tab(&self)         -> &TabState     { &self.tabs[self.active_tab] }
    fn tab_mut(&mut self) -> &mut TabState { &mut self.tabs[self.active_tab] }

    fn new_tab(&mut self) {
        let (webview, event_rx) = match build_webview(&self.window, &mut self.web_context) {
            Ok(pair) => pair,
            Err(e)   => { tracing::error!("new tab: WebView creation failed: {e:#}"); return; }
        };
        let tab_id = format!("tab-{}", self.next_tab_id);
        self.next_tab_id += 1;
        let _ = self.tabs[self.active_tab].webview.set_visible(false);
        self.tabs.push(TabState::new(webview, event_rx, tab_id));
        self.active_tab = self.tabs.len() - 1;
    }

    fn close_tab(&mut self) {
        if self.tabs.len() == 1 {
            let tab = &mut self.tabs[0];
            let _ = tab.webview.load_url("about:blank");
            tab.url_input.clear();
            tab.current_url.clear();
            tab.page_title.clear();
            tab.nav_loading = false;
            return;
        }
        let _ = self.tabs[self.active_tab].webview.set_visible(false);
        self.tabs.remove(self.active_tab);
        if self.active_tab >= self.tabs.len() {
            self.active_tab = self.tabs.len() - 1;
        }
        let _ = self.tabs[self.active_tab].webview.set_visible(true);
        let _ = self.tabs[self.active_tab].webview.focus();
    }

    fn switch_tab(&mut self, new_idx: usize) {
        if new_idx == self.active_tab { return; }
        let _ = self.tabs[self.active_tab].webview.set_visible(false);
        self.active_tab = new_idx;
        let sidebar_w = if self.tabs[new_idx].show_sidebar { SIDEBAR_W } else { 0 };
        self.apply_webview_bounds(new_idx, sidebar_w);
        let _ = self.tabs[self.active_tab].webview.set_visible(true);
        let _ = self.tabs[self.active_tab].webview.focus();
    }

    /// Recompute and apply bounds to the active tab's WebView.
    fn apply_webview_bounds(&self, tab_idx: usize, sidebar_w: u32) {
        let size      = self.window.inner_size().to_logical::<u32>(self.window.scale_factor());
        let content_h = size.height.saturating_sub(TOP_CHROME + STATUSBAR_H);
        let content_w = size.width.saturating_sub(sidebar_w);
        let _ = self.tabs[tab_idx].webview.set_bounds(Rect {
            position: LogicalPosition::new(0u32, TOP_CHROME).into(),
            size:     LogicalSize::new(content_w, content_h).into(),
        });
    }

    /// Resize all tabs' WebViews on window resize (only active tab is visible).
    fn resize_webviews(&self) {
        let size      = self.window.inner_size().to_logical::<u32>(self.window.scale_factor());
        let content_h = size.height.saturating_sub(TOP_CHROME + STATUSBAR_H);
        for (i, tab) in self.tabs.iter().enumerate() {
            let sidebar_w = if i == self.active_tab && tab.show_sidebar { SIDEBAR_W } else { 0 };
            let content_w = size.width.saturating_sub(sidebar_w);
            let _ = tab.webview.set_bounds(Rect {
                position: LogicalPosition::new(0u32, TOP_CHROME).into(),
                size:     LogicalSize::new(content_w, content_h).into(),
            });
        }
    }

    fn poll(&mut self) {
        let store = &self.store;
        let rt    = &self.rt;
        for tab in &mut self.tabs {
            tab.poll(rt, store);
        }
        // Complete pending MCP JS-injection commands as callbacks arrive
        while let Ok(raw) = self.mcp_js_result_rx.try_recv() {
            if let Some((transformer, tx)) = self.mcp_pending_js.pop_front() {
                let _ = tx.send(transformer.apply(raw));
            }
        }
    }

    // ── Navigation proxy methods ──────────────────────────────────────────────

    fn navigate_push(&mut self, url: String) {
        self.tabs[self.active_tab].navigate(url);
    }

    fn go_back(&mut self) {
        self.tabs[self.active_tab].go_back();
    }

    fn go_forward(&mut self) {
        self.tabs[self.active_tab].go_forward();
    }

    fn reload(&mut self) {
        self.tabs[self.active_tab].reload();
    }

    /// Find `query` in the active tab's page via `window.find()` JS injection.
    fn find_in_page(&self, query: &str, backward: bool) {
        if query.is_empty() { return; }
        let escaped = serde_json::to_string(query).unwrap_or_else(|_| "\"\"".to_string());
        let js = format!("window.find({escaped}, false, {backward}, true)");
        let _ = self.tabs[self.active_tab].webview.evaluate_script(&js);
    }

    fn ask_ai(&mut self, question: String) {
        self.tabs[self.active_tab].ask_ai(question);
    }

    // ── Session persistence ────────────────────────────────────────────────────

    /// If `startup.restore_tabs` is enabled, load the profile's saved session
    /// and open its URLs (the first tab reuses the initial blank tab).
    fn restore_session(&mut self) {
        if !self.profile.startup.restore_tabs { return; }
        let urls = ferrox_config::load_session(&self.profile.name).unwrap_or_default();
        for (i, url) in urls.into_iter().enumerate() {
            if i == 0 {
                self.navigate_push(url);
            } else {
                self.new_tab();
                self.navigate_push(url);
            }
        }
    }

    /// If `startup.restore_tabs` is enabled, persist the currently open tab
    /// URLs so they can be restored on the next launch.
    fn save_session(&self) {
        if !self.profile.startup.restore_tabs { return; }
        let urls: Vec<String> = self.tabs.iter()
            .map(|t| t.current_url.clone())
            .filter(|u| !u.is_empty())
            .collect();
        let _ = ferrox_config::save_session(&self.profile.name, &urls);
    }

    // ── Tab group management ──────────────────────────────────────────────────

    fn create_group(&mut self, name: &str) -> usize {
        let id    = self.next_group_id;
        let color = GROUP_COLORS[id % GROUP_COLORS.len()];
        self.groups.push(TabGroup { id, name: name.to_string(), color, collapsed: false });
        self.next_group_id += 1;
        id
    }

    fn assign_tab_to_group(&mut self, tab_idx: usize, group_id: Option<usize>) {
        if let Some(tab) = self.tabs.get_mut(tab_idx) {
            tab.group_id = group_id;
        }
    }

    fn refresh_bookmarks(&mut self) {
        if let Some(store) = &self.store {
            self.bookmarks_cache = store.bookmarks().unwrap_or_default();
        }
        self.bookmarks_dirty = false;
    }

    fn toggle_bookmark(&mut self) {
        let url   = self.tab().current_url.clone();
        let title = if self.tab().page_title.is_empty() { None }
                    else { Some(self.tab().page_title.clone()) };
        if let Some(store) = &self.store {
            if self.tab().is_bookmarked {
                let _ = store.remove_bookmark(&url);
            } else {
                let _ = store.add_bookmark(&url, title.as_deref());
            }
            let bookmarked = store.is_bookmarked(&url).unwrap_or(false);
            self.tab_mut().is_bookmarked = bookmarked;
        }
        self.bookmarks_dirty = true;
    }

    /// Dispatch a single MCP command on the main thread.
    /// Synchronous commands respond immediately via the oneshot sender.
    /// JS-injection commands queue a callback and complete via `poll()`.
    fn dispatch_command(&mut self, cmd: BrowserCommand, tx: oneshot::Sender<BrowserResponse>) {
        match cmd {
            BrowserCommand::Navigate { url } => {
                self.navigate_push(url);
                let _ = tx.send(BrowserResponse::Ok);
            }
            BrowserCommand::GetUrl => {
                let _ = tx.send(BrowserResponse::Url(self.tab().current_url.clone()));
            }
            BrowserCommand::ListTabs => {
                let tabs: Vec<ferrox_api::TabInfo> = self.tabs.iter().enumerate()
                    .map(|(i, t)| ferrox_api::TabInfo {
                        id:     t.tab_id.clone(),
                        url:    t.current_url.clone(),
                        title:  t.page_title.clone(),
                        active: i == self.active_tab,
                    })
                    .collect();
                let _ = tx.send(BrowserResponse::Tabs(tabs));
            }
            BrowserCommand::NewTab { url } => {
                self.new_tab();
                let new_id = self.tab().tab_id.clone();
                if let Some(u) = url {
                    self.navigate_push(u);
                }
                let _ = tx.send(BrowserResponse::TabId(new_id));
            }
            BrowserCommand::CloseTab { tab_id } => {
                if let Some(i) = self.tabs.iter().position(|t| t.tab_id == tab_id) {
                    self.active_tab = i;
                    self.close_tab();
                    let _ = tx.send(BrowserResponse::Ok);
                } else {
                    let _ = tx.send(BrowserResponse::Error(format!("tab not found: {tab_id}")));
                }
            }
            BrowserCommand::SwitchTab { tab_id } => {
                if let Some(i) = self.tabs.iter().position(|t| t.tab_id == tab_id) {
                    self.switch_tab(i);
                    let _ = tx.send(BrowserResponse::Ok);
                } else {
                    let _ = tx.send(BrowserResponse::Error(format!("tab not found: {tab_id}")));
                }
            }
            BrowserCommand::GoBack => {
                self.go_back();
                let _ = tx.send(BrowserResponse::Ok);
            }
            BrowserCommand::GoForward => {
                self.go_forward();
                let _ = tx.send(BrowserResponse::Ok);
            }
            BrowserCommand::Reload => {
                self.reload();
                let _ = tx.send(BrowserResponse::Ok);
            }
            BrowserCommand::Scroll { direction, pixels } => {
                let px = pixels.unwrap_or(200);
                let js = match direction {
                    ferrox_api::ScrollDirection::Up     => format!("window.scrollBy(0, -{})", px),
                    ferrox_api::ScrollDirection::Down   => format!("window.scrollBy(0, {})", px),
                    ferrox_api::ScrollDirection::Top    => "window.scrollTo(0, 0)".to_string(),
                    ferrox_api::ScrollDirection::Bottom =>
                        "window.scrollTo(0, document.body.scrollHeight)".to_string(),
                };
                let _ = self.tabs[self.active_tab].webview.evaluate_script(&js);
                let _ = tx.send(BrowserResponse::Ok);
            }
            BrowserCommand::FindText { query } => {
                let escaped = serde_json::to_string(&query)
                    .unwrap_or_else(|_| format!("\"{}\"", query));
                let js = format!("window.find({})", escaped);
                let _ = self.tabs[self.active_tab].webview.evaluate_script(&js);
                let _ = tx.send(BrowserResponse::Ok);
            }
            BrowserCommand::GetHistory { limit } => {
                let n = limit.unwrap_or(50) as u32;
                let entries = self.store.as_ref()
                    .and_then(|s| s.recent_history(n).ok())
                    .unwrap_or_default()
                    .into_iter()
                    .map(|e| ferrox_api::HistoryEntry {
                        url:        e.url,
                        title:      e.title,
                        visited_at: e.visited_at,
                    })
                    .collect();
                let _ = tx.send(BrowserResponse::History(entries));
            }
            BrowserCommand::GetBookmarks => {
                let entries = self.store.as_ref()
                    .and_then(|s| s.bookmarks().ok())
                    .unwrap_or_default()
                    .into_iter()
                    .map(|b| ferrox_api::BookmarkEntry { url: b.url, title: b.title })
                    .collect();
                let _ = tx.send(BrowserResponse::Bookmarks(entries));
            }
            BrowserCommand::AddBookmark { url, title } => {
                if let Some(store) = &self.store {
                    let _ = store.add_bookmark(&url, Some(&title));
                    self.bookmarks_dirty = true;
                }
                let _ = tx.send(BrowserResponse::Ok);
            }
            BrowserCommand::GetPageText => {
                let js_tx = self.mcp_js_result_tx.clone();
                let _ = self.tabs[self.active_tab].webview.evaluate_script_with_callback(
                    "document.body?.innerText ?? ''",
                    move |r| { let _ = js_tx.send(r); },
                );
                self.mcp_pending_js.push_back((JsTransformer::Text, tx));
            }
            BrowserCommand::GetPageHtml => {
                let js_tx = self.mcp_js_result_tx.clone();
                let _ = self.tabs[self.active_tab].webview.evaluate_script_with_callback(
                    "document.documentElement.outerHTML",
                    move |r| { let _ = js_tx.send(r); },
                );
                self.mcp_pending_js.push_back((JsTransformer::Html, tx));
            }
            BrowserCommand::ExecuteJs { code } => {
                let js_tx = self.mcp_js_result_tx.clone();
                let _ = self.tabs[self.active_tab].webview.evaluate_script_with_callback(
                    &code,
                    move |r| { let _ = js_tx.send(r); },
                );
                self.mcp_pending_js.push_back((JsTransformer::Exec, tx));
            }
            BrowserCommand::TakeScreenshot => {
                let _ = tx.send(BrowserResponse::Error("Screenshot not yet implemented".into()));
            }
        }
    }
}

// ── Storage helpers ───────────────────────────────────────────────────────────

fn open_store_for_profile(profile_name: &str) -> Option<ferrox_store::Store> {
    let path = ferrox_config::db_path(profile_name).ok()?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).ok()?;
    }
    match ferrox_store::Store::open(&path) {
        Ok(s)  => { tracing::info!("store opened at {}", path.display()); Some(s) }
        Err(e) => { tracing::warn!("could not open store: {e}"); None }
    }
}

// ── Theme engine ──────────────────────────────────────────────────────────────

fn build_visuals(theme: &ferrox_config::ThemeConfig) -> egui::Visuals {
    let bg  = theme.background_rgb();
    let pri = theme.primary_rgb();
    let lum = 0.299 * bg[0] as f32 + 0.587 * bg[1] as f32 + 0.114 * bg[2] as f32;
    let mut vis = if lum > 128.0 { egui::Visuals::light() } else { egui::Visuals::dark() };
    let bg_c  = egui::Color32::from_rgb(bg[0],  bg[1],  bg[2]);
    let pri_c = egui::Color32::from_rgb(pri[0], pri[1], pri[2]);
    vis.panel_fill              = bg_c;
    vis.window_fill             = bg_c;
    vis.selection.bg_fill       = pri_c.linear_multiply(0.5);
    vis.widgets.active.bg_fill  = pri_c;
    vis.widgets.hovered.bg_fill = pri_c.linear_multiply(0.7);
    vis
}

// ── egui chrome ───────────────────────────────────────────────────────────────

fn draw_chrome(ctx: &egui::Context, state: &mut BrowserState) {
    ctx.set_visuals(build_visuals(&state.profile.theme));

    // ── Toolbar ───────────────────────────────────────────────────────────────
    let mut addr_has_focus = false;
    egui::TopBottomPanel::top("toolbar").exact_height(TOOLBAR_H as f32).show(ctx, |ui| {
        ui.horizontal_centered(|ui| {
            if ui.button("◀").clicked() { state.go_back(); }
            if ui.button("▶").clicked() { state.go_forward(); }
            ui.separator();

            let was_open = state.tab().show_sidebar;
            let label = if was_open { "AI ▶" } else { "AI ◀" };
            if ui.button(label).clicked() {
                state.tab_mut().show_sidebar = !was_open;
                let new_sidebar_w = if !was_open { SIDEBAR_W } else { 0 };
                state.apply_webview_bounds(state.active_tab, new_sidebar_w);
            }

            let star = if state.tab().is_bookmarked { "★" } else { "☆" };
            if ui.button(star)
                .on_hover_text(if state.tab().is_bookmarked { "Remove bookmark  (Ctrl+D)" } else { "Bookmark this page  (Ctrl+D)" })
                .clicked()
                && !state.tab().current_url.is_empty()
            {
                state.toggle_bookmark();
            }
            ui.separator();

            let tab = state.tab_mut();
            let mut addr_edit = egui::TextEdit::singleline(&mut tab.url_input)
                .hint_text("Enter URL…")
                .desired_width(ui.available_width() - 70.0);
            if tab.focus_address_bar {
                addr_edit = addr_edit.cursor_at_end(true);
            }
            let resp = ui.add(addr_edit);
            if tab.focus_address_bar {
                resp.request_focus();
                tab.focus_address_bar = false;
            }
            addr_has_focus = resp.has_focus();

            if tab.nav_loading {
                ui.spinner();
                ctx.request_repaint();
            } else {
                let go    = ui.button("Go").clicked();
                let enter = resp.lost_focus() && ctx.input(|i| i.key_pressed(egui::Key::Enter));
                if go || enter {
                    let raw = state.tab().url_input.clone();
                    if !raw.is_empty() {
                        let url = normalise_url(&raw);
                        state.tab_mut().url_input = url.clone();
                        state.navigate_push(url);
                    }
                }
            }
        });
    });

    // ── Address bar history suggestions ──────────────────────────────────────
    if addr_has_focus {
        let query = state.tab().url_input.clone();
        let suggestions: Vec<ferrox_store::HistoryEntry> = if query.is_empty() {
            Vec::new()
        } else {
            state.store.as_ref()
                .and_then(|s| s.search_history(&query, 8).ok())
                .unwrap_or_default()
        };
        if !suggestions.is_empty() {
            egui::Area::new(egui::Id::new("addr_suggestions"))
                .fixed_pos(egui::pos2(70.0, TOOLBAR_H as f32))
                .show(ctx, |ui| {
                    egui::Frame::popup(ui.style()).show(ui, |ui| {
                        ui.set_min_width(320.0);
                        let mut chosen: Option<String> = None;
                        for entry in &suggestions {
                            let label = entry.title.as_deref().filter(|t| !t.is_empty())
                                .unwrap_or(&entry.url);
                            let text = format!("{label}  —  {}", entry.url);
                            if ui.selectable_label(false, text).clicked() {
                                chosen = Some(entry.url.clone());
                            }
                        }
                        if let Some(url) = chosen {
                            state.tab_mut().url_input = url.clone();
                            state.navigate_push(url);
                        }
                    });
                });
        }
    }

    // ── Tab strip ─────────────────────────────────────────────────────────────
    egui::TopBottomPanel::top("tabstrip").exact_height(TABSTRIP_H as f32).show(ctx, |ui| {
        ui.horizontal(|ui| {
            let mut activate_idx: Option<usize> = None;
            let mut close_idx:    Option<usize> = None;
            let mut toggle_group: Option<usize> = None;

            let group_snap: Vec<(usize, String, [u8; 3], bool)> = state.groups.iter()
                .map(|g| (g.id, g.name.clone(), g.color, g.collapsed))
                .collect();
            let n = state.tabs.len();

            // Grouped tabs
            for (gid, gname, gcolor, gcollapsed) in &group_snap {
                let [r, gc, b] = *gcolor;
                let col   = egui::Color32::from_rgb(r, gc, b);
                let arrow = if *gcollapsed { "▶" } else { "▼" };
                let lbl   = egui::RichText::new(format!("{arrow} {gname}")).color(col).small();
                if ui.small_button(lbl).on_hover_text("Collapse/expand group").clicked() {
                    toggle_group = Some(*gid);
                }
                if !gcollapsed {
                    let indices: Vec<usize> = state.tabs.iter().enumerate()
                        .filter(|(_, t)| t.group_id == Some(*gid))
                        .map(|(i, _)| i)
                        .collect();
                    for i in indices {
                        ensure_favicon_texture(ctx, &mut state.tabs[i]);
                        if let Some(tex) = &state.tabs[i].favicon_texture {
                            ui.image((tex.id(), egui::vec2(14.0, 14.0)));
                        }
                        let title = state.tabs[i].title_short().chars().take(16).collect::<String>();
                        let label = if state.tabs[i].nav_loading { format!("⏳ {title}") } else { title };
                        if ui.selectable_label(i == state.active_tab, &label).clicked() {
                            activate_idx = Some(i);
                        }
                        if n > 1 && ui.small_button("⊗").clicked() {
                            close_idx = Some(i);
                            break;
                        }
                    }
                }
                ui.separator();
            }

            // Ungrouped tabs
            let ungrouped: Vec<usize> = state.tabs.iter().enumerate()
                .filter(|(_, t)| t.group_id.is_none())
                .map(|(i, _)| i)
                .collect();
            for i in ungrouped {
                ensure_favicon_texture(ctx, &mut state.tabs[i]);
                if let Some(tex) = &state.tabs[i].favicon_texture {
                    ui.image((tex.id(), egui::vec2(14.0, 14.0)));
                }
                let title = state.tabs[i].title_short().chars().take(20).collect::<String>();
                let label = if state.tabs[i].nav_loading { format!("⏳ {title}") } else { title };
                if ui.selectable_label(i == state.active_tab, &label).clicked() {
                    activate_idx = Some(i);
                }
                if n > 1 && ui.small_button("⊗").clicked() {
                    close_idx = Some(i);
                    break;
                }
            }

            if ui.small_button("＋").clicked() {
                state.new_tab();
            }

            // Inline group-name input
            if let Some(ref mut name) = state.group_input {
                let resp = ui.add(
                    egui::TextEdit::singleline(name)
                        .hint_text("Group name…")
                        .desired_width(100.0),
                );
                resp.request_focus();
                let enter  = resp.lost_focus() && ctx.input(|i| i.key_pressed(egui::Key::Enter));
                let escape = ctx.input(|i| i.key_pressed(egui::Key::Escape));
                if enter {
                    let n = name.trim().to_string();
                    if !n.is_empty() {
                        let gid = state.create_group(&n);
                        let ai  = state.active_tab;
                        state.assign_tab_to_group(ai, Some(gid));
                    }
                    state.group_input = None;
                } else if escape {
                    state.group_input = None;
                }
            } else if ui.small_button("⊞")
                .on_hover_text("Add current tab to a new group  (Ctrl+Shift+G)")
                .clicked()
            {
                state.group_input = Some(String::new());
            }

            // Apply deferred mutations (avoids mid-render borrow conflicts)
            if let Some(i) = activate_idx { state.switch_tab(i); }
            if let Some(id) = toggle_group {
                if let Some(g) = state.groups.iter_mut().find(|g| g.id == id) {
                    g.collapsed = !g.collapsed;
                }
            }
            if let Some(i) = close_idx {
                state.tabs[i].group_id = None;
                state.active_tab = i;
                state.close_tab();
            }
        });
    });

    // ── Find-in-page bar (Ctrl+F) ────────────────────────────────────────────
    if state.tab().find_bar_open {
        egui::Area::new(egui::Id::new("find_bar"))
            .anchor(egui::Align2::RIGHT_TOP, egui::vec2(-12.0, TOP_CHROME as f32 + 6.0))
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    ui.horizontal(|ui| {
                        let tab = state.tab_mut();
                        let resp = ui.add(
                            egui::TextEdit::singleline(&mut tab.find_query)
                                .hint_text("Find in page…")
                                .desired_width(160.0),
                        );
                        if tab.focus_find_bar {
                            resp.request_focus();
                            tab.focus_find_bar = false;
                        }
                        let enter = resp.lost_focus() && ctx.input(|i| i.key_pressed(egui::Key::Enter));
                        let find_next = ui.button("Find").clicked() || enter;
                        let close     = ui.button("✕").clicked();

                        if find_next {
                            let query = state.tab().find_query.clone();
                            state.find_in_page(&query, false);
                        }
                        if close {
                            state.tab_mut().find_bar_open = false;
                        }
                    });
                });
            });
    }

    // ── Right sidebar (AI + Bookmarks) ───────────────────────────────────────
    if state.tab().show_sidebar {
        if state.bookmarks_dirty && state.tab().sidebar_tab == SidebarTab::Bookmarks {
            state.refresh_bookmarks();
        }
        egui::SidePanel::right("sidebar").min_width(SIDEBAR_W as f32).max_width(500.0).show(ctx, |ui| {
            // Tab selector
            ui.horizontal(|ui| {
                let ai_sel = state.tab().sidebar_tab == SidebarTab::Ai;
                if ui.selectable_label(ai_sel,      "AI").clicked()        { state.tab_mut().sidebar_tab = SidebarTab::Ai; }
                if ui.selectable_label(!ai_sel,     "Bookmarks").clicked() {
                    state.tab_mut().sidebar_tab = SidebarTab::Bookmarks;
                    if state.bookmarks_dirty { state.refresh_bookmarks(); }
                }
            });
            ui.separator();

            match state.tab().sidebar_tab {
                SidebarTab::Ai => {
                    ui.heading("Claude AI");
                    ui.separator();

                    let has_key = state.store.as_ref()
                        .and_then(|s| s.get_api_key().ok().flatten())
                        .is_some()
                        || std::env::var("ANTHROPIC_API_KEY").is_ok();

                    if !has_key {
                        ui.label("No Claude API key configured for this profile.");
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::TextEdit::singleline(&mut state.tab_mut().api_key_input)
                                    .password(true)
                                    .hint_text("sk-ant-…")
                                    .desired_width(ui.available_width() - 60.0),
                            );
                            if ui.button("Save").clicked() {
                                let key = state.tab().api_key_input.trim().to_string();
                                if !key.is_empty() {
                                    if let Some(store) = &state.store {
                                        let _ = store.set_api_key(&key);
                                    }
                                    state.tab_mut().api_key_input.clear();
                                }
                            }
                        });
                        ui.separator();
                    }

                    let page_title = state.tab().page_title.clone();
                    if !page_title.is_empty() {
                        ui.label(format!("Page: {page_title}"));
                        ui.separator();
                    }
                    let ir = ui.add(
                        egui::TextEdit::singleline(&mut state.tab_mut().ai_input)
                            .hint_text("Ask about this page…")
                            .desired_width(ui.available_width()),
                    );
                    let ask   = ui.button("Ask").clicked();
                    let enter = ir.lost_focus() && ctx.input(|i| i.key_pressed(egui::Key::Enter));
                    let (ai_ready, q) = {
                        let t = state.tab();
                        (!t.ai_input.is_empty() && !t.ai_loading, t.ai_input.clone())
                    };
                    if (ask || enter) && ai_ready {
                        state.tab_mut().ai_input.clear();
                        state.ask_ai(q);
                    }
                    ui.separator();
                    let tab = state.tab();
                    if !tab.ai_response.is_empty() {
                        let resp = tab.ai_response.clone();
                        egui::ScrollArea::vertical().show(ui, |ui| { ui.label(&resp); });
                        if tab.ai_loading { ui.spinner(); }
                    } else if tab.ai_loading {
                        ui.spinner();
                        ui.label("Asking Claude…");
                    } else {
                        ui.label("No response yet.");
                    }
                }
                SidebarTab::Bookmarks => {
                    ui.heading("Bookmarks");
                    ui.separator();
                    let bookmarks = state.bookmarks_cache.clone();
                    if bookmarks.is_empty() {
                        ui.label("No bookmarks yet.  Press ★ or Ctrl+D to add one.");
                    } else {
                        let mut navigate_url: Option<String> = None;
                        let mut remove_url:   Option<String> = None;
                        egui::ScrollArea::vertical().show(ui, |ui| {
                            for bm in &bookmarks {
                                let label = bm.title.as_deref().unwrap_or(&bm.url);
                                ui.horizontal(|ui| {
                                    if ui.link(label).on_hover_text(&bm.url).clicked() {
                                        navigate_url = Some(bm.url.clone());
                                    }
                                    if ui.small_button("✕").clicked() {
                                        remove_url = Some(bm.url.clone());
                                    }
                                });
                            }
                        });
                        if let Some(url) = navigate_url {
                            state.tab_mut().url_input = url.clone();
                            state.navigate_push(url);
                        }
                        if let Some(url) = remove_url {
                            if let Some(store) = &state.store {
                                let _ = store.remove_bookmark(&url);
                            }
                            if state.tab().current_url == url {
                                state.tab_mut().is_bookmarked = false;
                            }
                            state.bookmarks_dirty = true;
                            state.refresh_bookmarks();
                        }
                    }
                }
            }
        });
    }

    // ── Status bar ────────────────────────────────────────────────────────────
    egui::TopBottomPanel::bottom("statusbar").exact_height(STATUSBAR_H as f32).show(ctx, |ui| {
        ui.horizontal(|ui| {
            let url = &state.tab().current_url;
            if url.is_empty() { ui.label("Ready"); } else { ui.label(url.as_str()); }
        });
    });
}

/// Upload the tab's decoded favicon pixels to a GPU texture, if not done already.
fn ensure_favicon_texture(ctx: &egui::Context, tab: &mut TabState) {
    if tab.favicon_texture.is_some() { return; }
    let Some((rgba, w, h)) = &tab.favicon_pixels else { return; };
    let image = egui::ColorImage::from_rgba_unmultiplied([*w as usize, *h as usize], rgba);
    let tex = ctx.load_texture(format!("favicon-{}", tab.tab_id), image, egui::TextureOptions::default());
    tab.favicon_texture = Some(tex);
}

/// Extract `scheme://host[:port]` from a page URL, for building a
/// `/favicon.ico` request. Returns `None` for non-http(s) schemes.
fn page_origin(url: &str) -> Option<String> {
    if !(url.starts_with("http://") || url.starts_with("https://")) { return None; }
    let scheme_end   = url.find("://")?;
    let after_scheme = &url[scheme_end + 3..];
    let host_end     = after_scheme.find(['/', '?', '#']).unwrap_or(after_scheme.len());
    if host_end == 0 { return None; }
    Some(format!("{}{}", &url[..scheme_end + 3], &after_scheme[..host_end]))
}

/// Turn a bare user input string into a full URL.
fn normalise_url(raw: &str) -> String {
    if raw.starts_with("http://") || raw.starts_with("https://") || raw.starts_with("file://") {
        raw.to_string()
    } else if !raw.contains('.') {
        format!("https://{raw}.com")
    } else {
        format!("https://{raw}")
    }
}

// ── Software egui painter ─────────────────────────────────────────────────────

struct CpuTexture {
    pixels: Vec<[u8; 4]>,
    width:  usize,
    height: usize,
}

impl CpuTexture {
    fn empty() -> Self { Self { pixels: vec![[255, 255, 255, 255]], width: 1, height: 1 } }

    #[inline]
    fn sample(&self, u: f32, v: f32) -> [u8; 4] {
        let x = (u * self.width  as f32).clamp(0.0, self.width  as f32 - 1.0) as usize;
        let y = (v * self.height as f32).clamp(0.0, self.height as f32 - 1.0) as usize;
        self.pixels[y * self.width + x]
    }
}

fn apply_texture_delta(atlas: &mut CpuTexture, delta: &egui::TexturesDelta) {
    for (id, image_delta) in &delta.set {
        if *id != egui::TextureId::default() { continue; }
        let [w, h] = image_delta.image.size();
        let (ox, oy) = if let Some(pos) = image_delta.pos {
            (pos[0], pos[1])
        } else {
            atlas.pixels = vec![[0, 0, 0, 0]; w * h];
            atlas.width  = w;
            atlas.height = h;
            (0, 0)
        };
        match &image_delta.image {
            egui::ImageData::Font(font_img) => {
                for py in 0..h {
                    for px in 0..w {
                        let a   = (font_img.pixels[py * w + px] * 255.0) as u8;
                        let dst = (oy + py) * atlas.width + (ox + px);
                        if dst < atlas.pixels.len() { atlas.pixels[dst] = [255, 255, 255, a]; }
                    }
                }
            }
            egui::ImageData::Color(color_img) => {
                for py in 0..h {
                    for px in 0..w {
                        let c   = color_img.pixels[py * w + px];
                        let dst = (oy + py) * atlas.width + (ox + px);
                        if dst < atlas.pixels.len() {
                            atlas.pixels[dst] = [c.r(), c.g(), c.b(), c.a()];
                        }
                    }
                }
            }
        }
    }
}

fn paint_egui_software(
    prims:         &[egui::ClippedPrimitive],
    atlas:         &CpuTexture,
    buf:           &mut softbuffer::Buffer<'_, Arc<winit::window::Window>, Arc<winit::window::Window>>,
    win_w:         u32,
    win_h:         u32,
    pixels_per_pt: f32,
) {
    for cp in prims {
        let clip    = &cp.clip_rect;
        let clip_x0 = (clip.min.x * pixels_per_pt) as i32;
        let clip_y0 = (clip.min.y * pixels_per_pt) as i32;
        let clip_x1 = (clip.max.x * pixels_per_pt) as i32;
        let clip_y1 = (clip.max.y * pixels_per_pt) as i32;
        if let egui::epaint::Primitive::Mesh(mesh) = &cp.primitive {
            let use_atlas = mesh.texture_id == egui::TextureId::default();
            let indices   = &mesh.indices;
            let verts     = &mesh.vertices;
            for tri in 0..indices.len() / 3 {
                let i0 = indices[tri * 3]     as usize;
                let i1 = indices[tri * 3 + 1] as usize;
                let i2 = indices[tri * 3 + 2] as usize;
                if i0 >= verts.len() || i1 >= verts.len() || i2 >= verts.len() { continue; }
                let v0 = &verts[i0]; let v1 = &verts[i1]; let v2 = &verts[i2];
                let px = [v0.pos.x * pixels_per_pt, v1.pos.x * pixels_per_pt, v2.pos.x * pixels_per_pt];
                let py = [v0.pos.y * pixels_per_pt, v1.pos.y * pixels_per_pt, v2.pos.y * pixels_per_pt];
                let min_x = px.iter().cloned().fold(f32::INFINITY,     f32::min).floor() as i32;
                let max_x = px.iter().cloned().fold(f32::NEG_INFINITY, f32::max).ceil()  as i32;
                let min_y = py.iter().cloned().fold(f32::INFINITY,     f32::min).floor() as i32;
                let max_y = py.iter().cloned().fold(f32::NEG_INFINITY, f32::max).ceil()  as i32;
                let x0 = min_x.max(clip_x0).max(0);
                let x1 = max_x.min(clip_x1).min(win_w as i32 - 1);
                let y0 = min_y.max(clip_y0).max(0);
                let y1 = max_y.min(clip_y1).min(win_h as i32 - 1);
                for iy in y0..=y1 {
                    for ix in x0..=x1 {
                        let fx = ix as f32 + 0.5;
                        let fy = iy as f32 + 0.5;
                        if !point_in_triangle(fx, fy, px[0], py[0], px[1], py[1], px[2], py[2]) { continue; }
                        let (bx, by, bz) = barycentric(fx, fy, px[0], py[0], px[1], py[1], px[2], py[2]);
                        let vr = blend_u8(v0.color.r(), v1.color.r(), v2.color.r(), bx, by, bz);
                        let vg = blend_u8(v0.color.g(), v1.color.g(), v2.color.g(), bx, by, bz);
                        let vb = blend_u8(v0.color.b(), v1.color.b(), v2.color.b(), bx, by, bz);
                        let va = blend_u8(v0.color.a(), v1.color.a(), v2.color.a(), bx, by, bz);
                        let (r, g, b, a) = if use_atlas {
                            let u   = bx * v0.uv.x + by * v1.uv.x + bz * v2.uv.x;
                            let v   = bx * v0.uv.y + by * v1.uv.y + bz * v2.uv.y;
                            let tex = atlas.sample(u, v);
                            (
                                (vr as u32 * tex[0] as u32 / 255) as u8,
                                (vg as u32 * tex[1] as u32 / 255) as u8,
                                (vb as u32 * tex[2] as u32 / 255) as u8,
                                (va as u32 * tex[3] as u32 / 255) as u8,
                            )
                        } else {
                            (vr, vg, vb, va)
                        };
                        if a == 0 { continue; }
                        let idx = iy as usize * win_w as usize + ix as usize;
                        if idx >= buf.len() { continue; }
                        let existing = buf[idx];
                        let dst_r = ((existing >> 16) & 0xFF) as u8;
                        let dst_g = ((existing >>  8) & 0xFF) as u8;
                        let dst_b = ( existing        & 0xFF) as u8;
                        let af    = a as f32 / 255.0;
                        let out_r = (r as f32 * af + dst_r as f32 * (1.0 - af)) as u8;
                        let out_g = (g as f32 * af + dst_g as f32 * (1.0 - af)) as u8;
                        let out_b = (b as f32 * af + dst_b as f32 * (1.0 - af)) as u8;
                        buf[idx] = (0xFF << 24) | ((out_r as u32) << 16) | ((out_g as u32) << 8) | out_b as u32;
                    }
                }
            }
        }
    }
}

#[inline]
fn point_in_triangle(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32, cx: f32, cy: f32) -> bool {
    let d1 = sign(px, py, ax, ay, bx, by);
    let d2 = sign(px, py, bx, by, cx, cy);
    let d3 = sign(px, py, cx, cy, ax, ay);
    !((d1 < 0.0 || d2 < 0.0 || d3 < 0.0) && (d1 > 0.0 || d2 > 0.0 || d3 > 0.0))
}

#[inline]
fn sign(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    (px - bx) * (ay - by) - (ax - bx) * (py - by)
}

#[inline]
fn barycentric(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32, cx: f32, cy: f32) -> (f32, f32, f32) {
    let denom = (by - cy) * (ax - cx) + (cx - bx) * (ay - cy);
    if denom.abs() < 1e-10 { return (1.0/3.0, 1.0/3.0, 1.0/3.0); }
    let u = ((by - cy) * (px - cx) + (cx - bx) * (py - cy)) / denom;
    let v = ((cy - ay) * (px - cx) + (ax - cx) * (py - cy)) / denom;
    (u, v, 1.0 - u - v)
}

#[inline]
fn blend_u8(a: u8, b: u8, c: u8, wa: f32, wb: f32, wc: f32) -> u8 {
    (a as f32 * wa + b as f32 * wb + c as f32 * wc).clamp(0.0, 255.0) as u8
}

// ── Profile picker ────────────────────────────────────────────────────────────

struct ProfilePickerState {
    profiles:          Vec<String>,
    new_name:          String,
    error:             Option<String>,
    pending_selection: Option<String>,
}

fn resolve_startup_profile(
    profile_name: Option<String>,
) -> (Option<ferrox_config::ProfileConfig>, Option<Vec<String>>) {
    if let Some(name) = profile_name {
        let p = ferrox_config::load_or_create_profile(&name).unwrap_or_else(|e| {
            tracing::warn!("could not load profile '{name}': {e} — using defaults");
            ferrox_config::ProfileConfig::new(&name)
        });
        return (Some(p), None);
    }
    let profiles = ferrox_config::list_profiles().unwrap_or_default();
    match profiles.len() {
        0 => {
            let p = ferrox_config::load_or_create_profile("default").unwrap_or_else(|e| {
                tracing::warn!("could not create default profile: {e}");
                ferrox_config::ProfileConfig::new("default")
            });
            (Some(p), None)
        }
        1 => {
            let p = ferrox_config::load_or_create_profile(&profiles[0]).unwrap_or_else(|e| {
                tracing::warn!("could not load profile '{}': {e}", profiles[0]);
                ferrox_config::ProfileConfig::new(&profiles[0])
            });
            (Some(p), None)
        }
        _ => (None, Some(profiles)),
    }
}

fn draw_profile_picker(ctx: &egui::Context, picker: &mut ProfilePickerState) {
    egui::CentralPanel::default().show(ctx, |ui| {
        ui.vertical_centered(|ui| {
            ui.add_space(40.0);
            ui.heading("Choose a Profile");
            ui.add_space(24.0);
            egui::Grid::new("profile_grid")
                .num_columns(3)
                .spacing([16.0, 16.0])
                .show(ui, |ui| {
                    for (i, name) in picker.profiles.iter().enumerate() {
                        if i > 0 && i % 3 == 0 { ui.end_row(); }
                        let btn = egui::Button::new(egui::RichText::new(name).size(16.0))
                            .min_size(egui::vec2(140.0, 70.0));
                        if ui.add(btn).clicked() {
                            picker.pending_selection = Some(name.clone());
                        }
                    }
                });
            ui.add_space(32.0);
            ui.separator();
            ui.add_space(16.0);
            ui.label(egui::RichText::new("New profile").strong());
            ui.horizontal(|ui| {
                let response = ui.text_edit_singleline(&mut picker.new_name);
                let create   = ui.button("Create");
                if create.clicked()
                    || (response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)))
                {
                    let n = picker.new_name.trim().to_string();
                    if n.is_empty() {
                        picker.error = Some("Profile name cannot be empty.".into());
                    } else {
                        picker.error = None;
                        picker.pending_selection = Some(n);
                    }
                }
            });
            if let Some(err) = &picker.error {
                ui.colored_label(egui::Color32::RED, err);
            }
        });
    });
}

// ── Public entry point ────────────────────────────────────────────────────────

/// Open the browser window and run until it closes.
///
/// `profile_name` selects a profile directly; `None` shows the profile picker
/// (or auto-selects when zero or one profile exists). `mcp` additionally starts
/// the MCP stdio server on a dedicated thread.
pub fn run(profile_name: Option<String>, mcp: bool) -> Result<()> {
    // Create the MCP command bus and launch the server thread if requested.
    // The bus is created here (inside the shell) so MCP is not a separate layer.
    let mut cmd_rx: Option<CommandReceiver> = if mcp {
        let (sender, receiver) = ferrox_api::command_bus();
        std::thread::Builder::new()
            .name("ferrox-mcp".into())
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("MCP thread runtime");
                rt.block_on(mcp::serve(sender));
            })
            .expect("MCP thread spawn");
        Some(receiver)
    } else {
        None
    };
    let (initial_profile, picker_profiles) = resolve_startup_profile(profile_name);
    let window_title = match &initial_profile {
        Some(p) => format!("ferrox — {}", p.name),
        None    => "ferrox — Choose Profile".to_string(),
    };

    let event_loop = EventLoop::new()?;

    let window = Arc::new(
        event_loop.create_window(
            winit::window::Window::default_attributes()
                .with_title(window_title)
                .with_inner_size(winit::dpi::LogicalSize::new(VIEWPORT_W, VIEWPORT_H))
        )?,
    );

    let sb_context = softbuffer::Context::new(window.clone()).expect("softbuffer context");
    let mut surface = softbuffer::Surface::new(&sb_context, window.clone())
        .expect("softbuffer surface");

    let egui_ctx       = egui::Context::default();
    let mut egui_state = egui_winit::State::new(
        egui_ctx.clone(),
        egui::ViewportId::ROOT,
        &*window,
        None,
        None,
        None,
    );

    let mut browser_state: Option<BrowserState> = initial_profile
        .map(|p| BrowserState::new(p, window.clone()))
        .transpose()?;
    if let Some(st) = &mut browser_state {
        st.restore_session();
    }
    let mut picker: Option<ProfilePickerState> = picker_profiles.map(|profiles| {
        ProfilePickerState { profiles, new_name: String::new(), error: None, pending_selection: None }
    });
    let mut atlas = CpuTexture::empty();

    event_loop.run(move |event, elwt| {
        elwt.set_control_flow(ControlFlow::Poll);

        match event {
            Event::WindowEvent { event: ref wev, .. } => {
                let resp = egui_state.on_window_event(&window, wev);
                if resp.repaint { window.request_redraw(); }

                match wev {
                    WindowEvent::CloseRequested => {
                        if let Some(st) = &browser_state {
                            st.save_session();
                        }
                        elwt.exit();
                    }

                    WindowEvent::ModifiersChanged(mods) => {
                        if let Some(st) = &mut browser_state {
                            st.alt_held   = mods.state().alt_key();
                            st.ctrl_held  = mods.state().control_key();
                            st.shift_held = mods.state().shift_key();
                        }
                    }

                    WindowEvent::KeyboardInput { event: key_event, .. } => {
                        if key_event.state == ElementState::Pressed {
                            if let Key::Named(NamedKey::Escape) = &key_event.logical_key {
                                let find_open = browser_state.as_ref()
                                    .map(|st| st.tab().find_bar_open)
                                    .unwrap_or(false);
                                if find_open {
                                    if let Some(st) = &mut browser_state {
                                        st.tab_mut().find_bar_open = false;
                                    }
                                    window.request_redraw();
                                } else {
                                    elwt.exit();
                                }
                            }
                            if let Some(st) = &mut browser_state {
                                match &key_event.logical_key {
                                    Key::Named(NamedKey::ArrowLeft) if st.alt_held => {
                                        st.go_back();
                                        window.request_redraw();
                                    }
                                    Key::Named(NamedKey::ArrowRight) if st.alt_held => {
                                        st.go_forward();
                                        window.request_redraw();
                                    }
                                    Key::Character(c) if st.ctrl_held => {
                                        match c.as_str() {
                                            "l" | "L" if !st.shift_held => {
                                                st.tab_mut().focus_address_bar = true;
                                                window.request_redraw();
                                            }
                                            "r" | "R" if !st.shift_held => {
                                                st.reload();
                                                window.request_redraw();
                                            }
                                            "t" | "T" if !st.shift_held => {
                                                st.new_tab();
                                                window.request_redraw();
                                            }
                                            "w" | "W" if !st.shift_held => {
                                                st.close_tab();
                                                window.request_redraw();
                                            }
                                            "d" | "D" if !st.shift_held => {
                                                if !st.tab().current_url.is_empty() {
                                                    st.toggle_bookmark();
                                                    window.request_redraw();
                                                }
                                            }
                                            "f" | "F" if !st.shift_held => {
                                                st.tab_mut().find_bar_open  = true;
                                                st.tab_mut().focus_find_bar = true;
                                                window.request_redraw();
                                            }
                                            "g" | "G" if st.shift_held => {
                                                st.group_input = Some(String::new());
                                                window.request_redraw();
                                            }
                                            _ => {}
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }

                    WindowEvent::Resized(_) => {
                        if let Some(st) = &browser_state {
                            st.resize_webviews();
                        }
                        window.request_redraw();
                    }

                    WindowEvent::RedrawRequested => {
                        if let Some(st) = &mut browser_state {
                            st.poll();
                        }

                        if let Some(st) = &browser_state {
                            let title = &st.tab().page_title;
                            if title.is_empty() {
                                window.set_title(&format!("ferrox — {}", st.profile.name));
                            } else {
                                window.set_title(&format!("{title} — ferrox"));
                            }
                        }

                        let size  = window.inner_size();
                        let win_w = size.width.max(1);
                        let win_h = size.height.max(1);

                        let raw_input   = egui_state.take_egui_input(&window);
                        let full_output = egui_ctx.run(raw_input, |ctx| {
                            if let Some(p) = &mut picker {
                                draw_profile_picker(ctx, p);
                            } else if let Some(st) = &mut browser_state {
                                draw_chrome(ctx, st);
                            }
                        });
                        egui_state.handle_platform_output(&window, full_output.platform_output);
                        apply_texture_delta(&mut atlas, &full_output.textures_delta);

                        // Profile picker → browser transition
                        if let Some(chosen) =
                            picker.as_mut().and_then(|p| p.pending_selection.take())
                        {
                            match ferrox_config::load_or_create_profile(&chosen)
                                .and_then(|p| BrowserState::new(p, window.clone()))
                            {
                                Ok(mut bs) => {
                                    window.set_title(&format!("ferrox — {}", bs.profile.name));
                                    bs.restore_session();
                                    browser_state = Some(bs);
                                    picker        = None;
                                    window.request_redraw();
                                }
                                Err(e) => {
                                    tracing::error!("failed to start profile '{chosen}': {e}");
                                    if let Some(p) = &mut picker {
                                        p.error = Some(format!("{e}"));
                                    }
                                }
                            }
                        }

                        // softbuffer — paints only the egui chrome; wry child window covers content
                        surface
                            .resize(
                                NonZeroU32::new(win_w).unwrap(),
                                NonZeroU32::new(win_h).unwrap(),
                            )
                            .expect("resize softbuffer");

                        let mut buf = surface.buffer_mut().expect("softbuffer buffer");
                        buf.fill(0xFF_F8_F8_F8_u32);

                        let clipped = egui_ctx.tessellate(
                            full_output.shapes,
                            full_output.pixels_per_point,
                        );
                        paint_egui_software(
                            &clipped, &atlas, &mut buf,
                            win_w, win_h, full_output.pixels_per_point,
                        );
                        buf.present().expect("softbuffer present");
                    }

                    _ => {}
                }
            }

            Event::AboutToWait => {
                // Poll the MCP command bus (non-blocking — never stalls the event loop)
                if let Some(rx) = &mut cmd_rx {
                    while let Some((cmd, tx)) = rx.try_recv() {
                        if let Some(st) = &mut browser_state {
                            st.dispatch_command(cmd, tx);
                        } else {
                            let _ = tx.send(BrowserResponse::Error("browser not ready".into()));
                        }
                    }
                }
                window.request_redraw();
            }

            _ => {}
        }
    })?;

    Ok(())
}
