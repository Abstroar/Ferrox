# Architecture

## The one decision everything follows from

ferrox does not implement HTML, CSS, or JavaScript. `wry` wraps the OS WebView
(WebView2 — Chromium — on Windows) and that renders every page. This was not the
original plan: phases 1 and 2 built a real DOM/style/layout/paint pipeline
(`ferrox-dom`, `ferrox-style`, `ferrox-layout`, `ferrox-render`) and it worked on
toy pages and broke on real ones. Those four crates were deleted.

The engine sits behind two traits in `ferrox-shell/src/engine.rs` — `Engine`
(one per profile, makes views) and `PageView` (one per tab: load, URL, scripts,
navigation, bounds, visibility, capture). WebView2 is the only implementation.
Nothing else in the shell names `wry`, so moving to another engine — CEF, a
Chrome driven over the DevTools protocol, WebKit elsewhere — is a second
implementation of those traits, not a rewrite.

The consequence is that ferrox's entire surface area is *around* the page. That
is also what makes it a good browser for a model to drive: the model gets a real
Chromium page with real cookies and a real login session, and ferrox provides the
control surface over it.

## Crates

```
ferrox (bin)                     src/main.rs — CLI, logging, MCP installer
└── ferrox-shell                 window, event loop, chrome, WebViews, MCP server
    ├── ferrox-api               typed command bus    (leaf)
    ├── ferrox-ai                Claude Messages API  (leaf)
    ├── ferrox-config            profiles, TOML, sessions
    ├── ferrox-store             per-profile SQLite   (leaf)
    ├── ferrox-net               HTTP for favicons    (leaf)
    └── ferrox-pdf               PDF text             (leaf)

ferrox-pdf-worker (bin)          src/pdf_worker.rs — reads one PDF, no browser code
└── ferrox-pdf
```

`ferrox-pdf-worker.exe` ships beside `ferrox.exe`, which starts it to read a
PDF in a process of its own ([modules/ferrox-pdf.md](modules/ferrox-pdf.md)).

`ferrox-ai` builds its own `reqwest` client rather than going through
`ferrox-net`; both use `native-tls`, so one binary links one TLS stack.

**The dependency rule: a crate may only depend on crates below it in that list,
and `ferrox-api` must stay a leaf.** `ferrox-api` defines the vocabulary the MCP
server and the event loop share; if it ever imported `ferrox-shell` the two would
be welded together and the MCP layer could no longer be tested on its own. It is
the one architectural invariant worth being strict about.

## What a running ferrox looks like

```
┌─ winit window ─────────────────────────────────────────────┐
│  egui chrome, rasterised on the CPU, blitted by softbuffer │
│  ┌──────────────────────────────────────────────────────┐  │
│  │ toolbar  48px   back · fwd · AI · ★ · address bar    │  │
│  ├──────────────────────────────────────────────────────┤  │
│  │ tabstrip 28px   groups, tabs, favicons, +            │  │
│  ├───────────────────────────────────┬──────────────────┤  │
│  │                                   │                  │  │
│  │   wry WebView2 child HWND         │  AI sidebar      │  │
│  │   — a real Chromium page —        │  300px, egui     │  │
│  │   one per tab, only the           │  (AI/Bookmarks)  │  │
│  │   active one is visible           │                  │  │
│  │                                   │                  │  │
│  ├───────────────────────────────────┴──────────────────┤  │
│  │ statusbar 20px  current URL                          │  │
│  └──────────────────────────────────────────────────────┘  │
└────────────────────────────────────────────────────────────┘
```

The chrome and the page are **not composited together**. egui paints only the
strips above, below, and beside the content area; the WebView is a native child
window that Windows draws over that region. `apply_webview_bounds()` and
`resize_webviews()` (`crates/ferrox-shell/src/lib.rs`) keep the
child window's rectangle in sync with the egui layout. This is why opening the
sidebar physically narrows the WebView rather than drawing on top of it — there
is no "on top of" available.

The initial window size lives at the top of `crates/ferrox-shell/src/lib.rs`;
the chrome's sizes are in `chrome/layout.rs`.

## Threads

Three, and the boundaries between them matter more than anything else in the
codebase.

| Thread | Runs | Owns |
|---|---|---|
| **Main** | winit event loop | Every `wry::WebView`, all egui state, `BrowserState` |
| **tokio runtime** | multi-threaded, owned by `BrowserState` | Claude requests, favicon fetches; PDF reading (`spawn_blocking`) |
| **`ferrox-mcp`** | single-threaded tokio, spawned only with `--mcp` | stdin/stdout JSON-RPC framing |

**A `wry::WebView` may only be touched from the main thread.** This is a
WebView2 requirement, not a style preference, and it is the constraint that
shapes the async design. Nothing may reach into a WebView from a task; work is
handed *to* the main thread and results are handed back over channels.

So every asynchronous path in ferrox has the same shape:

```
main thread            channel              worker
    │                                          │
    ├─ start work ──── mpsc/oneshot ─────────► │
    │                                          ├─ do the slow thing
    │  ◄─────────────── mpsc ──────────────────┤
    ├─ poll() drains the channel each frame
    └─ apply result to state
```

`BrowserState::poll()` is called from `about_to_wait` on every pass of the event
loop and drains every channel with `try_recv()` — it never blocks. The loop
sleeps with `ControlFlow::WaitUntil` for at most `POLL_INTERVAL` (16 ms), so a
result waits at most one tick in its channel. An MCP command does not wait:
the command bus wakes the loop through a winit user event. Waking is cheap;
painting is not, so the window repaints only on input, when `poll()` reports a
change, when an MCP command arrives, or when egui asks for a frame (a spinner,
a tooltip), and never more than once per `POLL_INTERVAL`. Idle, the process
uses about 0.5% of a core, against a whole core when it repainted every pass.

## The four data flows

### 1. Navigation

```
address bar / link click
  └─► TabState::navigate()            tabs.rs
        └─► PageView::load_url()       engine.rs (WebView2 via wry)
              └─► WebView2 fetches and renders — ferrox is not involved
                    └─► with_navigation_handler   ─► PageEvent::NavStarted
                    └─► with_on_page_load_handler ─► PageEvent::NavFinished
                          └─► poll() ─► update URL, write history, check
                                        bookmark, fetch favicon once per origin
```

ferrox never sees page bytes. The callbacks registered in
`WebView2::new_view` (`engine.rs`) are its only window into what the
page is doing, which is why `PageEvent` (`tabs.rs`) has only a handful of
variants: title, navigation start and finish, URL, history, and a
permission request.

### 2. AI sidebar — browser asks the model

Two stages, because extracting page text is itself asynchronous:

```
user types a question
  └─► TabState::ask_ai()                        tabs.rs
        └─► evaluate_script_with_callback(content_script(TextScope::Main))
              └─► callback ─► page_text_tx ─► (PageContext, question)

poll() drains page_text_rx                      tabs.rs
  └─► rt.spawn(AiClient::ask_stream(...))
        └─► SSE deltas ─► AiStreamEvent::Chunk ─► ai_reply_tx
poll() drains ai_reply_rx ─► append to the tab's ChatEntry, redraw
```

The response appears token by token because each `Chunk` lands in the channel and
the next frame renders whatever has accumulated.

### 3. MCP — model drives the browser

```
Claude Desktop
  │  JSON-RPC over stdio, one message per line
  ▼
ferrox-mcp thread          mcp.rs — parse, map tool name to BrowserCommand
  │  CommandSender::send().await
  ▼
ferrox-api command bus     tokio mpsc, capacity 64
  │
  ▼
main thread, about_to_wait app.rs — rx.try_recv() in a loop
  └─► dispatch_audited() ─► dispatch_command()  gate.rs, dispatch.rs
        ├─ synchronous commands  ─► oneshot reply immediately
        ├─ JS-injection commands ─► inject_js() registers an id in
        │                            mcp_pending_js; poll() routes the
        │                            callback back to it by that id
        └─ Screenshot            ─► capture_viewport() does the same through
                                     mcp_pending_capture; the bytes come from
                                     the DevTools protocol (capture.rs)
```

Both deferred paths share one implementation, `PendingMap<M>`, because they share
the whole problem: a WebView2 callback that arrives later, on this same thread,
and must reach the request that issued it or expire rather than strand it.

This is the path that makes ferrox interesting, and it is documented in full in
[llm-integration.md](llm-integration.md).

### 4. Profiles and storage

```
--profile work  ─or─  profile picker
  └─► ferrox_config::load_or_create_profile()
        └─► %APPDATA%\ferrox\profiles\work\
              ├── config.toml    theme, startup, network   (ferrox-config)
              ├── session.json   open tabs and groups      (ferrox-config)
              ├── data.db        history, bookmarks, key   (ferrox-store)
              └── WebView2 data  cookies, cache, storage   (wry WebContext)
```

Isolation is a filesystem guarantee, not a runtime flag. Each profile gets its
own `wry::WebContext`, so two profiles can hold two different
logins to the same site simultaneously.

## Where the seams are

Worth knowing before changing anything:

- **The chrome is components placed by a layout**: `chrome/layout.rs` names
  each part (toolbar, tabs, sidebar, approval bar, shelf, status bar, find
  bar), says
  which edge of the window it sits against and how thick it is, and works out
  the rectangle left for the page from the same data, so the panels and the
  page view cannot disagree. `draw_chrome` (`chrome/mod.rs`) draws each
  component that is showing, slot by slot, in the order egui must lay them
  out; the panels live in `chrome/` beside it. Each still does
  layout, input and state mutation together, and deferred-mutation patterns
  (`activate_idx`, `close_idx`, `toggle_group`) remain where egui's borrow of
  `state` conflicts with mutating it mid-render. `draw_tab_strip` is the
  largest, at about 145 lines.
- **The chrome is drawn on the CPU, on purpose.** `egui_software_backend`
  rasterises it into a softbuffer. A GPU renderer would cost 80–280 MB to
  draw a toolbar; see [performance.md](performance.md).
- **What needs WebView2 or the event loop is not unit-tested.** The rest of
  `ferrox-shell` is reachable: `testing.rs` builds a real `BrowserState` on a
  stand-in window (`HostWindow`) and engine (`Engine`), so tests draw and
  press the whole chrome. It has 209 tests. Elsewhere: `ferrox-api` (40), `ferrox-ai` (28),
  `ferrox-config` (17), the `ferrox` binary (6), `ferrox-net` (4), `ferrox-store` (22).
