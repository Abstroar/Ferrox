# LLM integration

This is the reason ferrox exists. Everything else in the codebase is
infrastructure for this document.

Traffic runs in both directions, and they are independent subsystems:

| Direction | Mechanism | Lives in |
|---|---|---|
| Browser asks the model | Anthropic Messages API, SSE streaming | `ferrox-ai` + the sidebar |
| Model drives the browser | MCP server over stdio | `ferrox-shell/src/mcp.rs` |

## Why a browser is the right thing to give a model

A headless scraper fetches HTML. A model driving ferrox gets something
categorically different: a real Chromium page, rendered, with JavaScript run, in
a profile that is *already logged in*. The cookie jar is the user's. The session
is the user's. The model reads the page after the SPA has hydrated, not the
empty shell the server sent.

That is also the security posture, stated plainly: **a model connected to ferrox
can act as the user on every site that profile is signed into**, and
`browser_execute_js` will run whatever it is handed. This is powerful and it is
the risk. Per-profile isolation is what keeps it bounded — connect Claude to a
`research` profile, not the one with your bank in it. See
[Security](#security-model) below.

## Model → browser: the MCP server

### Wiring it up

```bash
cargo build --release
./target/release/ferrox --mcp-install   # writes the Claude Desktop config, exits
```

`--mcp-install` (`src/main.rs:33`) merges a `ferrox` entry into
`%APPDATA%\Claude\claude_desktop_config.json`, preserving any servers already
there:

```json
{ "mcpServers": { "ferrox": { "command": "C:\\path\\to\\ferrox.exe",
                              "args": ["--mcp"] } } }
```

Restart Claude Desktop, then ask it to open a page. Claude Desktop launches
`ferrox --mcp`, which starts **a full browser window plus the MCP server** — the
window is not optional and not headless. You watch the model browse.

### Protocol

JSON-RPC 2.0 with `Content-Length` framing (LSP-style), implemented by hand in
`mcp.rs`. There is no `rmcp` dependency: the protocol surface ferrox needs is
small, `serde_json` was already a dependency, and hand-rolling kept the
dependency tree honest. The trade is that capability negotiation and schema
validation are ours to maintain.

| Method | Handler | Notes |
|---|---|---|
| `initialize` | `mcp.rs:122` | Advertises protocol `2024-11-05`, tools + resources |
| `tools/list` | `mcp.rs:135` | The 17-tool catalogue |
| `tools/call` | `mcp.rs:240` | Maps tool name → `BrowserCommand` |
| `resources/list` | `mcp.rs:322` | Three `browser://` resources |
| `resources/read` | `mcp.rs:336` | |
| `ping` | — | Returns `{}` |

Notifications (messages with no `id`) are consumed and not answered, as the spec
requires (`mcp.rs:93`).

### The 17 tools

| Tool | Arguments | Returns |
|---|---|---|
| `browser_navigate` | `url` | OK |
| `browser_get_url` | — | Current URL |
| `browser_get_page_text` | — | `document.body.innerText` |
| `browser_get_page_html` | — | `documentElement.outerHTML` |
| `browser_list_tabs` | — | JSON array of `{id, url, title, active}` |
| `browser_new_tab` | `url?` | The new tab's id |
| `browser_close_tab` | `tab_id` | OK |
| `browser_switch_tab` | `tab_id` | OK |
| `browser_go_back` | — | OK |
| `browser_go_forward` | — | OK |
| `browser_reload` | — | OK |
| `browser_execute_js` | `code` | The expression's value as JSON |
| `browser_scroll` | `direction`, `pixels?` | OK |
| `browser_find_text` | `query` | OK |
| `browser_get_history` | `limit?` | JSON array of history entries |
| `browser_get_bookmarks` | — | JSON array of bookmarks |
| `browser_add_bookmark` | `url`, `title` | OK |

`browser_execute_js` is the escape hatch — anything not covered above (clicking a
selector, reading a specific element, filling a field) is one `evaluate_script`
away. That is deliberate for now, but it means the model reaches for raw JS where
a first-class `browser_click` tool would be safer and more legible. See
[roadmap.md](roadmap.md).

Tabs are addressed by **session-scoped** ids (`tab-0`, `tab-1`, …) assigned from
a counter that only increases (`lib.rs:460`). Ids are not reused within a run and
do not survive a restart, so a model should call `browser_list_tabs` rather than
assume an id it saw earlier is still valid.

### The three resources

Resources let the model pull context without spending a tool call:

| URI | Contents |
|---|---|
| `browser://current-page` | `{"url": …, "text": …}` for the active tab |
| `browser://tabs` | Every open tab |
| `browser://bookmarks` | All bookmarks in the profile |

### How a command actually reaches the page

The interesting part is the thread boundary. The MCP server runs on its own OS
thread; a `wry::WebView` may only be touched from the main thread. The two never
meet — `ferrox-api` sits between them:

```
mcp.rs  tools_call()
   │  sender.send(BrowserCommand::…).await     ferrox-api, mpsc capacity 64
   │  ...awaits a oneshot reply...
   ▼
main thread, Event::AboutToWait                lib.rs
   │  while let Some((cmd, tx)) = rx.try_recv()
   ▼
BrowserState::dispatch_command(cmd, tx)        lib.rs:635
```

`try_recv()` is deliberate: a blocking receive here would stall the event loop
and freeze the window whenever the model went quiet.

From `dispatch_command`, commands split in two:

**Synchronous** — `Navigate`, `GetUrl`, `ListTabs`, `GoBack`, `GetHistory`,
`AddBookmark`, and friends read or mutate `BrowserState` directly and send the
`oneshot` reply before returning.

**JS-injection** — `GetPageText`, `GetPageHtml`, `ExecuteJs` cannot answer
immediately. WebView2 returns script results through a callback, so
`dispatch_command` starts the script, pushes `(JsTransformer, oneshot::Sender)`
onto the `mcp_pending_js` queue, and returns. The callback pushes its raw string
onto `mcp_js_result_rx`; the next `poll()` (`lib.rs:530`) pops the queue front
and pairs them:

```rust
while let Ok(raw) = self.mcp_js_result_rx.try_recv() {
    if let Some((transformer, tx)) = self.mcp_pending_js.pop_front() {
        let _ = tx.send(transformer.apply(raw));
    }
}
```

`JsTransformer` (`lib.rs:63`) is what turns one untyped string into the right
`BrowserResponse` — `Text`, `Html`, or `JsResult` with the string parsed as JSON.

> **Known limitation.** Pairing is strictly FIFO: the *n*-th result is matched to
> the *n*-th pending request. WebView2 gives no ordering guarantee across
> concurrent `evaluate_script_with_callback` calls, so two JS commands in flight
> at once can have their answers swapped. Today the MCP client sends one tool
> call at a time and this does not bite; it is a correctness bug waiting for the
> first parallel caller. The fix is a request id carried through the injected
> script. Tracked in [`_internal/known-issues.md`](_internal/known-issues.md).

### What the model cannot do yet

Honest gaps, not planned features dressed up as limitations:

- **No screenshots.** `BrowserCommand::TakeScreenshot` exists in the enum and
  returns `"Screenshot not yet implemented"` — and it is not in the tool
  catalogue at all, so the model cannot even reach that error. Vision-based
  interaction is the single largest missing capability.
- **No structured clicking.** No `browser_click`, no accessibility tree, no
  element handles. `browser_execute_js` covers it, unsafely.
- **No page-change notification.** MCP is strictly request/response here; the
  model cannot subscribe to navigations or DOM mutations.
- **No form filling** beyond raw JS.
- **No profile control.** A model cannot list or switch profiles; the profile is
  fixed at launch. This is arguably correct as a safety boundary.

## Browser → model: the AI sidebar

Toggled with the **AI** toolbar button, per tab. Two panes, AI and Bookmarks.

The flow is two-stage because page text extraction is itself async — see
[architecture.md](architecture.md#2-ai-sidebar--browser-asks-the-model). The
model is `claude-sonnet-4-5`, hardcoded at `crates/ferrox-ai/src/lib.rs:18`,
with `max_tokens: 1024`.

Page text is truncated to **8,000 bytes** before being sent, stepping back to the
nearest character boundary (`truncate_on_char_boundary`). It is a crude limit —
a fixed byte cap rather than token counting — so a long page is cut off mid-
sentence and the model answers from a partial view without being told. Token-
aware truncation is on [roadmap.md](roadmap.md).

Each question is a **fresh, single-turn request**. There is no conversation
history — asking a follow-up gives the model no memory of the previous answer.

### API keys

Resolution order, decided in `poll()` (`lib.rs:311`):

1. The profile's stored key — `settings.anthropic_api_key` in that profile's
   `data.db`
2. `ANTHROPIC_API_KEY` from the environment

When neither is set, the sidebar shows an inline password field that writes the
key to the profile store. The key is stored **in plaintext**; anything that can
read the profile directory can read it.

## Security model

Stated plainly so it can be reasoned about:

| Concern | Where it stands |
|---|---|
| Model acts as the signed-in user | True, by design. Bounded only by which profile is connected. |
| Arbitrary JS execution | `browser_execute_js` runs anything, no sandbox, no allowlist. |
| No confirmation prompts | Every tool executes on arrival. Nothing asks the user. |
| API key at rest | Plaintext in SQLite. |
| Page text to Anthropic | Only on explicit sidebar use, but the whole visible page goes. |
| Cross-profile leakage | None found — isolation is per-directory and per-`WebContext`. |

The practical guidance: **give a model its own profile.** Profile isolation is
the only real containment boundary ferrox has, and it is a good one. Hardening
the rest — tool allowlists, confirmation for destructive actions, an OS keychain
for the API key — is on [roadmap.md](roadmap.md) and is not done.
