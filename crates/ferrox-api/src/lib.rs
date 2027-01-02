//! ferrox-api — internal command bus
//!
//! Typed message-passing layer between the MCP server and the winit event loop.
//! Leaf crate: no ferrox dependencies.

use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot, watch};

// ── Data types ────────────────────────────────────────────────────────────────

/// Snapshot of a single browser tab.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TabInfo {
    /// Stable per-session identifier for this tab (e.g. "tab-0", "tab-1").
    pub id: String,
    pub url: String,
    pub title: String,
    pub active: bool,
}

/// A single history entry.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HistoryEntry {
    pub url: String,
    pub title: Option<String>,
    /// Unix timestamp (seconds since epoch).
    pub visited_at: i64,
}

/// A single bookmark.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BookmarkEntry {
    pub url: String,
    pub title: Option<String>,
}

/// Scroll direction for the `Scroll` command.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub enum ScrollDirection {
    Up,
    Down,
    Top,
    Bottom,
}

// ── Capture ─────────────────────────────────────────────────────────────────

/// Encoded format a capture is returned in.
///
/// PNG is lossless and the right default for reading text off a page. JPEG is
/// for pages that are mostly imagery, where it is a fraction of the size; on a
/// page of text it is often *larger* than the PNG, because flat colour is
/// exactly what PNG compresses best.
///
/// Neither choice changes what a capture costs a model to look at. That is set
/// by the pixel count, which is what `CaptureOptions::max_width` and the budget
/// in `ferrox-shell`'s `capture::fit` control.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub enum ImageFormat {
    #[default]
    Png,
    Jpeg,
}

impl ImageFormat {
    /// MIME type for this format. Single definition, so the capture layer and
    /// the MCP content block cannot label the same bytes differently.
    pub fn mime(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
        }
    }

    /// Parse the wire spelling used by the `browser_screenshot` tool argument.
    /// `jpg` is accepted alongside `jpeg` because a model will write both.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "png" => Some(Self::Png),
            "jpeg" | "jpg" => Some(Self::Jpeg),
            _ => None,
        }
    }
}

/// How much of a page `browser_get_page_text` returns.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TextScope {
    /// Everything rendered in the body.
    #[default]
    Page,
    /// The main content only, as a reader mode picks it: navigation, headers,
    /// footers, sidebars and forms left out.
    Main,
}

impl TextScope {
    /// Parse the wire spelling used by the `scope` tool argument.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "page" => Some(Self::Page),
            "main" => Some(Self::Main),
            _ => None,
        }
    }
}

/// What a screenshot request asks for beyond "capture the page".
///
/// `format` and `max_width` only ever make the result *cheaper*. `max_width`
/// cannot enlarge a capture, and a budget is applied on top of it that the
/// caller cannot raise - see `ferrox-shell`'s `capture::fit`.
///
/// `full_page` is the one field that makes a capture *more* expensive to
/// produce - it renders the document beyond the viewport - but not more
/// expensive to look at:
/// the same pixel budget applies afterwards, which is why a tall page comes
/// back scaled well down. See [`CaptureScope`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CaptureOptions {
    pub format: ImageFormat,
    /// Shrink the capture to at most this many pixels wide.
    pub max_width: Option<u32>,
    /// Capture the whole scrollable document rather than what is on screen.
    pub full_page: bool,
}

/// How much of the page a capture covers.
///
/// This is an *outcome*, not a request: `CaptureOptions::full_page` asks, and
/// the scope records what was actually possible. A document taller than ferrox
/// will capture in one image comes back as `FullPageTruncated`, so the caller
/// learns there is more page below rather than assuming it saw everything.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CaptureScope {
    /// What was on screen at the moment of capture.
    #[default]
    Viewport,
    /// The whole document, top to bottom.
    FullPage,
    /// The top of a document too tall to capture whole. `document_height` is
    /// what the full document measures, in CSS pixels.
    FullPageTruncated { document_height: u32 },
    /// One element, cropped out of the viewport. `clipped` when the element
    /// did not fit in the viewport, so only part of it was captured; its size
    /// on the page, in CSS pixels, is `css_width` × `css_height`.
    Element {
        clipped: bool,
        css_width: u32,
        css_height: u32,
    },
}

/// A captured image, and what it cost to fit inside the response budget.
///
/// `source_*` is what was actually on screen; `width`/`height` is what the
/// model receives. They differ when the capture was scaled down, and the
/// difference is reported rather than hidden - a model reasoning about a
/// position in the image needs to know the image is not 1:1 with the page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedImage {
    pub format: ImageFormat,
    pub bytes: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub source_width: u32,
    pub source_height: u32,
    /// How much of the page these pixels cover.
    pub scope: CaptureScope,
    /// What the image is of, when that is narrower than the page: the element
    /// of an element capture, as a snapshot names it — `[e8] button "Pay now"`.
    pub subject: Option<String>,
    /// Anything else the model should know about the capture, each sent on its
    /// own line after the caption: a selector that matched several elements.
    pub notes: Vec<String>,
}

impl CapturedImage {
    pub fn mime(&self) -> &'static str {
        self.format.mime()
    }

    /// Whether the delivered pixels are smaller than what was captured.
    pub fn was_downscaled(&self) -> bool {
        (self.width, self.height) != (self.source_width, self.source_height)
    }

    /// One line describing the image, sent alongside it as a text block.
    ///
    /// Cheap - a couple of dozen tokens against an image worth a thousand - and
    /// it is the only place the scale factor is recoverable, since an `image`
    /// content block carries no metadata of its own.
    pub fn describe(&self) -> String {
        let kind = match self.format {
            ImageFormat::Png => "PNG",
            ImageFormat::Jpeg => "JPEG",
        };
        let of = match self.scope {
            CaptureScope::Viewport => "the viewport".to_string(),
            CaptureScope::FullPage => "the full page".to_string(),
            CaptureScope::FullPageTruncated { .. } => {
                format!("the top {} px of the page", self.source_height)
            }
            CaptureScope::Element { .. } => self
                .subject
                .clone()
                .unwrap_or_else(|| "one element".to_string()),
        };

        let mut line = if self.was_downscaled() {
            format!(
                "{kind} screenshot of {of}, {}\u{d7}{} \u{2014} scaled down from {}\u{d7}{}.",
                self.width, self.height, self.source_width, self.source_height,
            )
        } else {
            format!(
                "{kind} screenshot of {of}, {}\u{d7}{}.",
                self.width, self.height
            )
        };

        // The one case where the image is not the whole story: handing back the
        // top of a long document without saying so reads as "this is the page".
        if let CaptureScope::FullPageTruncated { document_height } = self.scope {
            line.push_str(&format!(
                " The document is {document_height} px tall, so this is the top of it \u{2014} \
                 scroll or read the page text to reach the rest.",
            ));
        }
        if let CaptureScope::Element {
            clipped: true,
            css_width,
            css_height,
        } = self.scope
        {
            line.push_str(&format!(
                " The element is {css_width}\u{d7}{css_height} px on the page, larger than the \
                 viewport, so this is only the part that fits on screen.",
            ));
        }
        for note in &self.notes {
            line.push('\n');
            line.push_str(note);
        }
        line
    }
}

#[cfg(test)]
mod element_capture_tests {
    use super::*;

    fn element_image(clipped: bool, notes: Vec<String>) -> CapturedImage {
        CapturedImage {
            format: ImageFormat::Png,
            bytes: vec![],
            width: 240,
            height: 80,
            source_width: 240,
            source_height: 80,
            scope: CaptureScope::Element {
                clipped,
                css_width: 160,
                css_height: 2400,
            },
            subject: Some(r#"[e8] button "Pay now""#.into()),
            notes,
        }
    }

    #[test]
    fn an_element_capture_is_captioned_with_the_element() {
        assert_eq!(
            element_image(false, vec![]).describe(),
            "PNG screenshot of [e8] button \"Pay now\", 240\u{d7}80.",
        );
    }

    #[test]
    fn a_clipped_element_says_it_was_cut_and_notes_follow() {
        let line = element_image(
            true,
            vec![".pay matched 2 elements; this was the first.".into()],
        )
        .describe();
        assert!(line.contains("160\u{d7}2400 px on the page"), "{line}");
        assert!(
            line.ends_with("\n.pay matched 2 elements; this was the first."),
            "{line}"
        );
    }
}

// ── Page snapshot ─────────────────────────────────────────────────────────────

/// One line of a [`PageSnapshot`]: something on the page the model can act on,
/// or a heading that says whereabouts on the page it is.
///
/// Deserialised straight from what the page-side script returns, so field names
/// follow its JSON; everything but `role` is optional there.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotElement {
    /// The handle for acting on this element, like `e12`. Stable for as long as
    /// the document lives; `None` for headings, which are context, not targets.
    #[serde(default, rename = "ref", skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
    /// ARIA role, explicit or implied by the tag: `link`, `button`, `textbox`…
    pub role: String,
    /// Approximate accessible name — what a screen reader would announce.
    #[serde(default)]
    pub name: String,
    /// Current value of a control that holds one. Passwords arrive masked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    /// `<input type>`, when it says more than the role does (`email`, `date`).
    #[serde(default, rename = "type", skip_serializing_if = "Option::is_none")]
    pub input_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub href: Option<String>,
    /// Heading level, 1–3.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level: Option<u8>,
    /// `checked`, `disabled`, `expanded`, `offscreen`, …
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub states: Vec<String>,
}

/// What on the current page can be acted on, in document order.
///
/// The model's alternative to guessing CSS selectors out of raw HTML: every
/// visible interactive element gets a short `ref`, a role and a name, which is
/// enough to say "click the second *Add to cart*" without reading markup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageSnapshot {
    pub url: String,
    #[serde(default)]
    pub title: String,
    /// Interactive elements on the page, including any past the limit.
    pub total: usize,
    pub elements: Vec<SnapshotElement>,
}

impl PageSnapshot {
    /// How many interactive elements a snapshot lists unless asked otherwise.
    /// Each line is ~15–25 tokens, so this is a few thousand at most.
    pub const DEFAULT_LIMIT: usize = 250;
    /// The most a caller can ask for. A page with more than this many controls
    /// is better read in pieces than paid for in one reply.
    pub const MAX_LIMIT: usize = 1000;

    /// How many interactive elements this snapshot actually lists.
    pub fn listed(&self) -> usize {
        self.elements
            .iter()
            .filter(|e| e.reference.is_some())
            .count()
    }

    /// The snapshot as the text the model reads: a header, then one line per
    /// element, headings as `#` lines so the structure reads at a glance.
    pub fn render(&self) -> String {
        let mut out = if self.title.trim().is_empty() {
            self.url.clone()
        } else {
            format!("{} \u{2014} {}", self.title.trim(), self.url)
        };
        out.push('\n');

        let listed = self.listed();
        if self.total == 0 {
            out.push_str("No visible interactive elements on this page.\n");
        } else if listed < self.total {
            out.push_str(&format!(
                "{} interactive elements; showing the first {listed} in document order \
                 \u{2014} pass a larger limit to see the rest. Refs stay valid until the \
                 page navigates.\n",
                self.total,
            ));
        } else {
            out.push_str(&format!(
                "{} interactive element{}. Refs stay valid until the page navigates.\n",
                self.total,
                if self.total == 1 { "" } else { "s" },
            ));
        }

        for el in &self.elements {
            out.push('\n');
            out.push_str(&el.render());
        }
        out
    }
}

impl SnapshotElement {
    /// The element's snapshot line: `[e8] button "Pay now"`, then whatever
    /// value and state it carries.
    pub fn render(&self) -> String {
        let Some(reference) = &self.reference else {
            let level = usize::from(self.level.unwrap_or(1).clamp(1, 6));
            return format!("{} {}", "#".repeat(level), self.name);
        };

        let mut line = format!("[{reference}] {}", self.role);
        if !self.name.is_empty() {
            line.push(' ');
            line.push_str(&quote(&self.name));
        }
        if let Some(t) = &self.input_type {
            line.push_str(&format!(" type={t}"));
        }
        if let Some(v) = &self.value {
            line.push_str(&format!(" value={}", quote(v)));
        }
        if let Some(p) = &self.placeholder {
            line.push_str(&format!(" placeholder={}", quote(p)));
        }
        if let Some(h) = &self.href {
            line.push_str(&format!(" \u{2192} {h}"));
        }
        if !self.states.is_empty() {
            line.push_str(&format!(" ({})", self.states.join(", ")));
        }
        line
    }
}

/// Quote a page-supplied string so a name containing `"` cannot be misread as
/// the end of one. JSON's escaping, because a model reads it without effort.
fn quote(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| format!("\"{s}\""))
}

// ── Element actions ───────────────────────────────────────────────────────────

/// Which element an action is aimed at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ElementTarget {
    /// A ref from `browser_snapshot`, like `e12`. Resolved against the page's
    /// own registry, so a ref from before a navigation cannot hit anything.
    Ref(String),
    /// A CSS selector, for when there is no snapshot to hand. The first match
    /// in document order, open shadow roots included.
    Selector(String),
}

/// What an element action did, as the page reports it. Failures do not come
/// back as this — they are a [`BrowserResponse::Error`] with the page's reason.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionReport {
    /// What was done, as a past-tense phrase that reads before the element:
    /// `clicked`, `hovered`, `typed into`, `selected in`, `pressed Enter on`.
    pub did: String,
    /// The element it was done to — ref, role and name, as in a snapshot.
    pub element: SnapshotElement,
    /// Anything the model should know about how it went: a selector that
    /// matched more than one element, a hit test that could not be made.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

impl ActionReport {
    /// `Clicked [e8] button "Pay now".`, then each note on its own line.
    pub fn render(&self) -> String {
        let mut chars = self.did.chars();
        let did: String = chars
            .next()
            .map(|c| c.to_uppercase().chain(chars).collect())
            .unwrap_or_default();
        let mut out = format!("{did} {}.", self.element.render());
        for note in &self.notes {
            out.push('\n');
            out.push_str(note);
        }
        out
    }
}

// ── Waiting ───────────────────────────────────────────────────────────────────

/// What `browser_wait_for` waits for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WaitCondition {
    /// An element to become visible (`visible`), or to be hidden or removed.
    Element {
        target: ElementTarget,
        visible: bool,
    },
    /// Text to appear in the page's rendered text (`visible`), or to leave it.
    /// Matched ignoring case and runs of whitespace.
    Text { text: String, visible: bool },
    /// The page to finish loading and then go `quiet` without a DOM change.
    Settled { quiet: std::time::Duration },
}

impl WaitCondition {
    /// Default quiet period for [`WaitCondition::Settled`].
    pub const DEFAULT_QUIET: std::time::Duration = std::time::Duration::from_millis(500);
    /// Default for how long a wait may take before it gives up.
    pub const DEFAULT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
    /// Longest wait allowed. The MCP request is held open for the whole wait,
    /// and a client gives up on a silent request eventually.
    pub const MAX_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
}

// ── Events ────────────────────────────────────────────────────────────────────

/// Something that happened in the browser, recorded so a model can learn of it
/// without polling the page: `browser_events` reads them, and a client
/// subscribed to `browser://events` is told when there are new ones.
///
/// Events are numbered in order from 1. A model passes the last number it saw
/// back as `since` and gets only what came after.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserEvent {
    pub seq: u64,
    /// When it happened, in milliseconds since the Unix epoch.
    pub at_ms: u64,
    /// The tab it happened in; `None` for downloads, which belong to the
    /// profile rather than a tab.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tab_id: Option<String>,
    #[serde(flatten)]
    pub kind: EventKind,
}

/// What happened. Serialised with its name in a `type` field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EventKind {
    /// A tab was opened, by the user, the model, or a page.
    TabOpened {
        url: String,
    },
    TabClosed,
    /// A tab became the one showing (and the one page tools act on).
    TabActivated,
    /// A new document began loading.
    NavigationStarted {
        url: String,
    },
    /// A load ended: `loaded`, `failed` (with `error`), or `download` when the
    /// address turned out to be a file.
    NavigationFinished {
        url: String,
        outcome: NavOutcome,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// The URL changed without a new document — a `#hash` link or a
    /// single-page app's router.
    UrlChanged {
        url: String,
    },
    DownloadStarted {
        id: u64,
        url: String,
        path: String,
    },
    DownloadFinished {
        id: u64,
        path: String,
        outcome: DownloadResult,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
}

impl EventKind {
    /// The name in the `type` field, which `browser_events` filters on.
    pub fn name(&self) -> &'static str {
        match self {
            Self::TabOpened { .. } => "tab_opened",
            Self::TabClosed => "tab_closed",
            Self::TabActivated => "tab_activated",
            Self::NavigationStarted { .. } => "navigation_started",
            Self::NavigationFinished { .. } => "navigation_finished",
            Self::UrlChanged { .. } => "url_changed",
            Self::DownloadStarted { .. } => "download_started",
            Self::DownloadFinished { .. } => "download_finished",
        }
    }

    /// Every name, for validating a filter.
    pub const NAMES: [&'static str; 8] = [
        "tab_opened",
        "tab_closed",
        "tab_activated",
        "navigation_started",
        "navigation_finished",
        "url_changed",
        "download_started",
        "download_finished",
    ];

    /// Whether it changes what `browser_list_tabs` would say.
    pub fn changes_tabs(&self) -> bool {
        matches!(
            self,
            Self::TabOpened { .. }
                | Self::TabClosed
                | Self::TabActivated
                | Self::NavigationFinished { .. }
                | Self::UrlChanged { .. }
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NavOutcome {
    Loaded,
    Failed,
    Download,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DownloadResult {
    Completed,
    Cancelled,
    Failed,
}

/// Which events `browser_events` returns, and how long it waits for one.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct EventQuery {
    /// Only events numbered after this. `None`: the most recent `limit`, or,
    /// when waiting, only ones that happen from now on.
    pub since: Option<u64>,
    /// Only these types; empty means all.
    pub types: Vec<String>,
    /// Only this tab's events (downloads have no tab and are left out).
    pub tab_id: Option<String>,
    /// Most events returned; the oldest are dropped past it.
    pub limit: usize,
    /// How long to wait for a matching event when there is none yet.
    pub wait: std::time::Duration,
}

impl EventQuery {
    pub const DEFAULT_LIMIT: usize = 50;
    /// Longest wait, for the same reason as `WaitCondition::MAX_TIMEOUT`.
    pub const MAX_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

    pub fn matches(&self, event: &BrowserEvent) -> bool {
        (self.types.is_empty() || self.types.iter().any(|t| t == event.kind.name()))
            && self
                .tab_id
                .as_ref()
                .is_none_or(|id| event.tab_id.as_ref() == Some(id))
    }
}

/// The answer to `browser_events`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventBatch {
    pub events: Vec<BrowserEvent>,
    /// Pass this as `since` next time: the newest event number the browser
    /// has, matching or not.
    pub next: u64,
    /// Events after `since` that were no longer held — too old, or past
    /// `limit` — so the model knows it did not see everything.
    #[serde(skip_serializing_if = "is_zero")]
    pub missed: u64,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// How far the event log has got, sent from the browser to the MCP server so
/// it can tell subscribed clients there is something new.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct EventMark {
    /// The newest event's number.
    pub latest: u64,
    /// The newest event that changed the tab list.
    pub tabs: u64,
}

// ── Development tools ─────────────────────────────────────────────────────────

/// Tools for developing ferrox itself: seeing and driving its own chrome, not
/// the page. Only a build with the shell's `dev-tools` feature offers them;
/// any other build can never make one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DevCommand {
    /// The whole window, chrome and page, as the user sees it.
    WindowScreenshot,
    /// Where each part of the chrome is, and the page's rectangle.
    Layout,
    /// The chrome's widgets, from its accessibility tree; only those whose
    /// name, role or value contains `filter`, when given.
    Elements { filter: Option<String> },
    /// Press a widget in the chrome.
    Click { target: DevTarget },
    /// Focus a text field in the chrome and replace its text, then press
    /// Enter if `submit`.
    Type {
        target: DevTarget,
        text: String,
        submit: bool,
    },
    /// Change one profile setting for this session, e.g.
    /// `theme.background` = `"#202124"`. Not saved.
    Set { key: String, value: String },
    /// Frame times and the browser process's memory.
    Perf,
}

/// Which chrome widget a development tool acts on: by the id
/// `dev_chrome_elements` gave it, or by its name (its label, or its text for
/// a label, or its placeholder for an empty text field). `nth` picks among
/// several with the same name, counting from 0.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DevTarget {
    pub id: Option<u64>,
    pub name: Option<String>,
    pub nth: usize,
}

// ── Command ───────────────────────────────────────────────────────────────────

/// Every action an MCP tool can ask the browser to perform.
#[derive(Debug)]
pub enum BrowserCommand {
    Navigate {
        url: String,
    },
    GetUrl,
    GetPageText {
        scope: TextScope,
        /// For a PDF, the page to start from; 1 when not given. A web page
        /// has no pages and ignores it.
        from_page: Option<u32>,
    },
    GetPageHtml,
    ListTabs,
    NewTab {
        url: Option<String>,
    },
    CloseTab {
        tab_id: String,
    },
    SwitchTab {
        tab_id: String,
    },
    GoBack,
    GoForward,
    Reload,
    ExecuteJs {
        code: String,
    },
    Scroll {
        direction: ScrollDirection,
        pixels: Option<u32>,
    },
    FindText {
        query: String,
    },
    GetHistory {
        limit: Option<usize>,
    },
    GetBookmarks,
    AddBookmark {
        url: String,
        title: String,
    },
    /// Capture the active tab as an image, sized to fit the response budget.
    /// The viewport by default, or the whole document when
    /// `options.full_page` is set. Answered with [`BrowserResponse::Image`].
    Screenshot {
        options: CaptureOptions,
    },
    /// Capture one element of the active tab: scrolled into view if it is not,
    /// then cropped out of the viewport. Answered with [`BrowserResponse::Image`].
    ScreenshotElement {
        target: ElementTarget,
        options: CaptureOptions,
    },
    /// List the active tab's visible interactive elements, each with a `ref`,
    /// up to `limit` of them. Answered with [`BrowserResponse::Snapshot`].
    Snapshot {
        limit: usize,
    },
    /// Click an element. Answered with [`BrowserResponse::Action`], or an
    /// error saying why the click was refused.
    Click {
        target: ElementTarget,
    },
    /// Move the pointer onto an element without clicking.
    Hover {
        target: ElementTarget,
    },
    /// Type `text` into a text field or contenteditable, key by key, replacing
    /// what is there unless `clear` is false, then press Enter if `submit`.
    Type {
        target: ElementTarget,
        text: String,
        clear: bool,
        submit: bool,
    },
    /// Choose options of a `<select>`, each named by value or visible label.
    Select {
        target: ElementTarget,
        values: Vec<String>,
    },
    /// Press a key combination like `Enter` or `Shift+Tab`, on `target` (which
    /// is focused first) or, with none, on whatever has focus.
    PressKey {
        target: Option<ElementTarget>,
        key: String,
    },
    /// Wait until `condition` holds in the active tab, or `timeout` passes.
    /// Answered with [`BrowserResponse::Text`] saying what was seen, or an
    /// error saying what the page showed instead when time ran out.
    WaitFor {
        condition: WaitCondition,
        timeout: std::time::Duration,
    },
    /// Read the browser's event log, waiting for a matching event if there
    /// is none yet. Answered with [`BrowserResponse::Events`].
    Events {
        query: EventQuery,
    },
    /// A development tool; see [`DevCommand`].
    Dev(DevCommand),
}

// ── Response ──────────────────────────────────────────────────────────────────

/// Return value sent back over the oneshot channel after a `BrowserCommand`.
///
/// Every variant here is one the browser can actually produce. `Image` arrived
/// with page capture through WebView2 — reached through `wry`'s
/// `WebViewExtWindows::controller()`, since `wry 0.40` has no capture API of its
/// own. It was absent until then rather than stubbed, because an enum that
/// promises more than the browser delivers is worse than one that is honestly
/// small.
#[derive(Debug)]
pub enum BrowserResponse {
    Ok,
    Url(String),
    Text(String),
    Html(String),
    Tabs(Vec<TabInfo>),
    TabId(String),
    JsResult(serde_json::Value),
    History(Vec<HistoryEntry>),
    Bookmarks(Vec<BookmarkEntry>),
    /// A capture, with the dimensions needed to interpret it. The bytes are
    /// the encoded image — *not* base64. The MCP layer encodes at the transport
    /// boundary, so nothing inside the browser carries an inflated copy.
    Image(CapturedImage),
    Snapshot(PageSnapshot),
    Action(ActionReport),
    Events(EventBatch),
    Error(String),
}

// ── Channel bus ───────────────────────────────────────────────────────────────

/// A `(BrowserCommand, reply_channel)` pair sent through the bus.
pub type CommandRequest = (BrowserCommand, oneshot::Sender<BrowserResponse>);

/// Sending half of the command bus. `Send + Clone` — safe to move into tokio tasks.
#[derive(Clone)]
pub struct CommandSender {
    tx: mpsc::Sender<CommandRequest>,
    marks: watch::Receiver<EventMark>,
    wake: Option<Wake>,
}

/// Wakes the browser's event loop, so a command is picked up at once rather
/// than at its next timed check.
pub type Wake = std::sync::Arc<dyn Fn() + Send + Sync>;

/// Receiving half of the command bus. Held by `ferrox-shell`'s winit event loop.
pub struct CommandReceiver {
    rx: mpsc::Receiver<CommandRequest>,
    marks: watch::Sender<EventMark>,
}

impl CommandSender {
    /// Send a command and wait for the browser to respond.
    ///
    /// Returns `Err` only if the browser's event loop has shut down.
    pub async fn send(&self, cmd: BrowserCommand) -> Result<BrowserResponse, String> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send((cmd, tx))
            .await
            .map_err(|_| "browser closed".to_string())?;
        if let Some(wake) = &self.wake {
            wake();
        }
        rx.await.map_err(|_| "browser did not respond".to_string())
    }

    /// Call `wake` after queueing each command, to wake the receiving loop.
    pub fn with_wake(mut self, wake: Wake) -> Self {
        self.wake = Some(wake);
        self
    }

    /// Follow the event log's progress. `changed()` on the result wakes when
    /// the browser records an event, and errors once the browser is gone.
    pub fn event_marks(&self) -> watch::Receiver<EventMark> {
        self.marks.clone()
    }
}

impl CommandReceiver {
    /// Non-blocking poll — used by the winit `AboutToWait` handler.
    pub fn try_recv(&mut self) -> Option<CommandRequest> {
        self.rx.try_recv().ok()
    }

    /// Whether every sender is gone: the MCP server has stopped, because its
    /// client closed stdin or the pipe broke. Commands already queued can
    /// still be received; drain with [`try_recv`](Self::try_recv) first.
    pub fn is_closed(&self) -> bool {
        self.rx.is_closed()
    }

    /// Blocking async receive — for use in the ferrox-mcp server task.
    pub async fn recv(&mut self) -> Option<CommandRequest> {
        self.rx.recv().await
    }

    /// Tell the MCP server how far the event log has got. Cheap, and only
    /// wakes anyone when the mark moved, so it can be called every tick.
    pub fn publish_events(&self, mark: EventMark) {
        self.marks.send_if_modified(|old| {
            let moved = *old != mark;
            *old = mark;
            moved
        });
    }
}

/// Create a new command bus. Returns `(sender, receiver)`.
///
/// The `CommandSender` goes to the MCP server; the `CommandReceiver` goes to
/// `ferrox-shell`'s winit event loop.
pub fn command_bus() -> (CommandSender, CommandReceiver) {
    let (tx, rx) = mpsc::channel(64);
    let (marks_tx, marks_rx) = watch::channel(EventMark::default());
    (
        CommandSender {
            tx,
            marks: marks_rx,
            wake: None,
        },
        CommandReceiver {
            rx,
            marks: marks_tx,
        },
    )
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_send<T: Send>(_: &T) {}
    fn assert_clone<T: Clone>(_: &T) {}

    #[test]
    fn sender_is_send_and_clone() {
        let (sender, _) = command_bus();
        assert_send(&sender);
        assert_clone(&sender);
        let _ = sender.clone();
    }

    #[test]
    fn the_bus_reports_closed_once_every_sender_is_gone() {
        let (sender, rx) = command_bus();
        let other = sender.clone();
        assert!(!rx.is_closed());
        drop(sender);
        assert!(!rx.is_closed());
        drop(other);
        assert!(rx.is_closed());
    }

    #[tokio::test]
    async fn a_new_event_mark_wakes_the_server_and_a_repeat_does_not() {
        let (sender, rx) = command_bus();
        let mut marks = sender.event_marks();
        let mark = EventMark { latest: 3, tabs: 2 };
        rx.publish_events(mark);
        assert!(marks.has_changed().unwrap());
        assert_eq!(*marks.borrow_and_update(), mark);
        rx.publish_events(mark);
        assert!(!marks.has_changed().unwrap());
    }

    #[test]
    fn an_event_serialises_with_its_type_and_without_empty_fields() {
        let event = BrowserEvent {
            seq: 7,
            at_ms: 1,
            tab_id: Some("tab-1".into()),
            kind: EventKind::NavigationFinished {
                url: "https://e.com/".into(),
                outcome: NavOutcome::Loaded,
                error: None,
            },
        };
        let json = serde_json::to_value(&event).unwrap();
        assert_eq!(json["type"], "navigation_finished");
        assert_eq!(json["outcome"], "loaded");
        assert_eq!(json["tab_id"], "tab-1");
        assert!(json.get("error").is_none());
        assert_eq!(event.kind.name(), "navigation_finished");
        assert!(EventKind::NAMES.contains(&event.kind.name()));
    }

    #[test]
    fn a_query_filters_by_type_and_tab() {
        let event = |tab: Option<&str>, kind| BrowserEvent {
            seq: 1,
            at_ms: 0,
            tab_id: tab.map(str::to_string),
            kind,
        };
        let q = EventQuery {
            types: vec!["tab_closed".into()],
            tab_id: Some("tab-2".into()),
            ..Default::default()
        };
        assert!(q.matches(&event(Some("tab-2"), EventKind::TabClosed)));
        assert!(!q.matches(&event(Some("tab-1"), EventKind::TabClosed)));
        assert!(!q.matches(&event(Some("tab-2"), EventKind::TabActivated)));
        assert!(EventQuery::default().matches(&event(None, EventKind::TabClosed)));
    }

    #[test]
    fn try_recv_empty_on_fresh_bus() {
        let (_, mut rx) = command_bus();
        assert!(rx.try_recv().is_none());
    }

    #[tokio::test]
    async fn round_trip_navigate() {
        let (sender, mut rx) = command_bus();

        tokio::spawn(async move {
            sender
                .send(BrowserCommand::Navigate {
                    url: "https://example.com".into(),
                })
                .await
                .unwrap();
        });

        let (cmd, tx) = rx.recv().await.expect("command received");
        assert!(matches!(cmd, BrowserCommand::Navigate { url } if url == "https://example.com"));
        let _ = tx.send(BrowserResponse::Ok);
    }

    #[tokio::test]
    async fn round_trip_get_url() {
        let (sender, mut rx) = command_bus();

        let handle =
            tokio::spawn(async move { sender.send(BrowserCommand::GetUrl).await.unwrap() });

        let (cmd, tx) = rx.recv().await.unwrap();
        assert!(matches!(cmd, BrowserCommand::GetUrl));
        let _ = tx.send(BrowserResponse::Url("https://test.com".into()));

        let resp = handle.await.unwrap();
        assert!(matches!(resp, BrowserResponse::Url(u) if u == "https://test.com"));
    }

    #[tokio::test]
    async fn round_trip_list_tabs() {
        let (sender, mut rx) = command_bus();

        let tabs = vec![
            TabInfo {
                id: "tab-0".into(),
                url: "https://a.com".into(),
                title: "A".into(),
                active: true,
            },
            TabInfo {
                id: "tab-1".into(),
                url: "https://b.com".into(),
                title: "B".into(),
                active: false,
            },
        ];
        let expected = tabs.clone();

        let handle =
            tokio::spawn(async move { sender.send(BrowserCommand::ListTabs).await.unwrap() });

        let (_, tx) = rx.recv().await.unwrap();
        let _ = tx.send(BrowserResponse::Tabs(tabs));

        let resp = handle.await.unwrap();
        if let BrowserResponse::Tabs(t) = resp {
            assert_eq!(t, expected);
        } else {
            panic!("expected Tabs response");
        }
    }

    #[tokio::test]
    async fn round_trip_get_history() {
        let (sender, mut rx) = command_bus();

        let entries = vec![HistoryEntry {
            url: "https://x.com".into(),
            title: Some("X".into()),
            visited_at: 1_000_000,
        }];
        let expected = entries.clone();

        let handle = tokio::spawn(async move {
            sender
                .send(BrowserCommand::GetHistory { limit: Some(10) })
                .await
                .unwrap()
        });

        let (cmd, tx) = rx.recv().await.unwrap();
        assert!(matches!(
            cmd,
            BrowserCommand::GetHistory { limit: Some(10) }
        ));
        let _ = tx.send(BrowserResponse::History(entries));

        let resp = handle.await.unwrap();
        if let BrowserResponse::History(h) = resp {
            assert_eq!(h, expected);
        } else {
            panic!("expected History response");
        }
    }

    #[tokio::test]
    async fn round_trip_error_response() {
        let (sender, mut rx) = command_bus();

        let handle =
            tokio::spawn(async move { sender.send(BrowserCommand::GetUrl).await.unwrap() });

        let (_, tx) = rx.recv().await.unwrap();
        let _ = tx.send(BrowserResponse::Error("not ready".into()));

        let resp = handle.await.unwrap();
        assert!(matches!(resp, BrowserResponse::Error(msg) if msg == "not ready"));
    }

    #[tokio::test]
    async fn multiple_commands_in_sequence() {
        let (sender, mut rx) = command_bus();
        let s2 = sender.clone();

        tokio::spawn(async move {
            let _ = sender.send(BrowserCommand::GoBack).await;
            let _ = s2.send(BrowserCommand::GoForward).await;
        });

        let (cmd1, tx1) = rx.recv().await.unwrap();
        assert!(matches!(cmd1, BrowserCommand::GoBack));
        let _ = tx1.send(BrowserResponse::Ok);

        let (cmd2, tx2) = rx.recv().await.unwrap();
        assert!(matches!(cmd2, BrowserCommand::GoForward));
        let _ = tx2.send(BrowserResponse::Ok);
    }

    #[test]
    fn tab_info_serializes() {
        let t = TabInfo {
            id: "tab-0".into(),
            url: "https://example.com".into(),
            title: "Example".into(),
            active: true,
        };
        let json = serde_json::to_string(&t).unwrap();
        let back: TabInfo = serde_json::from_str(&json).unwrap();
        assert_eq!(t, back);
    }

    #[test]
    fn history_entry_serializes() {
        let e = HistoryEntry {
            url: "https://example.com".into(),
            title: Some("Example".into()),
            visited_at: 1_700_000_000,
        };
        let json = serde_json::to_string(&e).unwrap();
        let back: HistoryEntry = serde_json::from_str(&json).unwrap();
        assert_eq!(e, back);
    }

    #[test]
    fn bookmark_entry_serializes() {
        let b = BookmarkEntry {
            url: "https://example.com".into(),
            title: None,
        };
        let json = serde_json::to_string(&b).unwrap();
        let back: BookmarkEntry = serde_json::from_str(&json).unwrap();
        assert_eq!(b, back);
    }

    #[tokio::test]
    async fn send_after_receiver_drop_returns_error() {
        let (sender, rx) = command_bus();
        drop(rx);
        let result = sender.send(BrowserCommand::GetUrl).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn a_sent_command_wakes_the_receiver() {
        let woken = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let w = woken.clone();
        let (sender, mut rx) = command_bus();
        let sender = sender.with_wake(std::sync::Arc::new(move || {
            w.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }));
        let handle = tokio::spawn(async move { sender.send(BrowserCommand::GetUrl).await });
        let (_, tx) = loop {
            if let Some(req) = rx.try_recv() {
                break req;
            }
            tokio::task::yield_now().await;
        };
        tx.send(BrowserResponse::Ok).unwrap();
        assert!(handle.await.unwrap().is_ok());
        assert_eq!(woken.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn round_trip_new_tab() {
        let (sender, mut rx) = command_bus();

        let handle = tokio::spawn(async move {
            sender
                .send(BrowserCommand::NewTab {
                    url: Some("https://rust-lang.org".into()),
                })
                .await
                .unwrap()
        });

        let (cmd, tx) = rx.recv().await.unwrap();
        assert!(
            matches!(cmd, BrowserCommand::NewTab { url: Some(u) } if u == "https://rust-lang.org")
        );
        let _ = tx.send(BrowserResponse::TabId("tab-1".into()));

        let resp = handle.await.unwrap();
        assert!(matches!(resp, BrowserResponse::TabId(id) if id == "tab-1"));
    }

    /// A capture with plausible metadata, for the tests that only care that it
    /// survives a trip somewhere.
    fn sample_image() -> CapturedImage {
        CapturedImage {
            subject: None,
            notes: Vec::new(),
            format: ImageFormat::Png,
            // The PNG magic number — enough to prove the bytes arrive intact.
            bytes: vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A],
            width: 1280,
            height: 704,
            source_width: 1280,
            source_height: 704,
            scope: CaptureScope::Viewport,
        }
    }

    #[tokio::test]
    async fn round_trip_screenshot() {
        let (sender, mut rx) = command_bus();

        let handle = tokio::spawn(async move {
            sender
                .send(BrowserCommand::Screenshot {
                    options: CaptureOptions {
                        format: ImageFormat::Jpeg,
                        max_width: Some(640),
                        full_page: true,
                    },
                })
                .await
                .unwrap()
        });

        let (cmd, tx) = rx.recv().await.unwrap();
        // The sizing the model asked for has to reach the browser, not just the
        // fact that it wants a picture.
        assert!(matches!(
            cmd,
            BrowserCommand::Screenshot {
                options: CaptureOptions {
                    format: ImageFormat::Jpeg,
                    max_width: Some(640),
                    full_page: true,
                }
            }
        ));
        let image = sample_image();
        let _ = tx.send(BrowserResponse::Image(image.clone()));

        let resp = handle.await.unwrap();
        match resp {
            BrowserResponse::Image(got) => assert_eq!(got, image),
            other => panic!("expected Image response, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn screenshot_can_fail_without_bytes() {
        let (sender, mut rx) = command_bus();

        let handle = tokio::spawn(async move {
            sender
                .send(BrowserCommand::Screenshot {
                    options: CaptureOptions::default(),
                })
                .await
                .unwrap()
        });

        let (_, tx) = rx.recv().await.unwrap();
        let _ = tx.send(BrowserResponse::Error("capture failed".into()));

        let resp = handle.await.unwrap();
        assert!(matches!(resp, BrowserResponse::Error(m) if m == "capture failed"));
    }

    #[test]
    fn a_capture_at_full_size_says_only_its_size() {
        let d = sample_image().describe();
        assert!(d.contains("PNG"), "got {d}");
        assert!(d.contains("1280"), "got {d}");
        assert!(d.contains("704"), "got {d}");
        assert!(!d.contains("scaled"), "got {d}");
    }

    /// The scale factor is the whole reason the text block exists: a model that
    /// measures something in the image has to be able to map it back to the page.
    #[test]
    fn a_downscaled_capture_reports_both_sizes() {
        let image = CapturedImage {
            subject: None,
            notes: Vec::new(),
            format: ImageFormat::Jpeg,
            width: 640,
            height: 352,
            ..sample_image()
        };
        assert!(image.was_downscaled());
        let d = image.describe();
        assert!(d.contains("JPEG"), "got {d}");
        assert!(d.contains("640"), "got {d}");
        assert!(d.contains("1280"), "got {d}");
        assert!(d.contains("scaled down"), "got {d}");
    }

    #[test]
    fn image_formats_parse_from_their_wire_spelling() {
        assert_eq!(ImageFormat::parse("png"), Some(ImageFormat::Png));
        assert_eq!(ImageFormat::parse("jpeg"), Some(ImageFormat::Jpeg));
        assert_eq!(ImageFormat::parse("jpg"), Some(ImageFormat::Jpeg));
        assert_eq!(ImageFormat::parse("webp"), None);
        assert_eq!(
            ImageFormat::parse("PNG"),
            None,
            "the schema enum is lowercase"
        );
    }

    #[test]
    fn mime_types_match_the_format() {
        assert_eq!(ImageFormat::Png.mime(), "image/png");
        assert_eq!(ImageFormat::Jpeg.mime(), "image/jpeg");
        assert_eq!(sample_image().mime(), "image/png");
    }

    /// Omitting both arguments has to mean "an ordinary screenshot", since that
    /// is what `browser_screenshot` with no arguments turns into.
    #[test]
    fn default_capture_options_are_a_full_size_png() {
        let o = CaptureOptions::default();
        assert_eq!(o.format, ImageFormat::Png);
        assert_eq!(o.max_width, None);
        assert!(
            !o.full_page,
            "full_page has to be opt-in: it is slower to produce"
        );
    }

    // ── describe(), across the three scopes ──────────────────────────────────

    #[test]
    fn a_full_page_capture_says_so_rather_than_claiming_the_viewport() {
        let image = CapturedImage {
            subject: None,
            notes: Vec::new(),
            height: 3000,
            source_height: 3000,
            scope: CaptureScope::FullPage,
            ..sample_image()
        };
        let d = image.describe();
        assert!(d.contains("full page"), "got {d}");
        assert!(!d.contains("viewport"), "got {d}");
        assert!(
            !d.contains("top of it"),
            "an untruncated page has no rest to warn about: {d}"
        );
    }

    /// The truncation notice is the point of the scope: an image that looks
    /// like a whole page but is not would be read as one.
    #[test]
    fn a_truncated_capture_names_both_what_it_shows_and_what_it_missed() {
        let image = CapturedImage {
            subject: None,
            notes: Vec::new(),
            width: 490,
            height: 1568,
            source_width: 1280,
            source_height: 4096,
            scope: CaptureScope::FullPageTruncated {
                document_height: 12_000,
            },
            ..sample_image()
        };
        let d = image.describe();
        assert!(d.contains("top 4096 px"), "what it shows: {d}");
        assert!(d.contains("12000 px"), "what it missed: {d}");
        assert!(d.contains("scaled down"), "the scale still matters: {d}");
    }

    #[tokio::test]
    async fn round_trip_execute_js() {
        let (sender, mut rx) = command_bus();

        let handle = tokio::spawn(async move {
            sender
                .send(BrowserCommand::ExecuteJs {
                    code: "1 + 1".into(),
                })
                .await
                .unwrap()
        });

        let (cmd, tx) = rx.recv().await.unwrap();
        assert!(matches!(cmd, BrowserCommand::ExecuteJs { code } if code == "1 + 1"));
        let _ = tx.send(BrowserResponse::JsResult(serde_json::json!(2)));

        let resp = handle.await.unwrap();
        assert!(matches!(resp, BrowserResponse::JsResult(v) if v == serde_json::json!(2)));
    }

    // ── Page snapshot ────────────────────────────────────────────────────────

    /// The shape `snapshot.js` actually returns: optional fields absent rather
    /// than null, headings with no ref.
    const PAGE_JSON: &str = r#"{
        "url": "https://shop.example/cart", "title": "Your cart", "total": 4,
        "elements": [
            {"role": "heading", "name": "Your cart", "level": 1},
            {"ref": "e1", "role": "link", "name": "Home", "href": "https://shop.example/"},
            {"ref": "e2", "role": "textbox", "name": "Email", "type": "email",
             "value": "", "placeholder": "you@example.com", "states": ["required"]},
            {"ref": "e3", "role": "checkbox", "name": "Gift wrap", "states": ["checked"]},
            {"ref": "e4", "role": "button", "name": "Check out", "states": ["disabled", "offscreen"]}
        ]
    }"#;

    #[test]
    fn a_snapshot_parses_from_what_the_page_script_returns() {
        let snap: PageSnapshot = serde_json::from_str(PAGE_JSON).unwrap();
        assert_eq!(snap.total, 4);
        assert_eq!(
            snap.listed(),
            4,
            "the heading is not an element you can act on"
        );
        assert_eq!(snap.elements[0].reference, None);
        assert_eq!(snap.elements[2].input_type.as_deref(), Some("email"));
    }

    #[test]
    fn each_element_renders_as_one_line_with_its_ref_first() {
        let snap: PageSnapshot = serde_json::from_str(PAGE_JSON).unwrap();
        let text = snap.render();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "Your cart \u{2014} https://shop.example/cart");
        assert!(
            text.contains("# Your cart\n"),
            "headings read as headings: {text}"
        );
        assert!(
            text.contains("[e1] link \"Home\" \u{2192} https://shop.example/"),
            "{text}"
        );
        assert!(text.contains(
            "[e2] textbox \"Email\" type=email value=\"\" placeholder=\"you@example.com\" (required)"
        ), "{text}");
        assert!(
            text.contains("[e4] button \"Check out\" (disabled, offscreen)"),
            "{text}"
        );
    }

    /// A page controls every name in a snapshot. One containing a quote must
    /// not be able to end its own string early and pose as something else.
    #[test]
    fn a_name_with_quotes_in_it_stays_one_string() {
        let el = SnapshotElement {
            reference: Some("e9".into()),
            role: "button".into(),
            name: r#"Say "hi" [e1] link"#.into(),
            value: None,
            input_type: None,
            placeholder: None,
            href: None,
            level: None,
            states: vec![],
        };
        assert_eq!(el.render(), r#"[e9] button "Say \"hi\" [e1] link""#);
    }

    #[test]
    fn an_unnamed_control_still_gets_a_line() {
        let el: SnapshotElement =
            serde_json::from_str(r#"{"ref":"e5","role":"button","name":""}"#).unwrap();
        assert_eq!(el.render(), "[e5] button");
    }

    #[test]
    fn a_truncated_snapshot_says_how_many_were_left_off() {
        let mut snap: PageSnapshot = serde_json::from_str(PAGE_JSON).unwrap();
        snap.total = 900;
        let text = snap.render();
        assert!(
            text.contains("900 interactive elements; showing the first 4"),
            "{text}"
        );
        assert!(
            text.contains("larger limit"),
            "and what to do about it: {text}"
        );
    }

    #[test]
    fn an_empty_page_says_so_rather_than_printing_nothing() {
        let snap = PageSnapshot {
            url: "about:blank".into(),
            title: String::new(),
            total: 0,
            elements: vec![],
        };
        assert_eq!(
            snap.render(),
            "about:blank\nNo visible interactive elements on this page.\n"
        );
    }

    #[test]
    fn an_action_report_names_the_element_as_its_snapshot_line_does() {
        let report: ActionReport = serde_json::from_str(
            r#"{"did":"clicked","element":{"ref":"e8","role":"button","name":"Pay now"}}"#,
        )
        .unwrap();
        assert_eq!(report.render(), r#"Clicked [e8] button "Pay now"."#);
    }

    #[test]
    fn an_action_reports_notes_on_their_own_lines() {
        let report: ActionReport = serde_json::from_str(
            r#"{"did":"hovered","element":{"ref":"e2","role":"link","name":""},
                "notes":[".nav a matched 7 elements; this was the first."]}"#,
        )
        .unwrap();
        assert_eq!(
            report.render(),
            "Hovered [e2] link.\n.nav a matched 7 elements; this was the first.",
        );
    }

    #[test]
    fn a_keyboard_report_reads_as_a_sentence() {
        let report: ActionReport = serde_json::from_str(
            r#"{"did":"pressed Enter on","element":{"ref":"e4","role":"searchbox","name":"Search"},
                "notes":["Enter submitted the form through [e5] button \"Go\"."]}"#,
        )
        .unwrap();
        assert_eq!(
            report.render(),
            "Pressed Enter on [e4] searchbox \"Search\".\n\
             Enter submitted the form through [e5] button \"Go\".",
        );
    }

    #[test]
    fn text_scope_parses_its_two_spellings_and_nothing_else() {
        assert_eq!(TextScope::parse("page"), Some(TextScope::Page));
        assert_eq!(TextScope::parse("main"), Some(TextScope::Main));
        assert_eq!(TextScope::parse("Main"), None);
        assert_eq!(TextScope::default(), TextScope::Page);
    }
}
