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
mod engine;
mod events;
mod pages;
mod sites;
use pages::PagesState;
mod mcp;

use anyhow::Result;
use engine::{Bounds, DownloadEvent, DownloadOutcome, Engine, PageView};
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
/// Height of the address-bar / toolbar egui panel.
const TOOLBAR_H: u32 = 48;
/// Height of the tab-strip egui panel.
const TABSTRIP_H: u32 = 28;
/// Height of the status-bar egui panel at the bottom.
const STATUSBAR_H: u32 = 20;
/// The download shelf, above the status bar while it is showing.
const SHELF_H: u32 = 34;
/// Height of the bar that asks the user to approve a model's request.
const APPROVAL_H: u32 = 34;
/// Y-coordinate where the wry content area begins (below top chrome panels).
const TOP_CHROME: u32 = TOOLBAR_H + TABSTRIP_H;
/// How often the open tabs are compared with the saved session, and written
/// if they changed. A crash loses at most this much.
const SESSION_SAVE_INTERVAL: Duration = Duration::from_secs(2);
/// Minimum AI sidebar width — WebView is narrowed by this when the sidebar is open.
const SIDEBAR_W: u32 = 300;

// ── Sidebar tabs ──────────────────────────────────────────────────────────────

#[derive(PartialEq, Clone, Copy)]
enum SidebarTab {
    Ai,
    Bookmarks,
    /// The audit log: what models did in this profile over MCP.
    Activity,
}

// ── MCP JS transformer ────────────────────────────────────────────────────────

/// Converts a raw JS callback string into the appropriate BrowserResponse variant.
///
/// WebView2 hands the script's result back *JSON-encoded*, so a string arrives
/// quoted with its newlines escaped. Text and HTML are decoded back to real
/// characters; `Exec` keeps the JSON shape, since the model asked for a value;
/// `Snapshot` and `Action` are parsed into the typed structures `snapshot.js`
/// and `action.js` promise.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JsTransformer {
    Html,
    Exec,
    Snapshot,
    Action,
    /// `content.js`'s `{ title, url, scope, text }`, rendered for the model,
    /// with the scope that was asked for.
    Content(TextScope),
}

impl JsTransformer {
    fn apply(self, raw: String) -> BrowserResponse {
        match self {
            Self::Html => BrowserResponse::Html(decode_js_string(raw)),
            Self::Exec => {
                let val =
                    serde_json::from_str(&raw).unwrap_or_else(|_| serde_json::Value::String(raw));
                BrowserResponse::JsResult(val)
            }
            // A script that threw comes back as `null`; a page that replaced a
            // built-in the script relies on can come back as anything. Either
            // way the model is told, rather than handed an empty page.
            Self::Snapshot => match serde_json::from_str(&raw) {
                Ok(snapshot) => BrowserResponse::Snapshot(snapshot),
                Err(e) => BrowserResponse::Error(format!(
                    "the page did not return a usable snapshot ({e}); it answered: {}",
                    raw.chars().take(200).collect::<String>(),
                )),
            },
            Self::Content(asked) => match serde_json::from_str::<PageText>(&raw) {
                Ok(page) => BrowserResponse::Text(page.render(asked)),
                Err(e) => BrowserResponse::Error(format!(
                    "the page did not return its text ({e}); it answered: {}",
                    raw.chars().take(200).collect::<String>(),
                )),
            },
            // `{ error }` is the page refusing, with a reason meant for the
            // model; anything else that is not a report is a script failure.
            Self::Action => {
                let value: serde_json::Value = serde_json::from_str(&raw).unwrap_or_default();
                if let Some(reason) = value["error"].as_str() {
                    return BrowserResponse::Error(reason.to_string());
                }
                match serde_json::from_value(value) {
                    Ok(report) => BrowserResponse::Action(report),
                    Err(e) => BrowserResponse::Error(format!(
                        "the page did not report what happened ({e}); it answered: {}",
                        raw.chars().take(200).collect::<String>(),
                    )),
                }
            }
        }
    }
}

/// Helpers every page-side tool script shares: the ref registry, visibility,
/// role and name. Spliced in ahead of each script's body by `page_script`.
const PAGE_JS: &str = include_str!("page.js");
/// The body of `browser_snapshot`'s page-side script.
const SNAPSHOT_JS: &str = include_str!("snapshot.js");
/// The body of the element-action tools' page-side script: click, hover,
/// type, select and press_key.
const ACTION_JS: &str = include_str!("action.js");

/// A page-side tool script: `body`, after the shared helpers, as the body of a
/// strict-mode function of `param` called with `arg`. The scripts are kept in
/// their own files so they read as JavaScript rather than escaped Rust
/// literals, and wrapping them here keeps their names out of the page's scope.
fn page_script(param: &str, arg: &str, body: &str) -> String {
    format!("(function ({param}) {{\n\"use strict\";\n{PAGE_JS}\n{body}\n}})({arg})")
}

/// The body of the page-text script: readable text, the whole body or only
/// the main content. Used by `browser_get_page_text` and the AI sidebar.
const CONTENT_JS: &str = include_str!("content.js");

/// The page-text script for `scope`.
fn content_script(scope: TextScope) -> String {
    let scope = match scope {
        TextScope::Page => "page",
        TextScope::Main => "main",
    };
    page_script(
        "args",
        &serde_json::json!({ "scope": scope }).to_string(),
        CONTENT_JS,
    )
}

/// What `content.js` returns. `scope` is what was actually serialised, which
/// is `"page"` when `"main"` was asked for and nothing stood out as the main
/// content.
#[derive(Debug, Default, serde::Deserialize)]
struct PageText {
    #[serde(default)]
    title: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    scope: String,
    #[serde(default)]
    text: String,
}

impl PageText {
    /// Whether the text is the main content alone.
    fn main_only(&self) -> bool {
        self.scope == "main"
    }

    /// The tool result. The whole page is the text alone, as it always was;
    /// asking for the main content gets a first line saying what was left out,
    /// or that nothing stood out and this is the page with its chrome removed.
    fn render(&self, asked: TextScope) -> String {
        match (asked, self.main_only()) {
            (TextScope::Page, _) => self.text.clone(),
            (TextScope::Main, true) => format!(
                "[Main content only: navigation, headers, footers and sidebars left out.]\n\n{}",
                self.text
            ),
            (TextScope::Main, false) => format!(
                "[No element stood out as the main content, so this is the whole page \
                 with navigation, headers, footers and sidebars left out.]\n\n{}",
                self.text
            ),
        }
    }

    fn into_context(self) -> ferrox_ai::PageContext {
        ferrox_ai::PageContext {
            main_only: self.main_only(),
            title: self.title,
            url: self.url,
            text: self.text,
        }
    }
}

/// The snapshot script, called with `limit`.
fn snapshot_script(limit: usize) -> String {
    page_script("limit", &limit.to_string(), SNAPSHOT_JS)
}

/// The action script for `op` on `target`, with the op's own arguments in
/// `extra` (an object, or `Value::Null` for none). Everything arrives as one
/// JSON literal, so a selector or typed text is only ever a string value in the
/// page — never code. Only a key press may go without a target.
fn action_script(op: &str, target: Option<&ElementTarget>, extra: serde_json::Value) -> String {
    let mut args = match extra {
        serde_json::Value::Object(map) => map,
        _ => serde_json::Map::new(),
    };
    args.insert("op".into(), op.into());
    match target {
        Some(ElementTarget::Ref(r)) => {
            args.insert("ref".into(), r.as_str().into());
        }
        Some(ElementTarget::Selector(s)) => {
            args.insert("selector".into(), s.as_str().into());
        }
        None => {}
    }
    page_script(
        "args",
        &serde_json::Value::Object(args).to_string(),
        ACTION_JS,
    )
}

/// Decode a JSON-encoded string result from WebView2. Anything that is not a
/// JSON string — `null` from an undefined result, a number, malformed output —
/// is passed through unchanged rather than discarded.
fn decode_js_string(raw: String) -> String {
    serde_json::from_str::<String>(&raw).unwrap_or(raw)
}

// ── Waiting ───────────────────────────────────────────────────────────────────
//
// `browser_wait_for` cannot be one script: WebView2 does not await a promise,
// and a navigation — often the very thing being waited for — kills a running
// script without calling back. So a wait is a job that sends a short probe
// (`wait.js`) every `WAIT_PROBE_INTERVAL` until the probe says the condition
// holds or the deadline passes. Like the full-page capture, it is advanced from
// `poll()`; unlike it, any number can run at once, since a probe only reads.

/// The body of `browser_wait_for`'s probe.
const WAIT_JS: &str = include_str!("wait.js");

/// Gap between one probe's answer and the next probe.
const WAIT_PROBE_INTERVAL: Duration = Duration::from_millis(100);

/// A probe unanswered after this long is presumed lost — it was running when
/// the page navigated, and WebView2 never calls back for it — and another is
/// sent in its place.
const WAIT_PROBE_LOST: Duration = Duration::from_secs(2);

/// The probe for `condition`, its arguments a JSON literal like every page script's.
fn wait_script(condition: &WaitCondition) -> String {
    let args = match condition {
        WaitCondition::Element { target, visible } => {
            let mut args = serde_json::json!({ "kind": "element", "visible": visible });
            match target {
                ElementTarget::Ref(r) => args["ref"] = r.as_str().into(),
                ElementTarget::Selector(s) => args["selector"] = s.as_str().into(),
            }
            args
        }
        WaitCondition::Text { text, visible } => {
            serde_json::json!({ "kind": "text", "text": text, "visible": visible })
        }
        WaitCondition::Settled { quiet } => {
            serde_json::json!({ "kind": "settled", "quiet": quiet.as_millis() as u64 })
        }
    };
    page_script("args", &args.to_string(), WAIT_JS)
}

/// One `browser_wait_for` in progress.
struct WaitJob {
    id: u64,
    /// By id, not index: a tab closed mid-wait must end the wait, not move it
    /// onto whichever tab slid into the index.
    tab_id: String,
    script: String,
    reply: oneshot::Sender<BrowserResponse>,
    started: Instant,
    deadline: Instant,
    /// Where the tab was when the wait began, so the reply can say if it moved.
    start_url: String,
    probe: WaitProbe,
    /// Probes answered "not yet". Zero when the condition is met means it
    /// already held when the wait was asked for.
    misses: u32,
    /// What the latest probe saw — the substance of a timeout's reply.
    last_seen: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WaitProbe {
    /// The next probe may go at this time.
    Due(Instant),
    /// A probe went at this time and has not answered.
    InFlight(Instant),
}

#[derive(Debug, PartialEq, Eq)]
enum WaitAction {
    Wait,
    Probe,
    GiveUp,
}

/// What `poll()` should do with a wait. Pure, so the timing can be tested.
fn next_wait_action(probe: WaitProbe, deadline: Instant, now: Instant) -> WaitAction {
    if now >= deadline {
        return WaitAction::GiveUp;
    }
    match probe {
        WaitProbe::Due(at) if now >= at => WaitAction::Probe,
        WaitProbe::InFlight(sent) if now.duration_since(sent) >= WAIT_PROBE_LOST => {
            WaitAction::Probe
        }
        _ => WaitAction::Wait,
    }
}

/// One probe's answer.
#[derive(Debug, PartialEq, Eq)]
enum ProbeResult {
    Met(String),
    NotYet(String),
    /// The condition can never hold — an invalid selector, a removed ref.
    Failed(String),
}

fn parse_wait_probe(raw: &str) -> ProbeResult {
    let v: serde_json::Value = serde_json::from_str(raw).unwrap_or(serde_json::Value::Null);
    if let Some(e) = v["error"].as_str() {
        return ProbeResult::Failed(e.to_string());
    }
    match (v["met"].as_bool(), v["observed"].as_str()) {
        (Some(true), Some(o)) => ProbeResult::Met(o.to_string()),
        (Some(false), Some(o)) => ProbeResult::NotYet(o.to_string()),
        // `null` is what a probe caught by a navigation returns. The next probe
        // runs on the new document, so this is "not yet", not a failure.
        _ => ProbeResult::NotYet(
            "The page did not answer — it may have been navigating.".to_string(),
        ),
    }
}

/// The reply to a wait that succeeded.
fn wait_met_message(
    seen: &str,
    elapsed: Duration,
    already: bool,
    moved_to: Option<&str>,
) -> String {
    let mut out = if already {
        format!("Already so: {seen}")
    } else {
        format!("After {:.1} s: {seen}", elapsed.as_secs_f64())
    };
    if let Some(url) = moved_to {
        out.push_str(&format!(
            "\nThe tab navigated during the wait and is now at {url}"
        ));
    }
    out
}

/// The reply to a wait that ran out of time.
fn wait_timeout_message(timeout: Duration, last_seen: Option<&str>) -> String {
    format!(
        "Gave up after {:.1} s. {} Take a browser_snapshot or browser_screenshot to see \
         what the page shows instead.",
        timeout.as_secs_f64(),
        last_seen.unwrap_or("The page never answered — it may still be loading."),
    )
}

// ── Element capture ───────────────────────────────────────────────────────────
//
// `browser_screenshot` with a ref or selector: measure the element (scrolling
// it into view if need be), let the page paint if it scrolled, capture the
// viewport, crop. Two callbacks and a wait between them, so a job advanced from
// `poll()` like the full-page capture — but many may run, since none of them
// resizes anything.

/// The body of the element-capture measuring script.
const ELEMENT_JS: &str = include_str!("element.js");

/// Measure, paint and capture, together. Each is quick; this only catches a
/// callback that never comes.
const ELEMENT_CAPTURE_TIMEOUT: Duration = Duration::from_secs(10);

fn element_capture_script(target: &ElementTarget) -> String {
    let args = match target {
        ElementTarget::Ref(r) => serde_json::json!({ "ref": r }),
        ElementTarget::Selector(s) => serde_json::json!({ "selector": s }),
    };
    page_script("args", &args.to_string(), ELEMENT_JS)
}

/// What the measuring script found.
#[derive(Debug, PartialEq)]
struct ElementMeasure {
    /// The element as a snapshot names it: `[e8] button "Pay now"`.
    subject: String,
    notes: Vec<String>,
    bbox: capture::ElementBox,
    /// It was scrolled into view, so the page needs a moment to paint.
    scrolled: bool,
}

fn parse_element_measure(raw: &str) -> Result<ElementMeasure, String> {
    let v: serde_json::Value = serde_json::from_str(raw).unwrap_or(serde_json::Value::Null);
    if let Some(e) = v["error"].as_str() {
        return Err(e.to_string());
    }
    let num = |k: &str| v[k].as_f64();
    let (Some(x), Some(y), Some(width), Some(height), Some(viewport_width)) = (
        num("x"),
        num("y"),
        num("width"),
        num("height"),
        num("viewport_width"),
    ) else {
        return Err(format!(
            "the page did not report where the element is; it answered: {}",
            raw.chars().take(200).collect::<String>(),
        ));
    };
    let element: ferrox_api::SnapshotElement = serde_json::from_value(v["element"].clone())
        .map_err(|e| format!("the page described the element unreadably ({e})"))?;
    Ok(ElementMeasure {
        subject: element.render(),
        notes: v["notes"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|n| n.as_str().map(String::from))
            .collect(),
        bbox: capture::ElementBox {
            x,
            y,
            width,
            height,
            viewport_width,
        },
        scrolled: v["scrolled"].as_bool().unwrap_or(false),
    })
}

struct ElementShotJob {
    id: u64,
    tab_id: String,
    options: CaptureOptions,
    reply: oneshot::Sender<BrowserResponse>,
    issued_at: Instant,
    stage: ElementShotStage,
}

enum ElementShotStage {
    /// Waiting on `element.js`.
    Measuring,
    /// Scrolled; letting the page paint until `until`.
    Painting {
        until: Instant,
        measure: ElementMeasure,
    },
    /// The capture is running.
    Capturing { measure: ElementMeasure },
}

enum ElementShotEvent {
    Measured(String),
    Captured(Result<Vec<u8>, String>),
}

// ── Pending WebView2 callbacks ────────────────────────────────────────────────

/// How often the event loop wakes to drain its channels when nothing else wakes
/// it. One frame at 60 Hz: the longest a WebView2 callback, an AI chunk or an
/// MCP command waits to be picked up. Waking costs a few `try_recv`s; only a
/// change repaints.
const POLL_INTERVAL: Duration = Duration::from_millis(16);

/// Logs, once, that the window has been drawn: the start-up mark a profiling
/// trace measures to (`docs/performance.md`).
static FIRST_FRAME: std::sync::Once = std::sync::Once::new();

/// How long a command waits for its WebView2 callback before its reply channel
/// is dropped. Applies to JS injection and to viewport capture alike.
const JS_CALLBACK_TIMEOUT: Duration = Duration::from_secs(30);

/// One command waiting for a WebView2 callback, with whatever the completion
/// path needs to turn the raw result into a response (`M`).
struct Pending<M> {
    meta: M,
    reply: oneshot::Sender<BrowserResponse>,
    issued_at: Instant,
}

/// Outstanding WebView2 callbacks, keyed by request id.
///
/// WebView2 gives no ordering guarantee across concurrent `ExecuteScript` calls,
/// so results cannot be paired with requests by arrival order — with two
/// commands in flight, the answers can swap. Every request gets an id, its
/// callback closure carries that id back, and the result is routed by it.
///
/// `M` is per-request context the completion needs: which transformer to apply
/// for JS, nothing at all for a capture. The routing, failure, and expiry rules
/// are identical for both, which is why they share one map rather than two.
struct PendingMap<M> {
    next_id: u64,
    entries: std::collections::HashMap<u64, Pending<M>>,
}

/// Hand-written rather than derived: `#[derive(Default)]` would demand
/// `M: Default`, which the meta types have no reason to satisfy.
impl<M> Default for PendingMap<M> {
    fn default() -> Self {
        Self {
            next_id: 0,
            entries: std::collections::HashMap::new(),
        }
    }
}

impl<M> PendingMap<M> {
    /// Reserve an id for a request that is about to be issued.
    fn register(&mut self, meta: M, reply: oneshot::Sender<BrowserResponse>) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.entries.insert(
            id,
            Pending {
                meta,
                reply,
                issued_at: Instant::now(),
            },
        );
        id
    }

    /// Claim the request that issued `id`, if it is still waiting. An id with no
    /// entry — a duplicate callback, or one that arrived after expiry — yields
    /// `None` rather than an answer routed to the wrong caller.
    fn take(&mut self, id: u64) -> Option<(M, oneshot::Sender<BrowserResponse>)> {
        match self.entries.remove(&id) {
            Some(p) => Some((p.meta, p.reply)),
            None => {
                tracing::warn!("callback for unknown request {id} — dropped");
                None
            }
        }
    }

    /// Answer a request that could not be issued at all.
    fn fail(&mut self, id: u64, message: String) {
        if let Some((_, reply)) = self.take(id) {
            let _ = reply.send(BrowserResponse::Error(message));
        }
    }

    /// Drop requests whose callback never fired — a navigation mid-script, a
    /// crashed renderer. Dropping the sender makes the MCP client fail with
    /// "browser did not respond" instead of waiting forever.
    fn expire(&mut self, timeout: Duration) {
        let now = Instant::now();
        self.entries.retain(|id, p| {
            let live = now.duration_since(p.issued_at) < timeout;
            if !live {
                tracing::warn!("request {id} expired with no callback");
            }
            live
        });
    }
}

/// JS-injection requests: the meta is which transformer decodes the result.
type PendingJsMap = PendingMap<JsTransformer>;

impl PendingJsMap {
    /// Route a script result to the request that issued it, decoded according to
    /// the transformer that request registered.
    fn complete(&mut self, id: u64, raw: String) {
        if let Some((transformer, reply)) = self.take(id) {
            let _ = reply.send(transformer.apply(raw));
        }
    }
}

/// Viewport-capture requests. The meta is the sizing the caller asked for: the
/// raw PNG arrives from WebView2 at whatever size the viewport happens to be,
/// and `capture::fit` turns it into the image this particular request wanted.
type PendingCaptureMap = PendingMap<CaptureOptions>;

impl PendingCaptureMap {
    /// Answer a capture request with its encoded image, or with why there is
    /// none. Sizing happens here rather than in the completion handler so that
    /// the handler stays a bare channel send — it runs inside a COM callback,
    /// which is no place to be decoding and re-encoding an image.
    fn complete(&mut self, id: u64, result: Result<Vec<u8>, String>) {
        if let Some((opts, reply)) = self.take(id) {
            let scoped = result.and_then(|png| capture::fit(&png, &opts, CaptureScope::Viewport));
            let _ = reply.send(match scoped {
                Ok(image) => BrowserResponse::Image(image),
                Err(e) => BrowserResponse::Error(e),
            });
        }
    }
}

// -- Full-page capture --------------------------------------------------------
//
// A capture photographs the viewport, so a full-page capture is made by
// briefly *making the viewport the page*: resize the WebView to the document
// height, capture, put it back. Unlike everything above it, that is not one
// request and one callback - it is measure, resize, wait, capture, restore, with
// two WebView2 round trips and a wait in the middle that no callback announces.
// Hence a small state machine driven from `poll()` rather than a `PendingMap`.
//
// Why resize rather than scroll-and-stitch: see `docs/_internal/decisions.md`.

/// Everything, request to answer. A page that never settles still has to give
/// its WebView back, so this is a backstop on the whole job, not on one stage.
const FULL_PAGE_TIMEOUT: Duration = Duration::from_secs(20);

/// How long to wait for the page to confirm it re-laid-out at the new height
/// before capturing anyway. A stale picture beats no picture.
const SETTLE_TIMEOUT: Duration = Duration::from_secs(3);

/// Gap between settle probes. `poll()` runs flat out under `ControlFlow::Poll`,
/// so without this the page would be handed thousands of scripts a second.
const PROBE_INTERVAL: Duration = Duration::from_millis(25);

/// Breathing room between the page reporting the new height and the capture.
/// `innerHeight` says the resize reached layout; it does not say the compositor
/// has drawn the newly exposed part of the page yet.
const PAINT_GRACE: Duration = Duration::from_millis(150);

/// Tolerance when comparing the page's reported viewport height against what the
/// WebView was set to. Scrollbars and sub-pixel DPI rounding lose a pixel or
/// two, and waiting for an exact match would time out on every page.
const SETTLE_SLACK: u32 = 4;

/// Document height and current scroll offset, in one round trip.
///
/// `documentElement` and `body` disagree depending on the page's doctype and
/// CSS, so both are asked and the larger believed. The scroll offset is read
/// here because the capture is about to destroy it - see
/// [`FullPageJob::scroll_y`].
const MEASURE_JS: &str = "(function(){var d=document.documentElement,b=document.body;\
return [Math.max(d?d.scrollHeight:0,b?b.scrollHeight:0),window.scrollY||0];})()";

/// The page's own view of how tall its viewport is - which is what the WebView
/// resize is trying to change, so it is the signal that the resize arrived -
/// and how tall the document is *now*, which is not necessarily what
/// `MEASURE_JS` said: see [`after_settle`].
const PROBE_JS: &str = "(function(){var d=document.documentElement,b=document.body;\
return [window.innerHeight,Math.max(d?d.scrollHeight:0,b?b.scrollHeight:0)];})()";

/// How many times a capture will chase a document that grows when the WebView
/// does. Layouts sized in `vh` converge geometrically - a `25vh` margin closes
/// three quarters of the remaining gap each round - so a handful of rounds
/// reaches the settle slack; one built on `100vh` plus content never converges
/// at all, and has to be stopped by something.
const MAX_REGROWS: u32 = 4;

/// A full-page capture in progress. At most one at a time: it resizes a real
/// WebView, and two jobs racing to resize and restore the same one would leave
/// the page whatever size the loser finished with.
struct FullPageJob {
    id: u64,
    /// Which tab, by id rather than index - a tab closed mid-capture must be
    /// noticed, and an index would silently become a different tab.
    tab_id: String,
    options: CaptureOptions,
    reply: oneshot::Sender<BrowserResponse>,
    /// What the finished image will claim to cover. Provisional until the
    /// measurement comes back and `capture::full_page_target` rules on it.
    scope: CaptureScope,
    /// Where the page was scrolled to when the capture was asked for.
    ///
    /// The capture scrolls to the top - otherwise a truncated capture of a long
    /// document would show the middle while its caption says "the top" - and a
    /// model that had scrolled somewhere deliberately should not find itself
    /// back at the top afterwards for having taken a photograph.
    scroll_y: u32,
    /// Resizes made after the first, because the document grew with the
    /// viewport. Bounded by [`MAX_REGROWS`].
    regrows: u32,
    stage: FullPageStage,
    issued_at: Instant,
}

enum FullPageStage {
    /// Waiting on `MEASURE_JS`.
    Measuring,
    /// The WebView has been resized; asking the page whether it noticed yet.
    Settling {
        target_h: u32,
        probe_inflight: bool,
        next_probe: Instant,
        deadline: Instant,
    },
    /// The page reported the new height. Letting it paint before capturing.
    Painting { until: Instant },
    /// The capture is running.
    Capturing,
}

/// Stage results, delivered from WebView2 callbacks on the main thread. Tagged
/// with the job id they belong to, so a probe that answers after its job ended
/// is discarded instead of advancing whatever job came next.
enum FullPageEvent {
    Measured(String),
    Probed(String),
    Captured(Result<Vec<u8>, String>),
}

/// What `poll()` should do with a job, given only where it is and what time it
/// is. Pulled out of `poll()` so the timing rules can be tested without a
/// WebView, which is the half of this machine most likely to be wrong.
#[derive(Debug, PartialEq, Eq)]
enum FullPageAction {
    /// Still waiting on a callback or on the clock.
    Wait,
    /// Ask the page whether the resize has landed.
    Probe,
    /// Take the picture.
    Capture,
    /// Out of time - restore the WebView and answer with a failure.
    GiveUp,
}

fn next_full_page_action(job: &FullPageJob, now: Instant) -> FullPageAction {
    if now.duration_since(job.issued_at) >= FULL_PAGE_TIMEOUT {
        return FullPageAction::GiveUp;
    }
    match &job.stage {
        // Both are waiting on a WebView2 callback, which arrives on its own.
        FullPageStage::Measuring | FullPageStage::Capturing => FullPageAction::Wait,

        FullPageStage::Settling {
            probe_inflight,
            next_probe,
            deadline,
            ..
        } => {
            if now >= *deadline {
                // The page never acknowledged the resize. Capturing anyway is
                // the better failure: at worst the image is the old size, and
                // `describe()` reports its real pixels rather than the request.
                FullPageAction::Capture
            } else if !*probe_inflight && now >= *next_probe {
                FullPageAction::Probe
            } else {
                FullPageAction::Wait
            }
        }

        FullPageStage::Painting { until } => {
            if now >= *until {
                FullPageAction::Capture
            } else {
                FullPageAction::Wait
            }
        }
    }
}

/// Whether the page's reported viewport height means the resize reached it.
fn resize_reached_the_page(reported: Option<u32>, target_h: u32) -> bool {
    reported.is_some_and(|h| h + SETTLE_SLACK >= target_h)
}

/// What to do once the page confirms it is `target_h` tall.
#[derive(Debug, PartialEq, Eq)]
enum AfterSettle {
    /// The document fits the WebView. Take the picture.
    Capture,
    /// The document grew when the WebView did. Resize to its new height.
    Regrow,
    /// It still does not fit and there is no more room or patience to make it:
    /// take the picture, but do not let the caption call it the full page.
    CaptureTruncated,
}

/// Decide whether the document still fits once the page has re-laid-out.
///
/// It may not. The height `MEASURE_JS` read was the document's height *at the
/// old viewport*, and anything sized in `vh` - a hero section, a `15vh` top
/// margin - grows when the viewport does. Stretching the WebView to the measured
/// height makes the document taller than the measurement, so a capture at that
/// height silently loses the bottom while its caption says "the full page".
/// That was found end to end on example.com, whose margins are in `vh`.
fn after_settle(document_h: u32, target_h: u32, regrows: u32) -> AfterSettle {
    if document_h <= target_h + SETTLE_SLACK {
        AfterSettle::Capture
    } else if target_h < capture::MAX_FULL_PAGE_HEIGHT && regrows < MAX_REGROWS {
        AfterSettle::Regrow
    } else {
        AfterSettle::CaptureTruncated
    }
}

/// Read a CSS-pixel length out of a JS result.
///
/// WebView2 returns script results JSON-encoded, and lengths come back
/// fractional often enough to matter - a document is routinely 4096.5 px tall.
/// Rounded up rather than truncated, because a capture one pixel short of the
/// document leaves a sliver off the bottom, which is the exact thing full-page
/// capture exists to prevent.
fn parse_js_length(raw: &str) -> Option<u32> {
    let n: f64 = serde_json::from_str(raw).ok()?;
    if !n.is_finite() || n < 0.0 {
        return None;
    }
    Some(n.ceil().min(f64::from(u32::MAX)) as u32)
}

/// Read a pair of lengths: `MEASURE_JS`'s `[height, scrollY]`, or `PROBE_JS`'s
/// `[innerHeight, height]`.
///
/// A page that fails to produce the pair at all - `about:blank` before a
/// document exists, a script blocked by CSP - yields `None`, which the caller
/// turns into an error rather than a capture of a guessed size.
fn parse_length_pair(raw: &str) -> Option<(u32, u32)> {
    let parts: Vec<serde_json::Value> = serde_json::from_str(raw).ok()?;
    let [height, scroll_y] = parts.as_slice() else {
        return None;
    };
    Some((
        parse_js_length(&height.to_string())?,
        parse_js_length(&scroll_y.to_string())?,
    ))
}

// ── Tab groups ────────────────────────────────────────────────────────────────

struct TabGroup {
    id: usize,
    name: String,
    color: [u8; 3],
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

// ── Events relayed from engine callbacks → main thread ────────────────────────

/// A page the browser draws itself, in place of the tab's web page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InternalPage {
    Settings,
    History,
    Bookmarks,
}

impl InternalPage {
    const ALL: [InternalPage; 3] = [Self::Settings, Self::History, Self::Bookmarks];

    fn url(self) -> &'static str {
        match self {
            Self::Settings => "ferrox://settings",
            Self::History => "ferrox://history",
            Self::Bookmarks => "ferrox://bookmarks",
        }
    }

    fn title(self) -> &'static str {
        match self {
            Self::Settings => "Settings",
            Self::History => "History",
            Self::Bookmarks => "Bookmarks",
        }
    }

    /// `ferrox://settings`, with any case and a trailing `/`.
    fn from_url(raw: &str) -> Option<Self> {
        let raw = raw.trim().trim_end_matches('/').to_ascii_lowercase();
        Self::ALL.into_iter().find(|p| p.url() == raw)
    }
}

/// Whether a command reads or acts on the active tab's web page — which, on
/// a browser page, is hidden and not what the user sees.
fn acts_on_page(cmd: &BrowserCommand) -> bool {
    use BrowserCommand as C;
    matches!(
        cmd,
        C::GetPageText { .. }
            | C::GetPageHtml
            | C::ExecuteJs { .. }
            | C::Scroll { .. }
            | C::FindText { .. }
            | C::Screenshot { .. }
            | C::ScreenshotElement { .. }
            | C::Snapshot { .. }
            | C::Click { .. }
            | C::Hover { .. }
            | C::Type { .. }
            | C::Select { .. }
            | C::PressKey { .. }
            | C::WaitFor { .. }
            | C::Reload
            | C::GoForward
    )
}

/// What a right-click in the tab strip opened. Drawn inline in the strip,
/// not as a popup: anything egui draws over the page is hidden by it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum StripMenu {
    /// Moving a tab, by id, between groups.
    Tab(String),
    /// A group, by id: ungroup it or close its tabs.
    Group(usize),
}

/// How a load ended.
#[derive(Debug, Clone, PartialEq, Eq)]
enum LoadOutcome {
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
    fn from_web_error(status: i32) -> Self {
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

/// One download on the shelf.
struct Download {
    id: u64,
    /// Where it is being saved.
    path: PathBuf,
    received: u64,
    total: Option<u64>,
    state: DownloadState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum DownloadState {
    Running,
    Done,
    Cancelled,
    Failed(String),
}

impl Download {
    fn name(&self) -> String {
        self.path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "download".into())
    }

    /// What the shelf says under the name.
    fn status(&self) -> String {
        match &self.state {
            DownloadState::Running => match self.total {
                Some(total) => format!(
                    "{}% · {} of {}",
                    (self.received * 100).checked_div(total).unwrap_or(0),
                    human_bytes(self.received),
                    human_bytes(total)
                ),
                None => human_bytes(self.received),
            },
            DownloadState::Done => human_bytes(self.total.unwrap_or(self.received)),
            DownloadState::Cancelled => "Cancelled".into(),
            DownloadState::Failed(why) => format!("Failed — {why}"),
        }
    }
}

/// A byte count the way a person reads one.
fn human_bytes(n: u64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    if n < 1024 {
        return format!("{n} B");
    }
    let mut value = n as f64 / 1024.0;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if value < 10.0 {
        format!("{value:.1} {}", UNITS[unit])
    } else {
        format!("{value:.0} {}", UNITS[unit])
    }
}

/// Open Explorer with `path` selected.
fn show_in_folder(path: &std::path::Path) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // Explorer parses its own command line: the path must be quoted
        // after the comma, which `arg` would not do.
        let result = std::process::Command::new("explorer")
            .raw_arg(format!("/select,\"{}\"", path.display()))
            .spawn();
        if let Err(e) = result {
            tracing::warn!("could not open Explorer: {e}");
        }
    }
    #[cfg(not(windows))]
    tracing::info!("show in folder is not implemented here: {}", path.display());
}

/// An MCP `browser_navigate` waiting for the load it started to end.
struct NavWaiter {
    reply: oneshot::Sender<BrowserResponse>,
    /// Whether the tab has started a navigation since the request — so a load
    /// already ending when it arrived is not taken for its own.
    started: bool,
    /// After this the request is answered anyway: the page is slow, not broken.
    deadline: Instant,
}

/// How long `browser_navigate` waits for the page before answering.
const NAVIGATE_WAIT: Duration = Duration::from_secs(30);

enum PageEvent {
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
}

/// Incremental events from the AI streaming task, relayed to the main thread.
enum AiStreamEvent {
    /// A text delta arrived — append to the in-progress response.
    Chunk(String),
    /// The stream finished, complete or not.
    Done(ferrox_ai::Ending),
    /// The stream failed; the string replaces the response as an error message.
    Error(String),
}

/// One question and its answer in a tab's sidebar conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ChatEntry {
    question: String,
    answer: String,
    status: ChatStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChatStatus {
    /// The answer is still streaming in.
    Streaming,
    /// The answer is complete, or was cut off at the length limit.
    Answered,
    /// The request failed or the model declined; `answer` says which. Shown,
    /// but never sent back as history.
    Failed,
}

impl ChatEntry {
    /// Apply one streaming event to the entry it belongs to.
    fn apply(&mut self, event: AiStreamEvent) {
        match event {
            AiStreamEvent::Chunk(text) => self.answer.push_str(&text),
            AiStreamEvent::Done(ending) => {
                if let Some(notice) = ending.notice() {
                    if !self.answer.is_empty() {
                        self.answer.push_str("\n\n");
                    }
                    self.answer.push_str(notice);
                }
                self.status = if ending == ferrox_ai::Ending::Refused {
                    ChatStatus::Failed
                } else {
                    ChatStatus::Answered
                };
            }
            AiStreamEvent::Error(msg) => {
                self.answer = msg;
                self.status = ChatStatus::Failed;
            }
        }
    }
}

/// The model `profile`'s sidebar asks: its `ai.model`, or the default when
/// that is unset or blank.
fn ai_model(profile: &ferrox_config::ProfileConfig) -> &str {
    profile
        .ai
        .model
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .unwrap_or(ferrox_ai::DEFAULT_MODEL)
}

/// The turns to send with the next question: every answered entry, in order.
/// Failed entries and the one still streaming are left out, so the model never
/// sees an error message as something it said.
fn chat_history(chat: &[ChatEntry]) -> Vec<ferrox_ai::Turn> {
    chat.iter()
        .filter(|e| e.status == ChatStatus::Answered)
        .map(|e| ferrox_ai::Turn {
            question: e.question.clone(),
            answer: e.answer.clone(),
        })
        .collect()
}

// ── Per-tab state ─────────────────────────────────────────────────────────────

struct TabState {
    /// The page this tab shows. Which engine renders it is `engine.rs`'s concern.
    view: Box<dyn PageView>,
    /// Receives `PageEvent`s from the engine's callbacks (title/nav changes).
    event_rx: mpsc::UnboundedReceiver<PageEvent>,

    // AI pipeline — two stages:
    //   Stage 1: ask_ai() calls evaluate_script_with_callback(innerText), result → page_text_rx
    //   Stage 2: poll() spawns a tokio task; reply → ai_reply_rx
    page_text_tx: mpsc::UnboundedSender<(ferrox_ai::PageContext, String)>, // (page, question)
    page_text_rx: mpsc::UnboundedReceiver<(ferrox_ai::PageContext, String)>,
    ai_reply_tx: mpsc::UnboundedSender<AiStreamEvent>,
    ai_reply_rx: mpsc::UnboundedReceiver<AiStreamEvent>,

    url_input: String,
    current_url: String,
    page_title: String,

    ai_input: String,
    /// This tab's conversation, oldest first. The last entry is the one
    /// streaming, while `ai_loading`.
    ai_chat: Vec<ChatEntry>,
    ai_loading: bool,
    /// Buffer for the "enter your API key" field, shown when no key is configured.
    api_key_input: String,
    show_sidebar: bool,
    sidebar_tab: SidebarTab,
    is_bookmarked: bool,

    nav_loading: bool,
    /// A restored tab's URL, loaded the first time the tab is shown — so a
    /// session of thirty tabs does not load thirty pages at launch.
    pending_url: Option<String>,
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
    nav_waiters: Vec<NavWaiter>,
    /// When the last navigation was aborted and at what URL, until a download
    /// claims it or `ABORT_GRACE` makes it a failure.
    aborted: Option<(Instant, String)>,
    /// A browser page showing instead of the web page, whose view is hidden
    /// meanwhile. The web page underneath is kept: Back returns to it.
    internal: Option<InternalPage>,
    /// Events for the event log, collected by `poll` and taken by
    /// `BrowserState::poll`, which knows the tab's id is still current.
    notices: Vec<EventKind>,
    focus_address_bar: bool,
    group_id: Option<usize>,
    tab_id: String,

    find_bar_open: bool,
    find_query: String,
    focus_find_bar: bool,

    /// Origin (scheme + host[:port]) the current favicon was fetched for —
    /// avoids re-fetching on every navigation within the same site.
    favicon_origin: Option<String>,
    /// Decoded favicon pixels, awaiting texture upload on the next redraw.
    favicon_pixels: Option<(Vec<u8>, u32, u32)>,
    favicon_texture: Option<egui::TextureHandle>,
    favicon_tx: mpsc::UnboundedSender<(Vec<u8>, u32, u32)>,
    favicon_rx: mpsc::UnboundedReceiver<(Vec<u8>, u32, u32)>,
}

impl TabState {
    fn new(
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
            nav_loading: false,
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
        }
    }

    fn title_short(&self) -> &str {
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
    fn live_url(&self) -> String {
        if let Some(page) = self.internal {
            return page.url().to_string();
        }
        if let Some(url) = &self.pending_url {
            return url.clone();
        }
        self.view.url().unwrap_or_else(|| self.current_url.clone())
    }

    fn navigate(&mut self, url: String) {
        self.leave_internal();
        self.pending_url = None;
        self.url_input = url.clone();
        self.nav_loading = true;
        self.view.load_url(&url);
    }

    fn go_back(&mut self) {
        // Back from a browser page is the web page underneath it.
        if self.leave_internal() {
            return;
        }
        self.nav_loading = true;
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

    fn go_forward(&mut self) {
        self.nav_loading = true;
        self.view.go_forward();
    }

    fn reload(&mut self) {
        self.nav_loading = true;
        self.view.reload();
    }

    /// Whether going back can do anything; `true` when the engine has not said.
    fn can_go_back(&self) -> bool {
        // From a browser page, Back returns to the web page under it.
        self.internal.is_some() || self.can_go.is_none_or(|(back, _)| back)
    }

    fn can_go_forward(&self) -> bool {
        self.can_go.is_none_or(|(_, forward)| forward)
    }

    /// Stage 1 of an AI query: ask the page for its text via JS. The callback
    /// pushes `(page_text, question)` onto `page_text_rx`, which `poll()` drains
    /// to spawn the actual Claude request.
    fn ask_ai(&mut self, question: String) {
        self.ai_loading = true;
        self.ai_chat.push(ChatEntry {
            question: question.clone(),
            answer: String::new(),
            status: ChatStatus::Streaming,
        });
        let tx = self.page_text_tx.clone();
        let q = question.clone();
        let _ = self.view.run_script_with_result(
            &content_script(TextScope::Main),
            Box::new(move |result| {
                // A page whose script failed still gets its question answered,
                // just without the page.
                let page = serde_json::from_str::<PageText>(&result)
                    .map(PageText::into_context)
                    .unwrap_or_default();
                let _ = tx.send((page, q.clone()));
            }),
        );
    }

    /// Decide an aborted navigation: it became a download, so the tab simply
    /// stays where it was, or it failed. Either way its waiters are answered.
    fn settle_abort(&mut self, became_download: bool) {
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
    fn poll(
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
            changed = true;
            match evt {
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
                    self.nav_loading = true;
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
                }
                PageEvent::UrlChanged { url, same_document } => {
                    // WebView2 reports no source for some pages (`data:`);
                    // the URL the navigation started with stands.
                    if url.is_empty() {
                        continue;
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
                            });
                        }
                    }
                }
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
        while let Ok((page, question)) = self.page_text_rx.try_recv() {
            changed = true;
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

// ── Page views ────────────────────────────────────────────────────────────────

/// A new page view sized to the content area, and the receiver its page
/// events arrive on, on the main thread.
fn new_view(
    engine: &mut dyn Engine,
    window: &winit::window::Window,
    bottom: u32,
) -> Result<(Box<dyn PageView>, mpsc::UnboundedReceiver<PageEvent>)> {
    let (event_tx, event_rx) = mpsc::unbounded_channel::<PageEvent>();
    let size = window.inner_size().to_logical::<u32>(window.scale_factor());
    let bounds = Bounds {
        x: 0,
        y: TOP_CHROME,
        width: size.width,
        height: size.height.saturating_sub(TOP_CHROME + bottom),
    };
    let view = engine.new_view(window, bounds, event_tx)?;
    Ok((view, event_rx))
}

// ── Browser state ─────────────────────────────────────────────────────────────

struct BrowserState {
    rt: tokio::runtime::Runtime,
    store: Option<ferrox_store::Store>,
    profile: ferrox_config::ProfileConfig,
    /// Makes this profile's page views; owns its cookies, storage and cache.
    engine: Box<dyn Engine>,
    /// Kept so new_tab() can create WebView children.
    window: Arc<winit::window::Window>,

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
}

impl BrowserState {
    /// `mcp`: started with `--mcp`, so the session is neither restored nor
    /// saved — a model's tabs do not become the profile's next session.
    fn new(
        profile: ferrox_config::ProfileConfig,
        window: Arc<winit::window::Window>,
        mcp: bool,
    ) -> Result<Self> {
        let rt = tokio::runtime::Runtime::new()?;
        let mut storage = StorageHealth::default();
        let store = storage.check(
            "open this profile's history and bookmarks; they will not be saved",
            open_store_for_profile(&profile.name),
        );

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

        let data_dir = ferrox_config::profile_dir(&profile.name).ok();
        let download_dir = Some(profile.downloads.dir.trim())
            .filter(|d| !d.is_empty())
            .map(PathBuf::from);
        let (download_tx, download_rx) = mpsc::unbounded_channel::<DownloadEvent>();
        let mut engine: Box<dyn Engine> =
            Box::new(engine::WebView2::new(data_dir, download_dir, download_tx));

        let (view, event_rx) = new_view(engine.as_mut(), &window, STATUSBAR_H)?;
        let (mcp_js_tx, mcp_js_rx) = mpsc::unbounded_channel::<(u64, String)>();
        let (mcp_cap_tx, mcp_cap_rx) = mpsc::unbounded_channel::<(u64, Result<Vec<u8>, String>)>();
        let (full_page_tx, full_page_rx) = mpsc::unbounded_channel::<(u64, FullPageEvent)>();
        let (wait_tx, wait_rx) = mpsc::unbounded_channel::<(u64, String)>();
        let (element_tx, element_rx) = mpsc::unbounded_channel::<(u64, ElementShotEvent)>();
        let initial_tab = TabState::new(view, event_rx, "tab-0".to_string());

        let state = Self {
            rt,
            store,
            profile,
            engine,
            window,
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
        };
        // The MCP thread reads it from here. One profile per process, set once.
        let _ = mcp::TOOL_POLICY.set(state.tool_policy.clone());
        Ok(state)
    }

    fn tab(&self) -> &TabState {
        &self.tabs[self.active_tab]
    }
    fn tab_mut(&mut self) -> &mut TabState {
        &mut self.tabs[self.active_tab]
    }

    /// Open a new tab and make it active.
    ///
    /// `url` navigates the new tab there. `None` falls back to the profile's
    /// `startup.homepage`, and leaves the tab blank when none is configured.
    fn new_tab(&mut self, url: Option<String>) {
        let bottom = self.bottom_chrome();
        let (view, event_rx) = match new_view(self.engine.as_mut(), &self.window, bottom) {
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

    /// Close the active tab.
    fn close_tab(&mut self) {
        self.close_tab_at(self.active_tab);
    }

    /// Close the tab at `idx`. Closing a background tab leaves the active one
    /// where it is; closing the active tab activates its neighbour. Closing
    /// the only tab replaces it with a fresh one — a new `TabState`, so no
    /// star, favicon, find bar or conversation survives from the old page.
    fn close_tab_at(&mut self, idx: usize) {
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
            self.apply_webview_bounds(active, self.sidebar_width_for(active));
            self.tabs[active]
                .view
                .set_visible(self.tabs[active].internal.is_none());
            self.tabs[active].view.focus();
        }
        self.prune_empty_groups();
    }

    fn switch_tab(&mut self, new_idx: usize) {
        if new_idx == self.active_tab {
            return;
        }
        self.tabs[self.active_tab].view.set_visible(false);
        self.active_tab = new_idx;
        if let Some(url) = self.tabs[new_idx].pending_url.take() {
            self.tabs[new_idx].navigate(url);
        }
        self.apply_webview_bounds(new_idx, self.sidebar_width_for(new_idx));
        let tab = &self.tabs[self.active_tab];
        tab.view.set_visible(tab.internal.is_none());
        self.tabs[self.active_tab].view.focus();
    }

    /// Logical size of the content area a WebView fills: the window, less the
    /// chrome above and below it, less the sidebar when that is showing.
    fn content_size(&self, sidebar_w: u32) -> (u32, u32) {
        let size = self
            .window
            .inner_size()
            .to_logical::<u32>(self.window.scale_factor());
        (
            size.width.saturating_sub(sidebar_w),
            size.height
                .saturating_sub(TOP_CHROME + self.bottom_chrome()),
        )
    }

    /// The chrome below the page: the status bar, and the shelf when showing.
    fn bottom_chrome(&self) -> u32 {
        STATUSBAR_H
            + if self.shelf_showing() { SHELF_H } else { 0 }
            + if self.approvals.front().is_some() {
                APPROVAL_H
            } else {
                0
            }
    }

    fn shelf_showing(&self) -> bool {
        self.shelf_open && !self.downloads.is_empty()
    }

    /// Show or hide the shelf, resizing the pages to make room.
    fn set_shelf_open(&mut self, open: bool) {
        if self.shelf_open != open {
            self.shelf_open = open;
            self.resize_webviews();
        }
    }

    /// Record tabs opened, closed and switched to, and browser pages shown and
    /// left, by comparing with what the log saw last. Comparing rather than
    /// recording at each call site catches every way it can happen — the tab
    /// strip, a shortcut, a command, a page opening a window.
    fn record_tab_changes(&mut self) {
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

    /// Apply what the engine said about downloads. A new one opens the shelf.
    fn poll_downloads(&mut self) -> bool {
        let mut changed = false;
        while let Ok(event) = self.download_rx.try_recv() {
            changed = true;
            match event {
                DownloadEvent::Started {
                    id,
                    url,
                    path,
                    total,
                } => {
                    tracing::info!("download {id} started: {url} -> {}", path.display());
                    self.events.record(
                        None,
                        EventKind::DownloadStarted {
                            id,
                            url: url.clone(),
                            path: path.display().to_string(),
                        },
                    );
                    // An aborted navigation waiting on this was this download.
                    for tab in &mut self.tabs {
                        tab.settle_abort(true);
                    }
                    self.downloads.insert(
                        0,
                        Download {
                            id,
                            path,
                            received: 0,
                            total,
                            state: DownloadState::Running,
                        },
                    );
                    self.set_shelf_open(true);
                }
                DownloadEvent::Progress {
                    id,
                    received,
                    total,
                } => {
                    if let Some(d) = self.downloads.iter_mut().find(|d| d.id == id) {
                        d.received = received;
                        d.total = total.or(d.total);
                    }
                }
                DownloadEvent::Finished { id, path, outcome } => {
                    tracing::info!("download {id} finished: {outcome:?}");
                    let shown = match self.downloads.iter().find(|d| d.id == id) {
                        Some(d) if path.as_os_str().is_empty() => d.path.display().to_string(),
                        _ => path.display().to_string(),
                    };
                    let (result, error) = match &outcome {
                        DownloadOutcome::Completed => (DownloadResult::Completed, None),
                        DownloadOutcome::Cancelled => (DownloadResult::Cancelled, None),
                        DownloadOutcome::Failed(why) => (DownloadResult::Failed, Some(why.clone())),
                    };
                    self.events.record(
                        None,
                        EventKind::DownloadFinished {
                            id,
                            path: shown,
                            outcome: result,
                            error,
                        },
                    );
                    if let Some(d) = self.downloads.iter_mut().find(|d| d.id == id) {
                        if !path.as_os_str().is_empty() {
                            d.path = path;
                        }
                        d.state = match outcome {
                            DownloadOutcome::Completed => {
                                d.total = Some(d.total.unwrap_or(d.received).max(d.received));
                                DownloadState::Done
                            }
                            DownloadOutcome::Cancelled => DownloadState::Cancelled,
                            DownloadOutcome::Failed(why) => DownloadState::Failed(why),
                        };
                    }
                }
            }
        }
        changed
    }

    /// How wide the sidebar makes a given tab's WebView - which is only ever
    /// the active tab, since the sidebar is drawn over the content area.
    fn sidebar_width_for(&self, tab_idx: usize) -> u32 {
        if tab_idx == self.active_tab && self.tabs[tab_idx].show_sidebar {
            SIDEBAR_W
        } else {
            0
        }
    }

    /// Place a WebView in the content area at a given height.
    ///
    /// Taking the height as a parameter is what lets a full-page capture reuse
    /// this: the capture wants the same rectangle, temporarily grown to the
    /// document's height. Everything else passes the content height.
    fn set_webview_bounds(&self, tab_idx: usize, width: u32, height: u32) {
        self.tabs[tab_idx].view.set_bounds(Bounds {
            x: 0,
            y: TOP_CHROME,
            width,
            height,
        });
    }

    /// Recompute and apply bounds to one tab's WebView.
    fn apply_webview_bounds(&self, tab_idx: usize, sidebar_w: u32) {
        let (w, h) = self.content_size(sidebar_w);
        self.set_webview_bounds(tab_idx, w, h);
    }

    /// Resize all tabs' WebViews on window resize (only active tab is visible).
    fn resize_webviews(&self) {
        for i in 0..self.tabs.len() {
            self.apply_webview_bounds(i, self.sidebar_width_for(i));
        }
    }

    fn tab_index(&self, tab_id: &str) -> Option<usize> {
        self.tabs.iter().position(|t| t.tab_id == tab_id)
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
        // Complete pending MCP JS-injection commands as their callbacks arrive,
        // matched by request id rather than by arrival order.
        while let Ok((id, raw)) = self.mcp_js_result_rx.try_recv() {
            self.mcp_pending_js.complete(id, raw);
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

    fn ask_ai(&mut self, question: String) {
        self.tabs[self.active_tab].ask_ai(question);
    }

    /// The model this profile's sidebar asks.
    fn ai_model(&self) -> &str {
        ai_model(&self.profile)
    }

    /// Switch this profile's sidebar model and save it to `config.toml`. The
    /// choice applies from the next question; one already streaming finishes
    /// on the model it started with.
    fn set_ai_model(&mut self, model: &str) {
        self.profile.ai.model = Some(model.to_string());
        if let Err(e) = ferrox_config::save_profile(&self.profile) {
            tracing::error!(
                "could not save the model choice for '{}': {e:#}",
                self.profile.name
            );
        }
    }

    // ── Session persistence ────────────────────────────────────────────────────

    /// Reopen the profile's last session: its tabs in order, its groups, and
    /// the tab that was showing. Only that tab loads now; the others load when
    /// first shown (`pending_url`). The first tab reuses the initial blank one.
    fn restore_session(&mut self) {
        if !self.keeps_session {
            return;
        }
        let session = match ferrox_config::load_session(&self.profile.name) {
            Ok(Some(s)) if !s.tabs.is_empty() => s,
            Ok(_) => return,
            Err(e) => {
                tracing::warn!("session: could not be read: {e:#}");
                return;
            }
        };
        for g in &session.groups {
            self.groups.push(TabGroup {
                id: g.id,
                name: g.name.clone(),
                color: g.color,
                collapsed: g.collapsed,
            });
            self.next_group_id = self.next_group_id.max(g.id + 1);
        }
        let active = session.active.min(session.tabs.len() - 1);
        for (i, saved) in session.tabs.iter().enumerate() {
            if i > 0 {
                let bottom = self.bottom_chrome();
                let (view, event_rx) = match new_view(self.engine.as_mut(), &self.window, bottom) {
                    Ok(pair) => pair,
                    Err(e) => {
                        tracing::error!("session: a tab could not be reopened: {e:#}");
                        continue;
                    }
                };
                view.set_visible(false);
                let tab_id = format!("tab-{}", self.next_tab_id);
                self.next_tab_id += 1;
                self.tabs.push(TabState::new(view, event_rx, tab_id));
            }
            let Some(tab) = self.tabs.last_mut() else {
                continue;
            };
            tab.page_title = saved.title.clone();
            tab.url_input = saved.url.clone();
            tab.group_id = saved
                .group
                .filter(|id| session.groups.iter().any(|g| g.id == *id));
            tab.pending_url = Some(saved.url.clone());
        }
        // Show the tab that was showing, which loads it. Tab 0 is the visible
        // one now, so switching to it would be a no-op: load it directly.
        let active = active.min(self.tabs.len() - 1);
        if active == 0 {
            if let Some(url) = self.tabs[0].pending_url.take() {
                self.tabs[0].navigate(url);
            }
        } else {
            self.switch_tab(active);
        }
        self.saved_session = Some(self.session_snapshot());
        tracing::info!("session: {} tab(s) restored", self.tabs.len());
    }

    /// The session as it stands: every tab with somewhere to go back to (a
    /// blank tab is left out), the groups they are in, and which is showing.
    fn session_snapshot(&self) -> ferrox_config::Session {
        let mut session = ferrox_config::Session::default();
        for (i, tab) in self.tabs.iter().enumerate() {
            let url = tab
                .pending_url
                .clone()
                .unwrap_or_else(|| tab.current_url.clone());
            if url.is_empty() || url == "about:blank" {
                continue;
            }
            if i == self.active_tab {
                session.active = session.tabs.len();
            }
            session.tabs.push(ferrox_config::SessionTab {
                url,
                title: tab.page_title.clone(),
                group: tab.group_id,
            });
        }
        session.groups = self
            .groups
            .iter()
            .filter(|g| session.tabs.iter().any(|t| t.group == Some(g.id)))
            .map(|g| ferrox_config::SessionGroup {
                id: g.id,
                name: g.name.clone(),
                color: g.color,
                collapsed: g.collapsed,
            })
            .collect();
        session
    }

    /// Write the session if it changed since it was last written. Called every
    /// `SESSION_SAVE_INTERVAL` from `poll` — so a crash loses at most that
    /// much — and once more when the window closes. Comparing snapshots means
    /// nothing that changes a tab has to remember to say so.
    fn save_session(&mut self) {
        if !self.keeps_session {
            return;
        }
        let now = self.session_snapshot();
        if self.saved_session.as_ref() == Some(&now) {
            return;
        }
        let written = self.storage.check(
            "save the open tabs",
            ferrox_config::save_session(&self.profile.name, &now),
        );
        if written.is_some() {
            self.saved_session = Some(now);
        }
    }

    // ── Tab group management ──────────────────────────────────────────────────

    fn create_group(&mut self, name: &str) -> usize {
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

    fn assign_tab_to_group(&mut self, tab_idx: usize, group_id: Option<usize>) {
        if let Some(tab) = self.tabs.get_mut(tab_idx) {
            tab.group_id = group_id;
        }
        self.prune_empty_groups();
    }

    /// Take every tab out of a group, and the group away.
    fn ungroup(&mut self, group_id: usize) {
        for tab in &mut self.tabs {
            if tab.group_id == Some(group_id) {
                tab.group_id = None;
            }
        }
        self.prune_empty_groups();
    }

    /// Close every tab in a group. If they are all the tabs there are, one
    /// fresh tab is left, as closing the last tab always does.
    fn close_group(&mut self, group_id: usize) {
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
        ferrox_config::save_profile(&new).map_err(|e| format!("{e:#}"))?;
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
            let bookmarked = self
                .storage
                .check("read bookmarks", store.is_bookmarked(&url))
                .unwrap_or(false);
            self.tabs[self.active_tab].is_bookmarked = bookmarked;
        }
        self.bookmarks_dirty = true;
    }

    /// Dispatch a single MCP command on the main thread.
    /// Synchronous commands respond immediately via the oneshot sender.
    /// JS-injection commands queue a callback and complete via `poll()`.
    /// Run an MCP command, recorded in the audit log. The log takes the reply
    /// channel and passes the answer on once it is written down; a command
    /// answered at once is finished here rather than a tick later.
    fn dispatch_audited(&mut self, cmd: BrowserCommand, tx: oneshot::Sender<BrowserResponse>) {
        let tx = self
            .audit
            .start(self.store.as_ref(), &mut self.storage, &cmd, tx);
        let tool = audit::tool_name(&cmd);
        let _span = tracing::trace_span!("command", tool).entered();
        if !self.tool_policy.permits(tool) {
            let why = match &self.tool_policy.error {
                Some(e) => e.clone(),
                None => format!("{tool} is not allowed in this profile ([mcp] in its config.toml)"),
            };
            let _ = tx.send(BrowserResponse::Error(why));
        } else if let Err(why) = self.check_sites(&cmd) {
            let _ = tx.send(BrowserResponse::Error(why));
        } else if self.tool_policy.confirms(tool) && self.approvals.must_ask(tool) {
            self.ask_approval(cmd, tx, tool);
        } else {
            self.dispatch_command(cmd, tx);
        }
        self.audit.poll(self.store.as_ref(), &mut self.storage);
    }

    /// Whether the profile's site rules let the model run `cmd`: where a
    /// navigation would go, or the site the active tab is on for a command
    /// that reads or acts on the page.
    fn check_sites(&self, cmd: &BrowserCommand) -> Result<(), String> {
        match cmd {
            BrowserCommand::Navigate { url } | BrowserCommand::NewTab { url: Some(url), .. } => {
                sites::refuse_script_url(url)?
            }
            _ => {}
        }
        let sites = &self.tool_policy.sites;
        if !sites.restricts() {
            return Ok(());
        }
        match cmd {
            BrowserCommand::Navigate { url } => sites.check(url),
            // A browser page as the home page opens as one, not as an address.
            BrowserCommand::NewTab { url: None }
                if InternalPage::from_url(&self.profile.startup.homepage).is_some() =>
            {
                Ok(())
            }
            BrowserCommand::NewTab { url } => match url.clone().or_else(|| self.homepage_url()) {
                Some(url) => sites.check(&url),
                None => Ok(()),
            },
            cmd if acts_on_page(cmd) => sites
                .check(&self.tab().live_url())
                .map_err(|why| format!("the active tab is on a site the model may not use: {why}")),
            _ => Ok(()),
        }
    }

    /// Hold a command until the user answers the approval bar.
    fn ask_approval(
        &mut self,
        cmd: BrowserCommand,
        tx: oneshot::Sender<BrowserResponse>,
        tool: &'static str,
    ) {
        let url = self.tab().live_url();
        let site = page_origin(&url).unwrap_or(url);
        let showing = self.approvals.front().is_some();
        self.approvals.ask(approval::Pending {
            summary: approval::summarise(&cmd, tool),
            cmd,
            reply: tx,
            tool,
            tab_id: self.tab().tab_id.clone(),
            site,
            deadline: Instant::now() + approval::APPROVAL_WAIT,
        });
        if !showing {
            self.resize_webviews();
            self.window
                .request_user_attention(Some(winit::window::UserAttentionType::Informational));
        }
    }

    /// Refuse approval requests nobody answered, and tick the bar's countdown.
    fn poll_approvals(&mut self) -> bool {
        let showing = self.approvals.front().is_some();
        let mut changed = self.approvals.expire(Instant::now());
        if showing && self.approvals.front().is_none() {
            self.resize_webviews();
        }
        if let Some(p) = self.approvals.front() {
            let left = p
                .deadline
                .saturating_duration_since(Instant::now())
                .as_secs();
            if left != self.approval_second {
                self.approval_second = left;
                changed = true;
            }
        }
        changed
    }

    /// Apply the user's answer to the approval bar.
    fn decide_approval(&mut self, decision: approval::Decision) {
        let run = self.approvals.decide(decision);
        for p in run {
            // An approval is for what the user saw: the same tab, on the
            // same site.
            let url = self.tab().live_url();
            let site = page_origin(&url).unwrap_or(url);
            if self.tab().tab_id != p.tab_id || site != p.site {
                let _ = p.reply.send(BrowserResponse::Error(format!(
                    "{} was approved for {} in {}, but the active tab has changed since; \
                     ask again",
                    p.tool, p.site, p.tab_id
                )));
                continue;
            }
            self.dispatch_command(p.cmd, p.reply);
        }
        if self.approvals.front().is_none() {
            self.resize_webviews();
        }
        self.audit.poll(self.store.as_ref(), &mut self.storage);
    }

    fn dispatch_command(&mut self, cmd: BrowserCommand, tx: oneshot::Sender<BrowserResponse>) {
        if let Some(page) = self.tab().internal {
            if acts_on_page(&cmd) {
                let _ = tx.send(BrowserResponse::Error(format!(
                    "the active tab shows {}, a browser page rather than a web page: \
                     navigate it, go back, or switch to another tab",
                    page.url()
                )));
                return;
            }
        }
        match cmd {
            BrowserCommand::Navigate { url } => {
                // Answered when the load ends: an error if it failed, so the
                // model is told rather than having to read an error page.
                self.navigate_push(url);
                self.tab_mut().nav_waiters.push(NavWaiter {
                    reply: tx,
                    started: false,
                    deadline: Instant::now() + NAVIGATE_WAIT,
                });
            }
            BrowserCommand::GetUrl => {
                let _ = tx.send(BrowserResponse::Url(self.tab().live_url()));
            }
            BrowserCommand::ListTabs => {
                let tabs: Vec<ferrox_api::TabInfo> = self
                    .tabs
                    .iter()
                    .enumerate()
                    .map(|(i, t)| ferrox_api::TabInfo {
                        id: t.tab_id.clone(),
                        url: t.live_url(),
                        title: match t.internal {
                            Some(page) => page.title().to_string(),
                            None => t.page_title.clone(),
                        },
                        active: i == self.active_tab,
                    })
                    .collect();
                let _ = tx.send(BrowserResponse::Tabs(tabs));
            }
            BrowserCommand::NewTab { url } => {
                self.new_tab(url);
                let _ = tx.send(BrowserResponse::TabId(self.tab().tab_id.clone()));
            }
            BrowserCommand::CloseTab { tab_id } => {
                if let Some(i) = self.tabs.iter().position(|t| t.tab_id == tab_id) {
                    self.close_tab_at(i);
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
            // Told plainly when there is nowhere to go, rather than an OK
            // for a press that did nothing.
            BrowserCommand::GoBack => {
                if self.tab().can_go_back() {
                    self.go_back();
                    let _ = tx.send(BrowserResponse::Ok);
                } else {
                    let _ = tx.send(BrowserResponse::Error(
                        "there is no page to go back to in this tab".into(),
                    ));
                }
            }
            BrowserCommand::GoForward => {
                if self.tab().can_go_forward() {
                    self.go_forward();
                    let _ = tx.send(BrowserResponse::Ok);
                } else {
                    let _ = tx.send(BrowserResponse::Error(
                        "there is no page to go forward to in this tab".into(),
                    ));
                }
            }
            BrowserCommand::Reload => {
                self.reload();
                let _ = tx.send(BrowserResponse::Ok);
            }
            BrowserCommand::Scroll { direction, pixels } => {
                let px = pixels.unwrap_or(200);
                let js = match direction {
                    ferrox_api::ScrollDirection::Up => format!("window.scrollBy(0, -{})", px),
                    ferrox_api::ScrollDirection::Down => format!("window.scrollBy(0, {})", px),
                    ferrox_api::ScrollDirection::Top => "window.scrollTo(0, 0)".to_string(),
                    ferrox_api::ScrollDirection::Bottom => {
                        "window.scrollTo(0, document.body.scrollHeight)".to_string()
                    }
                };
                self.tabs[self.active_tab].view.run_script(&js);
                let _ = tx.send(BrowserResponse::Ok);
            }
            BrowserCommand::FindText { query } => {
                let escaped =
                    serde_json::to_string(&query).unwrap_or_else(|_| format!("\"{}\"", query));
                let js = format!("window.find({})", escaped);
                self.tabs[self.active_tab].view.run_script(&js);
                let _ = tx.send(BrowserResponse::Ok);
            }
            // A read that fails is an error to the model, not an empty list it
            // would take for "no history".
            BrowserCommand::GetHistory { limit } => {
                let n = limit.unwrap_or(50) as u32;
                let reply = match &self.store {
                    None => BrowserResponse::Error(STORE_UNAVAILABLE.into()),
                    Some(store) => {
                        match self.storage.check("read history", store.recent_history(n)) {
                            None => BrowserResponse::Error(
                                self.storage.error.clone().unwrap_or_default(),
                            ),
                            Some(entries) => BrowserResponse::History(
                                entries
                                    .into_iter()
                                    .map(|e| ferrox_api::HistoryEntry {
                                        url: e.url,
                                        title: e.title,
                                        visited_at: e.visited_at,
                                    })
                                    .collect(),
                            ),
                        }
                    }
                };
                let _ = tx.send(reply);
            }
            BrowserCommand::GetBookmarks => {
                let reply = match &self.store {
                    None => BrowserResponse::Error(STORE_UNAVAILABLE.into()),
                    Some(store) => match self.storage.check("read bookmarks", store.bookmarks()) {
                        None => {
                            BrowserResponse::Error(self.storage.error.clone().unwrap_or_default())
                        }
                        Some(bookmarks) => BrowserResponse::Bookmarks(
                            bookmarks
                                .into_iter()
                                .map(|b| ferrox_api::BookmarkEntry {
                                    url: b.url,
                                    title: b.title,
                                })
                                .collect(),
                        ),
                    },
                };
                let _ = tx.send(reply);
            }
            BrowserCommand::AddBookmark { url, title } => {
                let reply = match &self.store {
                    None => BrowserResponse::Error(STORE_UNAVAILABLE.into()),
                    Some(store) => {
                        self.bookmarks_dirty = true;
                        match self
                            .storage
                            .check("save the bookmark", store.add_bookmark(&url, Some(&title)))
                        {
                            Some(()) => BrowserResponse::Ok,
                            None => BrowserResponse::Error(
                                self.storage.error.clone().unwrap_or_default(),
                            ),
                        }
                    }
                };
                let _ = tx.send(reply);
            }
            BrowserCommand::GetPageText { scope } => {
                self.inject_js(&content_script(scope), JsTransformer::Content(scope), tx);
            }
            BrowserCommand::GetPageHtml => {
                self.inject_js(
                    "document.documentElement.outerHTML",
                    JsTransformer::Html,
                    tx,
                );
            }
            BrowserCommand::ExecuteJs { code } => {
                self.inject_js(&code, JsTransformer::Exec, tx);
            }
            BrowserCommand::Screenshot { options } if options.full_page => {
                self.capture_full_page(options, tx);
            }
            BrowserCommand::Screenshot { options } => {
                self.capture_viewport(options, tx);
            }
            BrowserCommand::ScreenshotElement { target, options } => {
                self.capture_element(&target, options, tx);
            }
            BrowserCommand::Snapshot { limit } => {
                self.inject_js(&snapshot_script(limit), JsTransformer::Snapshot, tx);
            }
            BrowserCommand::Click { target } => {
                let js = action_script("click", Some(&target), serde_json::Value::Null);
                self.inject_js(&js, JsTransformer::Action, tx);
            }
            BrowserCommand::Hover { target } => {
                let js = action_script("hover", Some(&target), serde_json::Value::Null);
                self.inject_js(&js, JsTransformer::Action, tx);
            }
            BrowserCommand::Type {
                target,
                text,
                clear,
                submit,
            } => {
                let extra = serde_json::json!({ "text": text, "clear": clear, "submit": submit });
                self.inject_js(
                    &action_script("type", Some(&target), extra),
                    JsTransformer::Action,
                    tx,
                );
            }
            BrowserCommand::Select { target, values } => {
                let extra = serde_json::json!({ "values": values });
                self.inject_js(
                    &action_script("select", Some(&target), extra),
                    JsTransformer::Action,
                    tx,
                );
            }
            BrowserCommand::WaitFor { condition, timeout } => {
                self.start_wait(&condition, timeout, tx);
            }
            BrowserCommand::Events { query } => {
                // Whatever the previous commands changed is in the log first.
                self.record_tab_changes();
                self.events.start(query, tx);
            }
            BrowserCommand::PressKey { target, key } => {
                let extra = serde_json::json!({ "key": key });
                self.inject_js(
                    &action_script("press", target.as_ref(), extra),
                    JsTransformer::Action,
                    tx,
                );
            }
        }
    }

    /// Capture the active tab's viewport and answer `tx` when the bytes arrive.
    ///
    /// Mirrors `inject_js`: register first so the id exists, then start the work
    /// carrying that id. WebView2 runs the completion handler on this thread, so
    /// the handler only forwards down a channel — `poll()` does the answering,
    /// which keeps every response on one path.
    fn capture_viewport(&mut self, options: CaptureOptions, tx: oneshot::Sender<BrowserResponse>) {
        let id = self.mcp_pending_capture.register(options, tx);
        let cap_tx = self.mcp_capture_tx.clone();
        self.tabs[self.active_tab]
            .view
            .capture_png(Box::new(move |result| {
                let _ = cap_tx.send((id, result));
            }));
    }

    // -- Full-page capture ----------------------------------------------------
    //
    // Five stages across as many frames. Everything below runs on the main
    // thread; the only things that leave it are two scripts and a capture, each
    // of which comes back through `full_page_tx` tagged with the job id.

    /// Begin a full-page capture of the active tab.
    fn capture_full_page(&mut self, options: CaptureOptions, tx: oneshot::Sender<BrowserResponse>) {
        if self.full_page.is_some() {
            // Refusing beats queueing. The job resizes a live WebView, so two of
            // them interleaved would fight over the page's size, and a caller
            // told "busy" can simply ask again.
            let _ = tx.send(BrowserResponse::Error(
                "a full-page capture is already running - it resizes the live page, so only \
                 one can run at a time. Try again in a moment."
                    .to_string(),
            ));
            return;
        }

        let id = self.next_full_page_id;
        self.next_full_page_id += 1;
        self.full_page = Some(FullPageJob {
            id,
            tab_id: self.tab().tab_id.clone(),
            options,
            reply: tx,
            // Corrected the moment the measurement lands; never read before then.
            scope: CaptureScope::FullPage,
            scroll_y: 0,
            regrows: 0,
            stage: FullPageStage::Measuring,
            issued_at: Instant::now(),
        });

        if let Err(e) = self.full_page_eval(MEASURE_JS, FullPageEvent::Measured) {
            self.finish_full_page(Err(e));
        }
    }

    /// Advance the job: route in whatever the WebView has answered, then act on
    /// whatever the clock now allows.
    fn poll_full_page(&mut self) {
        while let Ok((id, event)) = self.full_page_rx.try_recv() {
            if self.full_page.as_ref().is_some_and(|job| job.id == id) {
                self.advance_full_page(event);
            } else {
                // A probe answering after its job timed out. The job it belonged
                // to is gone; the one that may have replaced it must not be
                // advanced by another job's answer.
                tracing::debug!("full-page event for finished job {id} - dropped");
            }
        }

        let Some(action) = self
            .full_page
            .as_ref()
            .map(|j| next_full_page_action(j, Instant::now()))
        else {
            return;
        };
        match action {
            FullPageAction::Wait => {}
            FullPageAction::Probe => self.probe_full_page(),
            FullPageAction::Capture => self.start_full_page_capture(),
            FullPageAction::GiveUp => self.finish_full_page(Err(
                "the page did not finish rendering in time for a full-page capture".to_string(),
            )),
        }
    }

    fn advance_full_page(&mut self, event: FullPageEvent) {
        match event {
            FullPageEvent::Measured(raw) => self.resize_for_full_page(raw),
            FullPageEvent::Probed(raw) => self.record_settle_probe(raw),
            FullPageEvent::Captured(res) => self.finish_full_page(res),
        }
    }

    /// The measurement came back: decide how tall to make the WebView, and make
    /// it that tall.
    fn resize_for_full_page(&mut self, raw: String) {
        let Some((document_h, scroll_y)) = parse_length_pair(&raw) else {
            return self.finish_full_page(Err(format!(
                "could not measure the page height - the page answered {raw}"
            )));
        };
        if let Some(job) = self.full_page.as_mut() {
            job.scroll_y = scroll_y;
        }
        self.resize_to_document(document_h);
    }

    /// Make the WebView tall enough for a `document_h` document, within the
    /// cap, and start waiting for the page to notice. Run once per measurement,
    /// and again for each regrow.
    fn resize_to_document(&mut self, document_h: u32) {
        let Some(idx) = self.full_page_tab() else {
            return self.finish_full_page(Err("the tab was closed mid-capture".to_string()));
        };

        let (w, viewport_h) = self.content_size(self.sidebar_width_for(idx));
        let (target_h, scope) = capture::full_page_target(document_h, viewport_h);

        if let Some(job) = self.full_page.as_mut() {
            job.scope = scope;
        }

        // A page that already fits needs no resize, so it skips straight to the
        // capture - no visible reflow, and none of the settle round trips.
        if target_h == viewport_h {
            return self.start_full_page_capture();
        }

        tracing::debug!("full-page: document {document_h} px, capturing at {target_h} px");
        self.set_webview_bounds(idx, w, target_h);

        // To the top, so a truncated capture really is of the top. Harmless when
        // the whole document fits, since then there is nowhere to scroll.
        self.tabs[idx].view.run_script("window.scrollTo(0, 0)");

        let now = Instant::now();
        if let Some(job) = self.full_page.as_mut() {
            job.stage = FullPageStage::Settling {
                target_h,
                probe_inflight: false,
                next_probe: now,
                deadline: now + SETTLE_TIMEOUT,
            };
        }
    }

    /// Ask the page whether the resize has reached it yet.
    fn probe_full_page(&mut self) {
        if let Some(FullPageStage::Settling { probe_inflight, .. }) =
            self.full_page.as_mut().map(|j| &mut j.stage)
        {
            // Set before the script is issued: a probe that answers instantly
            // must find the flag already true, or it would clear a flag that was
            // never set and let `poll()` issue a second probe.
            *probe_inflight = true;
        }
        if let Err(e) = self.full_page_eval(PROBE_JS, FullPageEvent::Probed) {
            self.finish_full_page(Err(e));
        }
    }

    /// A probe answered. Either the page has caught up, or it gets asked again.
    fn record_settle_probe(&mut self, raw: String) {
        let probe = parse_length_pair(&raw);
        let Some(job) = self.full_page.as_mut() else {
            return;
        };

        // The job moved on - a deadline fired between the probe going out and
        // coming back. Its answer is stale either way.
        let FullPageStage::Settling {
            target_h,
            probe_inflight,
            next_probe,
            ..
        } = &mut job.stage
        else {
            return;
        };
        *probe_inflight = false;
        let target_h = *target_h;

        let Some((reported, document_h)) =
            probe.filter(|&(inner, _)| resize_reached_the_page(Some(inner), target_h))
        else {
            *next_probe = Instant::now() + PROBE_INTERVAL;
            return;
        };

        tracing::debug!(
            "full-page: page confirmed the resize ({reported} px, document {document_h} px) after {:?}",
            job.issued_at.elapsed(),
        );
        match after_settle(document_h, target_h, job.regrows) {
            AfterSettle::Capture => {}
            AfterSettle::Regrow => {
                job.regrows += 1;
                return self.resize_to_document(document_h);
            }
            AfterSettle::CaptureTruncated => {
                job.scope = CaptureScope::FullPageTruncated {
                    document_height: document_h,
                };
            }
        }
        job.stage = FullPageStage::Painting {
            until: Instant::now() + PAINT_GRACE,
        };
    }

    fn start_full_page_capture(&mut self) {
        let Some((id, tab_id)) = self.full_page.as_mut().map(|job| {
            job.stage = FullPageStage::Capturing;
            (job.id, job.tab_id.clone())
        }) else {
            return;
        };
        let Some(idx) = self.tab_index(&tab_id) else {
            return self.finish_full_page(Err("the tab was closed mid-capture".to_string()));
        };

        let tx = self.full_page_tx.clone();
        self.tabs[idx].view.capture_png(Box::new(move |result| {
            let _ = tx.send((id, FullPageEvent::Captured(result)));
        }));
    }

    /// End the job however it ended: put the page back, then answer.
    ///
    /// Every exit runs through here, including the failures, because the WebView
    /// is left at the document's height until it does - a job that errored out
    /// without restoring would leave the browser visibly broken.
    fn finish_full_page(&mut self, result: Result<Vec<u8>, String>) {
        let Some(job) = self.full_page.take() else {
            return;
        };
        tracing::debug!(
            "full-page: job {} finished after {:?}",
            job.id,
            job.issued_at.elapsed()
        );

        if let Some(idx) = self.tab_index(&job.tab_id) {
            // Recomputed rather than remembered: the window can be resized or
            // the sidebar toggled while the capture is in flight, and putting a
            // stale rectangle back would leave the page the wrong size until
            // something else happened to resize it.
            self.apply_webview_bounds(idx, self.sidebar_width_for(idx));
            // Unconditionally, including back to zero. Shrinking the WebView
            // makes the page re-anchor its scroll to whatever was mid-view, so a
            // capture that started at the top ends up halfway down the document
            // unless it is put back explicitly.
            self.tabs[idx]
                .view
                .run_script(&format!("window.scrollTo(0, {})", job.scroll_y));
        }

        let sized = result.and_then(|png| capture::fit(&png, &job.options, job.scope));
        let _ = job.reply.send(match sized {
            Ok(image) => BrowserResponse::Image(image),
            Err(e) => BrowserResponse::Error(e),
        });
    }

    /// Index of the tab the job is capturing, if it is still open.
    fn full_page_tab(&self) -> Option<usize> {
        self.tab_index(&self.full_page.as_ref()?.tab_id)
    }

    /// Run `js` in the job's tab, delivering the result as `wrap(raw)` tagged
    /// with the job id.
    fn full_page_eval(&self, js: &str, wrap: fn(String) -> FullPageEvent) -> Result<(), String> {
        let job = self
            .full_page
            .as_ref()
            .ok_or("no full-page capture is running")?;
        let idx = self
            .full_page_tab()
            .ok_or("the tab was closed mid-capture")?;
        let id = job.id;
        let tx = self.full_page_tx.clone();
        self.tabs[idx].view.run_script_with_result(
            js,
            Box::new(move |raw| {
                let _ = tx.send((id, wrap(raw)));
            }),
        )
    }

    // -- Element capture ------------------------------------------------------

    /// Begin capturing one element of the active tab.
    fn capture_element(
        &mut self,
        target: &ElementTarget,
        options: CaptureOptions,
        tx: oneshot::Sender<BrowserResponse>,
    ) {
        let id = self.next_element_shot_id;
        self.next_element_shot_id += 1;
        let ev_tx = self.element_tx.clone();
        let sent = self.tab().view.run_script_with_result(
            &element_capture_script(target),
            Box::new(move |raw| {
                let _ = ev_tx.send((id, ElementShotEvent::Measured(raw)));
            }),
        );
        if let Err(e) = sent {
            let _ = tx.send(BrowserResponse::Error(e));
            return;
        }
        self.element_shots.push(ElementShotJob {
            id,
            tab_id: self.tab().tab_id.clone(),
            options,
            reply: tx,
            issued_at: Instant::now(),
            stage: ElementShotStage::Measuring,
        });
    }

    fn poll_element_shots(&mut self) {
        while let Ok((id, event)) = self.element_rx.try_recv() {
            let Some(i) = self.element_shots.iter().position(|j| j.id == id) else {
                continue;
            };
            match event {
                ElementShotEvent::Measured(raw) => match parse_element_measure(&raw) {
                    Err(e) => self.finish_element_shot(i, Err(e)),
                    Ok(measure) if measure.scrolled => {
                        let until = Instant::now() + PAINT_GRACE;
                        self.element_shots[i].stage = ElementShotStage::Painting { until, measure };
                    }
                    Ok(measure) => self.start_element_capture(i, measure),
                },
                ElementShotEvent::Captured(result) => {
                    let job = self.element_shots.swap_remove(i);
                    let image = match job.stage {
                        ElementShotStage::Capturing { measure } => result.and_then(|png| {
                            capture::fit_element(
                                &png,
                                &job.options,
                                &measure.bbox,
                                measure.subject,
                                measure.notes,
                            )
                        }),
                        _ => Err("internal error: a capture arrived before its measurement".into()),
                    };
                    let _ = job.reply.send(match image {
                        Ok(image) => BrowserResponse::Image(image),
                        Err(e) => BrowserResponse::Error(e),
                    });
                }
            }
        }

        let now = Instant::now();
        let mut i = 0;
        while i < self.element_shots.len() {
            let job = &self.element_shots[i];
            if now.duration_since(job.issued_at) >= ELEMENT_CAPTURE_TIMEOUT {
                self.finish_element_shot(
                    i,
                    Err("the element capture did not complete in time".into()),
                );
                continue;
            }
            if matches!(job.stage, ElementShotStage::Painting { until, .. } if now >= until) {
                let stage = std::mem::replace(
                    &mut self.element_shots[i].stage,
                    ElementShotStage::Measuring,
                );
                if let ElementShotStage::Painting { measure, .. } = stage {
                    self.start_element_capture(i, measure);
                    continue; // it may have finished, and moved another job into `i`
                }
            }
            i += 1;
        }
    }

    /// Photograph the viewport of job `i`'s tab, now that its element is in view.
    fn start_element_capture(&mut self, i: usize, measure: ElementMeasure) {
        let job = &self.element_shots[i];
        let Some(idx) = self.tab_index(&job.tab_id) else {
            return self.finish_element_shot(i, Err("the tab was closed mid-capture".into()));
        };
        let (id, ev_tx) = (job.id, self.element_tx.clone());
        self.element_shots[i].stage = ElementShotStage::Capturing { measure };
        self.tabs[idx].view.capture_png(Box::new(move |result| {
            let _ = ev_tx.send((id, ElementShotEvent::Captured(result)));
        }));
    }

    /// End job `i` with an error.
    fn finish_element_shot(&mut self, i: usize, result: Result<(), String>) {
        let job = self.element_shots.swap_remove(i);
        if let Err(e) = result {
            let _ = job.reply.send(BrowserResponse::Error(e));
        }
    }

    // -- Waiting --------------------------------------------------------------

    /// Begin waiting for `condition` in the active tab. The first probe goes
    /// on the next `poll()`.
    fn start_wait(
        &mut self,
        condition: &WaitCondition,
        timeout: Duration,
        tx: oneshot::Sender<BrowserResponse>,
    ) {
        let now = Instant::now();
        let tab = self.tab();
        let job = WaitJob {
            id: self.next_wait_id,
            tab_id: tab.tab_id.clone(),
            script: wait_script(condition),
            reply: tx,
            started: now,
            deadline: now + timeout,
            start_url: tab.live_url(),
            probe: WaitProbe::Due(now),
            misses: 0,
            last_seen: None,
        };
        self.next_wait_id += 1;
        self.waits.push(job);
    }

    /// Route in probe answers, then send whatever probes are due and end
    /// whatever waits are out of time.
    fn poll_waits(&mut self) {
        while let Ok((id, raw)) = self.wait_rx.try_recv() {
            let Some(i) = self.waits.iter().position(|j| j.id == id) else {
                continue; // a late probe for a wait that already ended
            };
            match parse_wait_probe(&raw) {
                ProbeResult::Met(seen) => {
                    let job = self.waits.swap_remove(i);
                    self.finish_wait(job, &seen);
                }
                ProbeResult::Failed(reason) => {
                    let job = self.waits.swap_remove(i);
                    let _ = job.reply.send(BrowserResponse::Error(reason));
                }
                ProbeResult::NotYet(seen) => {
                    let job = &mut self.waits[i];
                    job.misses += 1;
                    job.last_seen = Some(seen);
                    job.probe = WaitProbe::Due(Instant::now() + WAIT_PROBE_INTERVAL);
                }
            }
        }

        let now = Instant::now();
        let mut i = 0;
        while i < self.waits.len() {
            let Some(idx) = self.tab_index(&self.waits[i].tab_id) else {
                let job = self.waits.swap_remove(i);
                let _ = job.reply.send(BrowserResponse::Error(
                    "The tab was closed during the wait.".to_string(),
                ));
                continue;
            };
            let job = &self.waits[i];
            match next_wait_action(job.probe, job.deadline, now) {
                WaitAction::Wait => {}
                WaitAction::GiveUp => {
                    let job = self.waits.swap_remove(i);
                    let message = wait_timeout_message(
                        job.deadline.duration_since(job.started),
                        job.last_seen.as_deref(),
                    );
                    let _ = job.reply.send(BrowserResponse::Error(message));
                    continue;
                }
                WaitAction::Probe => {
                    let (id, tx) = (job.id, self.wait_tx.clone());
                    let sent = self.tabs[idx].view.run_script_with_result(
                        &job.script,
                        Box::new(move |raw| {
                            let _ = tx.send((id, raw));
                        }),
                    );
                    if let Err(e) = sent {
                        let job = self.waits.swap_remove(i);
                        let _ = job.reply.send(BrowserResponse::Error(e));
                        continue;
                    }
                    self.waits[i].probe = WaitProbe::InFlight(now);
                }
            }
            i += 1;
        }
    }

    fn finish_wait(&self, job: WaitJob, seen: &str) {
        let now_url = self
            .tab_index(&job.tab_id)
            .map(|idx| self.tabs[idx].live_url());
        let moved_to = now_url.as_deref().filter(|u| *u != job.start_url);
        let message = wait_met_message(seen, job.started.elapsed(), job.misses == 0, moved_to);
        let _ = job.reply.send(BrowserResponse::Text(message));
    }

    /// Run `js` in the active tab and answer `tx` when the callback comes back.
    ///
    /// The request id lives in the callback closure, so a result can only ever
    /// reach the command that asked for it, however WebView2 orders them.
    fn inject_js(
        &mut self,
        js: &str,
        transformer: JsTransformer,
        tx: oneshot::Sender<BrowserResponse>,
    ) {
        let id = self.mcp_pending_js.register(transformer, tx);
        let js_tx = self.mcp_js_result_tx.clone();
        if let Err(e) = self.tabs[self.active_tab].view.run_script_with_result(
            js,
            Box::new(move |raw| {
                let _ = js_tx.send((id, raw));
            }),
        ) {
            self.mcp_pending_js.fail(id, e);
        }
    }
}

// ── Storage helpers ───────────────────────────────────────────────────────────

/// The profile's storage failures, so a failed write is not mistaken for a
/// successful one. Each failure is logged; the latest is kept and shown in the
/// status bar until the user dismisses it.
#[derive(Debug, Default)]
struct StorageHealth {
    error: Option<String>,
}

impl StorageHealth {
    /// `result`'s value, or `None` after logging and recording the failure.
    /// `what` completes "Could not …", e.g. "save history".
    fn check<T>(&mut self, what: &str, result: anyhow::Result<T>) -> Option<T> {
        match result {
            Ok(value) => Some(value),
            Err(e) => {
                tracing::warn!("storage: could not {what}: {e:#}");
                self.error = Some(format!("Could not {what}: {e:#}"));
                None
            }
        }
    }
}

/// The MCP reply to a history or bookmark command when the profile's database
/// could not be opened.
const STORE_UNAVAILABLE: &str =
    "this profile's storage could not be opened, so history and bookmarks are unavailable";

/// Open the profile's database, creating its directory if need be.
fn open_store_for_profile(profile_name: &str) -> anyhow::Result<ferrox_store::Store> {
    use anyhow::Context as _;
    let path = ferrox_config::db_path(profile_name)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("could not create {}", parent.display()))?;
    }
    let store = ferrox_store::Store::open(&path)
        .with_context(|| format!("could not open {}", path.display()))?;
    tracing::info!("store opened at {}", path.display());
    Ok(store)
}

// ── Theme engine ──────────────────────────────────────────────────────────────

/// Minimum luminance gap between `theme.text_color` and `theme.background`
/// before the configured text colour is used at all.
const MIN_TEXT_CONTRAST: f32 = 64.0;

/// Perceptual luminance of an `[r, g, b]` triple, 0–255.
fn luminance(rgb: [u8; 3]) -> f32 {
    0.299 * rgb[0] as f32 + 0.587 * rgb[1] as f32 + 0.114 * rgb[2] as f32
}

fn build_visuals(theme: &ferrox_config::ThemeConfig) -> egui::Visuals {
    let bg = theme.background_rgb();
    let pri = theme.primary_rgb();
    let txt = theme.text_rgb();
    let lum = luminance(bg);
    let mut vis = if lum > 128.0 {
        egui::Visuals::light()
    } else {
        egui::Visuals::dark()
    };
    let bg_c = egui::Color32::from_rgb(bg[0], bg[1], bg[2]);
    let pri_c = egui::Color32::from_rgb(pri[0], pri[1], pri[2]);
    vis.panel_fill = bg_c;
    vis.window_fill = bg_c;
    vis.selection.bg_fill = pri_c.linear_multiply(0.5);
    vis.widgets.active.bg_fill = pri_c;
    vis.widgets.hovered.bg_fill = pri_c.linear_multiply(0.7);

    // Apply `text_color` only when it is legible on this background. Someone
    // who darkens `background` and leaves `text_color` at its near-black
    // default would otherwise get an unreadable chrome with no way to fix it
    // from inside the app; egui's own light/dark text is the safe fallback.
    if (luminance(txt) - lum).abs() >= MIN_TEXT_CONTRAST {
        vis.override_text_color = Some(egui::Color32::from_rgb(txt[0], txt[1], txt[2]));
    }
    vis
}

// ── egui chrome ───────────────────────────────────────────────────────────────

/// The browser chrome around the WebView: one function per panel, in the order
/// egui must lay them out — top panels, then the overlays, then the side and
/// bottom panels.
fn draw_chrome(ctx: &egui::Context, state: &mut BrowserState) {
    ctx.set_visuals(build_visuals(&state.profile.theme));

    let addr_has_focus = draw_toolbar(ctx, state);
    if addr_has_focus {
        draw_address_suggestions(ctx, state);
    }
    draw_tab_strip(ctx, state);
    if state.tab().find_bar_open {
        draw_find_bar(ctx, state);
    }
    if state.tab().show_sidebar {
        draw_sidebar(ctx, state);
    }
    draw_status_bar(ctx, state);
    if state.shelf_showing() {
        draw_download_shelf(ctx, state);
    }
    if state.approvals.front().is_some() {
        draw_approval_bar(ctx, state);
    }
    // Last: the central panel takes what the other panels leave.
    if let Some(page) = state.tab().internal {
        egui::CentralPanel::default().show(ctx, |ui| pages::draw(ui, state, page));
    }
}

/// The oldest MCP request waiting for the user, above the status bar and the
/// shelf: what it would do, where, and Allow / Allow for this session / Deny.
fn draw_approval_bar(ctx: &egui::Context, state: &mut BrowserState) {
    let Some(p) = state.approvals.front() else {
        return;
    };
    let more = state.approvals.len() - 1;
    let left = p
        .deadline
        .saturating_duration_since(Instant::now())
        .as_secs();
    let mut decision = None;
    egui::TopBottomPanel::bottom("approval")
        .exact_height(APPROVAL_H as f32)
        .frame(egui::Frame::side_top_panel(&ctx.style()).fill(ctx.style().visuals.extreme_bg_color))
        .show(ctx, |ui| {
            ui.horizontal_centered(|ui| {
                ui.colored_label(ui.visuals().warn_fg_color, "⚠");
                ui.label(egui::RichText::new(format!("The model wants to {}", p.summary)).strong())
                    .on_hover_text(format!("{} on {} ({})", p.tool, p.site, p.tab_id));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("Deny").clicked() {
                        decision = Some(approval::Decision::Deny);
                    }
                    if ui
                        .button("Allow for this session")
                        .on_hover_text(format!(
                            "Allow {} without asking until the browser closes",
                            p.tool
                        ))
                        .clicked()
                    {
                        decision = Some(approval::Decision::Session);
                    }
                    if ui.button("Allow").clicked() {
                        decision = Some(approval::Decision::Once);
                    }
                    let queued = if more > 0 {
                        format!(" · {more} more waiting")
                    } else {
                        String::new()
                    };
                    ui.label(
                        egui::RichText::new(format!("on {} · {left} s{queued}", p.site)).small(),
                    );
                });
            });
        });
    if let Some(d) = decision {
        state.decide_approval(d);
    }
}

/// The downloads, newest first, in a strip above the status bar: progress
/// and Cancel while running, Show in folder once done.
fn draw_download_shelf(ctx: &egui::Context, state: &mut BrowserState) {
    let mut cancel = None;
    let mut close = false;
    let mut clear = false;
    egui::TopBottomPanel::bottom("downloads")
        .exact_height(SHELF_H as f32)
        .show(ctx, |ui| {
            ui.horizontal_centered(|ui| {
                egui::ScrollArea::horizontal()
                    .max_width(ui.available_width() - 150.0)
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            for d in &state.downloads {
                                ui.group(|ui| {
                                    let mut name = d.name();
                                    if name.chars().count() > 28 {
                                        name = name.chars().take(26).collect::<String>() + "…";
                                    }
                                    ui.label(egui::RichText::new(name).strong())
                                        .on_hover_text(d.path.display().to_string());
                                    let status = egui::RichText::new(d.status()).small();
                                    match &d.state {
                                        DownloadState::Failed(_) => {
                                            ui.colored_label(ui.visuals().warn_fg_color, status);
                                        }
                                        _ => {
                                            ui.label(status);
                                        }
                                    }
                                    match d.state {
                                        DownloadState::Running => {
                                            if ui
                                                .small_button("×")
                                                .on_hover_text("Cancel")
                                                .clicked()
                                            {
                                                cancel = Some(d.id);
                                            }
                                        }
                                        DownloadState::Done => {
                                            if ui
                                                .small_button("Show")
                                                .on_hover_text("Show in folder")
                                                .clicked()
                                            {
                                                show_in_folder(&d.path);
                                            }
                                        }
                                        _ => {}
                                    }
                                });
                            }
                        });
                    });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .small_button("×")
                        .on_hover_text("Hide downloads")
                        .clicked()
                    {
                        close = true;
                    }
                    if state
                        .downloads
                        .iter()
                        .any(|d| d.state != DownloadState::Running)
                        && ui
                            .small_button("Clear")
                            .on_hover_text("Remove finished downloads")
                            .clicked()
                    {
                        clear = true;
                    }
                });
            });
        });
    if let Some(id) = cancel {
        if !state.engine.cancel_download(id) {
            tracing::warn!("download {id} could not be cancelled");
        }
    }
    if clear {
        state
            .downloads
            .retain(|d| d.state == DownloadState::Running);
        if state.downloads.is_empty() {
            state.resize_webviews();
        }
    }
    if close {
        state.set_shelf_open(false);
    }
}

/// Back, forward, the sidebar and bookmark toggles, and the address bar.
/// Returns whether the address bar has focus, which is when its history
/// suggestions show.
fn draw_toolbar(ctx: &egui::Context, state: &mut BrowserState) -> bool {
    let mut addr_has_focus = false;
    egui::TopBottomPanel::top("toolbar")
        .exact_height(TOOLBAR_H as f32)
        .show(ctx, |ui| {
            ui.horizontal_centered(|ui| {
                let (back, forward) = (state.tab().can_go_back(), state.tab().can_go_forward());
                if ui
                    .add_enabled(back, egui::Button::new("◀"))
                    .on_hover_text("Back (Alt+←)")
                    .clicked()
                {
                    state.go_back();
                }
                if ui
                    .add_enabled(forward, egui::Button::new("▶"))
                    .on_hover_text("Forward (Alt+→)")
                    .clicked()
                {
                    state.go_forward();
                }
                if ui.button("⟳").on_hover_text("Reload (Ctrl+R)").clicked() {
                    state.reload();
                }
                ui.separator();

                let was_open = state.tab().show_sidebar;
                let label = if was_open { "AI ▶" } else { "AI ◀" };
                if ui.button(label).clicked() {
                    state.tab_mut().show_sidebar = !was_open;
                    let new_sidebar_w = if !was_open { SIDEBAR_W } else { 0 };
                    state.apply_webview_bounds(state.active_tab, new_sidebar_w);
                }

                let star = if state.tab().is_bookmarked {
                    "★"
                } else {
                    "☆"
                };
                if ui
                    .button("⚙")
                    .on_hover_text("Settings, history and bookmarks  (Ctrl+,)")
                    .clicked()
                {
                    state.open_internal(InternalPage::Settings);
                }
                if !state.downloads.is_empty() {
                    let running = state
                        .downloads
                        .iter()
                        .filter(|d| d.state == DownloadState::Running)
                        .count();
                    let label = if running > 0 {
                        format!("⬇ {running}")
                    } else {
                        "⬇".to_string()
                    };
                    if ui.button(label).on_hover_text("Downloads").clicked() {
                        let open = !state.shelf_open;
                        state.set_shelf_open(open);
                    }
                }
                if ui
                    .button(star)
                    .on_hover_text(if state.tab().is_bookmarked {
                        "Remove bookmark  (Ctrl+D)"
                    } else {
                        "Bookmark this page  (Ctrl+D)"
                    })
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
                    let go = ui.button("Go").clicked();
                    let enter = resp.lost_focus() && ctx.input(|i| i.key_pressed(egui::Key::Enter));
                    if go || enter {
                        let raw = state.tab().url_input.clone();
                        if let Some(page) = InternalPage::from_url(&raw) {
                            state.show_internal(page);
                        } else if !raw.is_empty() {
                            let url = address_to_url(&raw, state.profile.search.template());
                            state.tab_mut().url_input = url.clone();
                            state.navigate_push(url);
                        }
                    }
                }
            });
        });
    addr_has_focus
}

/// History matches for what is typed in the address bar, under it.
fn draw_address_suggestions(ctx: &egui::Context, state: &mut BrowserState) {
    let query = state.tab().url_input.clone();
    let suggestions: Vec<ferrox_store::HistoryEntry> = if query.is_empty() {
        Vec::new()
    } else {
        // Best effort, and run every frame while typing: a failure here
        // only means no suggestions, and recording it would log each frame.
        state
            .store
            .as_ref()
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
                        let label = entry
                            .title
                            .as_deref()
                            .filter(|t| !t.is_empty())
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

/// Tabs, grouped and ungrouped, the new-tab button and the group-name input.
fn draw_tab_strip(ctx: &egui::Context, state: &mut BrowserState) {
    egui::TopBottomPanel::top("tabstrip")
        .exact_height(TABSTRIP_H as f32)
        .show(ctx, |ui| {
            ui.horizontal(|ui| {
                let mut activate_idx: Option<usize> = None;
                let mut close_idx: Option<usize> = None;
                let mut toggle_group: Option<usize> = None;
                let mut open_menu: Option<StripMenu> = None;

                let group_snap: Vec<(usize, String, [u8; 3], bool)> = state
                    .groups
                    .iter()
                    .map(|g| (g.id, g.name.clone(), g.color, g.collapsed))
                    .collect();
                let n = state.tabs.len();

                // Grouped tabs
                for (gid, gname, gcolor, gcollapsed) in &group_snap {
                    let [r, gc, b] = *gcolor;
                    let col = egui::Color32::from_rgb(r, gc, b);
                    let arrow = if *gcollapsed { "⏵" } else { "⏷" };
                    let lbl = egui::RichText::new(format!("{arrow} {gname}"))
                        .color(col)
                        .small();
                    let resp = ui
                        .small_button(lbl)
                        .on_hover_text("Click to collapse or expand; right-click for more");
                    if resp.clicked() {
                        toggle_group = Some(*gid);
                    }
                    if resp.secondary_clicked() {
                        open_menu = Some(StripMenu::Group(*gid));
                    }
                    if !gcollapsed {
                        let indices: Vec<usize> = state
                            .tabs
                            .iter()
                            .enumerate()
                            .filter(|(_, t)| t.group_id == Some(*gid))
                            .map(|(i, _)| i)
                            .collect();
                        for i in indices {
                            ensure_favicon_texture(ctx, &mut state.tabs[i]);
                            if let Some(tex) = &state.tabs[i].favicon_texture {
                                ui.image((tex.id(), egui::vec2(14.0, 14.0)));
                            }
                            let title = state.tabs[i]
                                .title_short()
                                .chars()
                                .take(16)
                                .collect::<String>();
                            let label = if state.tabs[i].nav_loading {
                                format!("⏳ {title}")
                            } else {
                                title
                            };
                            let resp = ui.selectable_label(i == state.active_tab, &label);
                            if resp.clicked() {
                                activate_idx = Some(i);
                            }
                            if resp.secondary_clicked() {
                                open_menu = Some(StripMenu::Tab(state.tabs[i].tab_id.clone()));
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
                let ungrouped: Vec<usize> = state
                    .tabs
                    .iter()
                    .enumerate()
                    .filter(|(_, t)| t.group_id.is_none())
                    .map(|(i, _)| i)
                    .collect();
                for i in ungrouped {
                    ensure_favicon_texture(ctx, &mut state.tabs[i]);
                    if let Some(tex) = &state.tabs[i].favicon_texture {
                        ui.image((tex.id(), egui::vec2(14.0, 14.0)));
                    }
                    let title = state.tabs[i]
                        .title_short()
                        .chars()
                        .take(20)
                        .collect::<String>();
                    let label = if state.tabs[i].nav_loading {
                        format!("⏳ {title}")
                    } else {
                        title
                    };
                    let resp = ui
                        .selectable_label(i == state.active_tab, &label)
                        .on_hover_text("Right-click to move to a group");
                    if resp.clicked() {
                        activate_idx = Some(i);
                    }
                    if resp.secondary_clicked() {
                        open_menu = Some(StripMenu::Tab(state.tabs[i].tab_id.clone()));
                    }
                    if n > 1 && ui.small_button("⊗").clicked() {
                        close_idx = Some(i);
                        break;
                    }
                }

                if ui.small_button("+").clicked() {
                    state.new_tab(None);
                }

                if let Some(menu) = state.strip_menu.clone() {
                    ui.separator();
                    draw_strip_menu(ui, state, menu);
                }

                // Inline group-name input. Escape cancels it, but that is handled
                // once for the whole window in `run` — see `handle_escape`.
                if let Some(ref mut name) = state.group_input {
                    let resp = ui.add(
                        egui::TextEdit::singleline(name)
                            .hint_text("Group name…")
                            .desired_width(100.0),
                    );
                    resp.request_focus();
                    let enter = resp.lost_focus() && ctx.input(|i| i.key_pressed(egui::Key::Enter));
                    if enter {
                        let n = name.trim().to_string();
                        if !n.is_empty() {
                            let gid = state.create_group(&n);
                            let target = state
                                .group_input_tab
                                .take()
                                .and_then(|id| state.tab_index(&id))
                                .unwrap_or(state.active_tab);
                            state.assign_tab_to_group(target, Some(gid));
                        }
                        state.group_input = None;
                        state.group_input_tab = None;
                    }
                } else if ui
                    .small_button("⊞")
                    .on_hover_text("Add current tab to a new group  (Ctrl+Shift+G)")
                    .clicked()
                {
                    state.group_input = Some(String::new());
                }

                // Apply deferred mutations (avoids mid-render borrow conflicts)
                if let Some(i) = activate_idx {
                    state.switch_tab(i);
                }
                if let Some(id) = toggle_group {
                    if let Some(g) = state.groups.iter_mut().find(|g| g.id == id) {
                        g.collapsed = !g.collapsed;
                    }
                }
                if let Some(i) = close_idx {
                    state.close_tab_at(i);
                }
                if let Some(menu) = open_menu {
                    state.group_input = None;
                    state.strip_menu = Some(menu);
                }
            });
        });
}

/// The inline menu a right-click opened, at the end of the strip.
fn draw_strip_menu(ui: &mut egui::Ui, state: &mut BrowserState, menu: StripMenu) {
    let mut done = false;
    match menu {
        StripMenu::Tab(tab_id) => {
            let Some(idx) = state.tab_index(&tab_id) else {
                state.strip_menu = None;
                return;
            };
            let current = state.tabs[idx].group_id;
            let title: String = state.tabs[idx].title_short().chars().take(16).collect();
            ui.label(egui::RichText::new(format!("Move “{title}” to:")).small());
            let groups: Vec<(usize, String, [u8; 3])> = state
                .groups
                .iter()
                .filter(|g| Some(g.id) != current)
                .map(|g| (g.id, g.name.clone(), g.color))
                .collect();
            for (gid, name, [r, g, b]) in groups {
                let label = egui::RichText::new(name)
                    .color(egui::Color32::from_rgb(r, g, b))
                    .small();
                if ui.small_button(label).clicked() {
                    state.assign_tab_to_group(idx, Some(gid));
                    done = true;
                }
            }
            if ui.small_button("New group…").clicked() {
                state.group_input = Some(String::new());
                state.group_input_tab = Some(tab_id.clone());
                done = true;
            }
            if current.is_some() && ui.small_button("No group").clicked() {
                state.assign_tab_to_group(idx, None);
                done = true;
            }
        }
        StripMenu::Group(gid) => {
            let Some(name) = state
                .groups
                .iter()
                .find(|g| g.id == gid)
                .map(|g| g.name.clone())
            else {
                state.strip_menu = None;
                return;
            };
            ui.label(egui::RichText::new(format!("“{name}”:")).small());
            if ui
                .small_button("Ungroup")
                .on_hover_text("Keep the tabs, remove the group")
                .clicked()
            {
                state.ungroup(gid);
                done = true;
            }
            if ui.small_button("Close tabs").clicked() {
                state.close_group(gid);
                done = true;
            }
        }
    }
    if ui.small_button("Cancel").clicked() || done {
        state.strip_menu = None;
    }
}

/// The Ctrl+F find-in-page bar.
fn draw_find_bar(ctx: &egui::Context, state: &mut BrowserState) {
    egui::Area::new(egui::Id::new("find_bar"))
        .anchor(
            egui::Align2::RIGHT_TOP,
            egui::vec2(-12.0, TOP_CHROME as f32 + 6.0),
        )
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
                    let close = ui.button("×").clicked();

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

/// The right sidebar: the AI and Bookmarks panes.
fn draw_sidebar(ctx: &egui::Context, state: &mut BrowserState) {
    if state.bookmarks_dirty && state.tab().sidebar_tab == SidebarTab::Bookmarks {
        state.refresh_bookmarks();
    }
    egui::SidePanel::right("sidebar")
        .min_width(SIDEBAR_W as f32)
        .max_width(500.0)
        .show(ctx, |ui| {
            // Tab selector
            ui.horizontal(|ui| {
                let current = state.tab().sidebar_tab;
                for (pane, label) in [
                    (SidebarTab::Ai, "AI"),
                    (SidebarTab::Bookmarks, "Bookmarks"),
                    (SidebarTab::Activity, "Activity"),
                ] {
                    if ui.selectable_label(current == pane, label).clicked() {
                        state.tab_mut().sidebar_tab = pane;
                        if pane == SidebarTab::Bookmarks && state.bookmarks_dirty {
                            state.refresh_bookmarks();
                        }
                    }
                }
            });
            ui.separator();

            match state.tab().sidebar_tab {
                SidebarTab::Ai => draw_ai_pane(ctx, ui, state),
                SidebarTab::Bookmarks => draw_bookmarks_pane(ui, state),
                SidebarTab::Activity => draw_activity_pane(ctx, ui, state),
            }
        });
}

/// The AI pane: API key entry, model picker, the question box and the
/// conversation.
fn draw_ai_pane(ctx: &egui::Context, ui: &mut egui::Ui, state: &mut BrowserState) {
    ui.heading("Claude AI");
    ui.separator();

    let has_key = state
        .store
        .as_ref()
        .and_then(|s| s.has_api_key().ok())
        .unwrap_or(false)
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
                        state
                            .storage
                            .check("save the API key", store.set_api_key(&key));
                    }
                    state.tab_mut().api_key_input.clear();
                }
            }
        });
        ui.separator();
    }

    // Model picker and "New chat". Changes are collected and
    // applied after the row, outside the borrow of `state`.
    let current_model = state.ai_model().to_string();
    let mut chosen_model: Option<&str> = None;
    let mut new_chat = false;
    ui.horizontal(|ui| {
        egui::ComboBox::from_id_salt("ai_model")
            .selected_text(ferrox_ai::model_name(&current_model))
            .show_ui(ui, |ui| {
                for (id, name) in ferrox_ai::MODELS {
                    if ui.selectable_label(current_model == *id, *name).clicked() {
                        chosen_model = Some(id);
                    }
                }
            });
        let t = state.tab();
        new_chat = ui
            .add_enabled(
                !t.ai_loading && !t.ai_chat.is_empty(),
                egui::Button::new("New chat"),
            )
            .on_hover_text("Forget this tab's conversation")
            .clicked();
    });
    if let Some(model) = chosen_model.filter(|m| *m != current_model) {
        state.set_ai_model(model);
    }
    if new_chat {
        state.tab_mut().ai_chat.clear();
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
    let ask = ui.button("Ask").clicked();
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
    if tab.ai_chat.is_empty() {
        ui.label("Ask a question about this page. Follow-ups remember the conversation.");
    } else {
        egui::ScrollArea::vertical()
            .stick_to_bottom(true)
            .show(ui, |ui| {
                for entry in &tab.ai_chat {
                    ui.label(egui::RichText::new(&entry.question).strong());
                    match entry.status {
                        ChatStatus::Streaming if entry.answer.is_empty() => {
                            ui.horizontal(|ui| {
                                ui.spinner();
                                ui.label("Asking Claude…");
                            });
                        }
                        ChatStatus::Streaming => {
                            ui.label(&entry.answer);
                            ui.spinner();
                        }
                        ChatStatus::Answered => {
                            ui.label(&entry.answer);
                        }
                        ChatStatus::Failed => {
                            ui.colored_label(ui.visuals().warn_fg_color, &entry.answer);
                        }
                    }
                    ui.add_space(8.0);
                }
            });
    }
}

/// The Bookmarks pane: each bookmark as a link, with a remove button.
fn draw_bookmarks_pane(ui: &mut egui::Ui, state: &mut BrowserState) {
    ui.heading("Bookmarks");
    ui.separator();
    let bookmarks = state.bookmarks_cache.clone();
    if bookmarks.is_empty() {
        ui.label("No bookmarks yet.  Press ★ or Ctrl+D to add one.");
    } else {
        let mut navigate_url: Option<String> = None;
        let mut remove_url: Option<String> = None;
        egui::ScrollArea::vertical().show(ui, |ui| {
            for bm in &bookmarks {
                let label = bm.title.as_deref().unwrap_or(&bm.url);
                ui.horizontal(|ui| {
                    if ui.link(label).on_hover_text(&bm.url).clicked() {
                        navigate_url = Some(bm.url.clone());
                    }
                    if ui.small_button("×").clicked() {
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
                state
                    .storage
                    .check("remove the bookmark", store.remove_bookmark(&url));
            }
            if state.tab().current_url == url {
                state.tab_mut().is_bookmarked = false;
            }
            state.bookmarks_dirty = true;
            state.refresh_bookmarks();
        }
    }
}

/// The audit log: every MCP command this profile has run, newest first, with
/// its arguments and how it ended.
fn draw_activity_pane(ctx: &egui::Context, ui: &mut egui::Ui, state: &mut BrowserState) {
    ui.heading("Activity");
    ui.label("What models did in this profile over MCP, newest first.");
    ui.separator();
    if state.audit.recent.is_empty() {
        ui.weak("Nothing yet. Commands a model sends over MCP are listed here.");
        return;
    }
    // The ages below are relative; keep them current while the pane is open.
    ctx.request_repaint_after(Duration::from_secs(1));
    let now_ms = unix_now_ms();
    let visuals = ui.visuals().clone();
    egui::ScrollArea::vertical().show(ui, |ui| {
        for entry in &state.audit.recent {
            let (word, colour) = match entry.outcome {
                ferrox_store::AuditOutcome::Ok => ("ok", egui::Color32::from_rgb(90, 170, 100)),
                ferrox_store::AuditOutcome::Error => ("error", visuals.error_fg_color),
                ferrox_store::AuditOutcome::Pending => ("running", visuals.weak_text_color()),
                ferrox_store::AuditOutcome::Interrupted => ("interrupted", visuals.warn_fg_color),
            };
            ui.horizontal(|ui| {
                let tool = entry.tool.strip_prefix("browser_").unwrap_or(&entry.tool);
                ui.monospace(egui::RichText::new(tool).strong());
                ui.colored_label(colour, word);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let took = entry
                        .duration_ms
                        .map(|ms| format!(", took {ms} ms"))
                        .unwrap_or_default();
                    ui.weak(age(now_ms - entry.started_at_ms))
                        .on_hover_text(format!("#{}{took}", entry.id));
                });
            });
            if !entry.args.is_empty() {
                let short = clip_chars(&entry.args, 160);
                let shown = ui.small(&short);
                if short != entry.args {
                    shown.on_hover_text(&entry.args);
                }
            }
            if let Some(detail) = entry.detail.as_deref().filter(|d| !d.is_empty()) {
                ui.small(egui::RichText::new(detail).color(colour));
            }
            ui.separator();
        }
    });
}

/// "12 s ago", "4 min ago", "3 h ago", "2 d ago".
fn age(ms: i64) -> String {
    let s = (ms / 1000).max(0);
    match s {
        0..=59 => format!("{s} s ago"),
        60..=3599 => format!("{} min ago", s / 60),
        3600..=86_399 => format!("{} h ago", s / 3600),
        _ => format!("{} d ago", s / 86_400),
    }
}

/// `s` cut to `max` characters, with an ellipsis if anything was cut.
fn clip_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max).collect();
    out.push('…');
    out
}

fn unix_now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or_default()
}

/// The URL of the active tab, or a storage failure until it is dismissed.
fn draw_status_bar(ctx: &egui::Context, state: &mut BrowserState) {
    egui::TopBottomPanel::bottom("statusbar")
        .exact_height(STATUSBAR_H as f32)
        .show(ctx, |ui| {
            ui.horizontal(|ui| {
                // A storage failure takes the bar until dismissed: nothing else
                // tells the user their history or bookmarks are not being saved.
                if let Some(error) = state.storage.error.clone() {
                    ui.colored_label(ui.visuals().warn_fg_color, format!("⚠ {error}"));
                    if ui.small_button("Dismiss").clicked() {
                        state.storage.error = None;
                    }
                    return;
                }
                // Likewise a tool policy that could not be read: the model has
                // no tools, and nothing else would say why.
                if let Some(notice) = state.policy_notice.clone() {
                    ui.colored_label(ui.visuals().warn_fg_color, format!("⚠ {notice}"));
                    if ui.small_button("Dismiss").clicked() {
                        state.policy_notice = None;
                    }
                    return;
                }
                let tab = state.tab();
                let url = match tab.internal {
                    Some(page) => page.url(),
                    None => tab.current_url.as_str(),
                };
                if url.is_empty() {
                    ui.label("Ready");
                } else {
                    ui.label(url);
                }
            });
        });
}

/// Upload the tab's decoded favicon pixels to a GPU texture, if not done already.
fn ensure_favicon_texture(ctx: &egui::Context, tab: &mut TabState) {
    if tab.favicon_texture.is_some() {
        return;
    }
    let Some((rgba, w, h)) = &tab.favicon_pixels else {
        return;
    };
    let image = egui::ColorImage::from_rgba_unmultiplied([*w as usize, *h as usize], rgba);
    let tex = ctx.load_texture(
        format!("favicon-{}", tab.tab_id),
        image,
        egui::TextureOptions::default(),
    );
    tab.favicon_texture = Some(tex);
}

/// Extract `scheme://host[:port]` from a page URL, for building a
/// `/favicon.ico` request. Returns `None` for non-http(s) schemes.
fn page_origin(url: &str) -> Option<String> {
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return None;
    }
    let scheme_end = url.find("://")?;
    let after_scheme = &url[scheme_end + 3..];
    let host_end = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    if host_end == 0 {
        return None;
    }
    Some(format!(
        "{}{}",
        &url[..scheme_end + 3],
        &after_scheme[..host_end]
    ))
}

/// Whether a visit to `url` belongs in history. Blank and inline pages are not
/// places anyone went: every new tab starts at `about:blank`.
fn records_history(url: &str) -> bool {
    !(url.is_empty() || url.starts_with("about:") || url.starts_with("data:"))
}

/// What the address bar does with what was typed: a URL as it is, something
/// shaped like a host with a scheme added, and anything else — a phrase, a
/// single word — searched for with `search_template` (`%s` for the query).
fn address_to_url(raw: &str, search_template: &str) -> String {
    let raw = raw.trim();
    let lower = raw.to_ascii_lowercase();
    if ["http://", "https://", "file://", "about:", "data:"]
        .iter()
        .any(|s| lower.starts_with(s))
    {
        return raw.to_string();
    }
    if !raw.contains(char::is_whitespace) {
        // The host part: up to the first `/`, `?` or `#`, less any port.
        let host_end = raw.find(['/', '?', '#']).unwrap_or(raw.len());
        let host = &raw[..host_end];
        let name = host.rsplit_once(':').map_or(host, |(name, port)| {
            if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) {
                name
            } else {
                host
            }
        });
        let is_local = name.eq_ignore_ascii_case("localhost")
            || (name.split('.').count() == 4
                && name
                    .split('.')
                    .all(|p| !p.is_empty() && p.parse::<u8>().is_ok()));
        if is_local {
            return format!("http://{raw}");
        }
        // A dotted name ending in an alphabetic label of two or more:
        // `docs.rs`, `example.co.uk` — not `1.5` or `v2.`.
        let looks_like_host = name.split('.').count() >= 2
            && name.split('.').all(|label| {
                !label.is_empty()
                    && label
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            })
            && name
                .rsplit('.')
                .next()
                .is_some_and(|tld| tld.len() >= 2 && tld.bytes().all(|b| b.is_ascii_alphabetic()));
        if looks_like_host {
            return format!("https://{raw}");
        }
    }
    search_template.replace("%s", &encode_query(raw))
}

/// `application/x-www-form-urlencoded`: what a search box sends.
fn encode_query(q: &str) -> String {
    let mut out = String::with_capacity(q.len() * 3);
    for b in q.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

// ── Software egui painter ─────────────────────────────────────────────────────

struct CpuTexture {
    pixels: Vec<[u8; 4]>,
    width: usize,
    height: usize,
}

impl CpuTexture {
    fn empty() -> Self {
        Self {
            pixels: vec![[255, 255, 255, 255]],
            width: 1,
            height: 1,
        }
    }

    #[inline]
    fn sample(&self, u: f32, v: f32) -> [u8; 4] {
        let x = (u * self.width as f32).clamp(0.0, self.width as f32 - 1.0) as usize;
        let y = (v * self.height as f32).clamp(0.0, self.height as f32 - 1.0) as usize;
        self.pixels[y * self.width + x]
    }
}

fn apply_texture_delta(atlas: &mut CpuTexture, delta: &egui::TexturesDelta) {
    for (id, image_delta) in &delta.set {
        if *id != egui::TextureId::default() {
            continue;
        }
        let [w, h] = image_delta.image.size();
        let (ox, oy) = if let Some(pos) = image_delta.pos {
            (pos[0], pos[1])
        } else {
            atlas.pixels = vec![[0, 0, 0, 0]; w * h];
            atlas.width = w;
            atlas.height = h;
            (0, 0)
        };
        match &image_delta.image {
            egui::ImageData::Font(font_img) => {
                for py in 0..h {
                    for px in 0..w {
                        let a = (font_img.pixels[py * w + px] * 255.0) as u8;
                        let dst = (oy + py) * atlas.width + (ox + px);
                        if dst < atlas.pixels.len() {
                            atlas.pixels[dst] = [255, 255, 255, a];
                        }
                    }
                }
            }
            egui::ImageData::Color(color_img) => {
                for py in 0..h {
                    for px in 0..w {
                        let c = color_img.pixels[py * w + px];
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
    prims: &[egui::ClippedPrimitive],
    atlas: &CpuTexture,
    buf: &mut softbuffer::Buffer<'_, Arc<winit::window::Window>, Arc<winit::window::Window>>,
    win_w: u32,
    win_h: u32,
    pixels_per_pt: f32,
) {
    for cp in prims {
        let clip = &cp.clip_rect;
        let clip_x0 = (clip.min.x * pixels_per_pt) as i32;
        let clip_y0 = (clip.min.y * pixels_per_pt) as i32;
        let clip_x1 = (clip.max.x * pixels_per_pt) as i32;
        let clip_y1 = (clip.max.y * pixels_per_pt) as i32;
        if let egui::epaint::Primitive::Mesh(mesh) = &cp.primitive {
            let use_atlas = mesh.texture_id == egui::TextureId::default();
            let indices = &mesh.indices;
            let verts = &mesh.vertices;
            for tri in 0..indices.len() / 3 {
                let i0 = indices[tri * 3] as usize;
                let i1 = indices[tri * 3 + 1] as usize;
                let i2 = indices[tri * 3 + 2] as usize;
                if i0 >= verts.len() || i1 >= verts.len() || i2 >= verts.len() {
                    continue;
                }
                let v0 = &verts[i0];
                let v1 = &verts[i1];
                let v2 = &verts[i2];
                let px = [
                    v0.pos.x * pixels_per_pt,
                    v1.pos.x * pixels_per_pt,
                    v2.pos.x * pixels_per_pt,
                ];
                let py = [
                    v0.pos.y * pixels_per_pt,
                    v1.pos.y * pixels_per_pt,
                    v2.pos.y * pixels_per_pt,
                ];
                let min_x = px.iter().cloned().fold(f32::INFINITY, f32::min).floor() as i32;
                let max_x = px.iter().cloned().fold(f32::NEG_INFINITY, f32::max).ceil() as i32;
                let min_y = py.iter().cloned().fold(f32::INFINITY, f32::min).floor() as i32;
                let max_y = py.iter().cloned().fold(f32::NEG_INFINITY, f32::max).ceil() as i32;
                let x0 = min_x.max(clip_x0).max(0);
                let x1 = max_x.min(clip_x1).min(win_w as i32 - 1);
                let y0 = min_y.max(clip_y0).max(0);
                let y1 = max_y.min(clip_y1).min(win_h as i32 - 1);
                // Most of the chrome is flat: panel and button backgrounds,
                // separators, where all three corners have one colour and one
                // texture point. Their colour is worked out once, not per pixel.
                let flat = (v0.color == v1.color
                    && v1.color == v2.color
                    && v0.uv == v1.uv
                    && v1.uv == v2.uv)
                    .then(|| shade(v0.color, use_atlas.then(|| atlas.sample(v0.uv.x, v0.uv.y))));
                if flat.is_some_and(|c| c[3] == 0) {
                    continue;
                }
                for iy in y0..=y1 {
                    let row = iy as usize * win_w as usize;
                    for ix in x0..=x1 {
                        let fx = ix as f32 + 0.5;
                        let fy = iy as f32 + 0.5;
                        if !point_in_triangle(fx, fy, px[0], py[0], px[1], py[1], px[2], py[2]) {
                            continue;
                        }
                        let [r, g, b, a] = match flat {
                            Some(c) => c,
                            None => {
                                let (bx, by, bz) =
                                    barycentric(fx, fy, px[0], py[0], px[1], py[1], px[2], py[2]);
                                let vr =
                                    blend_u8(v0.color.r(), v1.color.r(), v2.color.r(), bx, by, bz);
                                let vg =
                                    blend_u8(v0.color.g(), v1.color.g(), v2.color.g(), bx, by, bz);
                                let vb =
                                    blend_u8(v0.color.b(), v1.color.b(), v2.color.b(), bx, by, bz);
                                let va =
                                    blend_u8(v0.color.a(), v1.color.a(), v2.color.a(), bx, by, bz);
                                let tex = use_atlas.then(|| {
                                    let u = bx * v0.uv.x + by * v1.uv.x + bz * v2.uv.x;
                                    let v = bx * v0.uv.y + by * v1.uv.y + bz * v2.uv.y;
                                    atlas.sample(u, v)
                                });
                                shade(egui::Color32::from_rgba_premultiplied(vr, vg, vb, va), tex)
                            }
                        };
                        if a == 0 {
                            continue;
                        }
                        let Some(px_out) = buf.get_mut(row + ix as usize) else {
                            continue;
                        };
                        *px_out = over(*px_out, [r, g, b, a]);
                    }
                }
            }
        }
    }
}

/// A vertex colour times a texel, as egui means it: each channel scaled.
#[inline]
fn shade(c: egui::Color32, tex: Option<[u8; 4]>) -> [u8; 4] {
    let c = [c.r(), c.g(), c.b(), c.a()];
    match tex {
        None => c,
        Some(t) => std::array::from_fn(|i| (c[i] as u32 * t[i] as u32 / 255) as u8),
    }
}

/// `src` drawn over the 0RGB pixel `dst` with `src`'s alpha; opaque result.
#[inline]
fn over(dst: u32, [r, g, b, a]: [u8; 4]) -> u32 {
    if a == 255 {
        return 0xFF00_0000 | (r as u32) << 16 | (g as u32) << 8 | b as u32;
    }
    let a = a as u32;
    let mix = |s: u8, d: u32| (s as u32 * a + (d & 0xFF) * (255 - a) + 127) / 255;
    0xFF00_0000 | mix(r, dst >> 16) << 16 | mix(g, dst >> 8) << 8 | mix(b, dst)
}

#[inline]
fn point_in_triangle(
    px: f32,
    py: f32,
    ax: f32,
    ay: f32,
    bx: f32,
    by: f32,
    cx: f32,
    cy: f32,
) -> bool {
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
fn barycentric(
    px: f32,
    py: f32,
    ax: f32,
    ay: f32,
    bx: f32,
    by: f32,
    cx: f32,
    cy: f32,
) -> (f32, f32, f32) {
    let denom = (by - cy) * (ax - cx) + (cx - bx) * (ay - cy);
    if denom.abs() < 1e-10 {
        return (1.0 / 3.0, 1.0 / 3.0, 1.0 / 3.0);
    }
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
    profiles: Vec<String>,
    new_name: String,
    error: Option<String>,
    pending_selection: Option<String>,
}

/// What startup should do, decided before any profile is loaded.
#[derive(Debug, PartialEq, Eq)]
enum StartupChoice {
    /// Open this profile, creating it if it does not exist yet.
    Open(String),
    /// Show the picker over these profiles.
    Pick(Vec<String>),
}

/// The startup decision, with no filesystem access: `requested` is `--profile`,
/// `existing` is whatever `list_profiles()` found.
fn choose_startup(requested: Option<String>, existing: Vec<String>) -> StartupChoice {
    match requested {
        Some(name) => StartupChoice::Open(name),
        None => match existing.len() {
            0 => StartupChoice::Open("default".to_string()),
            1 => StartupChoice::Open(existing[0].clone()),
            _ => StartupChoice::Pick(existing),
        },
    }
}

fn resolve_startup_profile(
    profile_name: Option<String>,
) -> (Option<ferrox_config::ProfileConfig>, Option<Vec<String>>) {
    let existing = ferrox_config::list_profiles().unwrap_or_default();
    match choose_startup(profile_name, existing) {
        StartupChoice::Open(name) => {
            let p = ferrox_config::load_or_create_profile(&name).unwrap_or_else(|e| {
                tracing::warn!("could not load profile '{name}': {e} — using defaults");
                ferrox_config::ProfileConfig::new(&name)
            });
            (Some(p), None)
        }
        StartupChoice::Pick(profiles) => (None, Some(profiles)),
    }
}

/// Resolve Escape against whatever is open, innermost first. Returns whether
/// anything was dismissed, so the caller knows to redraw.
///
/// Escape never exits: in a browser it cancels the current thing, and quitting
/// is the window close button or Alt+F4. It used to call `elwt.exit()`, which
/// also made Escape-to-cancel on the group-name field unreachable.
fn handle_escape(state: Option<&mut BrowserState>) -> bool {
    let Some(state) = state else { return false };
    if state.tab().find_bar_open {
        state.tab_mut().find_bar_open = false;
        true
    } else if state.group_input.is_some() {
        state.group_input = None;
        state.group_input_tab = None;
        true
    } else if state.strip_menu.is_some() {
        state.strip_menu = None;
        true
    } else {
        false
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
                        if i > 0 && i % 3 == 0 {
                            ui.end_row();
                        }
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
                let create = ui.button("Create");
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
    let cmd_rx: Option<CommandReceiver> = if mcp {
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
        None => "ferrox — Choose Profile".to_string(),
    };

    let event_loop = EventLoop::new()?;
    let mut app = App {
        startup: Some(Startup {
            profile: initial_profile,
            mcp,
            picker_profiles,
            window_title,
        }),
        cmd_rx,
        ui: None,
        failed: None,
    };
    event_loop.run_app(&mut app)?;
    match app.failed {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// What `run` resolved before the event loop started, for the first `resumed`.
struct Startup {
    profile: Option<ferrox_config::ProfileConfig>,
    /// Started with `--mcp`.
    mcp: bool,
    /// The picker's profiles, when there is no single profile to open.
    picker_profiles: Option<Vec<String>>,
    window_title: String,
}

/// Everything that needs the window. winit hands out windows only from inside
/// the running event loop, so this is built on the first `resumed`.
struct Ui {
    window: Arc<winit::window::Window>,
    /// Kept alive for as long as `surface`.
    _sb_context: softbuffer::Context<Arc<winit::window::Window>>,
    surface: softbuffer::Surface<Arc<winit::window::Window>, Arc<winit::window::Window>>,
    egui_ctx: egui::Context,
    egui_state: egui_winit::State,
    browser_state: Option<BrowserState>,
    picker: Option<ProfilePickerState>,
    /// Started with `--mcp`, for a profile chosen later in the picker.
    mcp: bool,
    atlas: CpuTexture,
    /// When egui last asked to be repainted (a spinner, an animation, a
    /// tooltip delay); `None` when it has not.
    repaint_at: Option<Instant>,
}

impl Ui {
    fn new(event_loop: &ActiveEventLoop, startup: Startup) -> Result<Self> {
        let window = Arc::new(
            event_loop.create_window(
                winit::window::Window::default_attributes()
                    .with_title(startup.window_title)
                    .with_inner_size(winit::dpi::LogicalSize::new(VIEWPORT_W, VIEWPORT_H)),
            )?,
        );

        let sb_context = softbuffer::Context::new(window.clone())
            .map_err(|e| anyhow::anyhow!("softbuffer context: {e}"))?;
        let surface = softbuffer::Surface::new(&sb_context, window.clone())
            .map_err(|e| anyhow::anyhow!("softbuffer surface: {e}"))?;

        let egui_ctx = egui::Context::default();
        let egui_state = egui_winit::State::new(
            egui_ctx.clone(),
            egui::ViewportId::ROOT,
            &*window,
            None,
            None,
            None,
        );

        let mut browser_state: Option<BrowserState> = startup
            .profile
            .map(|p| BrowserState::new(p, window.clone(), startup.mcp))
            .transpose()?;
        if let Some(st) = &mut browser_state {
            st.restore_session();
            st.open_startup_page();
        }
        let picker = startup.picker_profiles.map(|profiles| ProfilePickerState {
            profiles,
            new_name: String::new(),
            error: None,
            pending_selection: None,
        });

        Ok(Ui {
            window,
            _sb_context: sb_context,
            surface,
            egui_ctx,
            egui_state,
            browser_state,
            picker,
            mcp: startup.mcp,
            atlas: CpuTexture::empty(),
            repaint_at: None,
        })
    }
}

/// The winit application: the MCP command bus, and the window once it exists.
struct App {
    /// Taken by the first `resumed`.
    startup: Option<Startup>,
    cmd_rx: Option<CommandReceiver>,
    ui: Option<Ui>,
    /// A startup failure, returned from `run` once the loop has exited.
    failed: Option<anyhow::Error>,
}

impl ApplicationHandler for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        // Windows resumes once; this keeps a second resume from opening a
        // second window.
        let Some(startup) = self.startup.take() else {
            return;
        };
        match Ui::new(event_loop, startup) {
            Ok(ui) => {
                ui.window.request_redraw();
                self.ui = Some(ui);
            }
            Err(e) => {
                self.failed = Some(e);
                event_loop.exit();
            }
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: winit::window::WindowId,
        event: WindowEvent,
    ) {
        let Some(Ui {
            window,
            surface,
            egui_ctx,
            egui_state,
            browser_state,
            picker,
            mcp,
            atlas,
            repaint_at,
            ..
        }) = &mut self.ui
        else {
            return;
        };
        let wev = &event;
        let resp = egui_state.on_window_event(window, wev);
        // egui-winit asks for a repaint on RedrawRequested itself; honouring
        // that would turn every frame into a request for the next one.
        if resp.repaint && !matches!(wev, WindowEvent::RedrawRequested) {
            window.request_redraw();
        }

        match wev {
            WindowEvent::CloseRequested => {
                if let Some(st) = browser_state {
                    st.save_session();
                }
                event_loop.exit();
            }

            WindowEvent::ModifiersChanged(mods) => {
                if let Some(st) = browser_state {
                    st.alt_held = mods.state().alt_key();
                    st.ctrl_held = mods.state().control_key();
                    st.shift_held = mods.state().shift_key();
                }
            }

            WindowEvent::KeyboardInput {
                event: key_event, ..
            } => {
                if key_event.state == ElementState::Pressed {
                    if let Key::Named(NamedKey::Escape) = &key_event.logical_key {
                        if handle_escape(browser_state.as_mut()) {
                            window.request_redraw();
                        }
                    }
                    if let Some(st) = browser_state {
                        match &key_event.logical_key {
                            Key::Named(NamedKey::ArrowLeft) if st.alt_held => {
                                st.go_back();
                                window.request_redraw();
                            }
                            Key::Named(NamedKey::ArrowRight) if st.alt_held => {
                                st.go_forward();
                                window.request_redraw();
                            }
                            Key::Character(c) if st.ctrl_held => match c.as_str() {
                                "l" | "L" if !st.shift_held => {
                                    st.tab_mut().focus_address_bar = true;
                                    window.request_redraw();
                                }
                                "r" | "R" if !st.shift_held => {
                                    st.reload();
                                    window.request_redraw();
                                }
                                "t" | "T" if !st.shift_held => {
                                    st.new_tab(None);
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
                                    st.tab_mut().find_bar_open = true;
                                    st.tab_mut().focus_find_bar = true;
                                    window.request_redraw();
                                }
                                "h" | "H" if !st.shift_held => {
                                    st.open_internal(InternalPage::History);
                                    window.request_redraw();
                                }
                                "o" | "O" if st.shift_held => {
                                    st.open_internal(InternalPage::Bookmarks);
                                    window.request_redraw();
                                }
                                "," => {
                                    st.open_internal(InternalPage::Settings);
                                    window.request_redraw();
                                }
                                "g" | "G" if st.shift_held => {
                                    st.group_input = Some(String::new());
                                    window.request_redraw();
                                }
                                _ => {}
                            },
                            _ => {}
                        }
                    }
                }
            }

            WindowEvent::Resized(_) => {
                if let Some(st) = browser_state {
                    st.resize_webviews();
                }
                window.request_redraw();
            }

            WindowEvent::RedrawRequested => {
                let _frame = tracing::trace_span!("frame").entered();
                // Only on a change: setting a window's title makes Windows
                // repaint it, which arrives as another RedrawRequested, so
                // setting it every frame kept the window painting forever.
                if let Some(st) = browser_state {
                    let page = &st.tab().page_title;
                    let title = if page.is_empty() {
                        format!("ferrox — {}", st.profile.name)
                    } else {
                        format!("{page} — ferrox")
                    };
                    if window.title() != title {
                        window.set_title(&title);
                    }
                }

                let size = window.inner_size();
                let win_w = size.width.max(1);
                let win_h = size.height.max(1);

                let raw_input = egui_state.take_egui_input(window);
                let egui_span = tracing::trace_span!("frame.egui").entered();
                let full_output = egui_ctx.run(raw_input, |ctx| {
                    if let Some(p) = picker {
                        draw_profile_picker(ctx, p);
                    } else if let Some(st) = browser_state {
                        draw_chrome(ctx, st);
                    }
                });
                drop(egui_span);
                egui_state.handle_platform_output(window, full_output.platform_output);
                // egui says when it next wants a frame; "never" is a huge
                // duration, which must not be added to an Instant.
                *repaint_at = full_output
                    .viewport_output
                    .get(&egui::ViewportId::ROOT)
                    .map(|v| v.repaint_delay)
                    .filter(|d| *d < Duration::from_secs(3600))
                    .map(|d| Instant::now() + d);
                apply_texture_delta(atlas, &full_output.textures_delta);

                // Profile picker → browser transition
                if let Some(chosen) = picker.as_mut().and_then(|p| p.pending_selection.take()) {
                    match ferrox_config::load_or_create_profile(&chosen)
                        .and_then(|p| BrowserState::new(p, window.clone(), *mcp))
                    {
                        Ok(mut bs) => {
                            window.set_title(&format!("ferrox — {}", bs.profile.name));
                            bs.restore_session();
                            bs.open_startup_page();
                            *browser_state = Some(bs);
                            *picker = None;
                            window.request_redraw();
                        }
                        Err(e) => {
                            tracing::error!("failed to start profile '{chosen}': {e}");
                            if let Some(p) = picker {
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

                let raster_span = tracing::trace_span!("frame.raster").entered();
                let mut buf = surface.buffer_mut().expect("softbuffer buffer");
                buf.fill(0xFF_F8_F8_F8_u32);

                let clipped = {
                    let _t = tracing::trace_span!("frame.tessellate").entered();
                    egui_ctx.tessellate(full_output.shapes, full_output.pixels_per_point)
                };
                paint_egui_software(
                    &clipped,
                    atlas,
                    &mut buf,
                    win_w,
                    win_h,
                    full_output.pixels_per_point,
                );
                drop(raster_span);
                {
                    let _t = tracing::trace_span!("frame.present").entered();
                    buf.present().expect("softbuffer present");
                }
                FIRST_FRAME.call_once(|| tracing::trace!("first frame"));
            }

            _ => {}
        }
    }

    /// Runs after each batch of events: drains every channel, answers MCP
    /// commands, and repaints only when something changed. The loop then sleeps
    /// until the next tick, so an idle window costs almost nothing, while a
    /// result from a WebView callback, the AI stream or the MCP bus waits at
    /// most one tick.
    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        event_loop.set_control_flow(ControlFlow::WaitUntil(Instant::now() + POLL_INTERVAL));
        let Some(Ui {
            window,
            browser_state,
            repaint_at,
            ..
        }) = &mut self.ui
        else {
            return;
        };
        let _tick = tracing::trace_span!("tick").entered();
        let mut redraw = false;
        if let Some(st) = browser_state.as_mut() {
            let _t = tracing::trace_span!("tick.poll").entered();
            redraw |= st.poll();
        }
        // Poll the MCP command bus (non-blocking — never stalls the event loop).
        // A command may change anything on screen, so each one repaints.
        if let Some(rx) = &mut self.cmd_rx {
            while let Some((cmd, tx)) = rx.try_recv() {
                redraw = true;
                if let Some(st) = browser_state.as_mut() {
                    st.dispatch_audited(cmd, tx);
                } else {
                    let _ = tx.send(BrowserResponse::Error("browser not ready".into()));
                }
            }
            if let Some(st) = browser_state.as_ref() {
                rx.publish_events(st.events.mark());
            }
            // The MCP server stopped: its client went away. A browser started
            // with `--mcp` exists for that client, so it goes too, saving its
            // session as a closed window would.
            if rx.is_closed() {
                tracing::info!("MCP client disconnected — exiting");
                if let Some(st) = browser_state.as_mut() {
                    st.save_session();
                }
                event_loop.exit();
                return;
            }
        }
        if repaint_at.is_some_and(|at| at <= Instant::now()) {
            *repaint_at = None;
            redraw = true;
        }
        if redraw {
            window.request_redraw();
        }
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────
//
// Only the parts that need neither a window nor a WebView: URL handling, theme
// derivation, the JS result path, and the startup decision. Everything else in
// this crate holds a `wry::WebView` and cannot run headless.

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blending_covers_opaque_clear_and_half_alpha() {
        let dst = 0xFF_00_00_00; // black
        assert_eq!(over(dst, [10, 20, 30, 255]), 0xFF_0A_14_1E);
        assert_eq!(over(0xFF_10_20_30, [200, 200, 200, 0]), 0xFF_10_20_30);
        assert_eq!(over(0xFF_FF_FF_FF, [0, 0, 0, 128]) & 0xFF, 127);
        assert_eq!(
            shade(
                egui::Color32::from_rgba_premultiplied(255, 128, 0, 255),
                Some([255, 255, 255, 255])
            ),
            [255, 128, 0, 255]
        );
        assert_eq!(
            shade(egui::Color32::WHITE, Some([0, 0, 0, 128])),
            [0, 0, 0, 128]
        );
    }

    /// Every symbol the chrome draws must be in egui's bundled fonts, or it
    /// shows as an empty box — as `▼` on group labels and `✕` once did.
    #[test]
    fn the_chrome_draws_no_missing_glyphs() {
        let ctx = egui::Context::default();
        let _ = ctx.run(Default::default(), |_| {});
        let font = egui::FontId::proportional(12.0);
        let missing: Vec<char> = "◀▶⏵⏷⟳☆★⬇×⊗⊞⏳…“”⚠·—⚙"
            .chars()
            .filter(|c| !ctx.fonts(|f| f.has_glyph(&font, *c)))
            .collect();
        assert!(missing.is_empty(), "not in the font: {missing:?}");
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
    fn byte_counts_read_naturally() {
        assert_eq!(human_bytes(0), "0 B");
        assert_eq!(human_bytes(1023), "1023 B");
        assert_eq!(human_bytes(1536), "1.5 KB");
        assert_eq!(human_bytes(250 * 1024 * 1024), "250 MB");
        assert_eq!(human_bytes(3 * 1024 * 1024 * 1024), "3.0 GB");
    }

    #[test]
    fn a_download_says_how_far_along_it_is() {
        let mut d = Download {
            id: 1,
            path: PathBuf::from("C:/dl/report.pdf"),
            received: 512 * 1024,
            total: Some(1024 * 1024),
            state: DownloadState::Running,
        };
        assert_eq!(d.name(), "report.pdf");
        assert_eq!(d.status(), "50% · 512 KB of 1.0 MB");
        d.total = None;
        assert_eq!(d.status(), "512 KB");
        d.state = DownloadState::Failed("network error".into());
        assert_eq!(d.status(), "Failed — network error");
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

    // ── address_to_url ────────────────────────────────────────────────────────

    #[test]
    fn blank_and_inline_pages_are_not_history() {
        assert!(!records_history("about:blank"));
        assert!(!records_history("data:text/html,<p>hi</p>"));
        assert!(!records_history(""));
        assert!(records_history("https://example.com/"));
        assert!(records_history("file:///C:/notes.html"));
    }

    const DDG: &str = "https://duckduckgo.com/?q=%s";

    fn addr(raw: &str) -> String {
        address_to_url(raw, DDG)
    }

    #[test]
    fn full_urls_pass_through() {
        assert_eq!(addr("https://example.com"), "https://example.com");
        assert_eq!(
            addr("http://example.com/a?b=c#d"),
            "http://example.com/a?b=c#d"
        );
        assert_eq!(addr("file:///C:/tmp/a.html"), "file:///C:/tmp/a.html");
        assert_eq!(addr("about:blank"), "about:blank");
        assert_eq!(addr("  https://x.test/  "), "https://x.test/");
    }

    #[test]
    fn host_shaped_input_gets_a_scheme() {
        assert_eq!(addr("example.com"), "https://example.com");
        assert_eq!(addr("docs.rs/serde"), "https://docs.rs/serde");
        assert_eq!(addr("example.co.uk:8443/x"), "https://example.co.uk:8443/x");
        assert_eq!(addr("localhost:3000/app"), "http://localhost:3000/app");
        assert_eq!(addr("192.168.1.10"), "http://192.168.1.10");
    }

    #[test]
    fn anything_else_is_searched_for() {
        assert_eq!(
            addr("rust ownership rules"),
            "https://duckduckgo.com/?q=rust+ownership+rules"
        );
        assert_eq!(addr("tokio"), "https://duckduckgo.com/?q=tokio");
        assert_eq!(addr("1.5"), "https://duckduckgo.com/?q=1.5");
        assert_eq!(
            addr("c++ & rust?"),
            "https://duckduckgo.com/?q=c%2B%2B+%26+rust%3F"
        );
        assert_eq!(addr("café"), "https://duckduckgo.com/?q=caf%C3%A9");
        assert_eq!(
            address_to_url("serde", "https://www.google.com/search?q=%s"),
            "https://www.google.com/search?q=serde"
        );
    }

    // ── page_origin ───────────────────────────────────────────────────────────

    #[test]
    fn page_origin_strips_path_query_and_fragment() {
        assert_eq!(
            page_origin("https://example.com/a/b?c=d#e").as_deref(),
            Some("https://example.com")
        );
        assert_eq!(
            page_origin("http://example.com").as_deref(),
            Some("http://example.com")
        );
    }

    #[test]
    fn page_origin_keeps_the_port() {
        assert_eq!(
            page_origin("http://localhost:8080/x").as_deref(),
            Some("http://localhost:8080")
        );
    }

    #[test]
    fn page_origin_rejects_non_http_schemes() {
        assert_eq!(page_origin("about:blank"), None);
        assert_eq!(page_origin("file:///C:/tmp/a.html"), None);
        assert_eq!(page_origin(""), None);
    }

    #[test]
    fn page_origin_rejects_a_url_with_no_host() {
        assert_eq!(page_origin("https:///nohost"), None);
    }

    // ── build_visuals ─────────────────────────────────────────────────────────

    fn theme(primary: &str, background: &str, text: &str) -> ferrox_config::ThemeConfig {
        ferrox_config::ThemeConfig {
            primary_color: primary.into(),
            background: background.into(),
            text_color: text.into(),
        }
    }

    #[test]
    fn build_visuals_picks_light_or_dark_from_background_luminance() {
        assert!(!build_visuals(&theme("#1a73e8", "#f1f3f4", "#202124")).dark_mode);
        assert!(build_visuals(&theme("#1a73e8", "#202124", "#f1f3f4")).dark_mode);
    }

    #[test]
    fn build_visuals_applies_the_configured_colours() {
        let vis = build_visuals(&theme("#ff0000", "#00ff00", "#0000ff"));
        assert_eq!(vis.panel_fill, egui::Color32::from_rgb(0, 255, 0));
        assert_eq!(vis.window_fill, egui::Color32::from_rgb(0, 255, 0));
        assert_eq!(
            vis.widgets.active.bg_fill,
            egui::Color32::from_rgb(255, 0, 0)
        );
    }

    #[test]
    fn build_visuals_uses_text_colour_when_it_is_readable() {
        let vis = build_visuals(&theme("#1a73e8", "#f1f3f4", "#202124"));
        assert_eq!(
            vis.override_text_color,
            Some(egui::Color32::from_rgb(0x20, 0x21, 0x24))
        );
    }

    #[test]
    fn build_visuals_ignores_text_colour_that_would_be_invisible() {
        // Dark background left with the default near-black text: egui's own
        // dark-mode text wins instead of rendering black on black.
        let vis = build_visuals(&theme("#1a73e8", "#202124", "#202124"));
        assert_eq!(vis.override_text_color, None);
        assert!(vis.dark_mode);
    }

    #[test]
    fn build_visuals_falls_back_on_unparseable_colours() {
        let vis = build_visuals(&theme("nonsense", "nonsense", "nonsense"));
        assert_eq!(vis.panel_fill, egui::Color32::from_rgb(0xf1, 0xf3, 0xf4));
        assert_eq!(
            vis.widgets.active.bg_fill,
            egui::Color32::from_rgb(0x1a, 0x73, 0xe8)
        );
    }

    // ── JsTransformer ─────────────────────────────────────────────────────────

    // ── Storage health ────────────────────────────────────────────────────────

    #[test]
    fn a_storage_failure_is_kept_for_the_status_bar() {
        let mut health = StorageHealth::default();
        assert_eq!(health.check("save history", Ok(3)), Some(3));
        assert!(health.error.is_none());

        let failed: anyhow::Result<()> = Err(anyhow::anyhow!("disk full"));
        assert_eq!(health.check("save history", failed), None);
        assert_eq!(
            health.error.as_deref(),
            Some("Could not save history: disk full")
        );

        // A later success does not hide the failure; only dismissing does.
        assert_eq!(health.check("read bookmarks", Ok(())), Some(()));
        assert!(health.error.is_some());
    }

    // ── Sidebar conversation ──────────────────────────────────────────────────

    fn entry(q: &str, a: &str, status: ChatStatus) -> ChatEntry {
        ChatEntry {
            question: q.into(),
            answer: a.into(),
            status,
        }
    }

    #[test]
    fn a_streamed_answer_accumulates_then_is_answered() {
        let mut e = entry("q", "", ChatStatus::Streaming);
        e.apply(AiStreamEvent::Chunk("Hel".into()));
        e.apply(AiStreamEvent::Chunk("lo".into()));
        e.apply(AiStreamEvent::Done(ferrox_ai::Ending::Complete));
        assert_eq!(e, entry("q", "Hello", ChatStatus::Answered));
    }

    #[test]
    fn a_cut_off_answer_keeps_its_text_and_says_so() {
        let mut e = entry("q", "partial", ChatStatus::Streaming);
        e.apply(AiStreamEvent::Done(ferrox_ai::Ending::MaxTokens));
        assert_eq!(e.status, ChatStatus::Answered);
        assert!(e.answer.starts_with("partial\n\n["), "got {:?}", e.answer);
    }

    #[test]
    fn a_refusal_or_error_fails_the_entry() {
        let mut e = entry("q", "", ChatStatus::Streaming);
        e.apply(AiStreamEvent::Done(ferrox_ai::Ending::Refused));
        assert_eq!(e.status, ChatStatus::Failed);
        assert!(
            e.answer.starts_with('['),
            "the notice alone: {:?}",
            e.answer
        );

        let mut e = entry("q", "half", ChatStatus::Streaming);
        e.apply(AiStreamEvent::Error("Error: boom".into()));
        assert_eq!(e, entry("q", "Error: boom", ChatStatus::Failed));
    }

    #[test]
    fn only_answered_entries_become_history() {
        let chat = [
            entry("q1", "a1", ChatStatus::Answered),
            entry("q2", "Error: x", ChatStatus::Failed),
            entry("q3", "a3", ChatStatus::Answered),
            entry("q4", "", ChatStatus::Streaming),
        ];
        let turns: Vec<_> = chat_history(&chat)
            .into_iter()
            .map(|t| (t.question, t.answer))
            .collect();
        assert_eq!(
            turns,
            [
                ("q1".to_string(), "a1".to_string()),
                ("q3".into(), "a3".into())
            ]
        );
    }

    #[test]
    fn the_sidebar_model_falls_back_to_the_default() {
        let mut p = ferrox_config::ProfileConfig::new("t");
        assert_eq!(ai_model(&p), ferrox_ai::DEFAULT_MODEL);
        p.ai.model = Some("  ".into());
        assert_eq!(ai_model(&p), ferrox_ai::DEFAULT_MODEL);
        p.ai.model = Some(" claude-haiku-5-5 ".into());
        assert_eq!(ai_model(&p), "claude-haiku-5-5");
    }

    /// What `content.js` returns, as WebView2 hands it back: JSON.
    fn page_text_raw(scope: &str, text: &str) -> String {
        serde_json::json!({ "title": "T", "url": "https://x.test/", "scope": scope, "text": text })
            .to_string()
    }

    #[test]
    fn page_text_for_the_whole_page_is_the_text_alone() {
        match JsTransformer::Content(TextScope::Page).apply(page_text_raw("page", "# A\n\nb")) {
            BrowserResponse::Text(t) => assert_eq!(t, "# A\n\nb"),
            other => panic!("expected Text, got {other:?}"),
        }
    }

    #[test]
    fn page_text_for_the_main_content_says_what_it_left_out() {
        match JsTransformer::Content(TextScope::Main).apply(page_text_raw("main", "body")) {
            BrowserResponse::Text(t) => {
                assert!(t.starts_with("[Main content only"), "got {t:?}");
                assert!(t.ends_with("\n\nbody"));
            }
            other => panic!("expected Text, got {other:?}"),
        }
    }

    /// Asked for the main content, the page found none and sent the whole
    /// body; the model must not be told it got the main content.
    #[test]
    fn page_text_says_when_no_main_content_stood_out() {
        match JsTransformer::Content(TextScope::Main).apply(page_text_raw("page", "body")) {
            BrowserResponse::Text(t) => {
                assert!(t.starts_with("[No element stood out"), "got {t:?}")
            }
            other => panic!("expected Text, got {other:?}"),
        }
    }

    #[test]
    fn page_text_that_failed_in_the_page_is_an_error() {
        match JsTransformer::Content(TextScope::Page).apply("null".to_string()) {
            BrowserResponse::Error(e) => assert!(e.contains("null"), "got {e}"),
            other => panic!("expected Error, got {other:?}"),
        }
    }

    #[test]
    fn page_text_becomes_sidebar_context_with_its_scope() {
        let page: PageText = serde_json::from_str(&page_text_raw("main", "body")).expect("parse");
        let ctx = page.into_context();
        assert!(ctx.main_only);
        assert_eq!(
            (ctx.title.as_str(), ctx.url.as_str(), ctx.text.as_str()),
            ("T", "https://x.test/", "body")
        );
    }

    #[test]
    fn content_script_carries_its_scope_as_a_json_literal() {
        let js = content_script(TextScope::Main);
        assert!(js.starts_with("(function (args) {"), "got {:?}", &js[..30]);
        assert!(js.ends_with(r#"})({"scope":"main"})"#));
        assert!(js.contains(CONTENT_JS));
    }

    #[test]
    fn js_html_is_decoded_from_its_json_encoding() {
        let raw = serde_json::to_string("<p class=\"x\">hi</p>").expect("encode");
        match JsTransformer::Html.apply(raw) {
            BrowserResponse::Html(h) => assert_eq!(h, "<p class=\"x\">hi</p>"),
            other => panic!("expected Html, got {other:?}"),
        }
    }

    #[test]
    fn js_html_passes_through_a_non_string_result() {
        match JsTransformer::Html.apply("null".to_string()) {
            BrowserResponse::Html(h) => assert_eq!(h, "null"),
            other => panic!("expected Html, got {other:?}"),
        }
    }

    #[test]
    fn js_exec_keeps_the_json_value() {
        match JsTransformer::Exec.apply(r#"{"a":[1,2]}"#.to_string()) {
            BrowserResponse::JsResult(v) => assert_eq!(v, serde_json::json!({"a": [1, 2]})),
            other => panic!("expected JsResult, got {other:?}"),
        }
    }

    #[test]
    fn js_snapshot_parses_into_a_typed_snapshot() {
        let raw = r#"{"url":"https://e.com/","title":"E","total":1,
                      "elements":[{"ref":"e1","role":"link","name":"More"}]}"#;
        match JsTransformer::Snapshot.apply(raw.to_string()) {
            BrowserResponse::Snapshot(s) => {
                assert_eq!(s.total, 1);
                assert_eq!(s.elements[0].reference.as_deref(), Some("e1"));
            }
            other => panic!("expected a snapshot, got {other:?}"),
        }
    }

    /// WebView2 reports a script that threw as `null`. That must reach the
    /// model as a failure, not as a page with nothing on it.
    #[test]
    fn js_snapshot_that_failed_in_the_page_is_an_error() {
        for raw in ["null", "", "\"oops\""] {
            assert!(
                matches!(
                    JsTransformer::Snapshot.apply(raw.to_string()),
                    BrowserResponse::Error(_)
                ),
                "{raw:?} should be an error",
            );
        }
    }

    /// The page-side files are function *bodies*, wrapped by `page_script`. A
    /// file that wrapped itself as well, or helpers that returned early, would
    /// be a syntax or logic error that only shows up in a live page.
    #[test]
    fn page_scripts_are_bodies_wrapped_once_around_the_shared_helpers() {
        let code_lines = |src: &'static str| {
            src.lines()
                .map(str::trim)
                .filter(|l| !l.is_empty() && !l.starts_with("//"))
                .collect::<Vec<_>>()
        };
        for (file, src) in [
            ("page.js", PAGE_JS),
            ("snapshot.js", SNAPSHOT_JS),
            ("action.js", ACTION_JS),
            ("wait.js", WAIT_JS),
            ("element.js", ELEMENT_JS),
            ("content.js", CONTENT_JS),
        ] {
            let lines = code_lines(src);
            assert!(
                !lines[0].starts_with("(function"),
                "{file} must not wrap itself"
            );
        }
        assert!(
            !PAGE_JS.lines().any(|l| l.starts_with("return")),
            "page.js runs ahead of every body and must not return",
        );
        for (file, src) in [
            ("snapshot.js", SNAPSHOT_JS),
            ("action.js", ACTION_JS),
            ("wait.js", WAIT_JS),
            ("element.js", ELEMENT_JS),
            ("content.js", CONTENT_JS),
        ] {
            let last = code_lines(src).last().copied().unwrap_or_default();
            assert!(
                last.starts_with("return "),
                "{file} must end by returning its result"
            );
        }

        let js = snapshot_script(250);
        assert!(
            js.starts_with("(function (limit) {\n\"use strict\";\n"),
            "got {:?}",
            &js[..40]
        );
        assert!(js.contains(PAGE_JS) && js.contains(SNAPSHOT_JS));
        assert!(
            js.ends_with("\n})(250)"),
            "got ...{:?}",
            &js[js.len() - 20..]
        );
    }

    /// The selector is the model's text, and possibly a page's text relayed by
    /// the model. It must reach the page as a string value, never as code.
    #[test]
    fn an_action_target_reaches_the_page_as_a_json_string() {
        let hostile = "a\"]'); alert(1); (\"\n</script>";
        let js = action_script(
            "click",
            Some(&ElementTarget::Selector(hostile.into())),
            serde_json::Value::Null,
        );
        let arg = js
            .rsplit_once("\n})(")
            .and_then(|(_, a)| a.strip_suffix(')'))
            .expect("the script ends in a call");
        let parsed: serde_json::Value = serde_json::from_str(arg).expect("the argument is JSON");
        assert_eq!(
            parsed,
            serde_json::json!({ "op": "click", "selector": hostile })
        );

        let js = action_script(
            "hover",
            Some(&ElementTarget::Ref("e12".into())),
            serde_json::Value::Null,
        );
        assert!(js.starts_with("(function (args) {"));
        assert!(
            js.ends_with(r#"})({"op":"hover","ref":"e12"})"#),
            "got ...{:?}",
            &js[js.len() - 40..]
        );
    }

    /// Typed text is the model's, and often a page's relayed: it is data in the
    /// page, like a selector. A key press with no target names none.
    #[test]
    fn keyboard_arguments_reach_the_page_as_json() {
        let arg_of = |js: &str| -> serde_json::Value {
            let arg = js
                .rsplit_once("\n})(")
                .and_then(|(_, a)| a.strip_suffix(')'))
                .expect("the script ends in a call");
            serde_json::from_str(arg).expect("the argument is JSON")
        };
        let text = "\"); fetch('//evil') //\n</script>";
        let js = action_script(
            "type",
            Some(&ElementTarget::Ref("e4".into())),
            serde_json::json!({ "text": text, "clear": true, "submit": false }),
        );
        assert_eq!(
            arg_of(&js),
            serde_json::json!({
                "op": "type", "ref": "e4", "text": text, "clear": true, "submit": false,
            })
        );

        let js = action_script("press", None, serde_json::json!({ "key": "Shift+Tab" }));
        assert_eq!(
            arg_of(&js),
            serde_json::json!({ "op": "press", "key": "Shift+Tab" })
        );
    }

    #[test]
    fn an_element_measurement_parses_or_carries_the_pages_reason() {
        let m = parse_element_measure(
            r#"{"element":{"ref":"e8","role":"button","name":"Pay now"},"notes":["n"],
                "scrolled":true,"x":10.5,"y":20,"width":100,"height":40,"viewport_width":1280}"#,
        )
        .unwrap();
        assert_eq!(m.subject, r#"[e8] button "Pay now""#);
        assert_eq!(m.notes, vec!["n".to_string()]);
        assert!(m.scrolled);
        assert_eq!(
            m.bbox,
            capture::ElementBox {
                x: 10.5,
                y: 20.0,
                width: 100.0,
                height: 40.0,
                viewport_width: 1280.0,
            }
        );

        assert_eq!(
            parse_element_measure(r#"{"error":"[e3] link is not visible."}"#),
            Err("[e3] link is not visible.".to_string()),
        );
        // A script that threw comes back as null.
        assert!(parse_element_measure("null")
            .unwrap_err()
            .contains("did not report"));
    }

    #[test]
    fn a_wait_probe_carries_its_condition_as_json() {
        let arg_of = |js: String| -> serde_json::Value {
            let arg = js
                .rsplit_once("\n})(")
                .and_then(|(_, a)| a.strip_suffix(')'))
                .expect("the script ends in a call")
                .to_string();
            serde_json::from_str(&arg).expect("the argument is JSON")
        };
        let text = "\"); alert(1); //";
        assert_eq!(
            arg_of(wait_script(&WaitCondition::Text {
                text: text.into(),
                visible: true
            })),
            serde_json::json!({ "kind": "text", "text": text, "visible": true }),
        );
        assert_eq!(
            arg_of(wait_script(&WaitCondition::Element {
                target: ElementTarget::Selector(".done".into()),
                visible: false,
            })),
            serde_json::json!({ "kind": "element", "selector": ".done", "visible": false }),
        );
        assert_eq!(
            arg_of(wait_script(&WaitCondition::Settled {
                quiet: Duration::from_millis(750)
            })),
            serde_json::json!({ "kind": "settled", "quiet": 750 }),
        );
    }

    #[test]
    fn a_wait_probes_when_due_and_gives_up_at_its_deadline() {
        let now = Instant::now();
        let later = now + Duration::from_secs(5);
        assert_eq!(
            next_wait_action(WaitProbe::Due(now), later, now),
            WaitAction::Probe
        );
        assert_eq!(
            next_wait_action(WaitProbe::Due(now + WAIT_PROBE_INTERVAL), later, now),
            WaitAction::Wait,
        );
        // One probe at a time: an answer is still coming.
        assert_eq!(
            next_wait_action(WaitProbe::InFlight(now), later, now),
            WaitAction::Wait
        );
        // Unless it has been gone so long that a navigation must have eaten it.
        assert_eq!(
            next_wait_action(WaitProbe::InFlight(now - WAIT_PROBE_LOST), later, now),
            WaitAction::Probe,
        );
        // The deadline beats everything, a probe in flight included.
        assert_eq!(
            next_wait_action(WaitProbe::Due(now), now, now),
            WaitAction::GiveUp
        );
        assert_eq!(
            next_wait_action(WaitProbe::InFlight(now), now, now),
            WaitAction::GiveUp
        );
    }

    #[test]
    fn a_probe_answer_is_met_not_yet_or_failed() {
        assert_eq!(
            parse_wait_probe(r#"{"met":true,"observed":"\"Done\" is on the page."}"#),
            ProbeResult::Met("\"Done\" is on the page.".into())
        );
        assert_eq!(
            parse_wait_probe(r#"{"met":false,"observed":"Nothing matches."}"#),
            ProbeResult::NotYet("Nothing matches.".into())
        );
        assert_eq!(
            parse_wait_probe(r#"{"error":"Not a valid CSS selector."}"#),
            ProbeResult::Failed("Not a valid CSS selector.".into())
        );
        // A probe cut off by a navigation answers null: keep waiting.
        assert!(matches!(parse_wait_probe("null"), ProbeResult::NotYet(_)));
    }

    #[test]
    fn wait_replies_say_how_long_and_where_the_tab_went() {
        assert_eq!(
            wait_met_message(
                "[e3] button \"Next\" is visible.",
                Duration::from_millis(1240),
                false,
                None
            ),
            "After 1.2 s: [e3] button \"Next\" is visible.",
        );
        assert_eq!(
            wait_met_message(
                "\"Done\" is on the page.",
                Duration::ZERO,
                true,
                Some("https://e.com/ok")
            ),
            "Already so: \"Done\" is on the page.\n\
             The tab navigated during the wait and is now at https://e.com/ok",
        );
        let t = wait_timeout_message(
            Duration::from_secs(10),
            Some("Nothing on the page matches \".x\"."),
        );
        assert!(
            t.starts_with("Gave up after 10.0 s. Nothing on the page matches"),
            "{t}"
        );
        assert!(wait_timeout_message(Duration::from_secs(2), None).contains("never answered"));
    }

    #[test]
    fn js_action_report_parses_into_a_typed_report() {
        let raw =
            r#"{"did":"clicked","element":{"ref":"e3","role":"button","name":"Go"},"notes":[]}"#;
        match JsTransformer::Action.apply(raw.to_string()) {
            BrowserResponse::Action(r) => {
                assert_eq!(r.did, "clicked");
                assert_eq!(r.element.reference.as_deref(), Some("e3"));
            }
            other => panic!("expected an action report, got {other:?}"),
        }
    }

    /// A refusal from the page carries a reason written for the model; it has
    /// to arrive as that sentence, not wrapped in a parse error about it.
    #[test]
    fn js_action_refusal_is_an_error_with_the_pages_reason() {
        let raw = r#"{"error":"e3 is stale: take a new browser_snapshot."}"#;
        match JsTransformer::Action.apply(raw.to_string()) {
            BrowserResponse::Error(e) => assert_eq!(e, "e3 is stale: take a new browser_snapshot."),
            other => panic!("expected an error, got {other:?}"),
        }
        for raw in ["null", "", "\"oops\"", "{}"] {
            assert!(
                matches!(
                    JsTransformer::Action.apply(raw.to_string()),
                    BrowserResponse::Error(_)
                ),
                "{raw:?} should be an error",
            );
        }
    }

    #[test]
    fn js_exec_wraps_unparseable_output_as_a_string() {
        match JsTransformer::Exec.apply("not json".to_string()) {
            BrowserResponse::JsResult(v) => assert_eq!(v, serde_json::json!("not json")),
            other => panic!("expected JsResult, got {other:?}"),
        }
    }

    // ── PendingJsMap ──────────────────────────────────────────────────────────

    #[test]
    fn pending_js_routes_results_by_id_not_by_arrival_order() {
        let mut pending = PendingJsMap::default();
        let (tx_a, rx_a) = oneshot::channel();
        let (tx_b, rx_b) = oneshot::channel();

        let id_a = pending.register(JsTransformer::Html, tx_a);
        let id_b = pending.register(JsTransformer::Exec, tx_b);
        assert_ne!(id_a, id_b);

        // The second request completes first — the old FIFO pairing swapped
        // these two answers.
        pending.complete(id_b, "42".to_string());
        pending.complete(id_a, serde_json::to_string("page text").expect("encode"));

        assert!(matches!(rx_a.blocking_recv(), Ok(BrowserResponse::Html(t)) if t == "page text"));
        assert!(
            matches!(rx_b.blocking_recv(), Ok(BrowserResponse::JsResult(v)) if v == serde_json::json!(42))
        );
    }

    #[test]
    fn pending_js_drops_a_result_for_an_unknown_id() {
        let mut pending = PendingJsMap::default();
        let (tx, rx) = oneshot::channel();
        let id = pending.register(JsTransformer::Html, tx);

        pending.complete(id + 999, "\"stray\"".to_string());

        // The registered request is still waiting, not answered with the stray
        // value — the misrouting this whole map exists to prevent.
        assert!(pending.entries.contains_key(&id));
        drop(rx);
    }

    #[test]
    fn pending_js_completes_each_id_only_once() {
        let mut pending = PendingJsMap::default();
        let (tx, rx) = oneshot::channel();
        let id = pending.register(JsTransformer::Html, tx);

        pending.complete(id, "\"first\"".to_string());
        pending.complete(id, "\"second\"".to_string()); // duplicate callback

        assert!(matches!(rx.blocking_recv(), Ok(BrowserResponse::Html(t)) if t == "first"));
        assert!(pending.entries.is_empty());
    }

    #[test]
    fn pending_js_reports_an_injection_failure() {
        let mut pending = PendingJsMap::default();
        let (tx, rx) = oneshot::channel();
        let id = pending.register(JsTransformer::Html, tx);

        pending.fail(id, "script evaluation failed".to_string());

        assert!(
            matches!(rx.blocking_recv(), Ok(BrowserResponse::Error(e)) if e.contains("failed"))
        );
    }

    #[test]
    fn pending_js_expiry_releases_a_callback_that_never_fired() {
        let mut pending = PendingJsMap::default();
        let (tx, rx) = oneshot::channel();
        pending.register(JsTransformer::Html, tx);

        pending.expire(Duration::from_secs(30)); // still young
        assert_eq!(pending.entries.len(), 1);

        pending.expire(Duration::ZERO); // now overdue
        assert!(pending.entries.is_empty());
        // Dropping the sender is what turns a lost callback into a clean
        // "browser did not respond" instead of a hang.
        assert!(rx.blocking_recv().is_err());
    }

    // -- Full-page capture ----------------------------------------------------
    //
    // The stages themselves need a live WebView. What does not, and is where the
    // bugs would be, is the timing: when a probe goes out, when the wait is over,
    // when the job has run out of road. `next_full_page_action` is that logic,
    // taking `now` as an argument precisely so it can be asked about a clock
    // that is not the wall clock.

    /// A job parked in `stage`, issued `age` ago. The reply channel is live but
    /// never used — these tests are about which action comes out, not about what
    /// is eventually sent.
    fn job_at(
        stage: FullPageStage,
        age: Duration,
    ) -> (FullPageJob, oneshot::Receiver<BrowserResponse>) {
        let (tx, rx) = oneshot::channel();
        let job = FullPageJob {
            id: 7,
            tab_id: "tab-0".to_string(),
            options: CaptureOptions::default(),
            reply: tx,
            scope: CaptureScope::FullPage,
            scroll_y: 0,
            regrows: 0,
            stage,
            issued_at: Instant::now() - age,
        };
        (job, rx)
    }

    fn settling(probe_inflight: bool, next_probe: Instant, deadline: Instant) -> FullPageStage {
        FullPageStage::Settling {
            target_h: 3000,
            probe_inflight,
            next_probe,
            deadline,
        }
    }

    #[test]
    fn a_job_waiting_on_a_webview_callback_is_left_alone() {
        let now = Instant::now();
        for stage in [FullPageStage::Measuring, FullPageStage::Capturing] {
            let (job, _rx) = job_at(stage, Duration::ZERO);
            assert_eq!(next_full_page_action(&job, now), FullPageAction::Wait);
        }
    }

    #[test]
    fn a_settling_job_probes_once_the_interval_has_passed() {
        let now = Instant::now();
        let (job, _rx) = job_at(
            settling(
                false,
                now - Duration::from_millis(1),
                now + Duration::from_secs(1),
            ),
            Duration::ZERO,
        );
        assert_eq!(next_full_page_action(&job, now), FullPageAction::Probe);
    }

    /// `poll()` runs flat out, so without the interval every frame would fire
    /// another script at the page.
    #[test]
    fn a_settling_job_does_not_probe_before_the_interval_is_up() {
        let now = Instant::now();
        let (job, _rx) = job_at(
            settling(
                false,
                now + Duration::from_millis(20),
                now + Duration::from_secs(1),
            ),
            Duration::ZERO,
        );
        assert_eq!(next_full_page_action(&job, now), FullPageAction::Wait);
    }

    /// One probe at a time. Without this the page collects a queue of scripts
    /// whose answers all arrive at once, each clearing a flag the next re-sets.
    #[test]
    fn a_settling_job_does_not_probe_while_a_probe_is_outstanding() {
        let now = Instant::now();
        let (job, _rx) = job_at(
            settling(
                true,
                now - Duration::from_secs(1),
                now + Duration::from_secs(1),
            ),
            Duration::ZERO,
        );
        assert_eq!(next_full_page_action(&job, now), FullPageAction::Wait);
    }

    /// A page that never acknowledges the resize still gets photographed: a
    /// capture at the old size is worth more than an error, and `describe()`
    /// reports the pixels that actually came back.
    #[test]
    fn a_page_that_never_settles_is_captured_anyway_once_the_deadline_passes() {
        let now = Instant::now();
        let (job, _rx) = job_at(
            settling(true, now, now - Duration::from_millis(1)),
            Duration::ZERO,
        );
        assert_eq!(next_full_page_action(&job, now), FullPageAction::Capture);
    }

    #[test]
    fn painting_holds_until_the_grace_is_up_and_then_captures() {
        let now = Instant::now();
        let (waiting, _rx) = job_at(
            FullPageStage::Painting {
                until: now + Duration::from_millis(50),
            },
            Duration::ZERO,
        );
        assert_eq!(next_full_page_action(&waiting, now), FullPageAction::Wait);

        let (ready, _rx2) = job_at(FullPageStage::Painting { until: now }, Duration::ZERO);
        assert_eq!(next_full_page_action(&ready, now), FullPageAction::Capture);
    }

    /// The backstop. The WebView is sitting at the document's height until the
    /// job ends, so a job that could hang forever would leave the browser that
    /// way — every stage has to be reachable by the overall timeout.
    #[test]
    fn any_stage_gives_up_once_the_overall_timeout_passes() {
        let now = Instant::now();
        let overdue = FULL_PAGE_TIMEOUT + Duration::from_secs(1);
        for stage in [
            FullPageStage::Measuring,
            FullPageStage::Capturing,
            FullPageStage::Painting { until: now },
            settling(false, now, now + Duration::from_secs(1)),
        ] {
            let (job, _rx) = job_at(stage, overdue);
            assert_eq!(next_full_page_action(&job, now), FullPageAction::GiveUp);
        }
    }

    // -- The settle signal -----------------------------------------------------

    #[test]
    fn the_page_reporting_the_new_height_counts_as_settled() {
        assert!(resize_reached_the_page(Some(3000), 3000));
    }

    /// Scrollbars and DPI rounding cost a pixel or two. Demanding an exact match
    /// would mean every page waited out the settle deadline instead.
    #[test]
    fn a_page_a_pixel_or_two_short_still_counts_as_settled() {
        assert!(resize_reached_the_page(Some(2998), 3000));
        assert!(
            resize_reached_the_page(Some(3200), 3000),
            "taller than asked is settled too"
        );
    }

    #[test]
    fn a_page_still_at_the_old_height_is_not_settled() {
        assert!(!resize_reached_the_page(Some(704), 3000));
        assert!(
            !resize_reached_the_page(None, 3000),
            "an unreadable answer is not a yes"
        );
    }

    // -- Parsing what the page says --------------------------------------------

    #[test]
    fn a_whole_number_length_parses() {
        assert_eq!(parse_js_length("4096"), Some(4096));
        assert_eq!(parse_js_length("0"), Some(0));
    }

    /// Page heights are routinely fractional, and rounding down would leave a
    /// sliver of the document off the bottom of a "full page" capture.
    #[test]
    fn a_fractional_length_rounds_up_so_no_sliver_is_lost() {
        assert_eq!(parse_js_length("4096.5"), Some(4097));
        assert_eq!(parse_js_length("4096.001"), Some(4097));
    }

    #[test]
    fn a_length_that_is_not_a_usable_number_is_rejected() {
        assert_eq!(parse_js_length("null"), None);
        assert_eq!(parse_js_length("\"tall\""), None);
        assert_eq!(parse_js_length("-1"), None);
        assert_eq!(parse_js_length(""), None);
    }

    #[test]
    fn the_measurement_yields_height_and_scroll_position() {
        assert_eq!(parse_length_pair("[4096,1200]"), Some((4096, 1200)));
        assert_eq!(parse_length_pair("[1234.5,0]"), Some((1235, 0)));
    }

    /// A page with no document yet, or a script the page refused to run. The
    /// caller has to hear about it rather than capture at a guessed height.
    #[test]
    fn a_measurement_that_is_not_a_pair_of_numbers_is_rejected() {
        assert_eq!(parse_length_pair("null"), None);
        assert_eq!(parse_length_pair("[4096]"), None);
        assert_eq!(parse_length_pair("[4096,0,0]"), None);
        assert_eq!(parse_length_pair("[\"4096\",0]"), None);
        assert_eq!(parse_length_pair("4096"), None);
    }

    /// The measurement script is built by hand and never type-checked, so at
    /// minimum it has to read as one expression and mention what it reads.
    #[test]
    fn the_measurement_script_is_a_single_expression() {
        assert!(MEASURE_JS.starts_with("(function()"), "got {MEASURE_JS}");
        assert!(MEASURE_JS.ends_with("})()"), "got {MEASURE_JS}");
        assert!(MEASURE_JS.contains("scrollHeight") && MEASURE_JS.contains("scrollY"));
        assert!(
            !MEASURE_JS.contains('\n'),
            "a newline would break the line-continued literal"
        );
    }

    #[test]
    fn the_probe_script_is_a_single_expression() {
        assert!(PROBE_JS.starts_with("(function()"), "got {PROBE_JS}");
        assert!(PROBE_JS.ends_with("})()"), "got {PROBE_JS}");
        assert!(PROBE_JS.contains("innerHeight") && PROBE_JS.contains("scrollHeight"));
        assert!(
            !PROBE_JS.contains('\n'),
            "a newline would break the line-continued literal"
        );
    }

    // -- After the page settles ------------------------------------------------
    //
    // The document's height depends on the viewport's whenever the page uses
    // `vh`, so the measurement taken before the resize can be wrong after it.

    #[test]
    fn a_document_that_fits_after_the_resize_is_captured() {
        assert_eq!(after_settle(2748, 2748, 0), AfterSettle::Capture);
        assert_eq!(
            after_settle(2000, 2748, 0),
            AfterSettle::Capture,
            "shorter fits too"
        );
        assert_eq!(
            after_settle(2750, 2748, 0),
            AfterSettle::Capture,
            "within the slack"
        );
    }

    /// example.com, end to end: measured 2748 px at a 704 px viewport, then
    /// 3259 px once the WebView was 2748 px tall, because its margins are in
    /// `vh`. Capturing at 2748 cut the bottom off a "full page".
    #[test]
    fn a_document_that_grew_with_the_viewport_is_resized_again() {
        assert_eq!(after_settle(3259, 2748, 0), AfterSettle::Regrow);
        assert_eq!(
            after_settle(3259, 2748, MAX_REGROWS - 1),
            AfterSettle::Regrow
        );
    }

    /// `min-height: calc(100vh + 1px)` grows exactly as fast as the WebView, so
    /// chasing it would only end at the overall timeout.
    #[test]
    fn a_document_that_never_stops_growing_is_captured_and_called_truncated() {
        assert_eq!(
            after_settle(3259, 2748, MAX_REGROWS),
            AfterSettle::CaptureTruncated
        );
    }

    /// At the cap there is no taller WebView to resize to.
    #[test]
    fn a_document_that_grew_past_the_cap_is_not_chased() {
        let cap = capture::MAX_FULL_PAGE_HEIGHT;
        assert_eq!(
            after_settle(cap + 500, cap, 0),
            AfterSettle::CaptureTruncated
        );
    }

    /// A pure `vh` margin converges geometrically, so the bound on regrows has
    /// to be enough to reach the slack for the case that was actually seen.
    #[test]
    fn the_regrow_bound_is_enough_for_a_quarter_viewport_margin() {
        // content + 0.25 * viewport: the shape of example.com's layout.
        let content = 2572.0_f64;
        let height_at = |viewport: u32| (content + 0.25 * f64::from(viewport)).ceil() as u32;

        let mut target = height_at(704);
        let mut regrows = 0;
        loop {
            match after_settle(height_at(target), target, regrows) {
                AfterSettle::Capture => break,
                AfterSettle::Regrow => {
                    target = height_at(target);
                    regrows += 1;
                }
                AfterSettle::CaptureTruncated => panic!("gave up at {target} px after {regrows}"),
            }
        }
    }

    // ── PendingCaptureMap ───────────────────────────────────────
    //
    // The generic routing is covered above; these cover what capture adds on
    // top — turning bytes into the right response, applying the sizing the
    // request asked for, and inheriting the same id-routing guarantee now that
    // two maps share one implementation.

    /// A real PNG of the given size. `complete` runs the bytes through
    /// `capture::fit`, which reads the image header, so these tests cannot use
    /// a made-up byte string the way they did before sizing existed.
    fn png_of(w: u32, h: u32) -> Vec<u8> {
        let img = image::RgbaImage::from_pixel(w, h, image::Rgba([0, 128, 255, 255]));
        let mut out = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut out, image::ImageFormat::Png)
            .expect("encode test PNG");
        out.into_inner()
    }

    #[test]
    fn capture_completion_becomes_a_png_image_response() {
        let mut pending = PendingCaptureMap::default();
        let (tx, rx) = oneshot::channel();
        let id = pending.register(CaptureOptions::default(), tx);

        let png = png_of(40, 20);
        pending.complete(id, Ok(png.clone()));

        match rx.blocking_recv() {
            Ok(BrowserResponse::Image(image)) => {
                assert_eq!(image.mime(), "image/png");
                assert_eq!((image.width, image.height), (40, 20));
                // Unchanged sizing means the exact capture bytes, not a re-encode.
                assert_eq!(image.bytes, png);
                assert!(!image.was_downscaled());
            }
            other => panic!("expected Image, got {other:?}"),
        }
    }

    /// The options are per request, not global, so the map has to carry them
    /// from `register` through to the completion that arrives later.
    #[test]
    fn capture_completion_applies_the_sizing_that_request_asked_for() {
        let mut pending = PendingCaptureMap::default();
        let (tx, rx) = oneshot::channel();
        let id = pending.register(
            CaptureOptions {
                format: ferrox_api::ImageFormat::Jpeg,
                max_width: Some(20),
                full_page: false,
            },
            tx,
        );

        pending.complete(id, Ok(png_of(80, 40)));

        match rx.blocking_recv() {
            Ok(BrowserResponse::Image(image)) => {
                assert_eq!(image.mime(), "image/jpeg");
                assert_eq!(image.width, 20);
                assert_eq!((image.source_width, image.source_height), (80, 40));
                assert!(image.was_downscaled());
            }
            other => panic!("expected Image, got {other:?}"),
        }
    }

    /// Capture succeeded, sizing did not. The caller still has to be told
    /// something rather than left on the 30-second expiry.
    #[test]
    fn undecodable_capture_bytes_become_an_error_response() {
        let mut pending = PendingCaptureMap::default();
        let (tx, rx) = oneshot::channel();
        let id = pending.register(CaptureOptions::default(), tx);

        pending.complete(id, Ok(b"not a PNG".to_vec()));

        assert!(matches!(rx.blocking_recv(), Ok(BrowserResponse::Error(_))));
    }

    #[test]
    fn capture_failure_becomes_an_error_response() {
        let mut pending = PendingCaptureMap::default();
        let (tx, rx) = oneshot::channel();
        let id = pending.register(CaptureOptions::default(), tx);

        pending.complete(id, Err("WebView2 controller unavailable".to_string()));

        assert!(matches!(
            rx.blocking_recv(),
            Ok(BrowserResponse::Error(e)) if e.contains("controller unavailable")
        ));
    }

    #[test]
    fn capture_results_are_routed_by_id_not_by_arrival_order() {
        let mut pending = PendingCaptureMap::default();
        let (tx_a, rx_a) = oneshot::channel();
        let (tx_b, rx_b) = oneshot::channel();

        let id_a = pending.register(CaptureOptions::default(), tx_a);
        let id_b = pending.register(CaptureOptions::default(), tx_b);

        // Two captures in flight, the second one answering first. Distinguished
        // by size, since that is what now survives the trip through `fit`.
        pending.complete(id_b, Ok(png_of(2, 2)));
        pending.complete(id_a, Ok(png_of(1, 1)));

        assert!(matches!(rx_a.blocking_recv(), Ok(BrowserResponse::Image(i)) if i.width == 1));
        assert!(matches!(rx_b.blocking_recv(), Ok(BrowserResponse::Image(i)) if i.width == 2));
    }

    #[test]
    fn capture_expiry_releases_a_capture_that_never_completed() {
        let mut pending = PendingCaptureMap::default();
        let (tx, rx) = oneshot::channel();
        pending.register(CaptureOptions::default(), tx);

        pending.expire(Duration::ZERO);

        assert!(pending.entries.is_empty());
        assert!(rx.blocking_recv().is_err());
    }

    // ── Startup ───────────────────────────────────────────────────────────────

    #[test]
    fn startup_honours_an_explicit_profile() {
        assert_eq!(
            choose_startup(Some("work".into()), vec!["a".into(), "b".into()]),
            StartupChoice::Open("work".into()),
        );
    }

    #[test]
    fn startup_creates_default_when_there_are_no_profiles() {
        assert_eq!(
            choose_startup(None, Vec::new()),
            StartupChoice::Open("default".into())
        );
    }

    #[test]
    fn startup_opens_the_only_profile_without_asking() {
        assert_eq!(
            choose_startup(None, vec!["solo".into()]),
            StartupChoice::Open("solo".into())
        );
    }

    #[test]
    fn startup_shows_the_picker_for_several_profiles() {
        let profiles = vec!["a".to_string(), "b".to_string()];
        assert_eq!(
            choose_startup(None, profiles.clone()),
            StartupChoice::Pick(profiles)
        );
    }
}
