//! ferrox-shell — window, event loop, and browser chrome
//!
//! This crate:
//!   - Creates a winit window and runs the event loop
//!   - Draws the egui browser chrome (tabs, address bar, AI sidebar)
//!   - Shows one page view per tab in the content area, made by the profile's
//!     page engine (`engine.rs`; WebView2 today), which also isolates profiles'
//!     cookies, storage and cache
//!   - Hosts the MCP server thread and applies its commands on the main thread
//!
//! # Threading
//!
//! Everything that touches a page view runs on the main thread — this is a
//! hard WebView2 requirement, not a preference, and part of `engine.rs`'s
//! contract for any engine. Background work (Claude
//! requests, favicon fetches) happens on the tokio runtime owned by
//! [`BrowserState`], and results come back over mpsc channels that `poll()`
//! drains once per frame. The MCP server runs on its own OS thread and reaches
//! the browser only through `ferrox-api`'s command bus, which the event loop
//! services in `AboutToWait`.
//!
//! See `docs/modules/ferrox-shell.md` for the full map.

mod approval;
mod audit;
mod capture;
mod cdp;
mod chrome;
#[cfg(feature = "dev-tools")]
mod devtools;
mod engine;
mod events;
mod pages;
mod sites;
use chrome::{draw_chrome, Component, Layout, Theme};
use pages::PagesState;
mod app;
mod chat;
mod dispatch;
mod downloads;
mod gate;
mod mcp;
mod netidle;
mod paint;
mod pdf;
mod pending;
mod persist;
mod picker;
mod scripts;
mod shots;
mod tabs;
#[cfg(test)]
mod testing;
mod urls;
mod waits;
pub use app::run;
use app::wake_loop;
use chat::{ai_model, chat_history, AiStreamEvent, ChatEntry, ChatStatus};
use dispatch::acts_on_page;
use downloads::{show_in_folder, Download, DownloadState};
use gate::SubmitCheck;
use pending::{PendingCaptureMap, PendingJsMap, JS_CALLBACK_TIMEOUT};
use persist::{open_store_for_profile, StorageHealth, STORE_UNAVAILABLE};
use picker::{draw_profile_picker, resolve_startup_profile, ProfilePickerState};
use scripts::{
    action_script, content_script, page_script, snapshot_script, JsTransformer, PageText,
};
use shots::{ElementShotEvent, ElementShotJob, FullPageEvent, FullPageJob};
use tabs::{
    marks_tab, new_view, permission_words, step_words, InternalPage, LoadOutcome, NavWaiter,
    PageEvent, StripMenu, TabGroup, TabState, MODEL_MARK_FOR, NAVIGATE_WAIT,
};
use urls::{address_to_url, page_origin, records_history};
use waits::WaitJob;

use anyhow::Result;
use engine::{Bounds, DownloadEvent, DownloadOutcome, Engine, HostWindow, PageView};
use ferrox_api::{
    BrowserCommand, BrowserResponse, CaptureOptions, CaptureScope, CommandReceiver, DownloadResult,
    ElementTarget, EventKind, NavOutcome, TextScope, WaitCondition,
};
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot};
use winit::{
    application::ApplicationHandler,
    event::{ElementState, WindowEvent},
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop},
    keyboard::{Key, NamedKey},
};

// ── Layout constants ─────────────────────────────────────────────────────────

const VIEWPORT_W: u32 = 1280;
const VIEWPORT_H: u32 = 800;
/// How often the open tabs are compared with the saved session, and written
/// if they changed. A crash loses at most this much.
const SESSION_SAVE_INTERVAL: Duration = Duration::from_secs(2);

// ── Sidebar tabs ──────────────────────────────────────────────────────────────

#[derive(PartialEq, Clone, Copy)]
enum SidebarTab {
    Ai,
    Bookmarks,
    /// The audit log: what models did in this profile over MCP.
    Activity,
}

/// How a profile is written to disk.
type SaveProfile = Box<dyn Fn(&ferrox_config::ProfileConfig) -> Result<()>>;

// ── Browser state ─────────────────────────────────────────────────────────────

struct BrowserState {
    store: Option<ferrox_store::Store>,
    profile: ferrox_config::ProfileConfig,
    /// Makes this profile's page views; owns its cookies, storage and cache.
    engine: Box<dyn Engine>,
    /// The window's size, and its call for attention. The engine has the
    /// window itself.
    window: Arc<dyn HostWindow>,
    /// Writes a changed profile to its `config.toml`. Tests replace it, so
    /// that none of them writes a real profile.
    save_profile: SaveProfile,
    /// Where each part of the chrome goes; the page gets what is left.
    layout: Layout,
    /// The chrome's look this frame, from the profile's `[theme]`.
    theme: Theme,
    /// The active page's rectangle last frame. When a bar comes or goes —
    /// a notice in the status bar, the find bar — it changes, and the pages
    /// are resized to match.
    page_shown: Option<Bounds>,
    /// Development commands that passed the tool policy, for the window to
    /// answer: they act on the chrome, which only the window can reach.
    #[cfg(feature = "dev-tools")]
    dev_queue: Vec<(ferrox_api::DevCommand, oneshot::Sender<BrowserResponse>)>,

    tabs: Vec<TabState>,
    active_tab: usize,

    alt_held: bool,
    ctrl_held: bool,
    shift_held: bool,

    groups: Vec<TabGroup>,
    next_group_id: usize,
    group_input: Option<String>,
    /// The tab the group-name field will put in the new group: the one a
    /// tab menu chose, or the active tab when `None`.
    group_input_tab: Option<String>,
    /// The tab-strip menu open after a right-click, if any.
    strip_menu: Option<StripMenu>,
    /// Started with `--mcp`.
    mcp: bool,
    /// The browser pages' own state.
    pages: PagesState,

    bookmarks_cache: Vec<ferrox_store::Bookmark>,
    bookmarks_dirty: bool,
    /// Storage failures, shown in the status bar.
    storage: StorageHealth,
    /// Every MCP command, recorded before it runs and finished when answered.
    audit: audit::AuditLog,
    /// What happened, for `browser_events` and `browser://events`.
    events: events::EventLog,
    /// MCP requests waiting for the user to allow them (`[mcp] confirm`).
    approvals: approval::Approvals,
    /// The countdown second the approval bar last showed, so it repaints
    /// once a second rather than every tick.
    approval_second: u64,
    /// The tabs, by id, and the active one — as the event log last saw them,
    /// so `poll` can record what was opened, closed and switched to, however
    /// it happened.
    seen_tabs: Vec<String>,
    seen_active: Option<String>,
    /// Which tabs were on which browser page, likewise.
    seen_internal: Vec<(String, Option<InternalPage>)>,
    /// Which MCP tools this profile allows, from `[mcp]` in its config.
    tool_policy: mcp::ToolPolicy,
    /// A problem with `[mcp]`, shown in the status bar until dismissed.
    policy_notice: Option<String>,
    /// This session's downloads, newest first.
    downloads: Vec<Download>,
    download_rx: mpsc::UnboundedReceiver<DownloadEvent>,
    /// Whether the download shelf is showing (when there is anything on it).
    shelf_open: bool,
    /// Whether the session is restored and saved: the profile's
    /// `startup.restore_session`, and never under `--mcp`.
    keeps_session: bool,
    /// The session as last written, to write only when it changes.
    saved_session: Option<ferrox_config::Session>,
    /// When to next compare the session with what was written.
    next_session_check: Instant,

    next_tab_id: usize,
    /// `(request id, raw JS result)` — the id is carried by the callback
    /// closure, which is what keeps concurrent results from being swapped.
    mcp_js_result_tx: mpsc::UnboundedSender<(u64, String)>,
    mcp_js_result_rx: mpsc::UnboundedReceiver<(u64, String)>,
    mcp_pending_js: PendingJsMap,

    /// `(request id, PNG bytes or why not)` from `capture::capture_png`. Same
    /// id-routed shape as the JS channel, for the same reason: two captures can
    /// be in flight and must not swap answers.
    mcp_capture_tx: mpsc::UnboundedSender<(u64, Result<Vec<u8>, String>)>,
    mcp_capture_rx: mpsc::UnboundedReceiver<(u64, Result<Vec<u8>, String>)>,
    mcp_pending_capture: PendingCaptureMap,

    /// Stage results for the full-page capture, if one is running. Not a
    /// `PendingMap`: a full-page capture is several round trips rather than
    /// one, and only ever one at a time, so it is a single job with a stage
    /// rather than a table of requests.
    /// Commands waiting on `submit.js` (`[mcp] confirm_submits`), by id.
    submit_checks: std::collections::HashMap<u64, SubmitCheck>,
    next_submit_check: u64,
    submit_tx: mpsc::UnboundedSender<(u64, String)>,
    submit_rx: mpsc::UnboundedReceiver<(u64, String)>,
    full_page_tx: mpsc::UnboundedSender<(u64, FullPageEvent)>,
    full_page_rx: mpsc::UnboundedReceiver<(u64, FullPageEvent)>,
    full_page: Option<FullPageJob>,
    next_full_page_id: u64,

    /// Element captures in progress, and their callbacks tagged by job id.
    element_tx: mpsc::UnboundedSender<(u64, ElementShotEvent)>,
    element_rx: mpsc::UnboundedReceiver<(u64, ElementShotEvent)>,
    element_shots: Vec<ElementShotJob>,
    next_element_shot_id: u64,

    /// Probe answers for `browser_wait_for`, tagged with their job's id.
    wait_tx: mpsc::UnboundedSender<(u64, String)>,
    wait_rx: mpsc::UnboundedReceiver<(u64, String)>,
    waits: Vec<WaitJob>,
    next_wait_id: u64,

    /// PDF pages being read as text.
    pdfs: pdf::Pdfs,

    /// Last, so dropped last: dropping it waits for its blocking tasks, and
    /// dropping `pdfs` is what stops a PDF worker one of them waits for.
    rt: tokio::runtime::Runtime,
}

impl BrowserState {
    /// `mcp`: started with `--mcp`, so the session is neither restored nor
    /// saved — a model's tabs do not become the profile's next session.
    fn new(
        profile: ferrox_config::ProfileConfig,
        window: Arc<winit::window::Window>,
        mcp: bool,
    ) -> Result<Self> {
        let mut storage = StorageHealth::default();
        let store = storage.check(
            "open this profile's history and bookmarks; they will not be saved",
            open_store_for_profile(&profile.name),
        );
        let data_dir = ferrox_config::profile_dir(&profile.name).ok();
        let download_dir = Some(profile.downloads.dir.trim())
            .filter(|d| !d.is_empty())
            .map(PathBuf::from);
        let (download_tx, download_rx) = mpsc::unbounded_channel::<DownloadEvent>();
        let engine = engine::WebView2::new(window.clone(), data_dir, download_dir, download_tx);
        let state = Self::with_parts(
            profile,
            window,
            Box::new(engine),
            download_rx,
            store,
            storage,
            mcp,
        )?;
        // The MCP thread reads it from here. One profile per process, set once.
        let _ = mcp::TOOL_POLICY.set(state.tool_policy.clone());
        Ok(state)
    }

    /// The browser on the window, engine and store it is given: what `new`
    /// makes from the profile, and tests from stand-ins (`testing.rs`).
    /// `download_rx` is where `engine` reports downloads; `storage` holds a
    /// failure to open the store, if there was one.
    fn with_parts(
        profile: ferrox_config::ProfileConfig,
        window: Arc<dyn HostWindow>,
        mut engine: Box<dyn Engine>,
        download_rx: mpsc::UnboundedReceiver<DownloadEvent>,
        store: Option<ferrox_store::Store>,
        mut storage: StorageHealth,
        mcp: bool,
    ) -> Result<Self> {
        let rt = tokio::runtime::Runtime::new()?;
        let audit = audit::AuditLog::load(store.as_ref(), &mut storage);
        let keeps_session = profile.startup.restore_session && !mcp;
        if let Some(s) = &store {
            if let Some(n) = storage.check(
                "trim old history",
                s.prune_history(profile.history.keep_days),
            ) {
                if n > 0 {
                    tracing::info!(
                        "history: {n} visit(s) older than {} days deleted",
                        profile.history.keep_days
                    );
                }
            }
        }
        let tool_policy = mcp::ToolPolicy::from_config(&profile.mcp);
        if let Some(e) = &tool_policy.error {
            tracing::warn!("{e}");
        } else {
            let (allowed, all) = tool_policy.counts();
            if allowed < all {
                tracing::info!("MCP: {allowed} of {all} tools allowed in this profile");
            }
        }

        let layout = Layout::from_ui(&profile.ui);
        let theme = Theme::from_config(&profile.theme);
        let (width, height) = window.logical_size();
        // The first tab, with nothing open beside or below it yet.
        let bounds = layout.page_rect(width, height, |c| {
            matches!(c, Component::Toolbar | Component::Tabs | Component::Status)
        });
        let (view, event_rx) = new_view(engine.as_mut(), bounds)?;
        let (mcp_js_tx, mcp_js_rx) = mpsc::unbounded_channel::<(u64, String)>();
        let (mcp_cap_tx, mcp_cap_rx) = mpsc::unbounded_channel::<(u64, Result<Vec<u8>, String>)>();
        let (full_page_tx, full_page_rx) = mpsc::unbounded_channel::<(u64, FullPageEvent)>();
        let (submit_tx, submit_rx) = mpsc::unbounded_channel::<(u64, String)>();
        let (wait_tx, wait_rx) = mpsc::unbounded_channel::<(u64, String)>();
        let (element_tx, element_rx) = mpsc::unbounded_channel::<(u64, ElementShotEvent)>();
        let initial_tab = TabState::new(view, event_rx, "tab-0".to_string());

        Ok(Self {
            rt,
            store,
            profile,
            engine,
            window,
            save_profile: Box::new(ferrox_config::save_profile),
            layout,
            theme,
            page_shown: None,
            #[cfg(feature = "dev-tools")]
            dev_queue: Vec::new(),
            tabs: vec![initial_tab],
            active_tab: 0,
            alt_held: false,
            ctrl_held: false,
            shift_held: false,
            groups: Vec::new(),
            next_group_id: 0,
            group_input: None,
            group_input_tab: None,
            strip_menu: None,
            mcp,
            pages: PagesState::default(),
            bookmarks_cache: Vec::new(),
            bookmarks_dirty: true,
            storage,
            audit,
            events: events::EventLog::default(),
            approvals: approval::Approvals::default(),
            approval_second: 0,
            seen_tabs: Vec::new(),
            seen_active: None,
            seen_internal: Vec::new(),
            policy_notice: tool_policy.error.clone(),
            keeps_session,
            downloads: Vec::new(),
            download_rx,
            shelf_open: false,
            saved_session: None,
            next_session_check: Instant::now() + SESSION_SAVE_INTERVAL,
            tool_policy,
            next_tab_id: 1,
            mcp_js_result_tx: mcp_js_tx,
            mcp_js_result_rx: mcp_js_rx,
            mcp_pending_js: PendingJsMap::default(),
            mcp_capture_tx: mcp_cap_tx,
            mcp_capture_rx: mcp_cap_rx,
            mcp_pending_capture: PendingCaptureMap::default(),
            submit_checks: std::collections::HashMap::new(),
            next_submit_check: 0,
            submit_tx,
            submit_rx,
            full_page_tx,
            full_page_rx,
            full_page: None,
            next_full_page_id: 0,
            element_tx,
            element_rx,
            element_shots: Vec::new(),
            next_element_shot_id: 0,
            wait_tx,
            wait_rx,
            waits: Vec::new(),
            next_wait_id: 0,
            pdfs: pdf::Pdfs::default(),
        })
    }

    fn tab(&self) -> &TabState {
        &self.tabs[self.active_tab]
    }
    fn tab_mut(&mut self) -> &mut TabState {
        &mut self.tabs[self.active_tab]
    }

    /// The profile's homepage as a full URL, or `None` when unset. Bare input
    /// goes through the same normalisation as the address bar.
    fn homepage_url(&self) -> Option<String> {
        let home = self.profile.startup.homepage.trim();
        if home.is_empty() {
            None
        } else {
            Some(address_to_url(home, self.profile.search.template()))
        }
    }

    /// Load the homepage into the first tab at launch, unless session restore
    /// has already put something there.
    fn open_startup_page(&mut self) {
        if self.tabs.iter().any(|t| !t.url_input.is_empty()) {
            return;
        }
        // A browser page as the home page: `ferrox://bookmarks`, say.
        if let Some(page) = InternalPage::from_url(&self.profile.startup.homepage) {
            self.show_internal(page);
            return;
        }
        if let Some(url) = self.homepage_url() {
            self.navigate_push(url);
        }
    }

    /// Whether a component of the chrome is showing for the tab at `tab_idx`.
    /// The sidebar belongs to a tab and shows only beside the active one;
    /// everything else belongs to the window.
    fn showing(&self, tab_idx: usize, c: Component) -> bool {
        match c {
            Component::Sidebar => tab_idx == self.active_tab && self.tabs[tab_idx].show_sidebar,
            Component::Find => self.tabs[tab_idx].find_bar_open,
            Component::Permission => !self.tabs[tab_idx].permissions.is_empty(),
            _ => self.bar_showing(c),
        }
    }

    /// Whether a component that belongs to the window is showing.
    fn bar_showing(&self, c: Component) -> bool {
        match c {
            Component::Toolbar | Component::Tabs => true,
            Component::Status => self.status_wanted(),
            Component::Shelf => self.shelf_showing(),
            Component::Approval => self.approvals.front().is_some(),
            Component::Sidebar => self.tab().show_sidebar,
            Component::Find => self.tab().find_bar_open,
            Component::Permission => !self.tab().permissions.is_empty(),
        }
    }

    /// Whether the status bar shows: always if the profile asks for it,
    /// otherwise only while it has a notice to give.
    fn status_wanted(&self) -> bool {
        self.profile.ui.status_bar || self.storage.error.is_some() || self.policy_notice.is_some()
    }

    /// Where the active tab's page view is, or `None` while a browser page
    /// shows in its place: what `paint.rs` needs to know of it.
    fn page_on_screen(&self) -> Option<Bounds> {
        match self.tab().internal {
            Some(_) => None,
            None => Some(self.page_bounds(self.active_tab)),
        }
    }

    /// The rectangle a tab's page view fills: the window, less the chrome
    /// showing for that tab.
    fn page_bounds(&self, tab_idx: usize) -> Bounds {
        self.page_rect(|c| self.showing(tab_idx, c))
    }

    /// The page rectangle for the active tab with the sidebar `open` or not,
    /// whatever it is now: what a tab about to open or toggle it will get.
    fn page_bounds_with(&self, sidebar: bool) -> Bounds {
        self.page_rect(|c| match c {
            Component::Sidebar => sidebar,
            _ => self.bar_showing(c),
        })
    }

    fn page_rect(&self, showing: impl Fn(Component) -> bool) -> Bounds {
        let (width, height) = self.window.logical_size();
        self.layout.page_rect(width, height, showing)
    }

    /// Recompute and apply bounds to one tab's WebView.
    fn apply_webview_bounds(&self, tab_idx: usize) {
        self.tabs[tab_idx]
            .view
            .set_bounds(self.page_bounds(tab_idx));
    }

    /// Resize all tabs' WebViews on window resize (only active tab is visible).
    fn resize_webviews(&self) {
        for i in 0..self.tabs.len() {
            self.apply_webview_bounds(i);
        }
    }

    /// Whether anything is in flight that `poll` must look at often: a
    /// callback or capture outstanding, a job or wait running, a page loading,
    /// an answer streaming, an approval counting down, the model's marker
    /// fading. While not, the event loop sleeps up to `IDLE_WAIT`.
    fn needs_ticks(&self) -> bool {
        !self.mcp_pending_js.is_empty()
            || !self.mcp_pending_capture.is_empty()
            || self.full_page.is_some()
            || !self.submit_checks.is_empty()
            || !self.element_shots.is_empty()
            || !self.waits.is_empty()
            || self.pdfs.busy()
            || self.approvals.front().is_some()
            || self.events.has_waiters()
            || self.audit.is_waiting()
            || self.tabs.iter().any(|t| {
                t.nav_loading
                    || t.ai_loading
                    || t.aborted.is_some()
                    || !t.nav_waiters.is_empty()
                    || t.model_working()
            })
    }

    /// Drain every channel and advance the MCP jobs. Called on every pass of
    /// the event loop, whether or not it repaints, so a result never waits on
    /// a redraw. Returns whether anything the chrome shows may have changed.
    fn poll(&mut self) -> bool {
        // Before the tabs' own events, so a tab is opened before it loads.
        self.record_tab_changes();
        let store = &self.store;
        let rt = &self.rt;
        let proxy = self.profile.network.proxy.as_deref();
        let model = ai_model(&self.profile);
        let mut changed = false;
        for tab in &mut self.tabs {
            changed |= tab.poll(rt, store, proxy, model, &mut self.storage);
        }
        changed |= self.poll_downloads();
        for tab in &mut self.tabs {
            for kind in tab.notices.drain(..) {
                self.events.record(Some(tab.tab_id.clone()), kind);
            }
        }
        self.events.poll(Instant::now());
        changed |= self.poll_approvals();
        self.poll_submit_checks();
        self.suspend_hidden_tabs(Instant::now());
        // Complete pending MCP JS-injection commands as their callbacks arrive,
        // matched by request id rather than by arrival order.
        while let Ok((id, raw)) = self.mcp_js_result_rx.try_recv() {
            if let Some((tab_id, nav, asker)) = self.mcp_pending_js.complete(id, raw) {
                self.read_pdf(&tab_id, nav, asker);
            }
        }
        self.mcp_pending_js.expire(JS_CALLBACK_TIMEOUT);

        // Same again for viewport captures. The capture's completion handler
        // already ran on this thread; this is where its bytes become a response.
        while let Ok((id, result)) = self.mcp_capture_rx.try_recv() {
            self.mcp_pending_capture.complete(id, result);
        }
        self.mcp_pending_capture.expire(JS_CALLBACK_TIMEOUT);

        self.poll_full_page();
        self.poll_waits();
        self.poll_element_shots();
        self.poll_pdf();
        // Last, so an answer produced above is logged and passed on this tick.
        changed |= self.audit.poll(self.store.as_ref(), &mut self.storage);
        if Instant::now() >= self.next_session_check {
            self.next_session_check = Instant::now() + SESSION_SAVE_INTERVAL;
            self.save_session();
        }
        changed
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
        if query.is_empty() {
            return;
        }
        let escaped = serde_json::to_string(query).unwrap_or_else(|_| "\"\"".to_string());
        let js = format!("window.find({escaped}, false, {backward}, true)");
        self.tabs[self.active_tab].view.run_script(&js);
    }

    fn refresh_bookmarks(&mut self) {
        if let Some(store) = &self.store {
            self.bookmarks_cache = self
                .storage
                .check("read bookmarks", store.bookmarks())
                .unwrap_or_default();
        }
        self.bookmarks_dirty = false;
    }

    /// Show a browser page: switch to a tab already showing it, else use the
    /// active tab if it is blank or on another browser page, else a new tab.
    fn open_internal(&mut self, page: InternalPage) {
        if let Some(i) = self.tabs.iter().position(|t| t.internal == Some(page)) {
            self.switch_tab(i);
            return;
        }
        let t = self.tab();
        let blank = t.internal.is_some()
            || (t.pending_url.is_none()
                && !t.nav_loading
                && (t.current_url.is_empty() || t.current_url == "about:blank"));
        if !blank {
            self.new_tab(Some("about:blank".into()));
        }
        self.show_internal(page);
    }

    /// Put a browser page in the active tab.
    fn show_internal(&mut self, page: InternalPage) {
        if page == InternalPage::Settings {
            self.pages.settings = None;
            self.pages.settings_notice = None;
        }
        self.pages.history = None;
        self.pages.confirm_clear = false;
        self.pages.bookmark_edit = None;
        if page == InternalPage::Bookmarks {
            self.refresh_bookmarks();
        }
        let tab = self.tab_mut();
        tab.internal = Some(page);
        tab.find_bar_open = false;
        tab.url_input = page.url().to_string();
        tab.view.set_visible(false);
    }

    /// Save the settings form and apply what can change while running.
    fn apply_settings(&mut self, new: ferrox_config::ProfileConfig) -> Result<(), String> {
        (self.save_profile)(&new).map_err(|e| format!("{e:#}"))?;
        let old = std::mem::replace(&mut self.profile, new);
        let p = &self.profile;
        self.keeps_session = p.startup.restore_session && !self.mcp;
        if p.downloads.dir != old.downloads.dir {
            let dir = Some(p.downloads.dir.trim())
                .filter(|d| !d.is_empty())
                .map(PathBuf::from);
            self.engine.set_download_dir(dir);
        }
        if p.history.keep_days != old.history.keep_days {
            if let Some(store) = &self.store {
                let days = p.history.keep_days;
                self.storage
                    .check("prune history", store.prune_history(days));
            }
        }
        Ok(())
    }

    /// Every tab on `url` shows its star filled, or empty.
    fn set_star(&mut self, url: &str, bookmarked: bool) {
        for tab in &mut self.tabs {
            if tab.current_url == url {
                tab.is_bookmarked = bookmarked;
            }
        }
    }

    fn toggle_bookmark(&mut self) {
        let url = self.tab().current_url.clone();
        let title = if self.tab().page_title.is_empty() {
            None
        } else {
            Some(self.tab().page_title.clone())
        };
        if let Some(store) = &self.store {
            if self.tabs[self.active_tab].is_bookmarked {
                self.storage
                    .check("remove the bookmark", store.remove_bookmark(&url));
            } else {
                self.storage.check(
                    "save the bookmark",
                    store.add_bookmark(&url, title.as_deref()),
                );
            }
            // A star that cannot be read is left as it was.
            let bookmarked = self
                .storage
                .check("read bookmarks", store.is_bookmarked(&url));
            if let Some(bookmarked) = bookmarked {
                self.set_star(&url, bookmarked);
            }
        }
        self.bookmarks_dirty = true;
    }
}

// Most tests sit beside the code they test, in each module. What needs the
// whole browser gets it from `testing.rs`, on a stand-in window and engine.
#[cfg(test)]
mod tests {
    /// Every symbol the chrome draws must be in egui's bundled fonts, or it
    /// shows as an empty box — as `▼` on group labels and `✕` once did.
    #[test]
    fn the_chrome_draws_no_missing_glyphs() {
        let ctx = egui::Context::default();
        let _ = ctx.run_ui(Default::default(), |_| {});
        let font = egui::FontId::proportional(12.0);
        let missing: Vec<char> = "◀▶⏵⏷⟳☆★⬇×⊗⊞⏳…“”⚠·—⚙"
            .chars()
            .filter(|c| !ctx.fonts_mut(|f| f.has_glyph(&font, *c)))
            .collect();
        assert!(missing.is_empty(), "not in the font: {missing:?}");
    }
}
