# ferrox-api

**The typed vocabulary the MCP server and the browser event loop share.**

A leaf crate: it depends on `tokio`, `serde`, and `serde_json`, and on nothing in
ferrox. That is the point. It is the smallest crate and the best tested — 14
tests, 355 lines.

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
`BookmarkEntry { url, title }`, `ScrollDirection { Up, Down, Top, Bottom }`.

All derive `Serialize`/`Deserialize`/`PartialEq` — they cross the JSON boundary
to the model and are compared in tests.

### `BrowserCommand`

Eighteen variants: `Navigate`, `GetUrl`, `GetPageText`, `GetPageHtml`,
`ListTabs`, `NewTab`, `CloseTab`, `SwitchTab`, `GoBack`, `GoForward`, `Reload`,
`ExecuteJs`, `Scroll`, `FindText`, `GetHistory`, `GetBookmarks`, `AddBookmark`,
`TakeScreenshot`.

Seventeen are wired to MCP tools. **`TakeScreenshot` is not** — it has no
catalogue entry, and `dispatch_command` answers it with
`"Screenshot not yet implemented"`. It is unreachable placeholder surface. Either
implement it or delete the variant; leaving it is what makes the enum lie about
what ferrox can do.

### `BrowserResponse`

`Ok`, `Url`, `Text`, `Html`, `Tabs`, `TabId`, `JsResult(serde_json::Value)`,
`History`, `Bookmarks`, `Screenshot(Vec<u8>)`, `Error(String)`.

`Screenshot` is likewise never constructed.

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
}

// Event loop — never blocks
impl CommandReceiver {
    pub fn try_recv(&mut self) -> Option<CommandRequest>;
    pub async fn recv(&mut self) -> Option<CommandRequest>;
}
```

`try_recv` is what the event loop uses. `recv` exists for async consumers and is
currently unused by the shell.

Errors are `String`, not a typed error enum — `"browser closed"` if the receiver
is gone, `"browser did not respond"` if the oneshot was dropped. Both surface to
the model as MCP errors.

## Testing

Fourteen tests, all offline, covering send/receive round trips per command
shape, `Send + Clone` bounds on the sender, serde round trips for every data
type, and the sender-after-receiver-drop error path.

This is the coverage model the rest of the workspace should follow: the crate has
no I/O, so everything about it is testable, and it is.

## Extending it

Adding a capability touches four places, in order:

1. A `BrowserCommand` variant here (and a `BrowserResponse` variant if the return
   shape is new)
2. A `catalogue()` entry in `ferrox-shell/src/mcp.rs` — name, description, JSON
   schema
3. A `parse_command` arm mapping tool name and arguments to the variant
4. A `dispatch_command` arm in `ferrox-shell/src/lib.rs` that does the work

Miss step 2 and the command becomes unreachable — which is exactly what happened
to `TakeScreenshot`.
