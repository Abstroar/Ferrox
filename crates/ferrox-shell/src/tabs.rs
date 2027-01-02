//! Tabs: per-tab state, groups, the events a page view sends, and opening,
//! closing, switching and suspending tabs.

use crate::netidle::{NetEvent, NetTracker};
use crate::urls::same_address;
use crate::*;

pub(crate) struct TabGroup {
    pub(crate) id: usize,
    pub(crate) name: String,
    pub(crate) color: [u8; 3],
    pub(crate) collapsed: bool,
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

/// A page the browser draws itself, in place of the tab's web page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InternalPage {
    Settings,
    History,
    Bookmarks,
}

impl InternalPage {
    pub(crate) const ALL: [InternalPage; 3] = [Self::Settings, Self::History, Self::Bookmarks];

    pub(crate) fn url(self) -> &'static str {
        match self {
            Self::Settings => "ferrox://settings",
            Self::History => "ferrox://history",
            Self::Bookmarks => "ferrox://bookmarks",
        }
    }

    pub(crate) fn title(self) -> &'static str {
        match self {
            Self::Settings => "Settings",
            Self::History => "History",
            Self::Bookmarks => "Bookmarks",
        }
    }

    /// `ferrox://settings`, with any case and a trailing `/`.
    pub(crate) fn from_url(raw: &str) -> Option<Self> {
        let raw = raw.trim().trim_end_matches('/').to_ascii_lowercase();
        Self::ALL.into_iter().find(|p| p.url() == raw)
    }
}

impl TabState {
    /// Whether the model used this tab within `MODEL_MARK_FOR`.
    pub(crate) fn model_working(&self) -> bool {
        self.model_at
            .is_some_and(|at| at.elapsed() < MODEL_MARK_FOR)
    }
}

/// How long a tab stays marked after the model last used it.
pub(crate) const MODEL_MARK_FOR: Duration = Duration::from_secs(4);

/// Whether `cmd` is the model working in the active tab, for the tab's
/// marker: what reads or acts on the page, and navigation. Listing tabs, or
/// the development tools, are not.
pub(crate) fn marks_tab(cmd: &BrowserCommand) -> bool {
    use BrowserCommand as C;
    acts_on_page(cmd) || matches!(cmd, C::Navigate { .. } | C::NewTab { .. } | C::GoBack)
}

/// What the model is doing, in a few words, for the address field while it
/// works in a tab: "Clicking e12", "Reading the page". Never what it types,
/// which may be a password, and never more than a short line.
pub(crate) fn step_words(cmd: &BrowserCommand) -> String {
    use ferrox_api::ElementTarget;
    use BrowserCommand as C;
    fn on(target: &ElementTarget) -> String {
        let t = match target {
            ElementTarget::Ref(r) => r.as_str(),
            ElementTarget::Selector(s) => s.as_str(),
        };
        if t.chars().count() > 32 {
            format!("{}…", t.chars().take(31).collect::<String>())
        } else {
            t.to_string()
        }
    }
    match cmd {
        C::Navigate { url } | C::NewTab { url: Some(url) } => match page_origin(url) {
            Some(site) => format!("Opening {}", site.split("://").nth(1).unwrap_or(&site)),
            None => "Opening a page".to_string(),
        },
        C::NewTab { url: None } => "Opening a tab".to_string(),
        C::GoBack => "Going back".to_string(),
        C::GoForward => "Going forward".to_string(),
        C::Reload => "Reloading".to_string(),
        C::GetPageText { .. } | C::GetPageHtml => "Reading the page".to_string(),
        C::Snapshot { .. } => "Looking at the page".to_string(),
        C::Screenshot { .. } => "Taking a screenshot".to_string(),
        C::ScreenshotElement { target, .. } => format!("Taking a screenshot of {}", on(target)),
        C::ExecuteJs { .. } => "Running a script".to_string(),
        C::Scroll { .. } => "Scrolling".to_string(),
        C::FindText { .. } => "Searching the page".to_string(),
        C::Click { target } => format!("Clicking {}", on(target)),
        C::Hover { target } => format!("Pointing at {}", on(target)),
        C::Type { target, .. } => format!("Typing into {}", on(target)),
        C::Select { target, .. } => format!("Choosing in {}", on(target)),
        C::PressKey { key, .. } => format!("Pressing {key}"),
        C::WaitFor { .. } => "Waiting".to_string(),
        _ => "Working".to_string(),
    }
}

/// What a right-click in the tab strip opened. Drawn inline in the strip,
/// not as a popup: anything egui draws over the page is hidden by it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StripMenu {
    /// Moving a tab, by id, between groups.
    Tab(String),
    /// A group, by id: ungroup it or close its tabs.
    Group(usize),
}

/// How a load ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LoadOutcome {
    Loaded,
    /// The page could not be loaded; why, in words.
    Failed(String),
    /// Another navigation started before this one finished. Not an error:
    /// that one's ending is the one that counts.
    Superseded,
    /// The navigation turned out to be a file, which went to the downloads;
    /// the tab stays on the page it was on.
    Download,
    /// The connection was aborted. Either a real failure or a download taking
    /// the navigation over — WebView2 can report the abort before the download
    /// starts — so it is decided within `ABORT_GRACE`.
    Aborted,
}

/// How long an aborted navigation waits for a download to claim it.
const ABORT_GRACE: Duration = Duration::from_millis(1500);

const ABORTED_REASON: &str = "the connection was closed by the server or the network";

impl LoadOutcome {
    /// From WebView2's `COREWEBVIEW2_WEB_ERROR_STATUS`.
    pub(crate) fn from_web_error(status: i32) -> Self {
        let why = match status {
            14 => return Self::Superseded,
            13 => "the site's address could not be found (DNS lookup failed)",
            12 | 6 => "the server could not be reached",
            11 => "the network connection was lost — the computer may be offline",
            9 => return Self::Aborted,
            10 => ABORTED_REASON,
            7 => "the server took too long to respond",
            1..=5 => "the site's security certificate is not valid",
            8 => "the server sent a response that is not valid HTTP",
            15 => "the page redirected in a way that could not be followed",
            17 => "the site requires a login",
            18 => "the proxy requires a login",
            _ => {
                return Self::Failed(format!(
                    "the page could not be loaded (WebView2 error {status})"
                ))
            }
        };
        Self::Failed(why.to_string())
    }
}

/// An MCP `browser_navigate` waiting for the load it started to end.
pub(crate) struct NavWaiter {
    pub(crate) reply: oneshot::Sender<BrowserResponse>,
    /// Whether the tab has started a navigation since the request — so a load
    /// already ending when it arrived is not taken for its own.
    pub(crate) started: bool,
    /// After this the request is answered anyway: the page is slow, not broken.
    pub(crate) deadline: Instant,
}

/// How long `browser_navigate` waits for the page before answering.
pub(crate) const NAVIGATE_WAIT: Duration = Duration::from_secs(30);

pub(crate) enum PageEvent {
    TitleChanged(String),
    /// A navigation began (fires for link clicks and address-bar navigations).
    NavStarted(String),
    /// A load ended — loaded, failed, or replaced by another navigation.
    NavFinished {
        url: String,
        outcome: LoadOutcome,
    },
    /// The page's URL changed. `same_document` is a `#hash` link or a
    /// `pushState` router — no `NavStarted`/`NavFinished` comes with it.
    UrlChanged {
        url: String,
        same_document: bool,
    },
    /// Whether back and forward can do anything now.
    HistoryChanged {
        back: bool,
        forward: bool,
    },
    /// The page asks for a permission (`kind`, WebView2's numbering; see
    /// `permission_words`). It waits until `PageView::answer_permission`.
    PermissionAsked {
        id: u64,
        kind: i32,
        uri: String,
    },
    /// A request began or ended, while the view is watching.
    Net(NetEvent),
}

/// A navigation that may not load a new document.
enum SameDocMove {
    /// To this address, which has a `#fragment`.
    Fragment(String),
    /// Back or forward, which `pushState` entries make same-document.
    /// `changed`: when the history moved. If the address stayed the same that
    /// is the only sign of it.
    History { changed: Option<Instant> },
}

/// How long after the history moves a back or forward that started no new
/// document is taken to be over. `NavStarted` for one that does comes first or
/// within this.
const HISTORY_MOVE_GRACE: Duration = Duration::from_millis(500);

/// A permission a page asked for, waiting in the permission bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PermissionAsk {
    pub(crate) id: u64,
    pub(crate) kind: i32,
    /// The host that asked, as the bar names it.
    pub(crate) site: String,
}

/// What a page asks to do, for "example.com wants to …". The numbers are
/// WebView2's `COREWEBVIEW2_PERMISSION_KIND`.
pub(crate) fn permission_words(kind: i32) -> &'static str {
    match kind {
        1 => "use your microphone",
        2 => "use your camera",
        3 => "know your location",
        4 => "show notifications",
        5 => "use your device's motion sensors",
        6 => "read your clipboard",
        7 => "download several files",
        8 => "read and change files on your computer",
        9 => "play sound and video by itself",
        10 => "use the fonts on your computer",
        11 => "take full control of your MIDI devices",
        12 => "place windows on your screens",
        _ => "use a feature ferrox does not know",
    }
}

/// The host a permission request came from: `https://a.example:8080/x`
/// gives `a.example:8080`. Anything else is shown as it came.
fn permission_site(uri: &str) -> String {
    match page_origin(uri) {
        Some(origin) => origin
            .split_once("://")
            .map_or(origin.clone(), |(_, host)| host.to_string()),
        None => uri.to_string(),
    }
}

pub(crate) struct TabState {
    /// The page this tab shows. Which engine renders it is `engine.rs`'s concern.
    pub(crate) view: Box<dyn PageView>,
    /// Receives `PageEvent`s from the engine's callbacks (title/nav changes).
    pub(crate) event_rx: mpsc::UnboundedReceiver<PageEvent>,

    // AI pipeline — two stages:
    //   Stage 1: ask_ai() calls evaluate_script_with_callback(innerText), result → page_text_rx
    //   Stage 2: poll() spawns a tokio task; reply → ai_reply_rx
    page_text_tx: mpsc::UnboundedSender<PageQuestion>,
    page_text_rx: mpsc::UnboundedReceiver<PageQuestion>,
    ai_reply_tx: mpsc::UnboundedSender<AiStreamEvent>,
    ai_reply_rx: mpsc::UnboundedReceiver<AiStreamEvent>,

    pub(crate) url_input: String,
    pub(crate) current_url: String,
    pub(crate) page_title: String,

    pub(crate) ai_input: String,
    /// This tab's conversation, oldest first. The last entry is the one
    /// streaming, while `ai_loading`.
    pub(crate) ai_chat: Vec<ChatEntry>,
    pub(crate) ai_loading: bool,
    /// Buffer for the "enter your API key" field, shown when no key is configured.
    pub(crate) api_key_input: String,
    pub(crate) show_sidebar: bool,
    pub(crate) sidebar_tab: SidebarTab,
    pub(crate) is_bookmarked: bool,
    /// When the model last used this tab: shown on the tab for
    /// `MODEL_MARK_FOR` afterwards, so the user can see where it is working.
    pub(crate) model_at: Option<Instant>,
    /// What the model last did in this tab, in a few words, shown with the
    /// marker: "click: ref=e12".
    pub(crate) model_step: String,

    pub(crate) nav_loading: bool,
    /// Whether a new document is on its way: between `NavStarted` and its end.
    loading_document: bool,
    /// A move asked for that may stay in the same document, and so end with
    /// `UrlChanged` alone.
    same_doc_move: Option<SameDocMove>,
    /// Documents loaded, so a wait can tell when the page was replaced.
    pub(crate) documents: u64,
    /// The page's open requests, once the model has used the tab.
    pub(crate) net: NetTracker,
    /// A restored tab's URL, loaded the first time the tab is shown — so a
    /// session of thirty tabs does not load thirty pages at launch.
    pub(crate) pending_url: Option<String>,
    /// Whether back and forward can do anything, as the engine last said.
    /// `None` until it says — then both buttons stay enabled.
    can_go: Option<(bool, bool)>,
    /// The title the page has reported since its navigation started, if any.
    /// `page_title` keeps the previous page's title until then, so it cannot
    /// say which page a title belongs to.
    nav_title: Option<String>,
    /// Whether the current navigation's visit is in history yet. A title that
    /// arrives after that updates the visit; one before goes in with it.
    visit_recorded: bool,
    /// Why the last load failed, until the next navigation starts.
    load_error: Option<String>,
    /// `browser_navigate` requests waiting for this tab's load to end.
    pub(crate) nav_waiters: Vec<NavWaiter>,
    /// When the last navigation was aborted and at what URL, until a download
    /// claims it or `ABORT_GRACE` makes it a failure.
    pub(crate) aborted: Option<(Instant, String)>,
    /// A browser page showing instead of the web page, whose view is hidden
    /// meanwhile. The web page underneath is kept: Back returns to it.
    pub(crate) internal: Option<InternalPage>,
    /// Events for the event log, collected by `poll` and taken by
    /// `BrowserState::poll`, which knows the tab's id is still current.
    pub(crate) notices: Vec<EventKind>,
    pub(crate) focus_address_bar: bool,
    pub(crate) group_id: Option<usize>,
    pub(crate) tab_id: String,

    pub(crate) find_bar_open: bool,
    pub(crate) find_query: String,
    pub(crate) focus_find_bar: bool,

    /// Origin (scheme + host[:port]) the current favicon was fetched for —
    /// avoids re-fetching on every navigation within the same site.
    favicon_origin: Option<String>,
    /// Decoded favicon pixels, awaiting texture upload on the next redraw.
    pub(crate) favicon_pixels: Option<(Vec<u8>, u32, u32)>,
    pub(crate) favicon_texture: Option<egui::TextureHandle>,
    favicon_tx: mpsc::UnboundedSender<(Vec<u8>, u32, u32)>,
    favicon_rx: mpsc::UnboundedReceiver<(Vec<u8>, u32, u32)>,

    /// Permissions the page asked for, oldest first, until the user answers.
    pub(crate) permissions: Vec<PermissionAsk>,

    /// Since when the tab has been out of sight; `None` while it is active.
    hidden_since: Option<Instant>,
    /// Whether the engine was asked to suspend the page. It may have
    /// declined; resuming is harmless either way.
    pub(crate) suspended: bool,

    /// How many navigations the tab has started: what tells a PDF read for
    /// this document from one for the document before.
    pub(crate) nav_count: u64,
    /// The PDF text read from this document, if it is one.
    pub(crate) pdf: Option<pdf::Read>,
    /// Sidebar questions about a PDF, for `poll_pdf` to take.
    pub(crate) pdf_asks: Vec<(u64, PageText, String)>,
}

/// A sidebar question with the page it is about, and, when the page says it
/// is a PDF whose text is still to be read, the navigation count then.
type PageQuestion = (PageText, String, Option<u64>);

/// Whether to suspend a tab now: it has been hidden for at least `after`
/// (`None`: never suspend), it is not suspended already, and nothing is
/// waiting on its page.
fn should_suspend(
    hidden_for: Duration,
    after: Option<Duration>,
    busy: bool,
    suspended: bool,
) -> bool {
    match after {
        Some(after) => !suspended && !busy && hidden_for >= after,
        None => false,
    }
}

impl TabState {
    pub(crate) fn new(
        view: Box<dyn PageView>,
        event_rx: mpsc::UnboundedReceiver<PageEvent>,
        tab_id: String,
    ) -> Self {
        let (page_text_tx, page_text_rx) = mpsc::unbounded_channel();
        let (ai_reply_tx, ai_reply_rx) = mpsc::unbounded_channel();
        let (favicon_tx, favicon_rx) = mpsc::unbounded_channel();
        Self {
            view,
            event_rx,
            page_text_tx,
            page_text_rx,
            ai_reply_tx,
            ai_reply_rx,
            url_input: String::new(),
            current_url: String::new(),
            page_title: String::new(),
            ai_input: String::new(),
            ai_chat: Vec::new(),
            ai_loading: false,
            api_key_input: String::new(),
            show_sidebar: false,
            sidebar_tab: SidebarTab::Ai,
            is_bookmarked: false,
            model_at: None,
            model_step: String::new(),
            nav_loading: false,
            loading_document: false,
            same_doc_move: None,
            documents: 0,
            net: NetTracker::default(),
            pending_url: None,
            can_go: None,
            nav_title: None,
            visit_recorded: false,
            load_error: None,
            nav_waiters: Vec::new(),
            aborted: None,
            internal: None,
            notices: Vec::new(),
            focus_address_bar: false,
            group_id: None,
            tab_id,

            find_bar_open: false,
            find_query: String::new(),
            focus_find_bar: false,

            favicon_origin: None,
            favicon_pixels: None,
            favicon_texture: None,
            favicon_tx,
            favicon_rx,
            permissions: Vec::new(),
            hidden_since: None,
            suspended: false,
            nav_count: 0,
            pdf: None,
            pdf_asks: Vec::new(),
        }
    }

    pub(crate) fn title_short(&self) -> &str {
        if let Some(page) = self.internal {
            return page.title();
        }
        if self.page_title.is_empty() {
            if self.current_url.is_empty() {
                "New Tab"
            } else {
                &self.current_url
            }
        } else {
            &self.page_title
        }
    }

    /// The URL the page is at now, as WebView2 reports it. `current_url` is only
    /// updated by `NavFinished`, which a same-document navigation — a `#hash`
    /// link, a `pushState` router — never sends; a click can cause either, so
    /// what the model is told comes from here. Falls back to `current_url`
    /// before the first navigation, when there is no source yet.
    pub(crate) fn live_url(&self) -> String {
        if let Some(page) = self.internal {
            return page.url().to_string();
        }
        if let Some(url) = &self.pending_url {
            return url.clone();
        }
        self.view.url().unwrap_or_else(|| self.current_url.clone())
    }

    pub(crate) fn navigate(&mut self, url: String) {
        self.leave_internal();
        self.pending_url = None;
        self.url_input = url.clone();
        // Going to the `#fragment` already showing moves nothing, and WebView2
        // reports nothing at all: there is no load to wait for. A page that
        // failed to load is not showing, and is loaded again.
        let there = !self.loading_document
            && self.load_error.is_none()
            && self.aborted.is_none()
            && url.contains('#')
            && self.view.url().is_some_and(|now| same_address(&now, &url));
        self.nav_loading = !there;
        // Only an address with a fragment can stay in the same document.
        self.same_doc_move = url
            .contains('#')
            .then(|| SameDocMove::Fragment(url.clone()));
        self.view.load_url(&url);
    }

    pub(crate) fn go_back(&mut self) {
        // Back from a browser page is the web page underneath it.
        if self.leave_internal() {
            return;
        }
        self.nav_loading = true;
        self.same_doc_move = Some(SameDocMove::History { changed: None });
        self.view.go_back();
    }

    /// Stop showing a browser page and show the web page again. Whether one
    /// was showing. Only an active tab is ever on one, so the view is shown.
    fn leave_internal(&mut self) -> bool {
        if self.internal.take().is_none() {
            return false;
        }
        self.url_input = self.current_url.clone();
        self.view.set_visible(true);
        true
    }

    pub(crate) fn go_forward(&mut self) {
        self.nav_loading = true;
        self.same_doc_move = Some(SameDocMove::History { changed: None });
        self.view.go_forward();
    }

    pub(crate) fn reload(&mut self) {
        self.nav_loading = true;
        self.same_doc_move = None;
        self.view.reload();
    }

    /// Whether going back can do anything; `true` when the engine has not said.
    pub(crate) fn can_go_back(&self) -> bool {
        // From a browser page, Back returns to the web page under it.
        self.internal.is_some() || self.can_go.is_none_or(|(back, _)| back)
    }

    pub(crate) fn can_go_forward(&self) -> bool {
        self.can_go.is_none_or(|(_, forward)| forward)
    }

    /// Track the page's requests from now on, if not already.
    pub(crate) fn watch_network(&mut self) {
        if self.net.watch() {
            self.view.watch_network();
        }
    }

    /// The URL moved within the document. If that is the move that was asked
    /// for, it is over: WebView2 sends no `NavStarted` or `NavFinished` for it.
    fn finish_same_document_move(&mut self, url: &str) {
        let arrived = match &self.same_doc_move {
            // WebView2 reports the address percent-encoded.
            Some(SameDocMove::Fragment(target)) => same_address(url, target),
            Some(SameDocMove::History { .. }) => true,
            None => false,
        };
        if arrived {
            self.end_same_document_move();
        }
    }

    fn end_same_document_move(&mut self) {
        self.same_doc_move = None;
        // A document still loading ends the loading state itself.
        if !self.loading_document {
            self.nav_loading = false;
        }
        for w in std::mem::take(&mut self.nav_waiters) {
            let _ = w.reply.send(BrowserResponse::Ok);
        }
    }

    /// Stage 1 of an AI query: ask the page for its text via JS. The callback
    /// pushes `(page_text, question)` onto `page_text_rx`, which `poll()` drains
    /// to spawn the actual Claude request.
    pub(crate) fn ask_ai(&mut self, question: String) {
        self.ai_loading = true;
        self.ai_chat.push(ChatEntry {
            question: question.clone(),
            answer: String::new(),
            status: ChatStatus::Streaming,
        });
        let tx = self.page_text_tx.clone();
        let q = question.clone();
        let nav = self.nav_count;
        let _ = self.view.run_script_with_result(
            &content_script(TextScope::Main),
            Box::new(move |result| {
                // A page whose script failed still gets its question answered,
                // just without the page.
                let page = serde_json::from_str::<PageText>(&result).unwrap_or_default();
                let pdf = (page.content_type == pdf::PDF_MIME).then_some(nav);
                let _ = tx.send((page, q.clone(), pdf));
            }),
        );
    }

    /// Ask Claude `question` about `page`, on the next `poll`.
    pub(crate) fn ask_with(&self, page: ferrox_ai::PageContext, question: String) {
        let page = PageText::from(page);
        let _ = self.page_text_tx.send((page, question, None));
    }

    /// The next sidebar question waiting for `poll`, taken, for tests.
    #[cfg(test)]
    pub(crate) fn take_question(&mut self) -> Option<(PageText, String)> {
        self.page_text_rx.try_recv().ok().map(|(p, q, _)| (p, q))
    }

    /// Decide an aborted navigation: it became a download, so the tab simply
    /// stays where it was, or it failed. Either way its waiters are answered.
    pub(crate) fn settle_abort(&mut self, became_download: bool) {
        let Some((_, url)) = self.aborted.take() else {
            return;
        };
        self.notices.push(EventKind::NavigationFinished {
            url: url.clone(),
            outcome: if became_download {
                NavOutcome::Download
            } else {
                NavOutcome::Failed
            },
            error: (!became_download).then(|| ABORTED_REASON.to_string()),
        });
        let error = (!became_download).then(|| {
            tracing::info!("load failed: {url}: {ABORTED_REASON}");
            self.load_error = Some(ABORTED_REASON.to_string());
            format!("could not load {url}: {ABORTED_REASON}")
        });
        let (done, waiting) = std::mem::take(&mut self.nav_waiters)
            .into_iter()
            .partition::<Vec<_>, _>(|w| w.started);
        self.nav_waiters = waiting;
        for w in done {
            let _ = w.reply.send(match &error {
                None => BrowserResponse::Ok,
                Some(e) => BrowserResponse::Error(e.clone()),
            });
        }
    }

    /// Drain all pending channels. Called each frame from BrowserState::poll().
    ///
    /// `proxy` is the profile's `network.proxy` setting, applied to both
    /// outbound HTTP paths spawned here: favicons and the Claude request.
    pub(crate) fn poll(
        &mut self,
        rt: &tokio::runtime::Runtime,
        store: &Option<ferrox_store::Store>,
        proxy: Option<&str>,
        model: &str,
        storage: &mut StorageHealth,
    ) -> bool {
        // Whether anything arrived, and so whether the chrome needs repainting.
        let mut changed = false;

        // Page lifecycle events from the engine
        while let Ok(evt) = self.event_rx.try_recv() {
            // Requests show nowhere in the chrome: no repaint for them.
            changed |= !matches!(evt, PageEvent::Net(_));
            match evt {
                PageEvent::Net(event) => self.net.apply(event, Instant::now()),
                PageEvent::TitleChanged(title) => {
                    self.page_title = title.clone();
                    if self.visit_recorded {
                        // The visit is already in history: give it its title.
                        // Also covers a single-page app retitling itself.
                        if let Some(s) = store {
                            storage.check(
                                "save history",
                                s.set_latest_history_title(&self.current_url, &title),
                            );
                        }
                    }
                    self.nav_title = Some(title);
                }
                PageEvent::NavStarted(url) => {
                    // What the old page asked for goes with it.
                    for ask in self.permissions.drain(..) {
                        self.view.answer_permission(ask.id, false);
                    }
                    self.nav_loading = true;
                    self.loading_document = true;
                    self.same_doc_move = None;
                    self.net.leaving();
                    self.nav_count += 1;
                    self.pdf = None;
                    self.load_error = None;
                    self.aborted = None;
                    for w in &mut self.nav_waiters {
                        w.started = true;
                    }
                    self.notices
                        .push(EventKind::NavigationStarted { url: url.clone() });
                    if self.internal.is_none() {
                        self.url_input = url;
                    }
                    self.nav_title = None;
                    self.visit_recorded = false;
                }
                PageEvent::HistoryChanged { back, forward } => {
                    self.can_go = Some((back, forward));
                    if let Some(SameDocMove::History { changed }) = &mut self.same_doc_move {
                        if !self.loading_document {
                            changed.get_or_insert_with(Instant::now);
                        }
                    }
                }
                PageEvent::PermissionAsked { id, kind, uri } => {
                    tracing::debug!(kind, %uri, "the page asks for a permission");
                    self.permissions.push(PermissionAsk {
                        id,
                        kind,
                        site: permission_site(&uri),
                    });
                }
                PageEvent::UrlChanged { url, same_document } => {
                    if !same_document {
                        self.net.left();
                    }
                    // WebView2 reports no source for some pages (`data:`);
                    // the URL the navigation started with stands.
                    if url.is_empty() {
                        continue;
                    }
                    if same_document {
                        self.finish_same_document_move(&url);
                    }
                    let moved = url != self.current_url;
                    self.current_url = url.clone();
                    if self.internal.is_none() {
                        self.url_input = url.clone();
                    }
                    // A new document is recorded by `NavFinished`. A same-document
                    // move is a visit too — an SPA's pages are all this — so it is
                    // recorded here, with the title the page has now.
                    if same_document && moved {
                        self.notices
                            .push(EventKind::UrlChanged { url: url.clone() });
                        if let Some(s) = store {
                            if records_history(&url) {
                                let title =
                                    Some(self.page_title.as_str()).filter(|t| !t.is_empty());
                                storage.check("save history", s.add_history(&url, title));
                                self.visit_recorded = true;
                            }
                            self.is_bookmarked = storage
                                .check("read bookmarks", s.is_bookmarked(&url))
                                .unwrap_or(false);
                        }
                    }
                }
                PageEvent::NavFinished { url, outcome } => {
                    if outcome == LoadOutcome::Superseded {
                        // The navigation that replaced it reports its own end.
                        continue;
                    }
                    self.nav_loading = false;
                    self.loading_document = false;
                    // Not for a download or an abort, which leave the page.
                    if matches!(outcome, LoadOutcome::Loaded | LoadOutcome::Failed(_)) {
                        self.documents += 1;
                    }
                    let url = if url.is_empty() {
                        self.url_input.clone()
                    } else {
                        url
                    };
                    self.current_url = url.clone();
                    if self.internal.is_none() {
                        self.url_input = url.clone();
                    }
                    if outcome == LoadOutcome::Aborted {
                        // Undecided: see `settle_abort`. Waiters keep waiting.
                        self.nav_loading = false;
                        self.aborted = Some((Instant::now(), url));
                        continue;
                    }
                    if let LoadOutcome::Failed(why) = &outcome {
                        tracing::info!("load failed: {url}: {why}");
                        self.load_error = Some(why.clone());
                    }
                    // The page it was on is still showing, and was already
                    // recorded when it loaded.
                    let downloaded = outcome == LoadOutcome::Download;
                    self.notices.push(EventKind::NavigationFinished {
                        url: url.clone(),
                        outcome: if downloaded {
                            NavOutcome::Download
                        } else if self.load_error.is_some() {
                            NavOutcome::Failed
                        } else {
                            NavOutcome::Loaded
                        },
                        error: self.load_error.clone(),
                    });
                    let reply = || match &self.load_error {
                        Some(why) => BrowserResponse::Error(format!("could not load {url}: {why}")),
                        None => BrowserResponse::Ok,
                    };
                    let (done, waiting) = std::mem::take(&mut self.nav_waiters)
                        .into_iter()
                        .partition::<Vec<_>, _>(|w| w.started);
                    self.nav_waiters = waiting;
                    for w in done {
                        let _ = w.reply.send(reply());
                    }
                    if self.load_error.is_some() || downloaded {
                        // An error page is not a visit.
                        continue;
                    }
                    if let Some(s) = store {
                        if records_history(&url) {
                            let title = self.nav_title.as_deref().filter(|t| !t.is_empty());
                            storage.check("save history", s.add_history(&url, title));
                            self.visit_recorded = true;
                        }
                        self.is_bookmarked = storage
                            .check("read bookmarks", s.is_bookmarked(&url))
                            .unwrap_or(false);
                    }

                    // Fetch the favicon once per origin — skip if we already have one.
                    if let Some(origin) = page_origin(&url) {
                        if self.favicon_origin.as_deref() != Some(origin.as_str()) {
                            self.favicon_origin = Some(origin.clone());
                            self.favicon_pixels = None;
                            self.favicon_texture = None;
                            let tx = self.favicon_tx.clone();
                            let proxy = proxy.map(str::to_owned);
                            rt.spawn(async move {
                                let favicon_url = format!("{origin}/favicon.ico");
                                let opts = ferrox_net::NetOptions {
                                    proxy,
                                    ..Default::default()
                                };
                                let net = match ferrox_net::NetClient::with_options(&opts) {
                                    Ok(n) => n,
                                    Err(e) => {
                                        tracing::warn!("favicon client: {e:#}");
                                        return;
                                    }
                                };
                                let Ok(resp) = net.fetch(&favicon_url).await else {
                                    return;
                                };
                                if !resp.status.is_success() {
                                    return;
                                }
                                let Ok(img) = image::load_from_memory(&resp.body) else {
                                    return;
                                };
                                let rgba = img.to_rgba8();
                                let (w, h) = rgba.dimensions();
                                let _ = tx.send((rgba.into_raw(), w, h));
                                wake_loop();
                            });
                        }
                    }
                }
            }
        }

        // A back or forward that kept the address and started no document.
        // `nav_loading` keeps the loop ticking until then.
        if let Some(SameDocMove::History { changed: Some(at) }) = self.same_doc_move {
            if !self.loading_document && at.elapsed() >= HISTORY_MOVE_GRACE {
                changed = true;
                self.end_same_document_move();
            }
        }

        // An abort no download claimed in time was a real failure.
        if self
            .aborted
            .as_ref()
            .is_some_and(|(at, _)| at.elapsed() >= ABORT_GRACE)
        {
            changed = true;
            self.settle_abort(false);
        }

        // A navigate request whose page is still loading is answered anyway.
        if self
            .nav_waiters
            .iter()
            .any(|w| Instant::now() >= w.deadline)
        {
            let (late, waiting) = std::mem::take(&mut self.nav_waiters)
                .into_iter()
                .partition::<Vec<_>, _>(|w| Instant::now() >= w.deadline);
            self.nav_waiters = waiting;
            for w in late {
                let _ = w.reply.send(BrowserResponse::Ok);
            }
        }

        // Favicon: decoded pixels arrived — texture is (re)created lazily on redraw
        while let Ok((rgba, w, h)) = self.favicon_rx.try_recv() {
            changed = true;
            self.favicon_pixels = Some((rgba, w, h));
            self.favicon_texture = None;
        }

        // Stage-1 AI: page text arrived → spawn a streaming Claude task
        while let Ok((page, question, pdf)) = self.page_text_rx.try_recv() {
            changed = true;
            if let Some(nav) = pdf {
                self.pdf_asks.push((nav, page, question));
                continue;
            }
            let page = page.into_context();
            let reply_tx = self.ai_reply_tx.clone();
            let stored_key = store
                .as_ref()
                .and_then(|s| storage.check("read the API key", s.get_api_key()))
                .flatten();
            let proxy = proxy.map(str::to_owned);
            let model = model.to_owned();
            let history = chat_history(&self.ai_chat);
            rt.spawn(async move {
                let client = match stored_key {
                    Some(key) => ferrox_ai::AiClient::new(key, proxy.as_deref()),
                    None => ferrox_ai::AiClient::from_env(proxy.as_deref()),
                };
                match client {
                    Ok(client) => {
                        let chunk_tx = reply_tx.clone();
                        let ask = ferrox_ai::Question {
                            model: &model,
                            page: Some(&page),
                            history: &history,
                            text: &question,
                        };
                        let result = client
                            .ask_stream(&ask, |chunk| {
                                let _ = chunk_tx.send(AiStreamEvent::Chunk(chunk.to_string()));
                            })
                            .await;
                        match result {
                            Ok(ending) => {
                                let _ = reply_tx.send(AiStreamEvent::Done(ending));
                            }
                            Err(e) => {
                                let _ =
                                    reply_tx.send(AiStreamEvent::Error(format!("Error: {e:#}")));
                            }
                        }
                    }
                    Err(e) => {
                        let _ =
                            reply_tx.send(AiStreamEvent::Error(format!("AI not available: {e:#}")));
                    }
                }
            });
        }

        // Stage-2 AI: streamed chunks arrive progressively; Done/Error end the turn
        while let Ok(evt) = self.ai_reply_rx.try_recv() {
            changed = true;
            let ends = !matches!(evt, AiStreamEvent::Chunk(_));
            // Only the streaming entry takes events; one cleared by "New chat"
            // mid-answer is gone, and its late events with it.
            if let Some(entry) = self
                .ai_chat
                .last_mut()
                .filter(|e| e.status == ChatStatus::Streaming)
            {
                entry.apply(evt);
            }
            if ends {
                self.ai_loading = false;
            }
        }
        changed
    }
}

/// A new page view at `bounds`, and the receiver its page
/// events arrive on, on the main thread.
pub(crate) fn new_view(
    engine: &mut dyn Engine,
    bounds: Bounds,
) -> Result<(Box<dyn PageView>, mpsc::UnboundedReceiver<PageEvent>)> {
    let (event_tx, event_rx) = mpsc::unbounded_channel::<PageEvent>();
    let view = engine.new_view(bounds, event_tx)?;
    Ok((view, event_rx))
}

impl BrowserState {
    /// Open a new tab and make it active.
    ///
    /// `url` navigates the new tab there. `None` falls back to the profile's
    /// `startup.homepage`, and leaves the tab blank when none is configured.
    pub(crate) fn new_tab(&mut self, url: Option<String>) {
        // The new tab becomes the active one, and opens without its sidebar.
        let bounds = self.page_bounds_with(false);
        let (view, event_rx) = match new_view(self.engine.as_mut(), bounds) {
            Ok(pair) => pair,
            Err(e) => {
                tracing::error!("new tab: WebView creation failed: {e:#}");
                return;
            }
        };
        let tab_id = format!("tab-{}", self.next_tab_id);
        self.next_tab_id += 1;
        self.tabs[self.active_tab].view.set_visible(false);
        self.tabs.push(TabState::new(view, event_rx, tab_id));
        self.active_tab = self.tabs.len() - 1;

        if url.is_none() {
            if let Some(page) = InternalPage::from_url(&self.profile.startup.homepage) {
                self.show_internal(page);
                return;
            }
        }
        if let Some(target) = url.or_else(|| self.homepage_url()) {
            self.navigate_push(target);
        }
    }

    /// Close the active tab.
    pub(crate) fn close_tab(&mut self) {
        self.close_tab_at(self.active_tab);
    }

    /// Close the tab at `idx`. Closing a background tab leaves the active one
    /// where it is; closing the active tab activates its neighbour. Closing
    /// the only tab replaces it with a fresh one — a new `TabState`, so no
    /// star, favicon, find bar or conversation survives from the old page.
    pub(crate) fn close_tab_at(&mut self, idx: usize) {
        if idx >= self.tabs.len() {
            return;
        }
        if self.tabs.len() == 1 {
            self.new_tab(None);
            if self.tabs.len() == 1 {
                // A new WebView could not be made; keep the one there is.
                return;
            }
        }
        let was_active = idx == self.active_tab;
        self.tabs[idx].view.set_visible(false);
        self.tabs.remove(idx);
        if idx < self.active_tab || self.active_tab >= self.tabs.len() {
            self.active_tab = self.active_tab.saturating_sub(1);
        }
        if was_active {
            let active = self.active_tab;
            // A restored tab never shown yet loads now, as in `switch_tab`.
            if let Some(url) = self.tabs[active].pending_url.take() {
                self.tabs[active].navigate(url);
            }
            self.apply_webview_bounds(active);
            self.tabs[active]
                .view
                .set_visible(self.tabs[active].internal.is_none());
            self.tabs[active].view.focus();
        }
        self.prune_empty_groups();
    }

    pub(crate) fn switch_tab(&mut self, new_idx: usize) {
        if new_idx == self.active_tab {
            return;
        }
        self.tabs[self.active_tab].view.set_visible(false);
        self.active_tab = new_idx;
        if std::mem::take(&mut self.tabs[new_idx].suspended) {
            self.tabs[new_idx].view.resume();
        }
        self.tabs[new_idx].hidden_since = None;
        if let Some(url) = self.tabs[new_idx].pending_url.take() {
            self.tabs[new_idx].navigate(url);
        }
        self.apply_webview_bounds(new_idx);
        let tab = &self.tabs[self.active_tab];
        tab.view.set_visible(tab.internal.is_none());
        self.tabs[self.active_tab].view.focus();
    }

    /// Record tabs opened, closed and switched to, and browser pages shown and
    /// left, by comparing with what the log saw last. Comparing rather than
    /// recording at each call site catches every way it can happen — the tab
    /// strip, a shortcut, a command, a page opening a window.
    pub(crate) fn record_tab_changes(&mut self) {
        let ids: Vec<String> = self.tabs.iter().map(|t| t.tab_id.clone()).collect();
        for gone in self.seen_tabs.iter().filter(|id| !ids.contains(id)) {
            self.events.record(Some(gone.clone()), EventKind::TabClosed);
        }
        for tab in self
            .tabs
            .iter()
            .filter(|t| !self.seen_tabs.contains(&t.tab_id))
        {
            let url = if tab.url_input.is_empty() {
                tab.live_url()
            } else {
                tab.url_input.clone()
            };
            self.events
                .record(Some(tab.tab_id.clone()), EventKind::TabOpened { url });
        }
        let active = self.tabs.get(self.active_tab).map(|t| t.tab_id.clone());
        if active != self.seen_active {
            if let Some(id) = &active {
                self.events
                    .record(Some(id.clone()), EventKind::TabActivated);
            }
        }
        let internal: Vec<(String, Option<InternalPage>)> = self
            .tabs
            .iter()
            .map(|t| (t.tab_id.clone(), t.internal))
            .collect();
        for (tab, (id, page)) in self.tabs.iter().zip(&internal) {
            let before = self
                .seen_internal
                .iter()
                .find(|(seen, _)| seen == id)
                .map(|(_, p)| *p);
            // A new tab's first page is said by its `tab_opened`.
            if before.is_some_and(|b| b != *page) {
                self.events.record(
                    Some(id.clone()),
                    EventKind::UrlChanged {
                        url: tab.live_url(),
                    },
                );
            }
        }
        self.seen_tabs = ids;
        self.seen_active = active;
        self.seen_internal = internal;
    }

    /// Suspend tabs left out of sight for `[tabs] suspend_after_minutes`, and
    /// resume the active one. Most of a tab's memory is its renderer, and a
    /// suspended page frees much of it and stops its timers. A tab that is
    /// loading, answering the sidebar, or that a model job is waiting on is
    /// left alone.
    pub(crate) fn suspend_hidden_tabs(&mut self, now: Instant) {
        let minutes = self.profile.tabs.suspend_after_minutes;
        let after = (minutes > 0).then(|| Duration::from_secs(u64::from(minutes) * 60));
        let jobs: Vec<&str> = self
            .waits
            .iter()
            .map(|j| j.tab_id.as_str())
            .chain(self.element_shots.iter().map(|j| j.tab_id.as_str()))
            .chain(self.full_page.as_ref().map(|j| j.tab_id.as_str()))
            .chain(self.pdfs.tabs())
            .collect();
        let busy: Vec<bool> = self
            .tabs
            .iter()
            .map(|t| t.nav_loading || t.ai_loading || jobs.contains(&t.tab_id.as_str()))
            .collect();
        let active = self.active_tab;
        for (i, tab) in self.tabs.iter_mut().enumerate() {
            if i == active {
                tab.hidden_since = None;
                if tab.suspended {
                    tab.view.resume();
                    tab.suspended = false;
                }
                continue;
            }
            let since = *tab.hidden_since.get_or_insert(now);
            if should_suspend(now.duration_since(since), after, busy[i], tab.suspended) {
                // With the Network domain on, suspending frees far less.
                if tab.net.unwatch() {
                    tab.view.unwatch_network();
                }
                tab.view.suspend();
                tab.suspended = true;
            }
        }
    }

    pub(crate) fn tab_index(&self, tab_id: &str) -> Option<usize> {
        self.tabs.iter().position(|t| t.tab_id == tab_id)
    }

    pub(crate) fn create_group(&mut self, name: &str) -> usize {
        let id = self.next_group_id;
        let color = GROUP_COLORS[id % GROUP_COLORS.len()];
        self.groups.push(TabGroup {
            id,
            name: name.to_string(),
            color,
            collapsed: false,
        });
        self.next_group_id += 1;
        id
    }

    pub(crate) fn assign_tab_to_group(&mut self, tab_idx: usize, group_id: Option<usize>) {
        if let Some(tab) = self.tabs.get_mut(tab_idx) {
            tab.group_id = group_id;
        }
        self.prune_empty_groups();
    }

    /// Take every tab out of a group, and the group away.
    pub(crate) fn ungroup(&mut self, group_id: usize) {
        for tab in &mut self.tabs {
            if tab.group_id == Some(group_id) {
                tab.group_id = None;
            }
        }
        self.prune_empty_groups();
    }

    /// Close every tab in a group. If they are all the tabs there are, one
    /// fresh tab is left, as closing the last tab always does.
    pub(crate) fn close_group(&mut self, group_id: usize) {
        let ids: Vec<String> = self
            .tabs
            .iter()
            .filter(|t| t.group_id == Some(group_id))
            .map(|t| t.tab_id.clone())
            .collect();
        for id in ids {
            if let Some(i) = self.tab_index(&id) {
                self.close_tab_at(i);
            }
        }
        self.prune_empty_groups();
    }

    /// A group with no tabs left is gone: its label would otherwise stay in
    /// the strip with nothing under it.
    fn prune_empty_groups(&mut self) {
        let tabs = &self.tabs;
        self.groups
            .retain(|g| tabs.iter().any(|t| t.group_id == Some(g.id)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_permission_request_names_its_site_and_what_it_wants() {
        assert_eq!(
            permission_site("https://a.example:8080/x?y"),
            "a.example:8080"
        );
        assert_eq!(permission_site("http://example.com"), "example.com");
        assert_eq!(permission_site("file:///C:/x.html"), "file:///C:/x.html");
        assert_eq!(permission_words(7), "download several files");
        assert_eq!(permission_words(2), "use your camera");
        assert_eq!(permission_words(99), "use a feature ferrox does not know");
    }

    use crate::netidle::NetEvent;
    use crate::testing::Browser;

    /// Send one page event to the first tab, and say whether `poll` reports a
    /// change to repaint.
    fn page_event(b: &mut Browser, event: PageEvent) -> bool {
        let sender = b.view(0).events.borrow().clone().unwrap();
        assert!(sender.send(event).is_ok());
        let state = &mut b.state;
        state.tabs[0].poll(&state.rt, &state.store, None, "", &mut state.storage)
    }

    fn run(b: &mut Browser, cmd: BrowserCommand) -> oneshot::Receiver<BrowserResponse> {
        let (tx, rx) = oneshot::channel();
        b.state.dispatch_command(cmd, tx);
        rx
    }

    fn asked(b: &Browser, tab: usize) -> Vec<&'static str> {
        b.view(tab).asked.borrow().clone()
    }

    fn click() -> BrowserCommand {
        BrowserCommand::Click {
            target: ferrox_api::ElementTarget::Ref("e1".into()),
        }
    }

    #[test]
    fn a_tab_is_watched_from_the_first_command_the_model_runs_in_it() {
        let mut b = Browser::new(900, 600, |_| {});
        run(&mut b, BrowserCommand::ListTabs);
        assert!(asked(&b, 0).is_empty(), "listing tabs is not using one");
        run(&mut b, click());
        run(&mut b, click());
        assert_eq!(asked(&b, 0), ["watch"]);
        run(&mut b, BrowserCommand::NewTab { url: None });
        assert_eq!(asked(&b, 1), ["watch"]);
    }

    #[test]
    fn suspending_a_tab_stops_watching_first_and_the_next_command_watches_again() {
        let mut b = Browser::new(900, 600, |_| {});
        run(&mut b, click());
        run(&mut b, BrowserCommand::NewTab { url: None });
        let now = Instant::now();
        b.state.suspend_hidden_tabs(now);
        b.state.suspend_hidden_tabs(now + Duration::from_secs(3600));
        assert_eq!(asked(&b, 0), ["watch", "unwatch", "suspend"]);
        b.state.switch_tab(0);
        run(&mut b, click());
        assert_eq!(asked(&b, 0).last(), Some(&"watch"));
    }

    #[test]
    fn a_request_is_no_reason_to_repaint_or_to_keep_the_loop_ticking() {
        let mut b = Browser::new(900, 600, |_| {});
        b.state.tab_mut().watch_network();
        let ticking = b.state.needs_ticks();
        let sent = NetEvent::Sent {
            id: "1".into(),
            url: "https://a.example/".into(),
            kind: "Fetch".into(),
        };
        assert!(!page_event(&mut b, PageEvent::Net(sent)));
        assert!(b.state.tab().net.state(Instant::now()).hold.is_some());
        assert_eq!(b.state.needs_ticks(), ticking);
        assert!(page_event(&mut b, PageEvent::TitleChanged("t".into())));
    }

    fn moved(url: &str) -> PageEvent {
        PageEvent::UrlChanged {
            url: url.into(),
            same_document: true,
        }
    }

    #[test]
    fn going_back_within_a_document_ends_the_loading_state() {
        let mut b = Browser::new(900, 600, |_| {});
        b.state.go_back();
        assert!(b.state.tab().nav_loading);
        page_event(&mut b, moved("https://a.example/one"));
        assert!(!b.state.tab().nav_loading);
    }

    #[test]
    fn a_navigation_to_a_fragment_is_answered_when_the_address_gets_there() {
        let mut b = Browser::new(900, 600, |_| {});
        let url = "https://a.example/#a b".to_string();
        let mut rx = run(&mut b, BrowserCommand::Navigate { url });
        page_event(&mut b, moved("https://a.example/#other"));
        assert!(rx.try_recv().is_err(), "the old page moving is not arrival");
        page_event(&mut b, moved("https://a.example/#a%20b"));
        assert!(matches!(rx.try_recv(), Ok(BrowserResponse::Ok)));
        assert!(!b.state.tab().nav_loading);
    }

    #[test]
    fn a_navigation_to_the_fragment_already_showing_is_answered_at_once() {
        let mut b = Browser::new(900, 600, |_| {});
        let url = "https://a.example/#h".to_string();
        b.state.tab_mut().view.load_url(&url);
        let mut rx = run(&mut b, BrowserCommand::Navigate { url });
        assert!(matches!(rx.try_recv(), Ok(BrowserResponse::Ok)));
        assert!(!b.state.tab().nav_loading);
    }

    #[test]
    fn a_change_of_address_within_the_old_page_does_not_end_a_real_navigation() {
        let mut b = Browser::new(900, 600, |_| {});
        let url = "https://b.example/".to_string();
        let mut rx = run(&mut b, BrowserCommand::Navigate { url: url.clone() });
        page_event(&mut b, moved("https://a.example/pushed"));
        assert!(b.state.tab().nav_loading);
        page_event(&mut b, PageEvent::NavStarted(url));
        // Nor once the new document is on its way, whatever was asked.
        b.state.go_back();
        page_event(&mut b, PageEvent::NavStarted("https://c.example/".into()));
        page_event(&mut b, moved("https://c.example/#x"));
        assert!(b.state.tab().nav_loading);
        assert!(rx.try_recv().is_err());
    }

    fn started(url: &str) -> PageEvent {
        PageEvent::NavStarted(url.into())
    }

    fn committed() -> PageEvent {
        PageEvent::UrlChanged {
            url: "https://b.example/".into(),
            same_document: false,
        }
    }

    /// A watched tab with one request open.
    fn fetching() -> Browser {
        let mut b = Browser::new(900, 600, |_| {});
        b.state.tab_mut().watch_network();
        let sent = NetEvent::Sent {
            id: "1".into(),
            url: "https://a.example/d".into(),
            kind: "Fetch".into(),
        };
        page_event(&mut b, PageEvent::Net(sent));
        b
    }

    fn held(b: &Browser) -> bool {
        b.state.tab().net.state(Instant::now()).hold.is_some()
    }

    #[test]
    fn a_new_document_forgets_the_requests_of_the_page_it_replaces() {
        let mut b = fetching();
        page_event(&mut b, started("https://b.example/"));
        assert!(held(&b), "the old page is still there");
        page_event(&mut b, committed());
        assert!(!held(&b));
    }

    #[test]
    fn the_old_page_moving_within_itself_does_not_forget_its_requests() {
        let mut b = fetching();
        page_event(&mut b, started("https://b.example/"));
        page_event(&mut b, moved("https://a.example/pushed"));
        assert!(held(&b));
    }

    #[test]
    fn going_back_while_a_document_loads_does_not_end_the_loading_state() {
        let mut b = Browser::new(900, 600, |_| {});
        page_event(&mut b, started("https://a.example/"));
        b.state.go_back();
        page_event(&mut b, moved("https://a.example/one"));
        assert!(b.state.tab().nav_loading);
    }

    #[test]
    fn a_navigation_to_the_address_showing_waits_while_a_document_loads() {
        let mut b = Browser::new(900, 600, |_| {});
        let url = "https://a.example/#h".to_string();
        b.state.tab_mut().view.load_url(&url);
        page_event(&mut b, started("https://c.example/"));
        let mut rx = run(&mut b, BrowserCommand::Navigate { url });
        assert!(rx.try_recv().is_err());
        assert!(b.state.tab().nav_loading);
    }

    #[test]
    fn a_page_that_failed_to_load_is_loaded_again_and_waited_for() {
        let url = "https://a.example/x#/route".to_string();
        for outcome in [
            LoadOutcome::Failed("no server".into()),
            LoadOutcome::Aborted,
        ] {
            let mut b = Browser::new(900, 600, |_| {});
            b.state.tab_mut().view.load_url(&url);
            page_event(
                &mut b,
                PageEvent::NavFinished {
                    url: url.clone(),
                    outcome,
                },
            );
            let mut rx = run(&mut b, BrowserCommand::Navigate { url: url.clone() });
            assert!(rx.try_recv().is_err(), "no answer before the load ends");
            assert!(b.state.tab().nav_loading);
        }
    }

    #[test]
    fn a_fragment_on_another_page_does_not_answer_a_navigation() {
        let mut b = Browser::new(900, 600, |_| {});
        let url = "https://A.example#h".to_string();
        let mut rx = run(&mut b, BrowserCommand::Navigate { url });
        page_event(&mut b, moved("https://a.example/other#h"));
        assert!(rx.try_recv().is_err());
        page_event(&mut b, moved("https://a.example/#h"));
        assert!(matches!(rx.try_recv(), Ok(BrowserResponse::Ok)));
    }

    fn history_changed() -> PageEvent {
        PageEvent::HistoryChanged {
            back: false,
            forward: true,
        }
    }

    /// As if the history had moved `HISTORY_MOVE_GRACE` ago.
    fn let_the_grace_pass(b: &mut Browser) {
        if let Some(SameDocMove::History { changed: Some(at) }) =
            &mut b.state.tab_mut().same_doc_move
        {
            *at -= HISTORY_MOVE_GRACE;
        }
        page_event(b, PageEvent::TitleChanged("t".into()));
    }

    #[test]
    fn going_back_to_the_same_address_ends_the_loading_state_after_a_moment() {
        let mut b = Browser::new(900, 600, |_| {});
        b.state.go_back();
        page_event(&mut b, history_changed());
        assert!(
            b.state.tab().nav_loading,
            "a new document may yet be starting"
        );
        let_the_grace_pass(&mut b);
        assert!(!b.state.tab().nav_loading);
    }

    #[test]
    fn going_back_to_another_document_stays_loading_until_it_has_loaded() {
        // Whichever of the two WebView2 reports first.
        for history_first in [true, false] {
            let mut b = Browser::new(900, 600, |_| {});
            b.state.go_back();
            let mut events = [history_changed(), started("https://a.example/")];
            if !history_first {
                events.reverse();
            }
            for event in events {
                page_event(&mut b, event);
            }
            let_the_grace_pass(&mut b);
            assert!(b.state.tab().nav_loading, "history first: {history_first}");
        }
    }

    #[test]
    fn a_click_approved_by_the_user_is_watched_before_it_runs() {
        let mut b = Browser::new(900, 600, |p| p.mcp.confirm = vec!["browser_click".into()]);
        let (tx, _rx) = oneshot::channel();
        b.state.dispatch_audited(click(), tx);
        assert!(asked(&b, 0).is_empty(), "nothing runs before the answer");
        b.state.decide_approval(crate::approval::Decision::Once);
        assert_eq!(asked(&b, 0), ["watch"]);
        assert_eq!(b.view(0).scripts.borrow().len(), 1);
    }

    #[test]
    fn a_hidden_tab_is_suspended_once_after_its_time_unless_busy_or_never() {
        let ten = Some(Duration::from_secs(600));
        let min = |m: u64| Duration::from_secs(m * 60);
        assert!(!should_suspend(min(9), ten, false, false), "too soon");
        assert!(should_suspend(min(10), ten, false, false));
        assert!(!should_suspend(min(30), ten, true, false), "busy");
        assert!(
            !should_suspend(min(30), ten, false, true),
            "already suspended"
        );
        assert!(!should_suspend(min(600), None, false, false), "never");
    }

    #[test]
    fn the_models_step_is_a_few_plain_words() {
        use ferrox_api::ElementTarget;
        let nav = BrowserCommand::Navigate {
            url: "https://www.example.com/a/b?c".into(),
        };
        assert_eq!(step_words(&nav), "Opening www.example.com");
        let click = BrowserCommand::Click {
            target: ElementTarget::Ref("e12".into()),
        };
        assert_eq!(step_words(&click), "Clicking e12");
        // What is typed is never shown: it may be a password.
        let typed = BrowserCommand::Type {
            target: ElementTarget::Selector("#password".into()),
            text: "hunter2".into(),
            clear: true,
            submit: false,
        };
        assert_eq!(step_words(&typed), "Typing into #password");
        let long = BrowserCommand::Hover {
            target: ElementTarget::Selector(
                "main > div.content > ul.items > li:nth-child(4)".into(),
            ),
        };
        assert!(step_words(&long).chars().count() <= "Pointing at ".len() + 32);
    }

    #[test]
    fn the_model_marks_the_tab_it_reads_acts_on_or_opens() {
        use ferrox_api::DevCommand;
        assert!(marks_tab(&BrowserCommand::GetPageHtml));
        assert!(marks_tab(&BrowserCommand::GoBack));
        assert!(marks_tab(&BrowserCommand::NewTab { url: None }));
        assert!(!marks_tab(&BrowserCommand::ListTabs));
        assert!(!marks_tab(&BrowserCommand::Dev(
            DevCommand::WindowScreenshot
        )));
    }

    #[test]
    fn browser_pages_are_found_by_their_address() {
        assert_eq!(
            InternalPage::from_url(" FERROX://Settings/ "),
            Some(InternalPage::Settings)
        );
        assert_eq!(
            InternalPage::from_url("ferrox://history"),
            Some(InternalPage::History)
        );
        assert_eq!(InternalPage::from_url("ferrox://nope"), None);
        assert_eq!(InternalPage::from_url("https://example.com"), None);
        for page in InternalPage::ALL {
            assert_eq!(InternalPage::from_url(page.url()), Some(page));
        }
    }

    #[test]
    fn web_errors_read_as_reasons() {
        assert_eq!(LoadOutcome::from_web_error(14), LoadOutcome::Superseded);
        assert_eq!(LoadOutcome::from_web_error(9), LoadOutcome::Aborted);
        let LoadOutcome::Failed(why) = LoadOutcome::from_web_error(13) else {
            panic!("a DNS failure is a failure");
        };
        assert!(why.contains("DNS"), "{why}");
        for status in [0, 1, 7, 11, 12, 99] {
            assert!(matches!(
                LoadOutcome::from_web_error(status),
                LoadOutcome::Failed(_)
            ));
        }
    }
}
