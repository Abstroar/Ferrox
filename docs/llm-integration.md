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

`--mcp-install` (`install_mcp_config` in `src/main.rs`) merges a `ferrox` entry into
`%APPDATA%\Claude\claude_desktop_config.json`, preserving any servers already
there:

```json
{ "mcpServers": { "ferrox": { "command": "C:\\path\\to\\ferrox.exe",
                              "args": ["--mcp"] } } }
```

Restart Claude Desktop, then ask it to open a page. Claude Desktop launches
`ferrox --mcp`, which starts **a full browser window plus the MCP server** — the
window is not optional and not headless. You watch the model browse.

To give the model a profile of its own, separate from the one you browse with,
install with `--mcp-install --profile <name>`; the entry's `args` then carry
`--profile <name>` too.

Claude Code takes the same command line, in a project's `.mcp.json` or with
`claude mcp add`:

```bash
claude mcp add ferrox -- C:/path/to/ferrox.exe --mcp --profile agent
```

A browser started with `--mcp` exits when its MCP client disconnects (stdin
closes). It neither restores nor saves the profile's session, so a model's
tabs never become what you see at your next launch. It exists for that client; a browser you
opened yourself, without `--mcp`, is unaffected.

A tab can show one of the browser's own pages (`ferrox://settings`,
`ferrox://history`, `ferrox://bookmarks`). `browser_get_url` and
`browser_list_tabs` report it; tools that read or act on the page return an
error naming it, and `browser_go_back` or `browser_navigate` leaves it.

Requests run concurrently: each is its own task and its reply is written when
it is ready, so a `browser_wait_for` does not hold up a screenshot asked for
meanwhile. Replies can therefore arrive out of order, which JSON-RPC allows —
they carry their request's `id`. `notifications/cancelled` stops waiting on
the request it names, and no reply is sent for it. The browser still runs
commands one at a time, in the order they arrive.

### Limiting the tools

A profile can narrow what a model may do, in the `[mcp]` section of its
`config.toml`:

```toml
[mcp]
# Only these tools. Leave allow out to start from all of them.
allow = ["browser_navigate", "browser_get_page_text", "browser_snapshot",
         "browser_screenshot", "browser_wait_for"]
# Never these, even if allow names them.
deny  = ["browser_execute_js"]
```

A tool that is not allowed is left out of `tools/list`, and so is a resource
that reads through one. A model that calls it by name anyway gets an error,
and the attempt is in the audit log. A name that is not a ferrox tool —
`browser_exec_js` for `browser_execute_js` — is treated as a mistake: the
profile then offers **no** tools, and the status bar says which name was
wrong. A misspelt `deny` must not quietly leave the tool open. The settings are
read when the browser starts.

### Asking the user first

`confirm` names tools that ask the user in the browser window before each use
(`approval.rs`):

```toml
[mcp]
# The default: ask before running JavaScript. [] asks for nothing.
confirm = ["browser_execute_js", "browser_type"]
```

The request is held and a bar appears above the status bar — *The model wants
to run JavaScript: document.title*, the site, a countdown — with **Allow**,
**Allow for this session** (that tool, until the browser closes) and **Deny**.
The taskbar button flashes. A denial is an error to the model, and so is no
answer within 60 s. Other requests keep running meanwhile.

An approval is for what the user saw: if the active tab, or its site, changed
before the answer, the command is refused instead of run somewhere else.
Names in `confirm` are checked like `allow` and `deny`: a misspelt one makes
the profile offer no tools.

Two more settings ask by what an action does rather than by its tool:

```toml
[mcp]
# Ask before changing anything on these sites (and their subdomains):
# a click, typing, choosing an option, a key, a script. Reading is not asked.
confirm_sites = ["bank.example", "mail.google.com"]
# Ask before any action that submits a form, on any site.
confirm_submits = true
```

`confirm_submits` asks the page first: before a click, or Enter, ferrox runs
`submit.js`, which says whether the target is a form's submit button (or,
for Enter, a field in a form), and the form's address. Only then does the
bar appear: *The model wants to click "#go" (this submits a form to
https://example.com/search)*. `browser_type` with `submit` asks without
looking. The check errs towards asking: Enter in any form field counts, and
an answer the page fails to give is refused rather than run.

For these, **Allow for this session** covers that tool on that site only —
clicks on `bank.example`, not clicks everywhere. Both are off by default.

### Limiting the sites

`allow_sites` and `deny_sites` limit which sites the model may use
(`sites.rs`). A site is a host name and covers its subdomains: `github.com`
covers `gist.github.com`, not `evilgithub.com`.

```toml
[mcp]
allow_sites = ["example.com", "github.com"]   # leave out for every site
deny_sites  = ["admin.example.com"]           # wins over allow_sites
```

`browser_navigate` and `browser_new_tab` are refused when they would go to a
site the profile does not open to the model. Every tool that reads or acts on
the page is refused when the active tab is on such a site — however it got
there: a link the model clicked, a redirect, a tab the user opened. Going back,
or switching tabs, is still allowed, so the model can leave. With
`allow_sites`, only `http`/`https` pages on those sites are open, plus
`about:blank`: not `file:` or `data:`. Entries are read forgivingly — a pasted
`https://GitHub.com/login` means `github.com` — but one that is not a host name
makes the profile offer no tools, as a misspelt tool name does.

This limits what the model can do and read on a site, not what it can learn
exists: tab lists, history and events still show other sites' URLs.

Every command that reaches the browser, allowed or refused, is recorded in the
profile's audit log and listed in the sidebar's **Activity** pane.

### Protocol

JSON-RPC 2.0 over stdio, implemented by hand in `mcp.rs`. Messages are
**newline-delimited JSON**, one per line — the MCP stdio transport, and what
Claude Desktop and Claude Code send. LSP-style `Content-Length` header framing
is read too, and every reply goes out in the framing its request used
(`Framing` in `mcp.rs`). The first non-blank line tells them apart: a JSON
message starts with `{`, a header never does.

Until December 2026 ferrox read *only* `Content-Length` frames. A
line-delimited client's first message never ended in the blank line the reader
was waiting for, so `initialize` hung and no real MCP client could connect.

There is no `rmcp` dependency: the protocol surface ferrox needs is
small, `serde_json` was already a dependency, and hand-rolling kept the
dependency tree honest. The trade is that capability negotiation and schema
validation are ours to maintain.

| Method | Handler | Notes |
|---|---|---|
| `initialize` | `initialize` | Advertises protocol `2024-11-05`, tools + resources with `subscribe` |
| `tools/list` | `tools_list` → `catalogue` | The 26-tool catalogue |
| `tools/call` | `tools_call` → `parse_command` | Maps tool name → `BrowserCommand` |
| `resources/list` | `resources_list` | Four `browser://` resources |
| `resources/read` | `resources_read` | |
| `resources/subscribe` / `unsubscribe` | `subscription` | `browser://events` and `browser://tabs` — see [Events](#events) |
| `ping` | — | Returns `{}` |

Notifications (messages with no `id`) are consumed and not answered, as the spec
requires (`handle_message`). The server sends one kind of its own,
`notifications/resources/updated`, to a client that subscribed.

### The 26 tools

| Tool | Arguments | Returns |
|---|---|---|
| `browser_navigate` | `url` | OK once the page has loaded (or after 30 s if it is still loading); an error naming the reason — DNS, unreachable, offline, certificate — if it failed. A `javascript:` URL is refused, here and in `browser_new_tab`: it would run a script without `browser_execute_js`'s checks |
| `browser_get_url` | — | Current URL |
| `browser_get_page_text` | `scope?` (`page` / `main`), `from_page?` | Readable text: `#` headings, `- ` list items, blank lines between blocks. `main` keeps only the main content; a PDF gives its text by page — see [Page text](#page-text) |
| `browser_get_page_html` | — | `documentElement.outerHTML` |
| `browser_list_tabs` | — | JSON array of `{id, url, title, active}` |
| `browser_new_tab` | `url?` | The new tab's id (no `url` opens the profile homepage) |
| `browser_close_tab` | `tab_id` | OK |
| `browser_switch_tab` | `tab_id` | OK |
| `browser_go_back` | — | OK, or an error when there is no page to go back to |
| `browser_go_forward` | — | OK, or an error when there is nothing ahead |
| `browser_reload` | — | OK |
| `browser_execute_js` | `code` | The expression's value as JSON |
| `browser_scroll` | `direction`, `pixels?` | OK |
| `browser_find_text` | `query` | OK |
| `browser_get_history` | `limit?` | JSON array of history entries |
| `browser_get_bookmarks` | — | JSON array of bookmarks |
| `browser_add_bookmark` | `url`, `title` | OK |
| `browser_screenshot` | `format?`, `max_width?`, `full_page?` or `ref?`/`selector?` | The viewport, the whole document, or one element as an MCP `image` block, captioned with its size — see [Element capture](#element-capture) |
| `browser_snapshot` | `limit?` | Visible interactive elements, one per line, each with a `ref` — see [Snapshots](#snapshots) |
| `browser_click` | `ref` or `selector` | `Clicked [e8] button "Pay now".`, or why it refused — see [Acting on elements](#acting-on-elements) |
| `browser_hover` | `ref` or `selector` | `Hovered [e3] generic "Products".`, or why it refused |
| `browser_type` | `ref` or `selector`, `text`, `clear?`, `submit?` | `Typed into [e4] textbox "Email".`, plus what Enter did and whether the field holds what was typed — see [Typing, selecting, keys](#typing-selecting-keys) |
| `browser_select` | `ref` or `selector`, `values` | `Selected in [e5] combobox "Country".` and what is now selected |
| `browser_press_key` | `key`, `ref?` or `selector?` | `Pressed Enter on [e4] searchbox "Search".` and what the key did |
| `browser_wait_for` | `ref`/`selector` or `text` or neither, `state?`, `quiet_ms?`, `timeout_ms?` | `After 1.1 s: "Receipt ready" is on the page.`, or a timeout error saying what was there instead — see [Waiting](#waiting) |
| `browser_events` | `since?`, `types?`, `tab_id?`, `wait_ms?`, `limit?` | `{"events": [...], "next": N}`: tabs opened, closed and switched, loads started and finished, same-page URL changes, downloads — see [Events](#events) |

`browser_execute_js` is the escape hatch — anything not covered above is one
`evaluate_script` away. The element tools — snapshot, click, hover, type,
select, press_key, wait_for — exist so that the ordinary work of using a page does not
need it: they are narrower, they refuse instead of guessing, and their replies
say what happened. See [roadmap.md](roadmap.md) for what is still missing.

`browser_get_url` and `browser_list_tabs` report the URL WebView2 has *now*, not
the one the last page load finished on, so a `#hash` link or a `pushState`
router that a click set off shows up straight away.

Tabs are addressed by **session-scoped** ids (`tab-0`, `tab-1`, …) assigned from
a counter that only increases. Ids are not reused within a run and
do not survive a restart, so a model should call `browser_list_tabs` rather than
assume an id it saw earlier is still valid.

### The four resources

Resources let the model pull context without spending a tool call:

| URI | Contents |
|---|---|
| `browser://current-page` | `{"url": …, "text": …}` for the active tab |
| `browser://tabs` | Every open tab |
| `browser://bookmarks` | All bookmarks in the profile |
| `browser://events` | The 50 most recent [events](#events); subscribable, as is `browser://tabs` |

### How a command actually reaches the page

The interesting part is the thread boundary. The MCP server runs on its own OS
thread; a `wry::WebView` may only be touched from the main thread. The two never
meet — `ferrox-api` sits between them:

```
mcp.rs  tools_call()
   │  sender.send(BrowserCommand::…).await     ferrox-api, mpsc capacity 64
   │  ...awaits a oneshot reply...
   ▼
main thread, App::about_to_wait                app.rs
   │  while let Some((cmd, tx)) = rx.try_recv()
   ▼
BrowserState::dispatch_audited(cmd, tx)        gate.rs
   │  policy, sites, the audit log, approvals
   ▼
BrowserState::dispatch_command(cmd, tx)        dispatch.rs
```

`try_recv()` is deliberate: a blocking receive here would stall the event loop
and freeze the window whenever the model went quiet.

From `dispatch_command`, commands split in two:

**Synchronous** — `Navigate`, `GetUrl`, `ListTabs`, `GoBack`, `GetHistory`,
`AddBookmark`, and friends read or mutate `BrowserState` directly and send the
`oneshot` reply before returning.

**JS-injection** — `GetPageText`, `GetPageHtml`, `ExecuteJs` cannot answer
immediately. WebView2 returns script results through a callback, so
`inject_js` registers the request in `PendingJsMap`, which hands back an **id**,
starts the script with a callback closure that carries that id, and returns. The
callback sends `(id, raw)` on `mcp_js_result_rx`; the next `poll()` routes each
result to the request that asked for it:

```rust
while let Ok((id, raw)) = self.mcp_js_result_rx.try_recv() {
    self.mcp_pending_js.complete(id, raw);
}
self.mcp_pending_js.expire(JS_CALLBACK_TIMEOUT);
```

This used to pair results with requests strictly FIFO, which WebView2 does not
guarantee: two JS commands in flight could have their answers swapped. The id
lives in the Rust closure rather than in the injected script, so nothing about
the page changes and no escaping or `eval` is involved — a result can only reach
the command that issued it, and an id with no entry is dropped rather than
answered to the wrong caller.

A callback that never fires — a navigation mid-script, a crashed renderer —
would otherwise strand its caller forever. `expire` drops entries after 30
seconds, which closes the `oneshot` and surfaces as `"browser did not respond"`.

`JsTransformer` is what turns one untyped string into the right
`BrowserResponse`. WebView2 hands back the script result **JSON-encoded**, so
`Text` and `Html` decode it back to real characters; `JsResult` keeps the JSON
value.

The map is generic — `PendingMap<M>`, where `M` is whatever the completion needs
to build a response. JS injection uses `M = JsTransformer`; viewport capture uses
`M = ()`, since its bytes arrive ready to send. Both get the same id routing and
the same 30-second expiry from one implementation.

## Screenshots

`browser_screenshot` returns the active tab's viewport — or, with `full_page`,
the whole document — as an MCP `image` content block. The path is `crates/ferrox-shell/src/capture.rs`:

```
BrowserCommand::Screenshot { options }
  → capture_viewport()          registers in PendingMap<CaptureOptions>, gets an id
  → capture::capture_png()      wry's WebViewExtWindows::controller()
                                  → CallDevToolsProtocolMethod(Page.captureScreenshot)
  → completion handler          fires on the main thread, sends (id, bytes)
  → poll()                      routes by id, then capture::fit() sizes and
                                  encodes → BrowserResponse::Image
  → mcp.rs content_blocks()     a caption, then base64 at the transport edge
```

`wry 0.40` has no capture API; this reaches past it to WebView2's own, which is
why `ferrox-shell` depends on `windows` and `webview2-com` directly. Versions
track wry's so there is one copy of each in the tree.

**By default it captures the viewport, not the document.** The WebView is sized
to the content area, so a capture contains the page and none of ferrox's toolbar,
tab strip, or sidebar — the frame a model driving the page should be reasoning
about.

### Element capture

With a `ref` or `selector` (not with `full_page`), the capture is of one
element: `element.js` resolves it like the action tools and refuses if it is
hidden; if it is not wholly on screen it is scrolled into view — centred if it
fits, top-left first if not — and given 150 ms to paint; the viewport is
captured; and the element's box is cropped out. The crop's scale is the
capture's width over the page's `innerWidth`, so display scaling and zoom need
no special case. The result is sized like any capture, so `max_width` and
`format` apply.

The caption names the element as a snapshot would — `PNG screenshot of [e8]
button "Pay now", 240×80.` — and adds a line when a selector matched several
elements. An element larger than the viewport is captured from its top-left
and the caption says so, giving its full size on the page. Verified by decoding
the returned pixels, at the display's own scaling.

### Full-page capture

`full_page: true` photographs the whole document: a script measures its height
and width, and one DevTools call (`Page.captureScreenshot` with
`captureBeyondViewport` and a clip) renders that region, beyond the viewport,
without resizing the page. A page that already fits is captured as the
viewport. Two callbacks, so it runs as a small job driven from `poll()` — see
[modules/ferrox-shell.md](modules/ferrox-shell.md#full-page-capture).

What the model should know about the result:

- **It is capped at 4096 px of document.** Anything taller comes back as the top
  4096 px, and the caption says so and gives the real document height. Past that
  point the image would arrive too narrow to read once the pixel budget scales it.
- **The page keeps its layout.** It is not resized or scrolled, so content
  sized in `vh` keeps the height the user sees. A long page takes one to two
  seconds.
- **It is not free.** A 3,400 px page arrives at about 590×1568 — the same ~1,150k
  pixel budget as any capture, so roughly the same token cost as a viewport shot,
  spread thinner. Small text will not survive; `browser_get_page_text` is the
  tool for reading.
- **One at a time.** A second full-page request while one runs is refused rather
  than queued; ask again.

Encoding happens in `content_blocks`, at the boundary, so no part of the browser
carries the ~33%-inflated base64 copy. `response_text` — the text-only path that
`resources/read` uses — describes the image rather than inlining it.

### What a capture costs, and the two knobs

A screenshot is the most expensive thing a tool call can return, and the cost is
**pixels, not bytes**: 1280×704 is ~1,200 image tokens whatever it compresses to.

- **`max_width`** is the knob that matters. Cost scales with pixel count, so
  halving the width quarters it — a 400 px shot of the standard viewport costs
  about a tenth of a full one.
- **`format`** is situational. `png` (the default) is lossless and right for
  reading small text. `jpeg` is smaller only on image-heavy pages; on a page of
  text it is usually *larger* than the PNG, because flat colour is exactly what
  PNG compresses best. Either way the token cost is identical, since the
  dimensions are.

On top of whatever is asked for, a capture is scaled to fit a budget the caller
cannot raise: a 1568 px long edge (past which the Claude API resizes it anyway)
and ~1.15M pixels total. The ordinary viewport is under both, so a viewport shot
is untouched; a full-page capture almost always hits it, which is what keeps one
from arriving as a five-figure token bill. The rules are in `capture::fit_within` and documented in
[modules/ferrox-shell.md](modules/ferrox-shell.md#sizing).

Every capture is preceded by a one-line text block naming its dimensions, and
saying what it was scaled down *from* when that happened. An `image` block has
nowhere to put metadata, so this is the only way the model can learn the picture
is not 1:1 with the page — which it needs before measuring anything in it.

### What the model cannot do yet

Honest gaps, not planned features dressed up as limitations:

- **No DOM-change events.** [Events](#events) cover tabs, loads and
  downloads; a change inside a page is waited for with `browser_wait_for`.
- **No file uploads, and no custom dropdowns in one call.** A file input
  cannot be filled from the page; a dropdown a page builds from `div`s is
  clicked open and then clicked, not selected.
- **No profile control.** A model cannot list or switch profiles; the profile is
  fixed at launch. This is arguably correct as a safety boundary.

## Snapshots

`browser_snapshot` answers "what can I do on this page?" without the model
reading HTML. It returns one line per visible interactive element — links,
buttons, form controls, ARIA widgets, `onclick`/`tabindex` divs — with h1–h3
headings interleaved for orientation:

```
Your cart — https://shop.example/cart
4 interactive elements. Refs stay valid until the page navigates.

# Your cart
[e1] link "Home" → https://shop.example/
[e2] textbox "Email" type=email value="" placeholder="you@example.com" (required)
[e3] checkbox "Gift wrap" (checked)
[e4] button "Check out" (disabled, offscreen)
```

- **Refs are stable within a document.** The page keeps a registry
  (`window.__ferroxRefs`, non-enumerable) mapping elements to refs, so the same
  element keeps its ref across snapshots and a newly inserted one gets the next
  number rather than renumbering the rest. A navigation replaces the window and
  the registry with it, so a ref from the previous page cannot resolve to
  something on this one.
- **Names approximate the accessible name**: `aria-label`, `aria-labelledby`,
  `<label>`, visible text, `title`, then whatever an icon-only control contains
  (`img[alt]`, a child's `aria-label`/`title`, an SVG `<title>`). Not the full
  accname algorithm — enough to tell two buttons apart.
- **Values are shown; passwords are not.** A filled password reads `"••••"`, an
  empty one `""`, so the model can tell whether to fill it without seeing it.
- **What is skipped**: anything with no box or hidden by CSS, `type=hidden`
  inputs, and a clickable wrapper whose only job is to contain a real control.
  Elements below the fold are kept and marked `offscreen`.
- **What cannot be reached**: closed shadow roots and iframes. Open shadow roots
  are walked.
- **Cost**: ~20 tokens a line. `limit` (default 250, max 1000) caps the listed
  elements in document order and the header says how many there were — Hacker
  News is ~227, a Wikipedia article ~1,700.

The script is `crates/ferrox-shell/src/snapshot.js`; it returns JSON, and
`PageSnapshot::render` in `ferrox-api` turns that into the text above, where it
can be unit-tested.

## Acting on elements

`browser_click` and `browser_hover` take either a `ref` from the latest snapshot
or a CSS `selector` — exactly one; both, or neither, is an invalid call. A ref is
accepted as a snapshot prints it, so `[e8]` works as well as `e8`.

A click does what a person's would, in the same order: scroll the element into
the middle of the viewport, then `pointerover` … `mousemove`, `pointerdown`,
`mousedown`, focus, `pointerup`, `mouseup`, `click`, all at the element's centre.
A hover stops after `mousemove`. The reply names what was acted on in snapshot
form — `Clicked [e8] button "Pay now".` — so a selector also gets the element a
ref.

**It refuses rather than guess**, with a reason the model can act on:

| Situation | Reply |
|---|---|
| A ref and no snapshot since the page loaded | no snapshot has been taken since it loaded; refs do not survive a navigation |
| A ref the page never issued | there is no `e999` on this page |
| The element was removed after the snapshot | `e6` is stale — take a new snapshot |
| Hidden or zero-size | not visible; open the menu or section it is in first |
| Disabled (click only) | disabled, so clicking would do nothing |
| Something else is on top at its centre | covered by `[e14] generic "cookie banner"`; dismiss that first |
| The selector is invalid, or matches nothing | says which |

A selector that matches several elements acts on the first and **says so** in
the reply. A covering element that is one of the target's own `<label>`s is not
a refusal — that is how custom checkboxes are drawn.

**The events are synthetic** (`isTrusted` is false). Page handlers run, links
follow, checkboxes toggle and submit buttons submit, including through React's
root listener — verified on react.dev, where a click routes the app to `/learn`.
What does not happen: CSS `:hover` styles, so a menu that only opens in CSS will
not open on hover, and anything a site gates on `isTrusted`. The page reacts
after the reply is sent; take a new snapshot or screenshot to see the result.

The script is `crates/ferrox-shell/src/action.js`, sharing `page.js` with the
snapshot so a ref is resolved and described by the code that issued it.

### Typing, selecting, keys

`browser_type`, `browser_select` and `browser_press_key` take a target the same
way, resolved by the same code, with the same stale, hidden and disabled
refusals. They do **not** refuse a covered element: they act through focus, not
the pointer, and a person can Tab into a field a banner happens to overlap.

**Typing** replaces the field's contents unless `clear` is false, then goes in
key by key: `keydown`, `keypress`, the insertion, `keyup`. The insertion is
`document.execCommand("insertText")` — the browser's own editing path, so the
page gets `beforeinput` and `input` events that are **trusted**, and React,
Vue and the rest see a real edit. Verified on a React 18 controlled input and
select. If editing commands do nothing, the value is set through the native
setter with an `input` event, which frameworks also notice. A `change` event
follows. Text over 200 characters goes in as one insertion rather than key by
key. A newline is Enter. `submit: true` presses Enter afterwards.

The reply says when the field does not hold what was typed — a `maxlength`, an
input mask, keys the page cancelled — and quotes what it does hold, except in a
password field. Refused: anything that is not a text field (with a pointer to
`browser_select` or `browser_click`), read-only, disabled.

**Selecting** works only on a `<select>`. Each value matches an option by
`value`, then by visible label, then by label ignoring case. No match lists the
options; a disabled option, or several values for a single select, is refused.
`input` and `change` fire only if something changed. A `div`-built dropdown
with role `combobox` or `listbox` gets an error saying to click it open
instead.

**Keys** are a single character or a name — `Enter`, `Escape`, `Tab`,
`Backspace`, `Delete`, arrows, `Home`, `End`, `PageUp`, `PageDown`, `F1`–`F12`,
`Space` — with `Control+`, `Shift+`, `Alt+`, `Meta+` in front. Events carry
`key`, `code`, and the legacy `keyCode`/`which` that many sites still test. A
synthetic keydown has no default action, so the defaults a model relies on are
performed by the script — and only when the page did not cancel the keydown:

| Key | Default performed |
|---|---|
| Enter in a one-line field | Implicit submission: the form's submit button is clicked; with none, the form is submitted only if it has a single text field |
| Enter in a text area / editable | A line break / new paragraph |
| Enter on a link or button | Activates it, as a click |
| Space on a button, checkbox or radio | Activates it, after keyup |
| Tab / Shift+Tab | Moves focus in tab order (shadow roots and iframes not entered) |
| A character, Backspace, Delete in a text field | Edits it |
| Anything else, any Control/Alt/Meta chord | Events only — the reply says so |

With no target, the key goes to whatever has focus. The reply always says what
the key did, including when the page cancelled it.

## Waiting

`browser_wait_for` replaces "snapshot again and hope". It waits for one of:

| Given | Waits until | `state: gone` waits until |
|---|---|---|
| `ref` or `selector` | an element is visible (any match, for a selector) | none is — hidden or removed |
| `text` | it is in the page's rendered text, ignoring case and whitespace runs | it is not |
| neither | the document has loaded, the DOM has not changed for `quiet_ms` (default 500), and its requests are done (below) | — |

`timeout_ms` defaults to 10 s and is clamped to 100 ms–30 s. Success is
`After 1.2 s: [e3] button "Next" is visible.`, or `Already so: …` when it held
from the start, plus a line saying where the tab went if it navigated. A
timeout is an error with the last thing the page showed — `Nothing on the page
matches "#done".`, `The page is still changing: its last change was 40 ms
ago.` — and a pointer to snapshot or screenshot. A condition that can never
hold fails at once: an invalid selector, an unknown ref, waiting for a removed
ref to become visible.

**It survives navigation.** Waiting is a probe sent every 100 ms, not a script
that sits in the page, so a probe after a navigation answers for the new
document — type with `submit`, then wait for text on the page the form leads to.
A probe lost to the navigation is replaced after 2 s. The wait stays on the tab
it started in, and ends with an error if that tab is closed.

Settling is measured by a `MutationObserver` the first probe installs in each
document. Attribute changes count, so a page with a running animation or a
ticking clock never settles; wait for an element or text there instead.

**Requests.** A wait with no target also waits for what the page is fetching,
so the click that loads data is followed by a wait that returns once the data
is there. A settled page is held while a request less than 5 s old is open, or
one ended under 150 ms ago, and never for more than 5 s in all, whatever the
page does meanwhile. A wait that reaches its deadline while held succeeds; if
the page has been seen changing again since, or another page has loaded, it
times out as usual. The reply adds `1 request open over 5 s was
ignored: host/path` or `Requests were still going: host/path` when that
happens; the query string is never shown. Long polls and streams are therefore
waited for at most 5 s, and a page that polls in short requests is hardly held.

Requests are seen from the first command the model runs in a tab, so one
already under way then is missed. Suspending a hidden tab stops the watching
until the next command in it, with the same effect. Service workers, dedicated workers and
cross-site iframes are not seen. EventSource, WebSocket, beacon, media and
prefetch requests do not count. Waits for an element or text are not affected:
they remain the better choice when the model knows what it expects.

## Events

The browser keeps a numbered log of what happens in it, whoever caused it — the
model, the user, or a page opening a window — so a model can be told rather
than poll (`events.rs`):

| `type` | Fields | When |
|---|---|---|
| `tab_opened` | `url` | A tab was opened |
| `tab_closed` | — | A tab was closed |
| `tab_activated` | — | A tab became the one showing, which page tools act on |
| `navigation_started` | `url` | A new document began loading |
| `navigation_finished` | `url`, `outcome` (`loaded` / `failed` / `download`), `error?` | A load ended; `download` when the address was a file |
| `url_changed` | `url` | The URL changed without a new document (`#hash`, `pushState`), or the tab moved to or from a `ferrox://` page |
| `download_started` | `id`, `url`, `path` | A download began |
| `download_finished` | `id`, `path`, `outcome` (`completed` / `cancelled` / `failed`), `error?` | A download ended |

Every event has `seq`, `at_ms` (Unix milliseconds) and, except downloads,
`tab_id`. Tab changes are found by comparing the tab list with what the log saw
last, so every way a tab can open, close or be switched to is covered.

**Reading.** `browser_events` returns the events after `since`, oldest first,
and `next` — the number to pass as `since` next time. With no `since` it returns
the most recent ones. `types` and `tab_id` filter; an unknown type is rejected
rather than waited on for nothing. At most `limit` (default 50) are returned,
the newest kept; `missed` says how many after `since` were not returned — past
the limit, or older than the 1000 the log holds.

**Waiting.** With `wait_ms` (at most 30 s), a read that finds nothing holds
until a matching event happens, and replies with none if the time runs out —
an empty answer, not an error. With no `since`, it waits for the next thing
from now on. Because requests run concurrently, a model can start a wait and
act meanwhile: wait for `navigation_finished` and click, or for
`download_finished` and click the download link.

**Push.** A client that sends `resources/subscribe` for `browser://events` gets
`notifications/resources/updated` when new events arrive, and for
`browser://tabs` when one changes the tab list — bursts within 200 ms are one
notification. MCP clients use this to re-read the resource; none puts a server
notification in front of the model on its own, which is why the waiting read
exists. The browser tells the MCP thread how far the log has got through a
`watch` channel on the command bus (`EventMark`), not a command, so nothing is
written to the audit log for it.

## Page text

`browser_get_page_text` and the sidebar share one page-side script,
`crates/ferrox-shell/src/content.js`. It walks the rendered DOM rather than
reading `innerText`, so the result keeps a little structure: `#` to `######`
headings, `- ` list items, `| `-separated table cells, `[image: alt]` for
images with alt text, and `<pre>` kept verbatim. Hidden elements, scripts,
styles, SVG, canvas and frames are skipped.

`scope: "page"` (the default) is everything rendered in the body.
`scope: "main"` first picks the element holding the main content:

1. A `<main>` or `[role=main]`, or the page's only `<article>`, if it holds a
   fair share of the text.
2. Otherwise a Readability-style score: each paragraph-like element's text is
   credited to its parent and, at half weight, its grandparent; the best
   container wins once link-heavy ones are discounted.

Within it, navigation, headers, footers, asides, forms and elements whose id
or class says *nav*, *sidebar*, *cookie* and the like are dropped. When nothing
stands out — a link aggregator, a landing page — the whole body is used with
that chrome removed, and the result's first line says so, so the model is never
told it has an article's text when it does not.

Measured on 2026-12-15: a Rust book chapter goes from 30k to 26k characters
with the table of contents gone; on Wikipedia `<main>` is already the article,
so `main` saves little; Hacker News and example.com fall back to the page.

### PDFs

When the tab shows a PDF, `browser_get_page_text`, `browser://current-page`
and the sidebar give its text; `scope` is ignored. A reply is whole pages up
to about 10,000 estimated tokens:

```
[Read by asking the server for the document again; it may differ from what is on screen.]
[PDF, 60 pages]
--- page 1 ---
...
[Pages 1-19 of 60.]
[Call browser_get_page_text with from_page=20 for more.]
```

The first line is on every web PDF: WebView2 may answer from its cache or ask
the server, and does not say which. A `file:` PDF is read from disk and has no
such line. The sidebar sees the start of a long document only.

What cannot be read is said in words: password protected, scanned (use
`browser_screenshot`; there is no OCR), over 32 MiB, or a server that will not
send the file again (a POST result, a one-time link). **In a profile with
`allow_sites` or `deny_sites`, web PDFs are not given to a model at all**, as a
redirect of the second request cannot be seen; `file:` PDFs still are. How it
works: [ferrox-shell](modules/ferrox-shell.md#pdf-text).

## Browser → model: the AI sidebar

Toggled with the **AI** toolbar button, per tab. Two panes, AI and Bookmarks.

The flow is two-stage because page text extraction is itself async — see
[architecture.md](architecture.md#2-ai-sidebar--browser-asks-the-model). The
model is chosen **per profile** from a picker at the top of the pane — Claude
Opus 5.5 (`claude-opus-5-5`, the default), Sonnet 5.5, Haiku 5.5 or Fable 5.2
(`ferrox_ai::MODELS`) — and saved as `ai.model` in the profile's
`config.toml`, where any other model id can also be written by hand.
`max_tokens` is 16,000: current models think before answering and the thinking
counts against the cap, so the old 1,024 cut most answers short.

The sidebar sends the page's **main content** (`content.js` with
`scope: "main"` — see [Page text](#page-text)) with its title and URL. It is cut
to **8,000 estimated tokens** (`MAX_CONTEXT_TOKENS`), at the last paragraph
break, sentence end or space near the limit, and the system prompt tells the
model when the page was cut and roughly how much it is missing. Tokens are
estimated, not counted: about four ASCII characters a token, two for accented
Latin, Greek or Cyrillic, one for CJK — deliberately on the high side.

**Each tab keeps a conversation.** A follow-up is sent with the earlier
questions and answers — the last 20 turns (`MAX_HISTORY_TURNS`) — as plain
text, and with the page as it is *now*, so moving to another page and asking
again talks about the new page with the earlier answers still in view.
**New chat** forgets the tab's conversation. Answers that failed, or that the
model declined, are shown but never sent back. An answer cut off at the
length limit or declined ends with a line saying so rather than stopping
silently.

### API keys

Resolution order, decided in `poll()`:

1. The profile's stored key — `settings.anthropic_api_key` in that profile's
   `data.db`
2. `ANTHROPIC_API_KEY` from the environment

When neither is set, the sidebar shows an inline password field that writes the
key to the profile store, sealed with Windows DPAPI: only the Windows user who
saved it can unseal it, so a copy of the profile directory — a backup, a synced
folder — does not give the key away. It is no defence against other programs
running as that same user. A key an older version stored in plaintext is
sealed the first time it is read, and the plaintext scrubbed from the file.

## Security model

Stated plainly so it can be reasoned about:

| Concern | Where it stands |
|---|---|
| Model acts as the signed-in user | True, by design. Bounded only by which profile is connected. |
| Arbitrary JS execution | `browser_execute_js` runs anything, no sandbox — but asks the user first, by default. `javascript:` URLs are refused, so navigation is not a way around that. |
| Which tools | All 26 unless the profile's `[mcp]` `allow`/`deny` narrows them; enforced in the browser, not only hidden from the list. |
| Which sites | All, unless `[mcp] allow_sites`/`deny_sites` narrow them; navigation to a closed site and page tools on one are refused. URLs of other sites still appear in tab lists, history and events. |
| Confirmation | Tools named in `[mcp] confirm` (default `browser_execute_js`) wait for the user to allow them in the window, for the tab and site shown; so does changing a page on a `confirm_sites` site, and, with `confirm_submits`, any action that submits a form. The rest run on arrival. |
| Seeing what it did | Every command that reaches the browser is in the profile's audit log — tool, arguments, outcome, time — shown in the sidebar's Activity pane. |
| API key at rest | Sealed with DPAPI in SQLite, for the Windows user who saved it. |
| Page text to Anthropic | Only on explicit sidebar use; the page's main content, up to ~8,000 tokens, with its title and URL. |
| Cross-profile leakage | None found — isolation is per-directory and per-`WebContext`. |

The practical guidance: **give a model its own profile.** Profile isolation is
the only real containment boundary ferrox has, and it is a good one. A tool
allowlist narrows what a model can do there, and the audit log shows what it
did, `confirm`, `confirm_sites` and `confirm_submits` put the user in front
of the risky actions, and `allow_sites` keeps the model to the sites it
needs.
