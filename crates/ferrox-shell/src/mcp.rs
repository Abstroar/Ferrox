//! MCP stdio server — lives inside ferrox-shell, runs on its own OS thread.
//!
//! Implements JSON-RPC 2.0 over stdio. The MCP stdio transport is one JSON
//! message per line, which is what Claude Desktop and Claude Code send; the
//! `Content-Length` header framing of LSP is accepted too, and each reply goes
//! out in the framing its request came in. See [`Framing`].
//!
//! Flow per request:
//!   stdin → read_message() → handle_message() → CommandSender::send().await
//!         → BrowserState::dispatch_audited() (main thread, about_to_wait)
//!         → oneshot response → write_message() → stdout

use ferrox_api::{
    BrowserCommand, BrowserResponse, CaptureOptions, CommandSender, ElementTarget, EventKind,
    EventQuery, ImageFormat, PageSnapshot, ScrollDirection, TextScope, WaitCondition,
};
use serde_json::{json, Value};
use std::sync::OnceLock;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

// ── Tool policy ───────────────────────────────────────────────────────────────

/// Which tools the open profile offers, from its `[mcp]` settings.
///
/// Enforced in two places, for two reasons. `tools/list` (and
/// `resources/list`) leave out what is not allowed, so a model is never shown a
/// tool it cannot use. `BrowserState::dispatch_audited` refuses what is not
/// allowed, so a model that calls a tool by name anyway is stopped — and the
/// refusal is in the audit log. The second is the one that matters; the first
/// is courtesy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ToolPolicy {
    allowed: Vec<String>,
    /// Tools the user is asked about before each use.
    confirm: Vec<String>,
    /// Which sites the model may use, and on which it asks first.
    pub(crate) sites: crate::sites::SitePolicy,
    /// Ask before an action that submits a form (`[mcp] confirm_submits`).
    pub(crate) confirm_submits: bool,
    /// What is wrong with the settings, if anything. Then nothing is allowed.
    pub(crate) error: Option<String>,
}

impl ToolPolicy {
    pub(crate) fn from_config(cfg: &ferrox_config::McpConfig) -> Self {
        let known = tool_names();
        let unknown: Vec<&str> = cfg
            .allow
            .iter()
            .flatten()
            .chain(&cfg.deny)
            .chain(&cfg.confirm)
            .map(String::as_str)
            .filter(|name| !known.iter().any(|k| k == name))
            .collect();
        if !unknown.is_empty() {
            // A misspelt deny would leave the tool open; fail closed instead.
            return Self {
                allowed: Vec::new(),
                confirm: Vec::new(),
                sites: Default::default(),
                confirm_submits: false,
                error: Some(format!(
                    "config.toml [mcp] names unknown tools ({}), so no MCP tools are \
                     offered until it is fixed",
                    unknown.join(", ")
                )),
            };
        }
        let allowed = known
            .into_iter()
            .filter(|name| cfg.allow.as_ref().is_none_or(|a| a.contains(name)))
            .filter(|name| !cfg.deny.contains(name))
            .collect();
        let sites = match crate::sites::SitePolicy::from_config(cfg) {
            Ok(sites) => sites,
            Err(e) => {
                return Self {
                    allowed: Vec::new(),
                    confirm: Vec::new(),
                    sites: Default::default(),
                    confirm_submits: false,
                    error: Some(format!(
                        "{e}, so no MCP tools are offered until it is fixed"
                    )),
                }
            }
        };
        Self {
            allowed,
            confirm: cfg.confirm.clone(),
            sites,
            confirm_submits: cfg.confirm_submits,
            error: None,
        }
    }

    /// Whether the user must approve each use of `tool`.
    pub(crate) fn confirms(&self, tool: &str) -> bool {
        self.confirm.iter().any(|t| t == tool)
    }

    pub(crate) fn permits(&self, tool: &str) -> bool {
        self.allowed.iter().any(|t| t == tool)
    }

    /// How many of the catalogue's tools are allowed, out of how many.
    pub(crate) fn counts(&self) -> (usize, usize) {
        (self.allowed.len(), tool_names().len())
    }
}

/// The open profile's policy. One process opens one profile, once, so this is
/// set once — by `BrowserState::new` — and read by the MCP thread.
pub(crate) static TOOL_POLICY: OnceLock<ToolPolicy> = OnceLock::new();

/// How long `tools/list` waits for a profile to be opened — the profile picker
/// may be showing — before answering with an error.
const POLICY_WAIT: Duration = Duration::from_secs(60);

async fn open_policy() -> Result<&'static ToolPolicy, (i64, String)> {
    let step = Duration::from_millis(50);
    let mut waited = Duration::ZERO;
    loop {
        if let Some(policy) = TOOL_POLICY.get() {
            return Ok(policy);
        }
        if waited >= POLICY_WAIT {
            return Err((
                -32603,
                "no profile is open yet: choose one in the ferrox window, then reconnect".into(),
            ));
        }
        tokio::time::sleep(step).await;
        waited += step;
    }
}

/// Every tool name in the catalogue.
fn tool_names() -> Vec<String> {
    catalogue()
        .as_array()
        .map(|tools| {
            tools
                .iter()
                .filter_map(|t| t["name"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

// ── Entry point ───────────────────────────────────────────────────────────────

/// Run the MCP server on the current thread until stdin closes.
/// Call from a dedicated OS thread: `rt.block_on(serve(sender))`.
pub async fn serve(sender: CommandSender) {
    tracing::info!("MCP server started (stdio)");
    serve_on(tokio::io::stdin(), tokio::io::stdout(), sender).await;
}

/// The server over any pair of streams — stdio in production, an in-memory
/// pipe in tests.
///
/// Every request runs as its own task and its reply is written when it is
/// ready, so a `browser_wait_for` holding for 30 seconds does not hold up a
/// screenshot asked for meanwhile. Replies go through one writer task, so two
/// never interleave on the wire. `notifications/cancelled` aborts the request
/// it names, and no reply is sent for it, as the protocol asks. When the input
/// ends every request still running is aborted: the client is gone, and its
/// tasks' senders must drop for the browser to see the bus close.
async fn serve_on<R, W>(input: R, output: W, sender: CommandSender)
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let mut reader = BufReader::new(input);
    let (reply_tx, mut reply_rx) = tokio::sync::mpsc::unbounded_channel::<(Value, Framing)>();
    let writer = tokio::spawn(async move {
        let mut output = output;
        while let Some((reply, framing)) = reply_rx.recv().await {
            if let Err(e) = write_message(&mut output, &reply, framing).await {
                tracing::warn!("MCP write error: {e}");
                break;
            }
        }
    });

    // Resources the client subscribed to, each with the framing to notify in.
    let subscribed: Subscriptions = Default::default();
    let notifier = tokio::spawn(notify_changes(
        sender.event_marks(),
        subscribed.clone(),
        reply_tx.clone(),
    ));

    // Requests in flight, by their JSON-RPC id as text, for cancellation.
    let mut running: std::collections::HashMap<String, tokio::task::AbortHandle> =
        std::collections::HashMap::new();
    loop {
        running.retain(|_, task| !task.is_finished());
        let (msg, framing) = match read_message(&mut reader).await {
            Ok(Some(message)) => message,
            Ok(None) => {
                tracing::info!("MCP: stdin closed — server stopping");
                break;
            }
            Err(e) => {
                tracing::warn!("MCP read error: {e}");
                break;
            }
        };
        if writer.is_finished() {
            break;
        }
        if msg["method"] == "notifications/cancelled" {
            let id = msg["params"]["requestId"].to_string();
            if let Some(task) = running.remove(&id) {
                task.abort();
                tracing::info!("MCP: request {id} cancelled by the client");
            }
            continue;
        }
        if let Some(reply) = subscription(&msg, framing, &subscribed) {
            let _ = reply_tx.send((reply, framing));
            continue;
        }
        let id = msg.get("id").filter(|v| !v.is_null()).map(Value::to_string);
        let (sender, replies) = (sender.clone(), reply_tx.clone());
        let task = tokio::spawn(async move {
            if let Some(reply) = handle_message(msg, &sender).await {
                let _ = replies.send((reply, framing));
            }
        });
        if let Some(id) = id {
            running.insert(id, task.abort_handle());
        }
    }
    for (_, task) in running.drain() {
        task.abort();
    }
    notifier.abort();
}

// ── Subscriptions ─────────────────────────────────────────────────────────────

/// The resources a client may subscribe to: each changes as the browser's
/// event log grows.
const SUBSCRIBABLE: [&str; 2] = ["browser://events", "browser://tabs"];

/// How long the notifier waits after a change before telling the client, so
/// a burst — a page load is three or four events — is one notification.
const NOTIFY_COALESCE: Duration = Duration::from_millis(200);

type Subscriptions = std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, Framing>>>;

/// Answer `resources/subscribe` and `resources/unsubscribe`; `None` for any
/// other message. Handled in the read loop rather than a task, because the
/// subscription must be in place before the next message is read.
fn subscription(msg: &Value, framing: Framing, subscribed: &Subscriptions) -> Option<Value> {
    let subscribe = match msg["method"].as_str()? {
        "resources/subscribe" => true,
        "resources/unsubscribe" => false,
        _ => return None,
    };
    let id = msg.get("id").filter(|v| !v.is_null())?.clone();
    let uri = msg["params"]["uri"].as_str().unwrap_or_default();
    if !SUBSCRIBABLE.contains(&uri) {
        return Some(json!({ "jsonrpc": "2.0", "id": id, "error": {
            "code": -32602,
            "message": format!(
                "{uri:?} cannot be subscribed to; these can: {}",
                SUBSCRIBABLE.join(", ")
            )
        }}));
    }
    if let Ok(mut subs) = subscribed.lock() {
        if subscribe {
            subs.insert(uri.to_string(), framing);
        } else {
            subs.remove(uri);
        }
    }
    tracing::info!(
        "MCP: {} {uri}",
        if subscribe {
            "subscribed to"
        } else {
            "unsubscribed from"
        }
    );
    Some(json!({ "jsonrpc": "2.0", "id": id, "result": {} }))
}

/// Tell the client when a resource it subscribed to has changed, until the
/// browser goes away. The client then reads it again; a notification carries
/// no content.
async fn notify_changes(
    mut marks: tokio::sync::watch::Receiver<ferrox_api::EventMark>,
    subscribed: Subscriptions,
    out: tokio::sync::mpsc::UnboundedSender<(Value, Framing)>,
) {
    let mut last = *marks.borrow_and_update();
    while marks.changed().await.is_ok() {
        tokio::time::sleep(NOTIFY_COALESCE).await;
        let mark = *marks.borrow_and_update();
        let subs = match subscribed.lock() {
            Ok(subs) => subs.clone(),
            Err(_) => return,
        };
        let changed = [
            ("browser://events", mark.latest != last.latest),
            ("browser://tabs", mark.tabs != last.tabs),
        ];
        for (uri, moved) in changed {
            if let (true, Some(framing)) = (moved, subs.get(uri)) {
                let note = json!({ "jsonrpc": "2.0",
                    "method": "notifications/resources/updated",
                    "params": { "uri": uri } });
                if out.send((note, *framing)).is_err() {
                    return;
                }
            }
        }
        last = mark;
    }
}

// ── Framing ───────────────────────────────────────────────────────────────────

/// How a message was delimited on stdin, so its reply can be delimited the same
/// way.
///
/// The MCP stdio transport is newline-delimited JSON: one message per line, no
/// headers. That is what every MCP client sends. ferrox was first written with
/// LSP's `Content-Length` header framing, which a line-delimited client cannot
/// talk to — the reader waited for a blank line that never came. Both are read,
/// told apart by the first non-blank line: a JSON message starts with `{` (or
/// `[`), a header never does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Framing {
    /// One JSON message per line — the MCP stdio transport.
    Line,
    /// `Content-Length: N`, a blank line, then N bytes of JSON — LSP style.
    Headers,
}

async fn read_message<R>(reader: &mut BufReader<R>) -> anyhow::Result<Option<(Value, Framing)>>
where
    R: tokio::io::AsyncRead + Unpin,
{
    // Skip blank lines between messages; the first line with content decides
    // the framing.
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line).await? == 0 {
            return Ok(None); // EOF
        }
        if !line.trim().is_empty() {
            break;
        }
    }

    let first = line.trim();
    if first.starts_with('{') || first.starts_with('[') {
        let val: Value = serde_json::from_str(first)?;
        tracing::debug!("MCP ← {first}");
        return Ok(Some((val, Framing::Line)));
    }

    // Headers until a blank line; the first one is already in `line`.
    let mut content_length: Option<usize> = None;
    loop {
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break; // blank line = end of headers
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse().ok();
            }
        }
        line.clear();
        if reader.read_line(&mut line).await? == 0 {
            return Ok(None); // EOF inside the headers
        }
    }

    let len = content_length.ok_or_else(|| anyhow::anyhow!("missing Content-Length"))?;
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body).await?;

    let val: Value = serde_json::from_slice(&body)?;
    tracing::debug!("MCP ← {}", serde_json::to_string(&val).unwrap_or_default());
    Ok(Some((val, Framing::Headers)))
}

async fn write_message<W: AsyncWriteExt + Unpin>(
    writer: &mut W,
    msg: &Value,
    framing: Framing,
) -> anyhow::Result<()> {
    // `to_string` escapes every newline inside strings, so the body is always
    // one line — which line framing requires.
    let body = serde_json::to_string(msg)?;
    tracing::debug!("MCP → {body}");
    let frame = match framing {
        Framing::Line => format!("{body}\n"),
        Framing::Headers => format!("Content-Length: {}\r\n\r\n{}", body.len(), body),
    };
    writer.write_all(frame.as_bytes()).await?;
    writer.flush().await?;
    Ok(())
}

// ── Dispatcher ────────────────────────────────────────────────────────────────

async fn handle_message(msg: Value, sender: &CommandSender) -> Option<Value> {
    // id is None for notifications — send no response
    let id = match msg.get("id") {
        Some(v) if !v.is_null() => v.clone(),
        _ => return None,
    };
    let method = msg["method"].as_str().unwrap_or("").to_string();
    let params = msg.get("params").cloned().unwrap_or(json!({}));

    let result: Result<Value, (i64, String)> = match method.as_str() {
        "initialize" => Ok(initialize()),
        "tools/list" => open_policy().await.map(tools_list),
        "tools/call" => tools_call(&params, sender).await,
        "resources/list" => open_policy().await.map(resources_list),
        "resources/read" => resources_read(&params, sender).await,
        "ping" => Ok(json!({})),
        other => Err((-32601, format!("method not found: {other}"))),
    };

    Some(match result {
        Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        Err((code, msg)) => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": msg }
        }),
    })
}

// ── initialize ────────────────────────────────────────────────────────────────

fn initialize() -> Value {
    json!({
        "protocolVersion": "2024-11-05",
        "capabilities": {
            "tools":     {},
            "resources": { "subscribe": true }
        },
        "serverInfo": { "name": "ferrox", "version": "0.1.0" }
    })
}

// ── tools/list ────────────────────────────────────────────────────────────────

/// The catalogue, less what the profile does not allow.
fn tools_list(policy: &ToolPolicy) -> Value {
    let tools: Vec<Value> = catalogue()
        .as_array()
        .into_iter()
        .flatten()
        .filter(|t| t["name"].as_str().is_some_and(|n| policy.permits(n)))
        .cloned()
        .collect();
    json!({ "tools": tools })
}

fn t(name: &str, desc: &str, schema: Value) -> Value {
    json!({ "name": name, "description": desc, "inputSchema": schema })
}

fn obj(props: Value, required: &[&str]) -> Value {
    json!({ "type": "object", "properties": props, "required": required })
}

fn catalogue() -> Value {
    #[cfg_attr(not(feature = "dev-tools"), allow(unused_mut))]
    let mut tools = browser_catalogue();
    #[cfg(feature = "dev-tools")]
    if let Some(all) = tools.as_array_mut() {
        all.extend(dev_catalogue());
    }
    tools
}

/// The tools every build offers.
fn browser_catalogue() -> Value {
    json!([
        t(
            "browser_navigate",
            "Navigate the active tab to a URL.",
            obj(
                json!({ "url": { "type": "string", "description": "Full URL to navigate to" } }),
                &["url"]
            )
        ),
        t(
            "browser_get_url",
            "Return the URL of the current page.",
            json!({ "type": "object", "properties": {} })
        ),
        t(
            "browser_get_page_text",
            "Return the readable text of the active tab: headings marked with #, list \
             items with -, blank lines between blocks. scope \"page\" (default) is \
             everything rendered; \"main\" is only the main content, as a reader mode \
             picks it, with navigation, headers, footers, sidebars and forms left out \
             - much shorter on most article and documentation pages. A PDF gives its text a \
             page at a time with page markers, ignoring scope; a long one says which \
             from_page to call with for more.",
            json!({ "type": "object", "properties": {
                "scope": { "type": "string", "enum": ["page", "main"],
                           "description": "\"page\" (default) or \"main\"" },
                "from_page": { "type": "integer", "minimum": 1,
                               "description": "For a PDF, the page to start from (default 1)" }
            } })
        ),
        t(
            "browser_get_page_html",
            "Return the full raw HTML of the current page.",
            json!({ "type": "object", "properties": {} })
        ),
        t(
            "browser_list_tabs",
            "List all open tabs with id, url, title, and active flag.",
            json!({ "type": "object", "properties": {} })
        ),
        t(
            "browser_new_tab",
            "Open a new browser tab, optionally navigating to a URL.",
            json!({ "type": "object", "properties": {
                "url": { "type": "string", "description": "Optional URL to load in the new tab" }
            }})
        ),
        t(
            "browser_close_tab",
            "Close a tab by its id (from browser_list_tabs).",
            obj(json!({ "tab_id": { "type": "string" } }), &["tab_id"])
        ),
        t(
            "browser_switch_tab",
            "Switch focus to a tab by its id.",
            obj(json!({ "tab_id": { "type": "string" } }), &["tab_id"])
        ),
        t(
            "browser_go_back",
            "Navigate backward in the active tab's history.",
            json!({ "type": "object", "properties": {} })
        ),
        t(
            "browser_go_forward",
            "Navigate forward in the active tab's history.",
            json!({ "type": "object", "properties": {} })
        ),
        t(
            "browser_reload",
            "Reload the current page.",
            json!({ "type": "object", "properties": {} })
        ),
        t(
            "browser_execute_js",
            "Execute JavaScript in the active tab and return the result as JSON.",
            obj(
                json!({ "code": { "type": "string", "description": "JavaScript expression or statements to execute" } }),
                &["code"]
            )
        ),
        t(
            "browser_scroll",
            "Scroll the current page in the given direction.",
            obj(
                json!({
                    "direction": {
                        "type": "string",
                        "enum": ["up", "down", "top", "bottom"],
                        "description": "Scroll direction"
                    },
                    "pixels": {
                        "type": "integer",
                        "description": "Pixels to scroll for up/down (default 200)"
                    }
                }),
                &["direction"]
            )
        ),
        t(
            "browser_find_text",
            "Highlight text on the current page using the browser's built-in find.",
            obj(json!({ "query": { "type": "string" } }), &["query"])
        ),
        t(
            "browser_get_history",
            "Return recent browser history entries.",
            json!({ "type": "object", "properties": {
                "limit": { "type": "integer", "description": "Max entries to return (default 50)" }
            }})
        ),
        t(
            "browser_get_bookmarks",
            "Return all saved bookmarks.",
            json!({ "type": "object", "properties": {} })
        ),
        t(
            "browser_add_bookmark",
            "Save a bookmark for the given URL.",
            obj(
                json!({
                    "url":   { "type": "string" },
                    "title": { "type": "string" }
                }),
                &["url", "title"]
            )
        ),
        t(
            "browser_screenshot",
            "Capture what the current page looks like and return it as an image. \
           Captures the visible viewport by default; set full_page to take in \
           the whole document at once, or give a ref or selector to capture just \
           that element, scrolled into view first and cropped to its box — the \
           cheapest way to look closely at one thing. Use this to check layout, read text that \
           is in images, or confirm an action had the effect you expected. A \
           large capture is scaled down to stay affordable, and the reply says \
           so when that happens.",
            json!({ "type": "object", "properties": {
                "format": {
                    "type": "string",
                    "enum": ["png", "jpeg"],
                    "description": "png (default) is lossless and best for reading \
                                    small text. jpeg is smaller only on image-heavy \
                                    pages; on a page of text it is usually larger."
                },
                "max_width": {
                    "type": "integer",
                    "description": "Shrink the image to at most this many pixels \
                                    wide. This is the knob that makes a capture \
                                    cheap: cost scales with pixel count, so halving \
                                    the width quarters it. Use it when the gist is \
                                    enough. Never enlarges."
                },
                "full_page": {
                    "type": "boolean",
                    "description": "Capture the whole scrollable document instead \
                                    of the viewport. Good for seeing a page's \
                                    overall structure in one image; bad for \
                                    reading it, because a tall capture is scaled \
                                    down hard to stay affordable and small text \
                                    will not survive. To read what is further \
                                    down, use browser_get_page_text, or scroll \
                                    and take an ordinary screenshot. Slower \
                                    than a viewport shot (one to two seconds on \
                                    a long page); only one can run at a time. \
                                    Very long documents are captured from \
                                    the top and the reply says how much was left \
                                    off. Not with ref or selector."
                },
                "ref": {
                    "type": "string",
                    "description": "Capture only this element: a ref from the \
                                    latest browser_snapshot, like e12. An element \
                                    taller or wider than the viewport is captured \
                                    from its top-left, and the reply says it was cut."
                },
                "selector": {
                    "type": "string",
                    "description": "Capture only the first element matching this \
                                    CSS selector, if there is no ref to use."
                }
            }})
        ),
        t(
            "browser_snapshot",
            "List what can be interacted with on the current page: links, buttons, \
           form fields, and anything else a user could click or type into, one \
           per line with its role, its visible name, and its current value or \
           state, plus the page's main headings for orientation. Each element \
           gets a ref like e12 that keeps naming the same element until the page \
           navigates, so a later snapshot can be compared with an earlier one, \
           and the ref is what browser_click, browser_hover, browser_type, \
           browser_select and browser_press_key take. Far cheaper \
           than reading the HTML, and says what a screenshot cannot: which \
           elements are real controls, and what they are called. Elements below \
           the fold are included and marked offscreen.",
            json!({ "type": "object", "properties": {
                "limit": {
                    "type": "integer",
                    "description": "Most interactive elements to list, in document \
                                    order (default 250, at most 1000). The reply \
                                    says how many there were in total."
                }
            }})
        ),
        t(
            "browser_click",
            "Click an element, named by a ref from browser_snapshot (preferred) or \
           by a CSS selector. Scrolls it into view first. Refuses, and says why, \
           when the element is gone, hidden, disabled, or covered by something \
           else such as a cookie banner or a dialog, rather than clicking \
           whatever is on top. The page reacts after this returns, so take a new \
           snapshot or screenshot to see what the click did. The click is \
           simulated in the page: handlers run and links and buttons work, but \
           a site that only trusts real input may ignore it.",
            target_schema()
        ),
        t(
            "browser_hover",
            "Move the pointer onto an element, named by a ref from \
           browser_snapshot (preferred) or by a CSS selector, without clicking. \
           For menus and tooltips that open on mouseover. Simulated in the \
           page, so it runs the page's hover handlers but does not apply CSS \
           :hover styles; a menu that is pure CSS will not open.",
            target_schema()
        ),
        t(
            "browser_type",
            "Type text into a text field, text area or editable region, named by \
           a ref from browser_snapshot (preferred) or by a CSS selector. Replaces \
           what is there unless clear is false. Types key by key, so \
           autocomplete and validation react as they would to a person, and the \
           page's framework sees the change. Set submit to press Enter afterwards, \
           which submits a form the way a person pressing Enter would. Refuses, \
           and says why, when the element is not a text field, or is gone, \
           hidden, disabled or read-only. The reply says if the field ended up \
           holding something other than what was typed, because the page limited \
           or reformatted it. For a dropdown use browser_select; for a checkbox, \
           browser_click.",
            with_target(
                json!({
                    "text": {
                        "type": "string",
                        "description": "What to type. A newline is the Enter key."
                    },
                    "clear": {
                        "type": "boolean",
                        "description": "Replace the current contents (default true). \
                                        False appends at the end."
                    },
                    "submit": {
                        "type": "boolean",
                        "description": "Press Enter after typing (default false)."
                    }
                }),
                &["text"]
            )
        ),
        t(
            "browser_select",
            "Choose options in a <select> dropdown or list, named by a ref from \
           browser_snapshot (preferred) or by a CSS selector. Each option is \
           matched by its value or by its visible text. Notifies the page as a \
           real choice would. A dropdown the page built itself from other \
           elements is not a <select>: open it with browser_click and click the \
           option instead; the error says so when that is the case.",
            with_target(
                json!({
                    "values": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "The options to choose, by value or visible \
                                        text. One for an ordinary dropdown; several only \
                                        for a list that allows multiple choices."
                    }
                }),
                &["values"]
            )
        ),
        t(
            "browser_press_key",
            "Press a key, like Enter, Escape, Tab, ArrowDown or a single \
           character, optionally with modifiers written as Control+, Shift+, \
           Alt+ or Meta+ (Shift+Tab). Goes to the element named by ref or \
           selector, which is focused first, or with neither to whatever has \
           focus. The page's key handlers run, and the browser's usual effect \
           follows unless the page cancels it: Enter submits a form or \
           activates a link or button, Tab moves focus, a character is inserted \
           into a text field. Other keys, such as Escape and the arrows, only \
           reach the page's handlers, which is what menus and dialogs listen \
           to. The reply says what the key did. Shortcuts like Control+C are \
           sent to the page but not performed by the browser.",
            with_target(
                json!({
                    "key": {
                        "type": "string",
                        "description": "The key, with any modifiers: Enter, Escape, \
                                        Tab, Shift+Tab, ArrowDown, a, Control+a."
                    }
                }),
                &["key"]
            )
        ),
        t(
            "browser_wait_for",
            "Wait until the page shows something, instead of snapshotting \
           repeatedly after a click or a submit. Give one of: a ref or CSS \
           selector, to wait for that element to become visible (or with state \
           gone, to be hidden or removed, as a spinner or a dialog is); text, to \
           wait for it to appear in the page (or with state gone, to leave it), \
           ignoring case; or neither, to wait for the page to finish loading, \
           stop changing for quiet_ms and finish its requests (held at most 5 s \
           for them, and the reply says if some were still going). Keeps waiting across a navigation, \
           so it can wait for the page a form submits to. Replies with what it \
           saw and how long it took, and whether the tab navigated meanwhile. \
           Times out with an error that says what the page showed instead.",
            json!({ "type": "object", "properties": {
                "ref": {
                    "type": "string",
                    "description": "A ref from the latest browser_snapshot, like e12."
                },
                "selector": {
                    "type": "string",
                    "description": "A CSS selector. Waits on any matching element."
                },
                "text": {
                    "type": "string",
                    "description": "Text to wait for in the page's visible text."
                },
                "state": {
                    "type": "string",
                    "enum": ["visible", "gone"],
                    "description": "visible (default) waits for the element or text \
                                    to be shown; gone waits for it to disappear."
                },
                "quiet_ms": {
                    "type": "integer",
                    "description": "With no element or text: how long the page must go \
                                    without changing (default 500)."
                },
                "timeout_ms": {
                    "type": "integer",
                    "description": "Longest to wait, in milliseconds (default 10000, \
                                    at most 30000)."
                }
            }})
        ),
        t(
            "browser_events",
            "What has happened in the browser, so you need not poll: tabs opened, \
           closed and switched to (by you, the user, or a page), loads started and \
           finished (with failures and their reason), same-page URL changes, and \
           downloads started and finished. Events are numbered; pass the reply's \
           `next` back as since to get only newer ones. With wait_ms, holds until \
           a matching event happens (at most 30000 ms) and replies with none if \
           nothing did - e.g. after a click, wait for navigation_finished, or for \
           download_finished after starting a download. Without since, returns the \
           most recent events, or with wait_ms, only ones from now on.",
            json!({ "type": "object", "properties": {
                "since": {
                    "type": "integer",
                    "description": "Only events numbered after this: the `next` of \
                                    your last call."
                },
                "types": {
                    "type": "array",
                    "items": { "type": "string", "enum": EventKind::NAMES },
                    "description": "Only these kinds of event (default all)."
                },
                "tab_id": {
                    "type": "string",
                    "description": "Only this tab's events. Downloads belong to no tab."
                },
                "wait_ms": {
                    "type": "integer",
                    "description": "If nothing matches yet, wait this long for \
                                    something that does (default 0, at most 30000)."
                },
                "limit": {
                    "type": "integer",
                    "description": "Most events returned, newest kept (default 50)."
                }
            }})
        ),
    ])
}

/// [`target_schema`] plus a tool's own properties, `required` naming which of
/// those must be given. The target itself is never listed as required — it is
/// one of two, which JSON Schema cannot say simply, and for a key press it is
/// optional.
fn with_target(props: Value, required: &[&str]) -> Value {
    let mut schema = target_schema();
    if let (Some(all), Some(own)) = (schema["properties"].as_object_mut(), props.as_object()) {
        all.extend(own.clone());
    }
    schema["required"] = json!(required);
    schema
}

/// The input schema shared by the tools that act on one element: exactly one
/// of `ref` and `selector`.
fn target_schema() -> Value {
    json!({ "type": "object", "properties": {
        "ref": {
            "type": "string",
            "description": "A ref from the latest browser_snapshot of this page, like e12."
        },
        "selector": {
            "type": "string",
            "description": "A CSS selector, if there is no ref to use. The first \
                            match in document order is used, and the reply says \
                            if there were others."
        }
    }})
}

// ── tools/call ────────────────────────────────────────────────────────────────

async fn tools_call(params: &Value, sender: &CommandSender) -> Result<Value, (i64, String)> {
    let name = params["name"]
        .as_str()
        .ok_or_else(|| (-32602i64, "missing tool name".to_string()))?;
    let args = params.get("arguments").cloned().unwrap_or(json!({}));

    let cmd = parse_command(name, &args)?;
    let resp = sender.send(cmd).await.map_err(|e| (-32000i64, e))?;

    Ok(match resp {
        // `isError` is the tool-level failure signal — a JSON-RPC error would
        // mean the *call* was malformed, which is a different thing.
        BrowserResponse::Error(e) => json!({
            "content":  [{ "type": "text", "text": e }],
            "isError":  true
        }),
        other => json!({ "content": content_blocks(other) }),
    })
}

/// Render a browser response as MCP content blocks.
///
/// Most responses are one text block. An image has to stay an image — flattening
/// it to a description would defeat the entire point of capturing pixels — so it
/// becomes a real `image` block, base64-encoded here, at the transport edge,
/// rather than anywhere the browser has to carry the inflated copy.
///
/// A capture also gets a one-line text block ahead of it. An `image` block has
/// nowhere to put metadata, so without this there is no way for the model to
/// learn that what it is looking at was scaled down — and a model measuring
/// something in an image it believes is 1:1 with the page will be wrong.
fn content_blocks(resp: BrowserResponse) -> Vec<Value> {
    match resp {
        BrowserResponse::Image(image) => vec![
            json!({ "type": "text", "text": image.describe() }),
            json!({
                "type":     "image",
                "data":     encode_base64(&image.bytes),
                "mimeType": image.mime(),
            }),
        ],
        other => vec![json!({ "type": "text", "text": response_text(other) })],
    }
}

/// Read the optional sizing arguments off a `browser_screenshot` call.
///
/// An unknown format is rejected rather than quietly defaulted: a model that
/// asked for `webp` and silently got PNG has no way to notice.
fn capture_options(args: &Value) -> Result<CaptureOptions, (i64, String)> {
    let format = match args["format"].as_str() {
        None => ImageFormat::default(),
        Some(f) => ImageFormat::parse(f)
            .ok_or_else(|| (-32602i64, format!("unknown image format: {f}")))?,
    };
    Ok(CaptureOptions {
        format,
        full_page: args["full_page"].as_bool().unwrap_or(false),
        // Clamped rather than rejected: the value can only shrink the result, so
        // an absurd one is harmless once it stops overflowing a u32.
        max_width: args["max_width"]
            .as_u64()
            .map(|n| n.min(u64::from(u32::MAX)) as u32),
    })
}

fn encode_base64(bytes: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn parse_command(name: &str, args: &Value) -> Result<BrowserCommand, (i64, String)> {
    let cmd = match name {
        "browser_navigate" => BrowserCommand::Navigate {
            url: req_str(args, "url")?,
        },
        "browser_get_url" => BrowserCommand::GetUrl,
        "browser_get_page_text" => BrowserCommand::GetPageText {
            scope: match args["scope"].as_str() {
                None => TextScope::default(),
                Some(s) => TextScope::parse(s).ok_or_else(|| {
                    (
                        -32602i64,
                        format!("unknown scope: {s} (expected \"page\" or \"main\")"),
                    )
                })?,
            },
            from_page: match &args["from_page"] {
                Value::Null => None,
                v => Some(
                    v.as_u64()
                        .and_then(|n| u32::try_from(n).ok())
                        .filter(|n| *n >= 1)
                        .ok_or_else(|| (-32602i64, "from_page must be 1 or more".to_string()))?,
                ),
            },
        },
        "browser_get_page_html" => BrowserCommand::GetPageHtml,
        "browser_list_tabs" => BrowserCommand::ListTabs,
        "browser_new_tab" => BrowserCommand::NewTab {
            url: args["url"].as_str().map(String::from),
        },
        "browser_close_tab" => BrowserCommand::CloseTab {
            tab_id: req_str(args, "tab_id")?,
        },
        "browser_switch_tab" => BrowserCommand::SwitchTab {
            tab_id: req_str(args, "tab_id")?,
        },
        "browser_go_back" => BrowserCommand::GoBack,
        "browser_go_forward" => BrowserCommand::GoForward,
        "browser_reload" => BrowserCommand::Reload,
        "browser_execute_js" => BrowserCommand::ExecuteJs {
            code: req_str(args, "code")?,
        },
        "browser_scroll" => {
            let dir = match args["direction"].as_str().unwrap_or("down") {
                "up" => ScrollDirection::Up,
                "down" => ScrollDirection::Down,
                "top" => ScrollDirection::Top,
                "bottom" => ScrollDirection::Bottom,
                other => return Err((-32602, format!("unknown direction: {other}"))),
            };
            BrowserCommand::Scroll {
                direction: dir,
                pixels: args["pixels"].as_u64().map(|n| n as u32),
            }
        }
        "browser_find_text" => BrowserCommand::FindText {
            query: req_str(args, "query")?,
        },
        "browser_get_history" => BrowserCommand::GetHistory {
            limit: args["limit"].as_u64().map(|n| n as usize),
        },
        "browser_get_bookmarks" => BrowserCommand::GetBookmarks,
        "browser_add_bookmark" => BrowserCommand::AddBookmark {
            url: req_str(args, "url")?,
            title: req_str(args, "title")?,
        },
        "browser_screenshot" => {
            let options = capture_options(args)?;
            match optional_target(args)? {
                None => BrowserCommand::Screenshot { options },
                Some(_) if options.full_page => return Err((
                    -32602,
                    "full_page captures the whole document; leave it out to capture one element"
                        .into(),
                )),
                Some(target) => BrowserCommand::ScreenshotElement { target, options },
            }
        }
        // Clamped rather than rejected, like `max_width`: an oversized limit
        // only means "all of them", and zero would be a request for nothing.
        "browser_snapshot" => BrowserCommand::Snapshot {
            limit: args["limit"]
                .as_u64()
                .map_or(PageSnapshot::DEFAULT_LIMIT, |n| {
                    usize::try_from(n)
                        .unwrap_or(usize::MAX)
                        .clamp(1, PageSnapshot::MAX_LIMIT)
                }),
        },
        "browser_click" => BrowserCommand::Click {
            target: element_target(args)?,
        },
        "browser_hover" => BrowserCommand::Hover {
            target: element_target(args)?,
        },
        "browser_type" => BrowserCommand::Type {
            target: element_target(args)?,
            text: req_str(args, "text")?,
            clear: opt_bool(args, "clear")?.unwrap_or(true),
            submit: opt_bool(args, "submit")?.unwrap_or(false),
        },
        "browser_select" => BrowserCommand::Select {
            target: element_target(args)?,
            values: option_values(args)?,
        },
        "browser_wait_for" => wait_command(args)?,
        "browser_events" => events_command(args)?,
        "browser_press_key" => BrowserCommand::PressKey {
            target: optional_target(args)?,
            key: match args["key"].as_str() {
                // A lone space is the space bar, not an empty argument.
                Some(k) if k == " " || !k.trim().is_empty() => k.to_string(),
                _ => return Err((-32602, "missing required argument: key".into())),
            },
        },
        #[cfg(feature = "dev-tools")]
        dev if dev.starts_with("dev_") => dev_command(dev, args)?,
        other => return Err((-32602, format!("unknown tool: {other}"))),
    };
    Ok(cmd)
}

// ── Development tools ─────────────────────────────────────────────────────────

/// The `dev_` tools, in a build with the `dev-tools` feature: see
/// `devtools.rs`.
#[cfg(feature = "dev-tools")]
fn dev_catalogue() -> Vec<Value> {
    let target = json!({
        "id": { "type": "string", "description": "An element's id from dev_chrome_elements." },
        "name": {
            "type": "string",
            "description": "An element's name from dev_chrome_elements (case is ignored)."
        },
        "nth": {
            "type": "integer",
            "description": "Which of several with the same name, from 0 (default 0)."
        }
    });
    let mut type_props = target.clone();
    if let Some(p) = type_props.as_object_mut() {
        p.insert(
            "text".into(),
            json!({ "type": "string", "description": "Text to type." }),
        );
        p.insert(
            "submit".into(),
            json!({ "type": "boolean", "description": "Press Enter afterwards (default false)." }),
        );
    }
    vec![
        t(
            "dev_window_screenshot",
            "Development build only. The whole ferrox window as the user sees it: \
             the chrome (toolbar, tabs, sidebar, bars) and the page, in physical pixels.",
            json!({ "type": "object", "properties": {} }),
        ),
        t(
            "dev_chrome_layout",
            "Development build only. Where each part of the chrome sits (component, \
             the window edge it is against, its rectangle) and the page's rectangle, \
             in logical pixels.",
            json!({ "type": "object", "properties": {} }),
        ),
        t(
            "dev_chrome_elements",
            "Development build only. The chrome's widgets from its accessibility tree: \
             id, role, name, value, rectangle in logical pixels, and whether each can \
             be clicked or focused. filter keeps those whose name, role or value \
             contains it.",
            json!({ "type": "object", "properties": {
                "filter": { "type": "string", "description": "Text to look for (case is ignored)." }
            }}),
        ),
        t(
            "dev_chrome_click",
            "Development build only. Press a widget in the chrome, by id or name. \
             The approval bar cannot be pressed.",
            json!({ "type": "object", "properties": target }),
        ),
        t(
            "dev_chrome_type",
            "Development build only. Focus a text field in the chrome (the address \
             bar, the find bar, the AI prompt) and replace its text; submit presses Enter.",
            obj(type_props, &["text"]),
        ),
        t(
            "dev_set_setting",
            "Development build only. Change one profile setting for this session, \
             not saved: key is its dotted path in config.toml (theme.background), \
             value is JSON or plain text. [mcp] settings cannot be changed.",
            obj(
                json!({
                    "key": { "type": "string", "description": "e.g. theme.background" },
                    "value": { "type": "string", "description": "e.g. #202124, or 7, or true" }
                }),
                &["key", "value"],
            ),
        ),
        t(
            "dev_perf",
            "Development build only. Recent frame times, and the memory of the ferrox \
             process itself (not its WebView2 processes).",
            json!({ "type": "object", "properties": {} }),
        ),
    ]
}

#[cfg(feature = "dev-tools")]
fn dev_command(name: &str, args: &Value) -> Result<BrowserCommand, (i64, String)> {
    use ferrox_api::{DevCommand as D, DevTarget};
    let target = || -> Result<DevTarget, (i64, String)> {
        let id = match args["id"].as_str() {
            Some(id) => Some(
                u64::from_str_radix(id.trim_start_matches('#'), 16)
                    .map_err(|_| (-32602i64, format!("not an element id: {id}")))?,
            ),
            None => None,
        };
        let name = args["name"].as_str().map(String::from);
        if id.is_none() && name.is_none() {
            return Err((-32602, "give the element's id or name".into()));
        }
        Ok(DevTarget {
            id,
            name,
            nth: args["nth"].as_u64().unwrap_or(0) as usize,
        })
    };
    let cmd = match name {
        "dev_window_screenshot" => D::WindowScreenshot,
        "dev_chrome_layout" => D::Layout,
        "dev_chrome_elements" => D::Elements {
            filter: args["filter"].as_str().map(String::from),
        },
        "dev_chrome_click" => D::Click { target: target()? },
        "dev_chrome_type" => D::Type {
            target: target()?,
            text: req_str(args, "text")?,
            submit: args["submit"].as_bool().unwrap_or(false),
        },
        "dev_set_setting" => D::Set {
            key: req_str(args, "key")?,
            value: req_str(args, "value")?,
        },
        "dev_perf" => D::Perf,
        other => return Err((-32602, format!("unknown tool: {other}"))),
    };
    Ok(BrowserCommand::Dev(cmd))
}

/// Read which element an action is aimed at: a `ref` or a `selector`, not both.
///
/// Both at once is rejected rather than one quietly preferred — if they
/// disagree, the model believes it aimed at something it did not. A ref is
/// accepted as it is printed in a snapshot, brackets and all.
fn element_target(args: &Value) -> Result<ElementTarget, (i64, String)> {
    let non_empty = |key| args[key].as_str().map(str::trim).filter(|s| !s.is_empty());
    match (non_empty("ref"), non_empty("selector")) {
        (Some(r), None) => Ok(ElementTarget::Ref(
            r.trim_start_matches('[').trim_end_matches(']').to_string(),
        )),
        (None, Some(s)) => Ok(ElementTarget::Selector(s.to_string())),
        (Some(_), Some(_)) => Err((-32602, "pass either ref or selector, not both".into())),
        (None, None) => Err((
            -32602,
            "missing ref (from browser_snapshot) or selector".into(),
        )),
    }
}

/// Read `browser_events`' arguments. An unknown event type is rejected: a
/// misspelt filter would otherwise wait the whole time for nothing.
fn events_command(args: &Value) -> Result<BrowserCommand, (i64, String)> {
    let mut types = Vec::new();
    if let Some(list) = args.get("types").filter(|v| !v.is_null()) {
        let list = list
            .as_array()
            .ok_or_else(|| (-32602i64, "types must be a list of event types".to_string()))?;
        for t in list {
            match t.as_str() {
                Some(name) if EventKind::NAMES.contains(&name) => types.push(name.to_string()),
                _ => {
                    return Err((
                        -32602,
                        format!(
                            "unknown event type {t}; known: {}",
                            EventKind::NAMES.join(", ")
                        ),
                    ))
                }
            }
        }
    }
    let millis = |key: &str| args[key].as_f64().unwrap_or(0.0) / 1000.0;
    Ok(BrowserCommand::Events {
        query: EventQuery {
            since: args["since"].as_u64(),
            types,
            tab_id: args["tab_id"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            limit: args["limit"].as_u64().map_or(0, |n| n as usize),
            wait: crate::events::wait_from_secs(millis("wait_ms")),
        },
    })
}

/// Read `browser_wait_for`'s arguments. An element, text, or neither (settle);
/// arguments that belong to a different kind of wait are rejected rather than
/// ignored, since the model that sent them expected them to mean something.
fn wait_command(args: &Value) -> Result<BrowserCommand, (i64, String)> {
    let visible = match args["state"].as_str() {
        None | Some("visible") => true,
        Some("gone") => false,
        Some(other) => {
            return Err((
                -32602,
                format!("state must be visible or gone, not {other}"),
            ))
        }
    };
    let target = optional_target(args)?;
    let text = args["text"].as_str().filter(|t| !t.trim().is_empty());
    let has_state = !args["state"].is_null();
    let has_quiet = !args["quiet_ms"].is_null();

    let condition = match (target, text) {
        (Some(_), Some(_)) => {
            return Err((-32602, "wait for an element or for text, not both".into()));
        }
        (Some(target), None) => WaitCondition::Element { target, visible },
        (None, Some(text)) => WaitCondition::Text {
            text: text.to_string(),
            visible,
        },
        (None, None) if has_state => {
            return Err((
                -32602,
                "state needs a ref, selector or text to apply to".into(),
            ));
        }
        (None, None) => WaitCondition::Settled {
            quiet: clamp_ms(args, "quiet_ms", WaitCondition::DEFAULT_QUIET, 50, 5_000)?,
        },
    };
    if has_quiet && !matches!(condition, WaitCondition::Settled { .. }) {
        return Err((
            -32602,
            "quiet_ms applies only when waiting for the page to settle".into(),
        ));
    }
    let timeout = clamp_ms(
        args,
        "timeout_ms",
        WaitCondition::DEFAULT_TIMEOUT,
        100,
        WaitCondition::MAX_TIMEOUT.as_millis() as u64,
    )?;
    Ok(BrowserCommand::WaitFor { condition, timeout })
}

/// An optional millisecond count, clamped into `lo..=hi` — out of range is
/// taken as "as much (or little) as allowed", like `max_width` — and rejected
/// only when it is not a number at all.
fn clamp_ms(
    args: &Value,
    key: &str,
    default: std::time::Duration,
    lo: u64,
    hi: u64,
) -> Result<std::time::Duration, (i64, String)> {
    match &args[key] {
        Value::Null => Ok(default),
        v => v
            .as_u64()
            .or_else(|| v.as_i64().map(|n| n.max(0) as u64))
            .map(|n| std::time::Duration::from_millis(n.clamp(lo, hi)))
            .ok_or_else(|| {
                (
                    -32602,
                    format!("{key} must be a whole number of milliseconds"),
                )
            }),
    }
}

/// A target that may be absent — for a key press, which otherwise goes to
/// whatever has focus. Both at once is still an error.
fn optional_target(args: &Value) -> Result<Option<ElementTarget>, (i64, String)> {
    let given = |key: &str| args[key].as_str().is_some_and(|s| !s.trim().is_empty());
    if given("ref") || given("selector") {
        element_target(args).map(Some)
    } else {
        Ok(None)
    }
}

/// An optional boolean. A wrong type is an error rather than the default, since
/// `"false"` quietly read as true would do the opposite of what was asked.
fn opt_bool(args: &Value, key: &str) -> Result<Option<bool>, (i64, String)> {
    match &args[key] {
        Value::Null => Ok(None),
        Value::Bool(b) => Ok(Some(*b)),
        _ => Err((-32602, format!("{key} must be true or false"))),
    }
}

/// The options to select: an array of strings, or one string, which a model
/// choosing a single option will often send.
fn option_values(args: &Value) -> Result<Vec<String>, (i64, String)> {
    let values: Vec<String> = match &args["values"] {
        Value::String(s) => vec![s.clone()],
        Value::Array(a) => a
            .iter()
            .map(|v| v.as_str().map(String::from))
            .collect::<Option<_>>()
            .ok_or_else(|| (-32602i64, "values must be strings".to_string()))?,
        Value::Null => return Err((-32602, "missing required argument: values".into())),
        _ => return Err((-32602, "values must be an array of strings".into())),
    };
    if values.is_empty() {
        return Err((-32602, "values is empty: name at least one option".into()));
    }
    Ok(values)
}

fn response_text(resp: BrowserResponse) -> String {
    match resp {
        BrowserResponse::Ok => "OK".to_string(),
        BrowserResponse::Url(u) => u,
        BrowserResponse::Text(t) => t,
        BrowserResponse::Html(h) => h,
        BrowserResponse::TabId(id) => id,
        BrowserResponse::Error(e) => e,
        BrowserResponse::Tabs(v) => serde_json::to_string(&v).unwrap_or_default(),
        BrowserResponse::History(v) => serde_json::to_string(&v).unwrap_or_default(),
        BrowserResponse::Bookmarks(v) => serde_json::to_string(&v).unwrap_or_default(),
        BrowserResponse::JsResult(v) => v.to_string(),
        BrowserResponse::Snapshot(s) => s.render(),
        BrowserResponse::Action(a) => a.render(),
        BrowserResponse::Events(b) => serde_json::to_string(&b).unwrap_or_default(),
        // Only reached where a text block is structurally required — a resource
        // read, which serves JSON. `content_block` handles the tool path and
        // keeps the pixels; here, saying what was dropped beats emitting a
        // megabyte of base64 into a field the client will parse as JSON.
        BrowserResponse::Image(image) => format!(
            "[{}, {} bytes — use the browser_screenshot tool to view it]",
            image.mime(),
            image.bytes.len(),
        ),
    }
}

// ── resources ─────────────────────────────────────────────────────────────────

/// The resources, less any that read through a tool the profile does not
/// allow. Reading one is the same command as the tool, and is refused the same.
fn resources_list(policy: &ToolPolicy) -> Value {
    let needs: [(&str, &[&str]); 4] = [
        (
            "browser://current-page",
            &["browser_get_url", "browser_get_page_text"],
        ),
        ("browser://tabs", &["browser_list_tabs"]),
        ("browser://bookmarks", &["browser_get_bookmarks"]),
        ("browser://events", &["browser_events"]),
    ];
    let mut all = all_resources();
    if let Some(list) = all["resources"].as_array_mut() {
        list.retain(|r| {
            let uri = r["uri"].as_str().unwrap_or_default();
            needs
                .iter()
                .find(|(u, _)| *u == uri)
                .is_some_and(|(_, tools)| tools.iter().all(|t| policy.permits(t)))
        });
    }
    all
}

fn all_resources() -> Value {
    json!({ "resources": [
        { "uri": "browser://current-page", "name": "Current Page",
          "description": "URL and text content of the active tab",
          "mimeType": "application/json" },
        { "uri": "browser://tabs",       "name": "Open Tabs",
          "description": "Snapshot of all open tabs",
          "mimeType": "application/json" },
        { "uri": "browser://bookmarks",  "name": "Bookmarks",
          "description": "All saved bookmarks",
          "mimeType": "application/json" },
        { "uri": "browser://events",     "name": "Browser Events",
          "description": "The 50 most recent browser events: tabs, loads, downloads. \
                          Subscribe to be told when there are new ones.",
          "mimeType": "application/json" },
    ]})
}

async fn resources_read(params: &Value, sender: &CommandSender) -> Result<Value, (i64, String)> {
    let uri = params["uri"]
        .as_str()
        .ok_or_else(|| (-32602i64, "missing uri".to_string()))?;

    let text = match uri {
        "browser://current-page" => {
            let url = send_text(sender, BrowserCommand::GetUrl).await?;
            let text = send_text(
                sender,
                BrowserCommand::GetPageText {
                    scope: TextScope::Page,
                    from_page: None,
                },
            )
            .await?;
            json!({ "url": url, "text": text }).to_string()
        }
        "browser://tabs" => send_text(sender, BrowserCommand::ListTabs).await?,
        "browser://bookmarks" => send_text(sender, BrowserCommand::GetBookmarks).await?,
        "browser://events" => {
            send_text(
                sender,
                BrowserCommand::Events {
                    query: EventQuery::default(),
                },
            )
            .await?
        }
        _ => return Err((-32002, format!("unknown resource: {uri}"))),
    };

    Ok(json!({ "contents": [{ "uri": uri, "mimeType": "application/json", "text": text }] }))
}

async fn send_text(sender: &CommandSender, cmd: BrowserCommand) -> Result<String, (i64, String)> {
    let r = sender.send(cmd).await.map_err(|e| (-32000i64, e))?;
    Ok(response_text(r))
}

// ── Helpers ───────────────────────────────────────────────────────────────────

fn req_str(args: &Value, key: &str) -> Result<String, (i64, String)> {
    args[key]
        .as_str()
        .map(String::from)
        .ok_or_else(|| (-32602i64, format!("missing required argument: {key}")))
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    /// Adding a `BrowserCommand` variant without a `catalogue()` entry is how
    /// `TakeScreenshot` ended up unreachable and eventually deleted. This is the
    /// half of that pairing a test can actually check: everything the catalogue
    /// advertises must parse into a command.
    #[test]
    fn every_advertised_tool_parses_into_a_command() {
        // Minimal valid arguments per tool, so `parse_command` sees required
        // fields and the assertion is about reachability, not validation.
        let args_for = |name: &str| match name {
            "browser_navigate" => json!({ "url": "https://example.com" }),
            "browser_close_tab" | "browser_switch_tab" => json!({ "tab_id": "tab-0" }),
            "browser_execute_js" => json!({ "code": "1" }),
            "browser_scroll" => json!({ "direction": "down" }),
            "browser_find_text" => json!({ "query": "x" }),
            "browser_add_bookmark" => json!({ "url": "https://e.com", "title": "E" }),
            "browser_click" | "browser_hover" => json!({ "ref": "e1" }),
            "browser_type" => json!({ "ref": "e1", "text": "x" }),
            "browser_select" => json!({ "ref": "e1", "values": ["x"] }),
            "browser_press_key" => json!({ "key": "Enter" }),
            "browser_wait_for" => json!({ "text": "Done" }),
            "dev_chrome_click" => json!({ "name": "Go" }),
            "dev_chrome_type" => json!({ "name": "Search", "text": "x" }),
            "dev_set_setting" => json!({ "key": "theme.background", "value": "#000" }),
            _ => json!({}),
        };

        let tools = catalogue();
        let tools = tools.as_array().expect("catalogue is an array");
        assert!(!tools.is_empty());

        for tool in tools {
            let name = tool["name"].as_str().expect("tool has a name");
            let cmd = parse_command(name, &args_for(name)).unwrap_or_else(|e| {
                panic!("{name} is advertised by tools/list but parse_command rejects it: {e:?}")
            });
            // The audit log names a command by the tool that made it.
            assert_eq!(crate::audit::tool_name(&cmd), name);
        }
    }

    #[test]
    fn the_catalogue_advertises_screenshots() {
        let tools = catalogue();
        let names: Vec<&str> = tools
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert!(names.contains(&"browser_screenshot"), "got {names:?}");
    }

    /// A capture with known bytes and a known scale, so the assertions below
    /// are about the encoding rather than about image processing.
    fn sample_capture(width: u32, source_width: u32) -> ferrox_api::CapturedImage {
        ferrox_api::CapturedImage {
            subject: None,
            notes: Vec::new(),
            format: ImageFormat::Png,
            // The PNG signature, so the encoding is exercised on bytes that are
            // not valid UTF-8 — the case a text block could not carry at all.
            bytes: vec![0x89u8, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A],
            width,
            height: 100,
            source_width,
            source_height: 100,
            scope: ferrox_api::CaptureScope::Viewport,
        }
    }

    #[test]
    fn an_image_response_becomes_an_image_block_not_text() {
        let image = sample_capture(200, 200);
        let blocks = content_blocks(BrowserResponse::Image(image.clone()));

        let img = blocks
            .iter()
            .find(|b| b["type"] == "image")
            .expect("an image block");
        assert_eq!(img["mimeType"], "image/png");
        assert_eq!(img["data"], "iVBORw0KGgo=");

        // Round-trips: what the client decodes is byte-for-byte what we captured.
        use base64::Engine as _;
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(img["data"].as_str().unwrap())
            .expect("valid base64");
        assert_eq!(decoded, image.bytes);
    }

    /// The caption is the only channel for the scale factor, so a downscaled
    /// capture must not arrive as pixels alone.
    #[test]
    fn a_capture_is_captioned_with_its_dimensions() {
        let blocks = content_blocks(BrowserResponse::Image(sample_capture(100, 400)));

        assert_eq!(
            blocks.len(),
            2,
            "expected a caption and an image, got {blocks:?}"
        );
        assert_eq!(blocks[0]["type"], "text", "the caption comes first");
        assert_eq!(blocks[1]["type"], "image");

        let caption = blocks[0]["text"].as_str().unwrap();
        assert!(caption.contains("100"), "got {caption}");
        assert!(caption.contains("400"), "got {caption}");
    }

    #[test]
    fn a_text_response_still_becomes_a_text_block() {
        let blocks = content_blocks(BrowserResponse::Url("https://example.com".into()));
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0]["type"], "text");
        assert_eq!(blocks[0]["text"], "https://example.com");
    }

    #[test]
    fn an_image_in_a_text_only_context_describes_itself_rather_than_inlining() {
        // `resources/read` serves JSON and has nowhere to put an image block.
        // Better to say what was withheld than to inline a megabyte of base64.
        let text = response_text(BrowserResponse::Image(ferrox_api::CapturedImage {
            subject: None,
            notes: Vec::new(),
            bytes: vec![0; 2048],
            ..sample_capture(200, 200)
        }));
        assert!(text.contains("image/png"), "got {text}");
        assert!(text.contains("2048"), "got {text}");
    }

    // ── Screenshot arguments ──────────────────────────────────

    #[test]
    fn a_bare_screenshot_call_asks_for_a_full_size_png() {
        match parse_command("browser_screenshot", &json!({})) {
            Ok(BrowserCommand::Screenshot { options }) => {
                assert_eq!(options, CaptureOptions::default());
            }
            other => panic!("expected a Screenshot command, got {other:?}"),
        }
    }

    #[test]
    fn screenshot_sizing_arguments_reach_the_command() {
        match parse_command(
            "browser_screenshot",
            &json!({ "format": "jpg", "max_width": 640 }),
        ) {
            Ok(BrowserCommand::Screenshot { options }) => {
                assert_eq!(options.format, ImageFormat::Jpeg);
                assert_eq!(options.max_width, Some(640));
            }
            other => panic!("expected a Screenshot command, got {other:?}"),
        }
    }

    /// Silently substituting PNG would hand back an image the caller cannot
    /// tell apart from the one it asked for.
    #[test]
    fn page_text_scope_defaults_to_the_whole_page_and_rejects_unknown_values() {
        match parse_command("browser_get_page_text", &json!({})) {
            Ok(BrowserCommand::GetPageText { scope, .. }) => assert_eq!(scope, TextScope::Page),
            other => panic!("unexpected: {other:?}"),
        }
        match parse_command("browser_get_page_text", &json!({ "scope": "main" })) {
            Ok(BrowserCommand::GetPageText { scope, .. }) => assert_eq!(scope, TextScope::Main),
            other => panic!("unexpected: {other:?}"),
        }
        let err = parse_command("browser_get_page_text", &json!({ "scope": "article" }))
            .expect_err("should reject");
        assert_eq!(err.0, -32602);
        assert!(err.1.contains("article"), "got {}", err.1);
    }

    #[test]
    fn an_unsupported_image_format_is_rejected_rather_than_defaulted() {
        let err = parse_command("browser_screenshot", &json!({ "format": "webp" }))
            .expect_err("should reject");
        assert_eq!(err.0, -32602);
        assert!(err.1.contains("webp"), "got {}", err.1);
    }

    /// The schema says integer, but nothing enforces a schema on the way in.
    #[test]
    fn an_oversized_max_width_is_clamped_rather_than_overflowing() {
        match parse_command(
            "browser_screenshot",
            &json!({ "max_width": 99_999_999_999u64 }),
        ) {
            Ok(BrowserCommand::Screenshot { options }) => {
                assert_eq!(options.max_width, Some(u32::MAX));
            }
            other => panic!("expected a Screenshot command, got {other:?}"),
        }
    }

    #[test]
    fn the_catalogue_advertises_snapshots() {
        let tools = catalogue();
        let names: Vec<&str> = tools
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert!(names.contains(&"browser_snapshot"), "got {names:?}");
    }

    fn snapshot_limit(args: Value) -> usize {
        match parse_command("browser_snapshot", &args).unwrap() {
            BrowserCommand::Snapshot { limit } => limit,
            other => panic!("expected a snapshot command, got {other:?}"),
        }
    }

    #[test]
    fn a_bare_snapshot_call_uses_the_default_limit() {
        assert_eq!(snapshot_limit(json!({})), PageSnapshot::DEFAULT_LIMIT);
        assert_eq!(snapshot_limit(json!({ "limit": 40 })), 40);
    }

    #[test]
    fn a_snapshot_limit_out_of_range_is_clamped() {
        assert_eq!(
            snapshot_limit(json!({ "limit": 0 })),
            1,
            "zero would ask for nothing"
        );
        assert_eq!(
            snapshot_limit(json!({ "limit": u64::MAX })),
            PageSnapshot::MAX_LIMIT
        );
    }

    #[test]
    fn a_snapshot_response_is_rendered_as_text() {
        let snap = PageSnapshot {
            url: "https://e.com/".into(),
            title: "E".into(),
            total: 0,
            elements: vec![],
        };
        let blocks = content_blocks(BrowserResponse::Snapshot(snap));
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0]["type"], "text");
        assert!(blocks[0]["text"]
            .as_str()
            .unwrap()
            .starts_with("E \u{2014} https://e.com/"));
    }

    /// A description is read by the model as written. A continuation line that
    /// lost its trailing `\` keeps its indentation as a run of spaces in the
    /// middle of a sentence — which is how `browser_snapshot` first shipped.
    #[test]
    fn no_tool_description_has_a_broken_line_continuation() {
        let cat = catalogue();
        let mut texts = vec![];
        for tool in cat.as_array().unwrap() {
            texts.push((
                tool["name"].to_string(),
                tool["description"].as_str().unwrap().to_string(),
            ));
            for (prop, schema) in tool["inputSchema"]["properties"].as_object().unwrap() {
                if let Some(d) = schema["description"].as_str() {
                    texts.push((format!("{}.{prop}", tool["name"]), d.to_string()));
                }
            }
        }
        for (what, text) in texts {
            assert!(!text.contains("  "), "{what} has a run of spaces: {text:?}");
        }
    }

    #[test]
    fn the_catalogue_advertises_element_actions() {
        let cat = catalogue();
        let names: Vec<&str> = cat
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert!(
            names.contains(&"browser_click") && names.contains(&"browser_hover"),
            "got {names:?}"
        );
    }

    fn click_target(args: Value) -> Result<ElementTarget, (i64, String)> {
        match parse_command("browser_click", &args)? {
            BrowserCommand::Click { target } => Ok(target),
            other => panic!("expected a click command, got {other:?}"),
        }
    }

    #[test]
    fn a_click_takes_a_ref_or_a_selector() {
        assert_eq!(
            click_target(json!({ "ref": "e12" })),
            Ok(ElementTarget::Ref("e12".into()))
        );
        assert_eq!(
            click_target(json!({ "selector": "#buy" })),
            Ok(ElementTarget::Selector("#buy".into())),
        );
        match parse_command("browser_hover", &json!({ "ref": "e3" })).unwrap() {
            BrowserCommand::Hover { target } => assert_eq!(target, ElementTarget::Ref("e3".into())),
            other => panic!("expected a hover command, got {other:?}"),
        }
    }

    #[test]
    fn a_ref_is_accepted_as_a_snapshot_prints_it() {
        assert_eq!(
            click_target(json!({ "ref": " [e12] " })),
            Ok(ElementTarget::Ref("e12".into()))
        );
    }

    /// If the two disagreed, using either would act on something the model
    /// did not mean; neither is a call that can do anything at all.
    #[test]
    fn a_click_needs_exactly_one_target() {
        for args in [
            json!({ "ref": "e1", "selector": "a" }),
            json!({}),
            json!({ "ref": "  " }),
        ] {
            let err = click_target(args.clone()).expect_err("should reject");
            assert_eq!(err.0, -32602, "{args}");
        }
    }

    #[test]
    fn typing_defaults_to_replacing_without_submitting() {
        match parse_command("browser_type", &json!({ "ref": "e4", "text": "hello" })).unwrap() {
            BrowserCommand::Type {
                target,
                text,
                clear,
                submit,
            } => {
                assert_eq!(target, ElementTarget::Ref("e4".into()));
                assert_eq!(text, "hello");
                assert!(clear && !submit);
            }
            other => panic!("expected a type command, got {other:?}"),
        }
        match parse_command(
            "browser_type",
            &json!({ "selector": "#q", "text": "", "clear": false, "submit": true }),
        )
        .unwrap()
        {
            BrowserCommand::Type {
                text,
                clear,
                submit,
                ..
            } => {
                assert_eq!(text, "", "typing nothing is a way to clear a field");
                assert!(!clear && submit);
            }
            other => panic!("expected a type command, got {other:?}"),
        }
    }

    #[test]
    fn typing_needs_text_a_target_and_real_booleans() {
        for args in [
            json!({ "ref": "e4" }),
            json!({ "text": "hi" }),
            json!({ "ref": "e4", "text": "hi", "submit": "false" }),
        ] {
            let err = parse_command("browser_type", &args).expect_err("should reject");
            assert_eq!(err.0, -32602, "{args}");
        }
    }

    #[test]
    fn select_takes_an_array_or_a_lone_string() {
        let values = |args: Value| match parse_command("browser_select", &args) {
            Ok(BrowserCommand::Select { values, .. }) => Ok(values),
            Ok(other) => panic!("expected a select command, got {other:?}"),
            Err(e) => Err(e.0),
        };
        assert_eq!(
            values(json!({ "ref": "e5", "values": ["IN", "Japan"] })),
            Ok(vec!["IN".to_string(), "Japan".to_string()])
        );
        assert_eq!(
            values(json!({ "ref": "e5", "values": "India" })),
            Ok(vec!["India".to_string()])
        );
        assert_eq!(values(json!({ "ref": "e5", "values": [] })), Err(-32602));
        assert_eq!(values(json!({ "ref": "e5", "values": [1] })), Err(-32602));
        assert_eq!(values(json!({ "ref": "e5" })), Err(-32602));
    }

    #[test]
    fn a_key_press_may_go_to_whatever_has_focus() {
        match parse_command("browser_press_key", &json!({ "key": "Escape" })).unwrap() {
            BrowserCommand::PressKey { target, key } => {
                assert_eq!(target, None);
                assert_eq!(key, "Escape");
            }
            other => panic!("expected a key press, got {other:?}"),
        }
        match parse_command("browser_press_key", &json!({ "key": " ", "ref": "[e2]" })).unwrap() {
            BrowserCommand::PressKey { target, key } => {
                assert_eq!(target, Some(ElementTarget::Ref("e2".into())));
                assert_eq!(key, " ");
            }
            other => panic!("expected a key press, got {other:?}"),
        }
        for args in [
            json!({}),
            json!({ "key": "" }),
            json!({ "key": "a", "ref": "e1", "selector": "b" }),
        ] {
            let err = parse_command("browser_press_key", &args).expect_err("should reject");
            assert_eq!(err.0, -32602, "{args}");
        }
    }

    #[test]
    fn keyboard_tools_list_their_own_arguments_as_required() {
        let cat = catalogue();
        let tool = |name: &str| {
            cat.as_array()
                .unwrap()
                .iter()
                .find(|t| t["name"] == name)
                .cloned()
                .unwrap_or_else(|| panic!("{name} is listed"))
        };
        for (name, req) in [
            ("browser_type", "text"),
            ("browser_select", "values"),
            ("browser_press_key", "key"),
        ] {
            let schema = &tool(name)["inputSchema"];
            assert_eq!(schema["required"], json!([req]), "{name}");
            assert!(
                schema["properties"]["ref"].is_object(),
                "{name} takes a ref"
            );
            assert!(
                schema["properties"]["selector"].is_object(),
                "{name} takes a selector"
            );
        }
    }

    fn wait(args: Value) -> Result<(WaitCondition, std::time::Duration), i64> {
        match parse_command("browser_wait_for", &args) {
            Ok(BrowserCommand::WaitFor { condition, timeout }) => Ok((condition, timeout)),
            Ok(other) => panic!("expected a wait, got {other:?}"),
            Err(e) => Err(e.0),
        }
    }

    #[test]
    fn a_wait_is_for_an_element_text_or_the_page_settling() {
        use std::time::Duration;
        assert_eq!(
            wait(json!({ "selector": ".spinner", "state": "gone" })),
            Ok((
                WaitCondition::Element {
                    target: ElementTarget::Selector(".spinner".into()),
                    visible: false
                },
                WaitCondition::DEFAULT_TIMEOUT,
            ))
        );
        assert_eq!(
            wait(json!({ "text": "Order placed", "timeout_ms": 3000 })),
            Ok((
                WaitCondition::Text {
                    text: "Order placed".into(),
                    visible: true
                },
                Duration::from_secs(3),
            ))
        );
        assert_eq!(
            wait(json!({})),
            Ok((
                WaitCondition::Settled {
                    quiet: WaitCondition::DEFAULT_QUIET
                },
                WaitCondition::DEFAULT_TIMEOUT,
            ))
        );
    }

    #[test]
    fn wait_times_are_clamped_not_refused() {
        use std::time::Duration;
        let (_, timeout) = wait(json!({ "text": "x", "timeout_ms": 999_999 })).unwrap();
        assert_eq!(timeout, WaitCondition::MAX_TIMEOUT);
        let (_, timeout) = wait(json!({ "text": "x", "timeout_ms": -5 })).unwrap();
        assert_eq!(timeout, Duration::from_millis(100));
        let (cond, _) = wait(json!({ "quiet_ms": 1 })).unwrap();
        assert_eq!(
            cond,
            WaitCondition::Settled {
                quiet: Duration::from_millis(50)
            }
        );
    }

    /// Each of these was sent by a model expecting it to mean something.
    #[test]
    fn a_wait_rejects_arguments_that_do_not_go_together() {
        for args in [
            json!({ "ref": "e1", "text": "x" }),
            json!({ "state": "gone" }),
            json!({ "text": "x", "state": "hidden" }),
            json!({ "selector": "a", "quiet_ms": 300 }),
            json!({ "text": "x", "timeout_ms": "soon" }),
        ] {
            assert_eq!(wait(args.clone()).map(|_| ()), Err(-32602), "{args}");
        }
    }

    #[test]
    fn a_screenshot_with_a_target_is_of_that_element() {
        match parse_command(
            "browser_screenshot",
            &json!({ "ref": "[e8]", "max_width": 300 }),
        )
        .unwrap()
        {
            BrowserCommand::ScreenshotElement { target, options } => {
                assert_eq!(target, ElementTarget::Ref("e8".into()));
                assert_eq!(options.max_width, Some(300));
            }
            other => panic!("expected an element capture, got {other:?}"),
        }
        assert!(matches!(
            parse_command("browser_screenshot", &json!({})).unwrap(),
            BrowserCommand::Screenshot { .. },
        ));
        for args in [
            json!({ "ref": "e8", "full_page": true }),
            json!({ "ref": "e8", "selector": "a" }),
        ] {
            let err = parse_command("browser_screenshot", &args).expect_err("should reject");
            assert_eq!(err.0, -32602, "{args}");
        }
    }

    #[test]
    fn an_unknown_tool_is_rejected() {
        let err = parse_command("browser_teleport", &json!({})).expect_err("should reject");
        assert_eq!(err.0, -32602);
        assert!(err.1.contains("browser_teleport"));
    }

    // ── Framing ───────────────────────────────────────────────────────────────

    fn read_all(input: &str) -> Vec<(Value, Framing)> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        rt.block_on(async {
            let mut reader = BufReader::new(input.as_bytes());
            let mut out = Vec::new();
            while let Some(msg) = read_message(&mut reader).await.expect("read") {
                out.push(msg);
            }
            out
        })
    }

    /// What Claude Desktop and Claude Code actually send.
    #[test]
    fn reads_newline_delimited_messages() {
        let input = "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n\
                     {\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\r\n";
        let msgs = read_all(input);
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].0["method"], "ping");
        assert_eq!(msgs[1].0["method"], "notifications/initialized");
        assert!(msgs.iter().all(|(_, f)| *f == Framing::Line));
    }

    #[test]
    fn reads_content_length_framed_messages() {
        let body = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
        let input = format!(
            "Content-Length: {}\r\nContent-Type: application/json\r\n\r\n{body}\
             content-length: {}\r\n\r\n{body}",
            body.len(),
            body.len()
        );
        let msgs = read_all(&input);
        assert_eq!(msgs.len(), 2);
        assert!(msgs
            .iter()
            .all(|(m, f)| m["id"] == 1 && *f == Framing::Headers));
    }

    #[test]
    fn skips_blank_lines_between_messages() {
        let msgs = read_all("\n\r\n{\"id\":7}\n\n");
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].0["id"], 7);
    }

    #[test]
    fn replies_in_the_framing_the_request_used() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        let msg = json!({ "id": 1, "result": { "text": "two\nlines" } });

        let mut line = Vec::new();
        rt.block_on(write_message(&mut line, &msg, Framing::Line))
            .expect("write");
        let line = String::from_utf8(line).expect("utf8");
        assert!(line.ends_with('\n'));
        assert_eq!(
            line.matches('\n').count(),
            1,
            "one message, one line: {line:?}"
        );

        let mut framed = Vec::new();
        rt.block_on(write_message(&mut framed, &msg, Framing::Headers))
            .expect("write");
        let framed = String::from_utf8(framed).expect("utf8");
        assert!(framed.starts_with("Content-Length: "));
        assert!(!framed.ends_with('\n'));
    }

    // ── Tool policy ───────────────────────────────────────────────────────────

    fn policy(allow: Option<&[&str]>, deny: &[&str]) -> ToolPolicy {
        ToolPolicy::from_config(&ferrox_config::McpConfig {
            allow: allow.map(|a| a.iter().map(|s| s.to_string()).collect()),
            deny: deny.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        })
    }

    fn listed(v: &Value, key: &str, field: &str) -> Vec<String> {
        v[key]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t[field].as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn with_no_settings_every_tool_is_allowed() {
        let p = policy(None, &[]);
        assert!(p.error.is_none());
        let (allowed, all) = p.counts();
        assert_eq!(allowed, all);
        assert_eq!(
            listed(&tools_list(&p), "tools", "name").len(),
            catalogue().as_array().unwrap().len()
        );
        assert_eq!(listed(&resources_list(&p), "resources", "uri").len(), 4);
    }

    #[test]
    fn deny_removes_a_tool_from_the_list_and_the_policy() {
        let p = policy(None, &["browser_execute_js"]);
        assert!(!p.permits("browser_execute_js"));
        assert!(p.permits("browser_navigate"));
        let names = listed(&tools_list(&p), "tools", "name");
        assert!(!names.iter().any(|n| n == "browser_execute_js"));
        assert_eq!(names.len(), p.counts().1 - 1);
    }

    #[test]
    fn allow_is_the_only_tools_and_deny_wins_over_it() {
        let p = policy(
            Some(&[
                "browser_navigate",
                "browser_get_page_text",
                "browser_get_url",
            ]),
            &["browser_get_url"],
        );
        assert_eq!(
            listed(&tools_list(&p), "tools", "name"),
            ["browser_navigate", "browser_get_page_text"]
        );
        // The current-page resource reads through get_url, which is denied.
        assert!(listed(&resources_list(&p), "resources", "uri").is_empty());
    }

    #[test]
    fn an_unknown_name_allows_nothing_and_says_which() {
        // A typo in deny must not leave the tool it meant open.
        let p = policy(None, &["browser_exec_js"]);
        assert!(!p.permits("browser_execute_js"));
        assert!(!p.permits("browser_navigate"));
        assert!(listed(&tools_list(&p), "tools", "name").is_empty());
        assert!(p.error.as_deref().unwrap().contains("browser_exec_js"));
    }

    #[test]
    fn confirm_names_the_tools_that_ask_and_a_typo_there_fails_closed_too() {
        let p = policy(None, &[]);
        assert!(
            p.confirms("browser_execute_js"),
            "asks for JavaScript by default"
        );
        assert!(!p.confirms("browser_navigate"));

        let typo = ToolPolicy::from_config(&ferrox_config::McpConfig {
            confirm: vec!["browser_clik".into()],
            ..Default::default()
        });
        assert!(!typo.permits("browser_click"));
        assert!(typo.error.as_deref().unwrap().contains("browser_clik"));
    }

    // ── Concurrency ───────────────────────────────────────────────────────────

    /// A browser stand-in: answers `GetUrl` at once, and `Reload` — standing in
    /// for a slow command like a wait — only after `slow`.
    fn fake_browser(
        mut rx: ferrox_api::CommandReceiver,
        slow: std::time::Duration,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            while let Some((cmd, reply)) = rx.recv().await {
                match cmd {
                    BrowserCommand::Reload => {
                        tokio::spawn(async move {
                            tokio::time::sleep(slow).await;
                            let _ = reply.send(BrowserResponse::Ok);
                        });
                    }
                    _ => {
                        let _ = reply.send(BrowserResponse::Url("https://fast.test/".into()));
                    }
                }
            }
        })
    }

    fn call(id: u64, tool: &str) -> String {
        json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call",
                "params": { "name": tool, "arguments": {} } })
        .to_string()
            + "\n"
    }

    async fn next_reply(lines: &mut tokio::io::Lines<BufReader<tokio::io::DuplexStream>>) -> Value {
        let line = tokio::time::timeout(std::time::Duration::from_secs(5), lines.next_line())
            .await
            .expect("a reply in time")
            .unwrap()
            .expect("a line");
        serde_json::from_str(&line).unwrap()
    }

    fn policy_for_tests() {
        let _ = TOOL_POLICY.set(ToolPolicy::from_config(&Default::default()));
    }

    #[tokio::test]
    async fn a_slow_request_does_not_hold_up_a_fast_one() {
        policy_for_tests();
        let (sender, rx) = ferrox_api::command_bus();
        let _browser = fake_browser(rx, std::time::Duration::from_millis(500));
        let (mut client, server_in) = tokio::io::duplex(4096);
        let (server_out, client_out) = tokio::io::duplex(4096);
        tokio::spawn(serve_on(server_in, server_out, sender));
        let mut lines = BufReader::new(client_out).lines();

        client
            .write_all(call(1, "browser_reload").as_bytes())
            .await
            .unwrap();
        client
            .write_all(call(2, "browser_get_url").as_bytes())
            .await
            .unwrap();

        assert_eq!(next_reply(&mut lines).await["id"], 2, "the fast one first");
        assert_eq!(next_reply(&mut lines).await["id"], 1);
    }

    #[tokio::test]
    async fn a_cancelled_request_gets_no_reply() {
        policy_for_tests();
        let (sender, rx) = ferrox_api::command_bus();
        let _browser = fake_browser(rx, std::time::Duration::from_millis(300));
        let (mut client, server_in) = tokio::io::duplex(4096);
        let (server_out, client_out) = tokio::io::duplex(4096);
        tokio::spawn(serve_on(server_in, server_out, sender));
        let mut lines = BufReader::new(client_out).lines();

        client
            .write_all(call(7, "browser_reload").as_bytes())
            .await
            .unwrap();
        let cancel = json!({ "jsonrpc": "2.0", "method": "notifications/cancelled",
                             "params": { "requestId": 7, "reason": "user" } });
        client
            .write_all(format!("{cancel}\n").as_bytes())
            .await
            .unwrap();
        client
            .write_all(call(8, "browser_get_url").as_bytes())
            .await
            .unwrap();

        assert_eq!(next_reply(&mut lines).await["id"], 8);
        // Long enough for the slow one to have answered, had it not been cancelled.
        let more =
            tokio::time::timeout(std::time::Duration::from_millis(600), lines.next_line()).await;
        assert!(
            more.is_err(),
            "no reply for the cancelled request: {more:?}"
        );
    }
    #[test]
    fn an_events_read_parses_its_filters_and_rejects_unknown_types() {
        let cmd = parse_command(
            "browser_events",
            &json!({ "since": 4, "types": ["tab_closed"], "tab_id": "tab-2",
                     "wait_ms": 90000, "limit": 3 }),
        )
        .unwrap();
        let BrowserCommand::Events { query } = cmd else {
            panic!("expected an events read, got {cmd:?}");
        };
        assert_eq!(query.since, Some(4));
        assert_eq!(query.types, ["tab_closed"]);
        assert_eq!(query.tab_id.as_deref(), Some("tab-2"));
        assert_eq!(query.limit, 3);
        assert_eq!(query.wait, EventQuery::MAX_WAIT, "clamped");

        let err =
            parse_command("browser_events", &json!({ "types": ["page_loaded"] })).unwrap_err();
        assert!(err.1.contains("navigation_finished"), "{}", err.1);
    }

    #[tokio::test]
    async fn a_subscribed_client_is_told_when_events_arrive() {
        policy_for_tests();
        let (sender, rx) = ferrox_api::command_bus();
        let (mut client, server_in) = tokio::io::duplex(4096);
        let (server_out, client_out) = tokio::io::duplex(4096);
        tokio::spawn(serve_on(server_in, server_out, sender));
        let mut lines = BufReader::new(client_out).lines();

        let request = |id: u64, method: &str, uri: &str| {
            json!({ "jsonrpc": "2.0", "id": id, "method": method,
                    "params": { "uri": uri } })
            .to_string()
                + "\n"
        };
        client
            .write_all(request(1, "resources/subscribe", "browser://nope").as_bytes())
            .await
            .unwrap();
        assert!(next_reply(&mut lines).await["error"].is_object());
        client
            .write_all(request(2, "resources/subscribe", "browser://events").as_bytes())
            .await
            .unwrap();
        assert_eq!(next_reply(&mut lines).await["id"], 2);

        // An event that does not change the tab list: only events is told.
        rx.publish_events(ferrox_api::EventMark { latest: 1, tabs: 0 });
        let note = next_reply(&mut lines).await;
        assert_eq!(note["method"], "notifications/resources/updated");
        assert_eq!(note["params"]["uri"], "browser://events");
        assert!(note.get("id").is_none());

        client
            .write_all(request(3, "resources/unsubscribe", "browser://events").as_bytes())
            .await
            .unwrap();
        assert_eq!(next_reply(&mut lines).await["id"], 3);
        rx.publish_events(ferrox_api::EventMark { latest: 2, tabs: 2 });
        let more =
            tokio::time::timeout(std::time::Duration::from_millis(500), lines.next_line()).await;
        assert!(more.is_err(), "nothing after unsubscribing: {more:?}");
    }
}
