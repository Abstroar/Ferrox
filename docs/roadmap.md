# Roadmap

## Where this is going

ferrox's thesis is that the interesting artifact is not a browser with an AI
feature — it is **a browser built to be operated by a model**, where the model
gets a real, logged-in, rendered page and a control surface over it.

Measured against that, the control surface is now real: a model can see the
page (snapshots, screenshots), act on it by element (click, type, select,
keys), wait for it, be told when it changes, and be held to the tools and
sites a profile allows, asking the user first where it should. What is left
is making ferrox **good enough to use every day**: light and fast enough to
leave open, and filling the few gaps in what a model can read.

Everything below is ordered by that priority. What is finished is recorded
under [Done](#done).

Delivery is tracked unit by unit in `_internal/tracker.md`, which slices these
sections into single-session increments and records what shipped when. This
document stays the statement of intent; the tracker is only its schedule.

---

## Now — fast and light enough to use every day

Measured with `tools/perf` ([performance.md](performance.md)): one tab costs
about 89 MB across all processes, ferrox itself 16 MB, each further tab
30–45 MB, and an idle window about 0.5% of a core. In order of what each
would buy:

- ~~**Suspend background tabs.**~~ **Done** (2026-12-16): a tab hidden for
  `[tabs] suspend_after_minutes` (default 10) is suspended with
  `TrySuspend` and resumed when shown. Five large tabs hidden: 372 → 149 MB
  in all. See [ferrox-shell.md](modules/ferrox-shell.md#tab-lifecycle).
- ~~**Wake on every channel.**~~ **Done** (2026-12-16): the loop ticks
  every 16 ms only while something is in flight, and otherwise sleeps up to
  a second; WebView2's callbacks wake it as window messages, other threads
  through `wake_loop`. Idle wake-ups 63 → 14.5 a second. Cost seen: a
  viewport screenshot after idle took about 25 ms longer (333 against 308
  ms, three alternating runs each); navigate unchanged.
- ~~**Full-page screenshots without resizing the page.**~~ **Done**
  (2026-12-16), and it was a bug fix: the resize method came back black
  below the first screenful (since viewport captures switched to
  `fromSurface: false`), and stretched `100vh` sections to the whole
  document. Now one `captureBeyondViewport` call; 1–2 s on a long page,
  0.25 s for a page that fits. Chromium leaves the page without its
  scrollbar after such a capture and ignores the DevTools calls to undo it;
  a one-pixel resize of the view and back restores it.
- ~~**Repaint only what changed on screen.**~~ **Done** (2026-12-27): each
  frame is compared with the last (`paint.rs`; the renderer keeps its dirty
  tiles to itself). One that looks the same is neither drawn nor copied, and
  otherwise only the areas that changed are copied. Four alternating runs
  each: copying 0.46 → 0.10 ms, a whole repaint 1.55 → 1.18 ms, the shell's
  memory unchanged at 16 MB.

Run `python tools/perf/run.py --compare tools/perf/baseline.json` before and
after each, and re-save the baseline when one lands.

## Now — presentable

The chrome should look like a finished browser: not a copy of one, but up to
the standard of Zen or Firefox. Each item's state is kept here, and its
detail below.

| Item | State |
|---|---|
| One theme for the whole chrome | Done |
| Real icons and a real font | Done |
| Tabs down the side, by default | Done |
| Where the model is working (tab marker) | Done |
| Checked by eye with the development tools | Done |
| Find in page visible (it was hidden behind the page) | Done |
| Shelf and approval bar on the theme | Done |
| A second download from a page never starts | Done: asked in a permission bar; Allow needs a check by hand |
| A group's name as a flat row in the side list | Done |
| Address bar: emphasise the site | Done |
| Less fixed chrome: link overlay, status bar only when needed | Done; the bubble needs a check by hand |
| Show the model's current step | Done |
| Sidebar panes on the theme | Done |
| Memory re-measured after the fonts | Done |
| Screenshot tests of the widgets and the whole chrome | Done |

- **One theme for the whole chrome** — `chrome/theme.rs`; `[theme]` and
  `[ui]` in `config.toml`.
- **Real icons and a real font** — Phosphor icons, and the system UI font
  (Segoe UI) read from Windows rather than a bundled one, which would have
  meant downloading and shipping a font file.
- **Tabs down the side, by default** — `[ui] tabs = "side" | "top"`. Later: a
  narrow, icons-only list.
- **Where the model is working** — a dot on the icon of a tab the model read,
  acted on or opened in the last 4 seconds.
- **Checked by eye** with the development tools: side and top tabs, light and
  dark, a group, the sidebar, typing in the address field and the group
  name. It found that Enter in the group-name input never made the group
  (fixed, with a test) and that two icons had their font's private character
  as their accessible name (fixed). The second pass, of the shelf, the
  approval bar and find in page, found two more:
  - **Find in page was invisible.** The find bar was an egui `Area` over the
    page's corner, and the page is a native window above egui, so Ctrl+F
    opened a bar no one could see. It is now a component under the toolbar,
    with previous and next, and the page moves down while it is open.
  - **A second download from a page never starts.** Clicking a second
    download link on the same page, without a real user gesture as the
    model's clicks are, makes WebView2 ask for the
    `MULTIPLE_AUTOMATIC_DOWNLOADS` permission. ferrox does not answer
    permission requests, nothing shows on screen, and the download never
    begins, so the model can download one file per page. **Decided: ask
    the user**, as Chrome does. Every permission request (downloads, camera,
    location, notifications …) now waits in a bar under the toolbar with
    Allow and Block, which the development tools may not press (see
    [ferrox-shell.md](modules/ferrox-shell.md#permissions)). Checked live: a
    page starting three downloads shows the bar after the first, the tools
    are refused, and navigating away clears it. *Not yet seen:* Allow
    pressed with the real mouse letting the rest through. Later:
    remembering an answer per site.
- **Shelf and approval bar** — on the theme: each download a small card
  with a file icon, icon buttons for cancel, show in folder, clear and hide;
  the approval bar on the raised surface with a warning icon.
- **A group's name in the side list** — a flat row in the group's colour,
  like New tab.
- **Address bar** — the rounded field and flat icon buttons, and the site
  standing out from the rest of its address (the host after any user name,
  so `paypal.com@evil.test` shows `evil.test`).
- **Less fixed chrome** — the status bar shows only for a notice
  (`[ui] status_bar = true` keeps it), and the link under the pointer is
  WebView2's own bubble over the page, which wry turns off and ferrox turns
  back on. *Not yet seen:* the bubble shows only for the real mouse
  pointer, which the development tools do not move; hover a link by hand to
  check it. Later: tabs and controls drawn into the title bar.
- **Show what the model is doing** — beyond the marker, the address field
  ends with the model's last step in that tab ("Clicking e12"), for the same
  four seconds. Never what it typed. No other browser has this; it is
  ferrox's own.
- **Sidebar panes** — a segmented control picks the pane; the AI pane's
  question box is a rounded field with a send button inside, and each
  question sits in a card over its answer; bookmarks are flat rows with a
  remove button; the activity log is spaced, with its detail in the weak
  colour.
- **Memory** — re-measured with `tools/perf` and the baseline re-saved: the
  shell is 16 MB (USS) against 13.5 MB before, the two fonts' cost; one tab
  in all is 89 MB against 84. A build from before the theme, run the same
  night, still measured 13.5 MB, so the difference is the change and not the
  machine. Repaints take 1.5 ms (p50) against 1.3. The run also showed that
  the animated page's CPU swings with whether the screen is on (see
  [performance.md](performance.md#last-measured)).
- **Keep the look from slipping** — screenshot tests of the chrome's
  widgets, light and dark (`chrome/snapshot.rs`; see
  [development.md](development.md#screenshot-tests)). They need no GPU and
  no new crate: the widgets are rasterised by the backend the window uses,
  rather than by `egui_kittest`'s wgpu renderer. The whole window has them
  too (2026-12-27): the engine now holds the real window and `BrowserState`
  only a small trait of it, so tests run the real browser state on stand-ins
  and press its buttons (`testing.rs`). The first run found the permission
  bar 2 px too tall, with its edge under the page, and the approval bar
  drawing the site over the request in a narrow window; both fixed.

**Principle: layout is configuration, not constants.** Build this section on
a structure that will not need undoing:

- **Theme values come from the profile.** Spacing, radii, colours, type and
  bar sizes live in `config.toml` (with defaults), not in Rust constants.
- **The chrome is made of components placed in slots** — done
  (`chrome/layout.rs`): each part is a named component, a `Layout` says which
  edge each sits against, and the page's rectangle is worked out from the
  same data, read from the profile's `[ui]`.

Defaults ship for every choice, and only a few values need to exist at first
(tabs `side` | `top`). The full set of options belongs under Later, and so do
widgets: with components and slots in place, a widget is one more component.

## Now — the model's control surface

This is the substance of the project, and most of it is done.

### Vision

**Screenshots — viewport and full page are done, and both are affordable.**
`browser_screenshot` returns the active tab's visible area, or with `full_page`
the whole document up to 4096 px, as an image block captured through the
DevTools protocol (`Page.captureScreenshot`, about 0.2 s), sized to a pixel
budget and captioned with what was delivered. With a `ref` or selector it captures one element, cropped to
its box. See [llm-integration.md](llm-integration.md#screenshots). Vision has
no open items.

### Structured interaction

**Seeing and pointing are done.** `browser_snapshot` lists what is
interactable, each element with a `ref` that stays valid until navigation, and
`browser_click` / `browser_hover` / `browser_type` / `browser_select` /
`browser_press_key` act on a ref or a selector — see
[llm-integration.md](llm-integration.md#acting-on-elements).

**Waiting is done too**: `browser_wait_for` waits for an element, text, or the
page settling, across navigations — see
[llm-integration.md](llm-integration.md#waiting). It is asked for, not pushed:
pushing is the next section.

### Notification

**Browser events are done**: tabs, loads and downloads are logged, read and
waited for with `browser_events`, and pushed to subscribed clients as
`browser://events` updates — see
[llm-integration.md](llm-integration.md#events). Network idle is part of
`browser_wait_for` rather than an event: a model is not shown pushes, and a
wait costs the same call. Still open: DOM changes beyond what
`browser_wait_for` covers.

### Better page context

- **PDF text, what is left.** Tools and the sidebar read a PDF's text
  ([llm-integration.md](llm-integration.md#pdfs)). Not yet: web PDFs for a
  model in profiles with site rules, POST results and one-time links (all three
  need the response caught as it arrives, the DevTools `Fetch` domain), PDFs
  in frames, `blob:` PDFs, and OCR for scans.

---

## Then — safety, and making this usable by other people

The capabilities above make ferrox genuinely powerful. Shipping them without
this section would be irresponsible.

- ~~**Confirmation for more than named tools.**~~ **Done** (2026-12-16):
  `[mcp] confirm_sites` asks before the model changes anything on the sites
  it names, and `confirm_submits` before any action that submits a form
  (the page is asked first, by `submit.js`). "Allow for this session" covers
  the tool on that site only. Both off by default. Checked live: a plain
  click ran in 15 ms; a submit click and Enter in the form's field waited in
  the bar and were refused unanswered; reading a `confirm_sites` page ran,
  clicking on it asked. Not yet: knowing which sites the profile is signed
  in to, to ask there without a list.

Profile isolation is ferrox's main containment boundary. Tool and site limits
and confirmation now sit inside it.

---

## Later — product

- **Move a tab to another profile.** Each profile is its own process, so this
  means handing the URL to another ferrox instance.
- **A configurable layout.** Building on the settings started under
  Presentable: compact and roomy densities, hiding or moving each bar,
  per-profile layouts, and all of it editable from `ferrox://settings`.
- **Widgets.** Small panels the user adds to the chrome (a clock, notes,
  what the model is working on), placed like any built-in component. Whether
  others can write them, and how, is a question for then.

## Open questions

- **Which Chromium, and how.** ferrox uses the system WebView2 runtime through
  `wry`. Embedding Chromium as a library (CEF) or driving a bundled Chrome
  would give more control: versions, flags, process sharing. The deciding
  measure is **memory**. CEF keeps Chromium's one-renderer-per-site model, so
  the per-tab cost is unlikely to fall by itself; the case would have to be
  made by what it lets ferrox do about that. The engine already sits behind
  `Engine` / `PageView` (`engine.rs`), so trying one is an addition, and
  `tools/perf` can weigh it the same way.
- **Which platforms, and in what order.** ferrox runs only on Windows today,
  but most of the stack is cross-platform (winit, egui, softbuffer; `wry`
  also drives WKWebView on macOS, WebKitGTK on Linux and the system WebView
  on Android and iOS). The Windows-only code is mostly confined to
  `engine.rs` (WebView2 calls: downloads, DevTools-protocol screenshots),
  `capture.rs` and `secret.rs` (DPAPI), each with a non-Windows stub.
  - *macOS and Linux* are a port: replace those pieces (screenshots without
    the DevTools protocol, the Keychain or Secret Service for the key,
    downloads) and run the tests and `tools/perf` there. A Chromium engine
    (above) would make page behaviour the same everywhere; WebKit would not.
  - *Phones* are a different product. iOS requires WebKit, does not let an
    app run a local MCP server that Claude Desktop starts, and limits
    background work; a phone would more likely be a companion that a model
    drives remotely, with a touch-first chrome. Android is more open but has
    the same shape.
  Keep new platform code behind `Engine` / `PageView` and `cfg` in the same
  few files, so the ports stay possible.
- **Is a Chromium base what makes a browser bloated?** Chromium-based
  browsers have a name for bloat, and it is not yet clear how much of that
  comes from Chromium and how much from what each vendor adds on top
  (wallets, rewards, shopping, news, assistants). It matters to ferrox in two
  ways. WebView2 is Edge's runtime, so it may bring Edge's background
  services: SmartScreen checks, diagnostic data, the component updater. And
  any engine change (above) could bring more. **Measured 2027-01-01**
  ([performance.md](performance.md#what-ferrox-runs-and-sends-when-idle)):
  WebView2's extras cost network requests and about 25 MB of disk a profile,
  not memory, and no switch tried saved memory. Still to decide: whether to turn
  off Edge's remote configuration, and whether component updates and
  SmartScreen should be settings; each gives up some protection. Still to
  explain: one connection to Microsoft 365 that the net log does not show.

---

## Engineering debt

Not urgent, but it compounds.

- ~~**Test the chrome.**~~ **Done** (2027-01-01): tests in `chrome/` press the
  bars' buttons, the tab menus, the sidebar's panes, the `ferrox://` pages and
  the profile picker, and check what the browser, the store and the page were
  told. What the window does with the picker's choice (`app.rs`) and the
  keyboard shortcuts other than Escape are not covered.
- **The chrome for screen readers.** The development tools turn on egui's
  AccessKit tree in their builds only. Turning it on for every build, and
  connecting it to Windows UI Automation (`egui-winit`'s `accesskit`
  adapter), would let screen readers use the chrome, and give tests a second
  way to find and press its buttons.
- ~~**Split `ferrox-shell/src/lib.rs`.**~~ **Done** (2026-12-16): from
  ~5,700 lines to ~680. `BrowserState` stays in `lib.rs`; tabs, downloads,
  the sidebar chat, the session, URLs, the profile picker, the event loop,
  the page scripts, waits, captures, callback maps, the command gate and
  dispatch are each a module with their own `impl BrowserState` block and
  tests. `tabs.rs` (~1,200) is now the largest after `mcp.rs`.
- **Dependencies behind.** `wry` 0.40 (current 0.58) and with it
  `webview2-com` 0.30 and `windows` 0.56. egui is held at 0.34 by
  `egui_software_backend`.

---

## Done

- **Clippy is clean** (2026-12-16): the seven warnings older than the
  profiling work are fixed, none of them a change in behaviour.

For context on how the current shape came about.

- **Phases 1–2 — custom engine, then abandoned.** `ferrox-dom`, `ferrox-style`,
  `ferrox-layout`, `ferrox-render` were built and deleted. They proved the
  architecture and could not render real pages. Replaced by `wry`/WebView2.
- **Phase 3 — chrome.** Multi-tab, address bar, back/forward/reload, keyboard
  shortcuts, tab groups, profile picker, per-profile theming and `WebContext`
  isolation.
- **Phase 4 — polish.** Session persistence, address-bar history suggestions,
  Ctrl+F find, favicons, AI SSE streaming, per-profile API keys.
- **Phases MCP-1 to MCP-3 — the LLM surface.** `ferrox-api` command bus, the
  MCP stdio server inside `ferrox-shell` (17 tools then, 26 now), three
  `browser://` resources,
  and `--mcp-install` for Claude Desktop. Built by hand on `serde_json` rather
  than with `rmcp`.
- **Documentation pass.** These documents; deleted the broken `gpu` feature and
  its 589-line dead module; fixed a UTF-8 truncation panic; moved logging to
  stderr so it cannot corrupt the MCP transport. Details in
  [`_internal/decisions.md`](_internal/decisions.md).
- **`browser_screenshot`.** The first unit of the Vision track. WebView2's
  `CapturePreview` reached through `wry`'s controller handle, routed back through
  a generalised `PendingMap`, and returned as an MCP `image` block. Viewport only
  — see [Vision](#vision) for the rest.
- **A size budget for captures.** `format` (`png`/`jpeg`) and `max_width`, plus
  a ceiling the caller cannot raise: a 1568 px long edge and ~1.15M pixels. Every
  capture arrives captioned with its dimensions, and with what it was scaled down
  from when that happened. The budget counts **pixels, not bytes** — measuring
  found that downscaling a page of text makes the PNG *larger* while cutting its
  token cost tenfold.
- **Full-page capture.** `full_page: true` stretches the WebView to the
  document, captures, and restores size and scroll. Capped at 4096 px with the
  caption saying when the document was taller, and it re-measures after the
  resize, because pages laid out in `vh` grow when the viewport does.
- **`browser_snapshot`.** The first unit of Structured interaction: visible
  interactive elements with roles, names, values and states, each with a `ref`
  held in a page-side registry that survives across snapshots and dies with the
  document.
- **`browser_click` and `browser_hover`.** By snapshot ref or CSS selector, with
  refusals instead of guesses — stale ref, hidden, disabled, or covered by
  something else. `browser_get_url` now follows same-document navigations.
- **`browser_type`, `browser_select`, `browser_press_key`.** Typing through the
  browser's own editing path, so frameworks see trusted input events; native
  `<select>` by value or label; keys with the browser's default actions
  (Enter submits, Tab moves focus) performed unless the page cancels them.
- **Element capture.** `browser_screenshot` with a `ref` or selector: scrolled
  into view, cropped to the element's box, captioned with its snapshot name.
- **`browser_wait_for`.** An element visible or gone, text present or gone, or
  the page settled; polled by probe, so it keeps waiting across a navigation.
- **MCP framing that real clients speak.** The server read only
  `Content-Length` frames; MCP stdio is one JSON message per line. Both are
  read now, so Claude Desktop and Claude Code can actually connect.
- **Readable page text, main content, and a token budget.** `content.js`
  serialises the page with `#` headings, `- ` list items and blank lines
  between blocks, and with `scope: "main"` keeps only the main content, the
  way a reader mode picks it. The sidebar sends the main content, title and
  URL, cut to ~8,000 *estimated* tokens at a paragraph or sentence, and tells
  the model when it was cut.
- **Sidebar conversations and a model per profile.** Follow-ups carry the tab's
  earlier turns; a picker chooses the model (Claude Opus 5.5 by default) and
  saves it as `ai.model`; `max_tokens` is sized for models that think; cut-off
  and declined answers say so.
- **Dead HTTP cache deleted.** `ferrox-store`'s `http_cache` table and
  `cache_*` functions, and `ferrox-net`'s conditional GET and `file://` path —
  two halves of a cache WebView2 made unnecessary.
- **Storage failures are visible.** Logged, shown in the status bar until
  dismissed, and returned to the model as errors by the MCP history and
  bookmark tools instead of `OK` or an empty list.
- **Command-line parsing.** Unknown flags are errors, `--help` and `--version`
  exist, `--mcp-install --profile <name>` installs a server for one profile,
  and `--mcp-install` no longer doubles path separators or replaces a config
  file it cannot parse.
- **`draw_chrome` split** into one function per panel.
- **winit `ApplicationHandler`.** The event loop is an `App` run by `run_app`,
  clearing the last two compiler warnings.
- **Redraw only when something changed.** Idle CPU went from a whole core to
  under 1%; channels are still drained every 16 ms.
- **Native back/forward/reload**, with the buttons greyed out when there is
  nowhere to go, and an address bar that follows `#hash` and `pushState`
  navigation (WebView2's `HistoryChanged` and `SourceChanged`).
- **Page engine behind a trait.** `engine.rs`: `Engine` and `PageView`, with
  WebView2 the one implementation, so a future engine is an addition.
- **API key sealed with DPAPI.** Stored keys are encrypted for the Windows
  user, and old plaintext keys sealed and scrubbed on first read.
- **Site limits.** `[mcp] allow_sites` and `deny_sites` keep a model's
  navigation and page tools to the sites a profile names.
- **Asking before risky tools.** `[mcp] confirm` holds a request until the
  user allows it in a bar above the status bar, for the tab and site shown;
  JavaScript asks by default.
- **`browser_events`.** A numbered log of tab, load and download events,
  read after a cursor, filtered, and waited on; `browser://events` and
  `browser://tabs` can be subscribed to.
- **Settings, history and bookmark pages.** `ferrox://settings` edits the
  profile and applies it live; `ferrox://history` searches, removes and clears;
  `ferrox://bookmarks` filters, renames and removes. ⚙ in the toolbar, Ctrl+,
  Ctrl+H and Ctrl+Shift+O open them.
- **Moving tabs between groups.** Right-click a tab to move it, a group to
  ungroup or close it; empty groups disappear.
- **Downloads shelf.** Progress, cancel and show-in-folder for each download,
  WebView2's flyout replaced; `downloads.dir` chooses the folder. A link that
  downloads is no longer reported to a model as a failed load.
- **Load failures are reported.** `browser_navigate` waits for the page and
  returns an error naming why a load failed; failed loads stay out of history.
  The page shown is WebView2's own error page, which already explains the
  failure, so ferrox does not draw its own.
- **Session restore.** Tabs, groups and the active tab come back at launch,
  on by default; saved every 2 s when changed and on close, crash-safe.
  Background tabs load when first shown.
- **Search from the address bar.** Input that is not a URL is searched for,
  with DuckDuckGo by default (`search.engine`).
- **History pruning.** Visits older than `history.keep_days` (90) are deleted
  when a profile opens.
- **Tab closing fixed.** Closing a background tab no longer leaves two pages
  drawn over each other; closing the last tab gives a genuinely fresh tab.
- **Tool allowlist per profile.** `[mcp]` `allow` and `deny` in `config.toml`;
  disallowed tools are left out of `tools/list` and refused if called.
- **Audit log.** Every MCP command that reaches the browser is recorded in the
  profile's store before it runs and finished when answered, and shown in the
  sidebar's Activity pane.
- **Schema versioning in `ferrox-store`.** Numbered steps tracked in
  `user_version`, each in a transaction; a database from a newer build is
  refused rather than misread.
- **A `--mcp` browser exits with its client.** When stdin closes, the session
  is saved and the process ends, instead of leaving an orphaned window.
- **`ferrox-pdf` deleted.** It was never depended on. A page with no readable
  text — a PDF among them — is now named to the model as unreadable instead of
  sent as nothing.
- **Cleanup and correctness pass.** The list that used to head this document:
  - JS results are routed by request id instead of FIFO order, so two
    concurrent JS commands can no longer swap answers, and a callback that never
    fires now expires instead of stranding its caller. Page text and HTML are
    also decoded out of their JSON encoding on the way back.
  - Escape resolves against what is open — find bar, then group input — and
    never exits the application.
  - `TakeScreenshot` and `BrowserResponse::Screenshot` deleted. The enum no
    longer promised a capability `wry` could not provide. Both have since
    returned as `Screenshot` / `Image`, backed by real bytes — see
    [Vision](#vision).
  - One TLS stack: `ferrox-ai` moved from `rustls` to `native-tls`, matching
    `ferrox-net` and the OS certificate store.
  - `Cargo.lock` un-ignored, so builds of a commit are reproducible.
  - The four inert settings resolved: `theme.text_color`, `network.proxy`, and
    `startup.homepage` are wired up; `theme.toolbar_position` is deleted.
  - `ferrox-net` has connect and request timeouts, and takes its proxy from the
    profile.
  - Tests: 73 offline, up from 31 — 26 in `ferrox-shell`, which had none, and an
    extracted `ferrox-ai` SSE parser tested against splits mid-line and
    mid-UTF-8.
- **Profiling.** `tools/perf/run.py` drives a fixed scenario and weighs every
  process; a `profiling` build records `tracing` spans to a Perfetto trace
  ([performance.md](performance.md)). The first run found screenshots taking
  1.0–1.6 s and chrome repaints 6.6 ms; they now take 0.3 s and 3.1 ms.
- **Chrome renderer.** egui upgraded from 0.29 to 0.34 to use
  `egui_software_backend`, a SIMD CPU renderer that redraws only what
  changed; the hand-written rasteriser is gone. A GPU renderer was measured
  and turned down: 80–280 MB more memory to draw a toolbar. Repaints are
  capped at one per 16 ms, and MCP commands wake the event loop.
- **The chrome as components.** The drawing code moved out of `lib.rs` into
  `chrome/`; `chrome/layout.rs` names each part of the chrome, places it
  against an edge of the window, and works out the page's rectangle from the
  same data, replacing the fixed-size constants.
- **Development tools over MCP.** The `dev-tools` feature adds seven `dev_`
  tools: capture the whole window, list the layout and the chrome's widgets
  (from egui's accessibility tree), press and type into them, change a
  setting for the session, and read frame times and memory. The approval bar
  and `[mcp]` settings are out of their reach.
