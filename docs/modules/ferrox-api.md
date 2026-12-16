# ferrox-api

**The typed vocabulary the MCP server and the browser event loop share.**

A leaf crate: it depends on `tokio`, `serde`, and `serde_json`, and on nothing in
ferrox. That is the point. It is the smallest crate and the best tested — 35
tests, 980 lines.

## Why it exists

The MCP server runs on its own thread. WebViews may only be touched from the
main thread. Something has to sit between them, and it must not drag the shell
into the MCP server's build.

`ferrox-api` is that seam. It defines *what can be asked* without knowing
anything about how it is done, so `mcp.rs` can be written and tested against
commands rather than against a browser.

**`ferrox-api` must never import `ferrox-shell`.** If it did, the dependency
would invert, the seam would close, and the command bus would become untestable
in isolation. This is the workspace's one hard architectural rule.

## Contents

### Data types

`TabInfo { id, url, title, active }`, `HistoryEntry { url, title, visited_at }`,
`BookmarkEntry { url, title }`, `ScrollDirection { Up, Down, Top, Bottom }`,
`TextScope { Page, Main }` (how much of a page `browser_get_page_text` returns,
with its wire spelling in `parse()`).

All derive `Serialize`/`Deserialize`/`PartialEq` — they cross the JSON boundary
to the model and are compared in tests.

### `BrowserCommand`

Twenty-one variants: `Navigate`, `GetUrl`, `GetPageText { scope }`, `GetPageHtml`,
`ListTabs`, `NewTab`, `CloseTab`, `SwitchTab`, `GoBack`, `GoForward`, `Reload`,
`ExecuteJs`, `Scroll`, `FindText`, `GetHistory`, `GetBookmarks`, `AddBookmark`,
`Screenshot { options }`, `Snapshot { limit }`, `Click { target }`,
`Hover { target }`.

`Dev(DevCommand)` carries the development tools (`WindowScreenshot`, `Layout`,
`Elements`, `Click`, `Type`, `Set`, `Perf`; a `DevTarget` names a chrome
widget by id or name). Only a shell built with its `dev-tools` feature
catalogues and parses them, so no other build can make one; it answers any
that arrive with an error.

Every one is wired to an MCP tool, and that is the invariant to keep: this enum
is the definition of what the model can ask for, so a variant with no catalogue
entry is a promise nothing keeps. A test in `mcp.rs` now enforces the other
direction — every catalogued tool must parse into a command.

`Screenshot` is the one that used to be missing. An earlier `TakeScreenshot` had
no catalogue entry and answered `"Screenshot not yet implemented"`; it was
deleted rather than left as a lie, and returned only once a real WebView2 capture
was wired up. See
[ferrox-shell.md](ferrox-shell.md#screenshot-capture).

### Capture types

`Screenshot` is the only command carrying a struct rather than loose fields,
because the sizing it asks for travels further than the command does: it has to
survive in a `PendingMap` until a WebView2 callback comes back, minutes later in
the worst case.

| Type | What |
|---|---|
| `ImageFormat` | `Png` (default) or `Jpeg`; owns `mime()` and the wire spelling in `parse()` |
| `CaptureOptions` | `format`, optional `max_width`, and `full_page` — the one field that makes a capture *more* expensive |
| `CaptureScope` | What the pixels cover: `Viewport`, `FullPage`, `FullPageTruncated { document_height }`, or `Element { clipped, css_width, css_height }` |
| `CapturedImage` | bytes, delivered `width`/`height`, `source_width`/`source_height`, and its `scope` |

`CapturedImage` keeps **both** sizes so `describe()` can say when the image is
not 1:1 with the page. An MCP `image` block has nowhere to put metadata, so that
one line of text is the only channel the scale factor has — and a model
measuring something in an image it believes is full size will be wrong.

`ImageFormat::parse` is here rather than in `mcp.rs` so that the spellings the
tool schema advertises and the spellings the browser accepts cannot drift.

### Snapshot types

| Type | What |
|---|---|
| `SnapshotElement` | `reference` (`ref` on the wire; `None` for headings), `role`, `name`, and optional `value`, `input_type`, `placeholder`, `href`, `level`, `states` |
| `PageSnapshot` | `url`, `title`, `total` interactive elements on the page, and the listed `elements`; `DEFAULT_LIMIT` 250, `MAX_LIMIT` 1000 |

Deserialised directly from what `ferrox-shell/src/snapshot.js` returns, so the
serde field names are that script's JSON. `PageSnapshot::render` is the text the
model reads — one line per element, headings as `#` lines — and lives here, like
`CapturedImage::describe`, so the wording is tested without a browser. Every
page-supplied string is JSON-quoted on the way out, so a name containing `"`
cannot end itself early and impersonate another element.

### Element-action types

| Type | What |
|---|---|
| `ElementTarget` | `Ref(String)` from a snapshot, or `Selector(String)` |
| `ActionReport` | `did` (`clicked`, `hovered`), the `element` as a `SnapshotElement`, and any `notes` |

`ActionReport::render` gives `Clicked [e8] button "Pay now".` — the element in
exactly its snapshot form — then each note on its own line. A refused action is
not an `ActionReport`; it is `BrowserResponse::Error` with the page's reason.

### Event types

`BrowserEvent { seq, at_ms, tab_id, kind }` is one entry in the browser's event
log; `EventKind` is what happened, serialised with its name in a `type` field
(`tab_opened`, `navigation_finished`, `download_finished`…). `EventKind::NAMES`
lists every name, and `changes_tabs` says which change the tab list.
`EventQuery` is a `browser_events` read — `since`, `types`, `tab_id`, `limit`,
`wait`, with `matches` for the filter — and `EventBatch` its answer, with
`next` and `missed`. `EventMark { latest, tabs }` is how far the log has got.

### `BrowserResponse`

`Ok`, `Url`, `Text`, `Html`, `Tabs`, `TabId`, `JsResult(serde_json::Value)`,
`History`, `Bookmarks`, `Image(CapturedImage)`, `Snapshot(PageSnapshot)`, `Action(ActionReport)`,
`Events(EventBatch)`, `Error(String)`.

`Image` carries **raw encoded bytes**, not base64. The MCP layer encodes at the
transport boundary, so nothing inside the browser holds the inflated copy.

### The bus

```rust
pub type CommandRequest = (BrowserCommand, oneshot::Sender<BrowserResponse>);

pub fn command_bus() -> (CommandSender, CommandReceiver);
```

`CommandSender` is `Clone + Send` and goes to the MCP thread; `CommandReceiver`
stays on the event loop. Capacity is 64.

Every command carries its own `oneshot` reply channel, so a slow command (a JS
injection waiting on a WebView callback) never blocks the ones behind it in the
queue.

```rust
// MCP thread — send and await the reply
impl CommandSender {
    pub async fn send(&self, cmd: BrowserCommand) -> Result<BrowserResponse, String>;
    pub fn event_marks(&self) -> watch::Receiver<EventMark>;
    pub fn with_wake(self, wake: Wake) -> Self;   // Wake = Arc<dyn Fn() + Send + Sync>
}

// Event loop — never blocks
impl CommandReceiver {
    pub fn try_recv(&mut self) -> Option<CommandRequest>;
    pub fn is_closed(&self) -> bool;
    pub async fn recv(&mut self) -> Option<CommandRequest>;
    pub fn publish_events(&self, mark: EventMark);
}
```

Beside the commands, the bus carries a `watch` channel the other way: the
browser publishes its event log's `EventMark` and the MCP server watches it to
notify subscribed clients. It is a value, not a queue — only the latest mark
matters — and `publish_events` wakes the watcher only when the mark moved, so
the event loop can call it every tick.

`with_wake` gives the sender a function to call after queueing each command.
The shell passes one that sends a winit user event, so the event loop wakes
and picks the command up at once instead of at its next 16 ms tick; that took
an MCP round trip from up to 16 ms to about 3 ms. The bus itself knows
nothing of winit.

`try_recv` is what the event loop uses. `is_closed` is true once every
`CommandSender` is dropped — the MCP server has stopped — and is how the event
loop knows its client went away. `recv` exists for async consumers and is
currently unused by the shell.

Errors are `String`, not a typed error enum — `"browser closed"` if the receiver
is gone, `"browser did not respond"` if the oneshot was dropped. Both surface to
the model as MCP errors.

## Testing

39 tests, all offline, covering send/receive round trips per command shape,
`Send + Clone` bounds on the sender, serde round trips for every data type, the
sender-after-receiver-drop error path, every wording `CapturedImage::describe`
can produce, snapshot parsing and rendering — including a name that tries to
smuggle in a quote — action-report rendering, event serialisation and filtering, and the event mark.

This is the coverage model the rest of the workspace should follow: the crate has
no I/O, so everything about it is testable, and it is.

## Extending it

Adding a capability touches five places, in order:

1. A `BrowserCommand` variant here (and a `BrowserResponse` variant if the return
   shape is new)
2. A `catalogue()` entry in `ferrox-shell/src/mcp.rs` — name, description, JSON
   schema
3. A `parse_command` arm mapping tool name and arguments to the variant
4. A `dispatch_command` arm in `ferrox-shell/src/dispatch.rs` that does the work
5. A `tool_name` arm in `ferrox-shell/src/audit.rs`, naming the tool for the
   audit log and the tool policy. The match is exhaustive, so the build fails
   without it, and the catalogue test checks the name.

Miss step 2 and the command becomes unreachable — which is exactly what happened
to `TakeScreenshot`. `mcp.rs`'s
`every_advertised_tool_parses_into_a_command` catches the mirror-image mistake
(step 2 without step 3); nothing yet catches step 2 being skipped entirely, so
that one is still on the author.

If the command reads a value out of the page, step 4 goes through `inject_js`
rather than answering directly: the WebView returns script results through a
callback, and the reply channel is completed later from `poll()`. Anything else
that answers via a WebView2 callback — capture is the other one today — follows
the same shape through a `PendingMap`.
