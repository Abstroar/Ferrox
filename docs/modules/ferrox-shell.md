# ferrox-shell

**Window, event loop, browser chrome, WebView hosting, and the MCP server.**

The only crate with a real public API surface of one function, and by far the
largest: about 9,500 lines in its top-level files and the `chrome/` module
besides, tests included. The biggest are `mcp.rs` (~2,400), `tabs.rs`
(~1,200), `capture.rs` (~860) and `lib.rs` (~680). Everything that is not
pure data lives here.

```rust
pub fn run(profile_name: Option<String>, mcp: bool) -> anyhow::Result<()>
```

That is the entire public API. It returns when the window closes.

## Responsibilities

- Owns the winit event loop and the single OS window
- Rasterises the egui chrome on the CPU and blits it with softbuffer
- Marks its frames, event-loop ticks and MCP commands with `trace`-level
  `tracing` spans, which a profiling build records ([performance.md](../performance.md))
- Creates and positions one page view per tab through the page engine (`engine.rs`; WebView2 via `wry`)
- Holds the tokio runtime that background work runs on
- Owns `BrowserState`, the whole of a browsing session
- Hosts the MCP server thread and applies its commands (`mcp.rs`)
- Records every MCP command in the profile's audit log and shows it (`audit.rs`)
- Keeps a numbered log of tab, load and download events for `browser_events` (`events.rs`)
- Holds what `[mcp] confirm`, `confirm_sites` and `confirm_submits` ask about until the user allows it (`approval.rs`)
- Keeps the model to the sites `[mcp] allow_sites`/`deny_sites` allow (`sites.rs`)
- With the `dev-tools` feature, offers MCP tools that see and drive the chrome
  itself (`devtools.rs`)
- Reads the text of a PDF in a tab, through the PDF worker (`pdf.rs`)
- Captures the page through WebView2's own API, and sizes the result to fit a
  pixel budget (`capture.rs`)

It does **not** render pages, parse HTML, or speak HTTP for page loads. Those
belong to WebView2.

## Source map

By file. No line numbers: they drift with every change, so search for the
symbol. `BrowserState` is defined in `lib.rs`, and each file below adds its
own `impl BrowserState` block for its part of the job. The modules reach
each other through `use crate::*`: `lib.rs` imports what they share.

| File | What |
|---|---|
| `lib.rs` | `BrowserState` and its core: `new`, `poll`, `needs_ticks`, the page's rectangle (`page_bounds`, `resize_webviews`), navigation, browser pages, settings, bookmarks. Also `VIEWPORT_W`/`VIEWPORT_H` and `SidebarTab` |
| `app.rs` | `run`, `Startup`, `Ui` (with `Ui::renderer`: egui's output → the softbuffer), `App`, the winit `ApplicationHandler` — see "Event loop". `POLL_INTERVAL`, `IDLE_WAIT`, `wake_loop`, `handle_escape` |
| `picker.rs` | The profile picker, `choose_startup`, `resolve_startup_profile` |
| `tabs.rs` | `TabState` (per-tab state, navigation, history recording, the AI request, its `poll()`), `PageEvent`, `LoadOutcome`, `PermissionAsk`, `InternalPage`, `TabGroup` and `StripMenu`, the model's tab marker (`marks_tab`, `step_words`), `new_view`; opening, closing, switching, suspending and grouping tabs |
| `testing.rs` (tests only) | `Browser`: a real `BrowserState` on a stand-in window and engine, with the chrome drawn and pressed headlessly |
| `paint.rs` | `LastFrame`: what of the window each frame repaints — see [Rendering the chrome](#rendering-the-chrome) |
| `downloads.rs` | `Download`, `human_bytes`, the shelf |
| `chat.rs` | `ChatEntry`, `AiStreamEvent`, `ai_model`, `chat_history`, asking the sidebar's model |
| `persist.rs` | Saving and restoring the session; `StorageHealth`, `open_store_for_profile` |
| `urls.rs` | `page_origin`, `records_history`, `address_to_url` |
| `gate.rs` | `dispatch_audited` and what it checks — tool policy, sites, approvals (`must_confirm`, `ask_approval`), the form-submit check (`submit.js`) |
| `dispatch.rs` | `dispatch_command`, one arm per command, and `inject_js` |
| `scripts.rs` | `JsTransformer` (raw JS result → the right `BrowserResponse`), `page_script` and the `content`/`snapshot`/`action` script builders, `PageText` |
| `pending.rs` | `PendingMap<M>`: in-flight WebView2 callbacks, keyed by id; aliased as `PendingJsMap` and `PendingCaptureMap` |
| `waits.rs` | `WaitJob`, its probe script and timing, `browser_wait_for`'s replies |
| `netidle.rs` | `NetTracker`: a tab's open requests, and whether they hold a settled wait; `parse_cdp`. Pure, no browser or clock |
| `shots.rs` | `capture_viewport`; `FullPageJob` (measure, then one capture beyond the viewport) and `ElementShotJob` (measure, paint, capture, crop) |
| `pdf.rs` | `PdfJob` state machine, its askers and the per-tab cache — see [PDF text](#pdf-text) |
| `cdp.rs` | One DevTools protocol call on a page, behind `PageView::devtools` |
| `chrome/` (its own module) | The UI. `layout.rs`: `Component`, `Slot`, `Sizes`, `Layout` (from `[ui]`) and `page_rect`. `theme.rs`: `Theme` (`[theme]` → colours and egui's style), `fonts`, and the shared widgets `icon_button`, `icon_toggle` and `tab_item`. `mod.rs`: `draw_chrome`. `toolbar.rs`, `tabs.rs`, `sidebar.rs` (AI, Bookmarks and Activity panes), `bars.rs` (approval bar, permission bar, shelf, find bar, status bar) |

## Page engine

`engine.rs` is the only file that names `wry`. `BrowserState` holds a
`Box<dyn Engine>` (made once per profile with its data directory) and each
`TabState` a `Box<dyn PageView>`; `new_view` in `tabs.rs` places a view at
the rectangle the layout leaves for the page and hands the engine the tab's `PageEvent` sender. The traits'
contract — main thread only, callbacks later and on that thread, page events to
the channel — is written at the top of `engine.rs`. `WebView2` implements it
with `wry` 0.40, and calls into `capture.rs` for screenshots. It passes its own
browser arguments (`BROWSER_ARGS`) in place of wry's: SmartScreen stays on,
autoplay without a click stays blocked, and `with_proxy_config` would have no
effect. WebView2 refuses to open a profile already open with other arguments,
so a build that changes them cannot share one with a running older build.

`capture.rs` is separate rather than part of `shots.rs` because it is the
only Windows-COM code in the workspace, and it should stay easy to find and easy
to `#[cfg]` out. `audit.rs` is separate because it is self-contained and is the
one place every command passes through.

## Audit log

Every command off the bus goes through `dispatch_audited`, never straight to
`dispatch_command`. `AuditLog::start` writes a `pending` row (tool name and
arguments) to the profile's store and swaps the command's reply channel for one
it owns; `AuditLog::poll`, last in `BrowserState::poll` and once more right
after dispatch, finishes the row when the answer arrives — outcome, a one-line
detail, duration — and only then passes the answer to the MCP thread.
`dispatch_command` does not know it is being audited, so no command path can
skip it.

The same chokepoint enforces the profile's tool policy (`mcp::ToolPolicy`, from
`[mcp]` in `config.toml`): a command whose tool is not allowed is logged and
answered with an error, and never reaches `dispatch_command`. `BrowserState::new`
builds the policy and publishes it in `mcp::TOOL_POLICY`, a `OnceLock` — one
profile per process — which the MCP thread reads to filter `tools/list` and
`resources/list`. Until it is set (the profile picker is up) those two wait,
for up to a minute. A policy naming an unknown tool allows nothing and is shown
in the status bar (`policy_notice`).

- **Tool name** comes from `audit::tool_name`, an exhaustive match; `mcp.rs`'s
  catalogue test checks each name against the tool that produced the command.
- **Arguments** are the command's `Debug` form minus the variant name, cut at
  1,000 characters with a note of how much was left. Everything the model sent
  is kept, including text it typed into a page.
- **Detail** counts page content rather than copying it ("1045 characters of
  text"); errors are kept, cut at 300 characters.
- A command that drops its reply is logged as `error` / "no response". A row
  still `pending` when the profile next opens is marked `interrupted`, and the
  log is trimmed to its newest 10,000 rows (`AuditLog::load`).
- Calls the MCP layer refuses — unknown tool, bad arguments — never become
  commands and are not logged. Calls the *profile* refuses are logged.
- A resource read is logged under the tool it reads through
  (`browser://tabs` as `browser_list_tabs`).

The sidebar's **Activity** pane shows the newest 200, held in
`AuditLog::recent`: tool, outcome in colour, arguments, detail, and age, which
it keeps current by asking egui for a repaint each second while open. Without a
store the log still works in memory, with negative ids, and is lost at exit.

## State model

Two structs, nested.

**`TabState`** — one per tab. Holds the `wry::WebView` itself, the
receiver for its lifecycle callbacks, both AI pipeline channels, the favicon
channel, and all per-tab UI state (URL input, sidebar open, find bar, group
membership). Notably per-tab rather than global: sidebar visibility, AI
conversation, and the find bar — switching tabs switches all three.

**`BrowserState`** — the session. Owns the tokio runtime, the optional
store, the profile config, the profile's single `wry::WebContext`, the window
`Arc`, the tab vector, tab groups, the bookmark cache, and the MCP pending-JS
map.

`store` is `Option<ferrox_store::Store>` — **ferrox runs without persistence if
the database cannot be opened** (`open_store_for_profile`, logs a warning and
returns `None`). History, bookmarks, and the stored API key silently do nothing
in that state. Deliberate: a corrupt profile database should not stop you
browsing.

## Tab lifecycle

Every tab is a real WebView2 child window. Only the active one is visible;
switching flips `set_visible` on both (`switch_tab`).

A tab out of sight for `[tabs] suspend_after_minutes` (default 10) is
suspended: `suspend_hidden_tabs`, called from `poll`, asks WebView2 to
suspend it (`PageView::suspend`, `ICoreWebView2_3::TrySuspend`), after
turning request reporting off (see [Waiting](#waiting)), which stops
its scripts and frees most of its renderer's memory. WebView2 may decline,
for a page playing sound for one; it logs that at debug level. A tab that is
loading, answering the sidebar, or that a `browser_wait_for`, element or
full-page capture is waiting on is left alone. `switch_tab` resumes a tab as
it shows it (`PageView::resume`), before anything else touches it, and
`poll` resumes the active tab if it is still marked. The decision is
`should_suspend`, tested on its own. Measured with five large tabs hidden:
all processes went from 372 to 149 MB, and the one shown again came back
with 33 MB.

Tabs close through `close_tab_at(idx)`. Closing a background tab leaves the
active one alone; closing the active tab activates its right-hand neighbour
(or the left one at the end). Closing the **last** tab does not close the
window — it opens a fresh tab first and then closes the old one, so nothing of
the old page (star, favicon, find bar, conversation) survives, `tabs` is never
empty, and `tabs[active_tab]` is always valid.
That invariant is what lets `tab()`/`tab_mut()` index without bounds checks.

Tab ids come from a monotonically increasing counter (`next_tab_id`) and are
formatted `tab-N`. They are stable within a session, never reused, and mean
nothing after a restart.

`new_tab(url)` takes where to go: an explicit URL, or `None` to fall
back to the profile's `startup.homepage`, or a blank tab when no homepage is
set. The same fallback runs once at launch (`open_startup_page`) unless session
restore already put a page in the first tab.

## Navigation

`navigate` calls `PageView::load_url`. Back, forward and reload are native
WebView2 calls (`GoBack`, `GoForward`, `Reload` on `ICoreWebView2`, which
`wry` 0.40 does not wrap), so a page's CSP or a replaced `history` object
cannot defeat them; the page's own `history.back()` is only the fallback when
there is no WebView2 core.

**Moves within a document** (`#hash`, `pushState` entries) raise no
`NavigationStarting` or `NavigationCompleted`. So `navigate` to a `#fragment`,
`go_back` and `go_forward` note the move asked for (`SameDocMove`), and
`end_same_document_move` ends it: it clears `nav_loading` (unless a document is
loading) and answers the `nav_waiters`. Its signs:

- `SourceChanged` with `IsNewDocument` false. For a fragment move the whole
  address must match (`urls::same_address`, which compares parsed URLs), so the
  old page changing its own address does not answer a navigation.
- For back and forward, `HistoryChanged` when no document is loading, followed
  by `HISTORY_MOVE_GRACE` (500 ms) without `NavigationStarting`. This covers an
  entry with the same address, which raises no `SourceChanged`.

Going to the fragment already showing raises nothing at all, so `navigate` does
not mark the tab loading and MCP `browser_navigate` is answered at once. A page
that failed to load is not "showing": it is loaded again and waited for.

**How a load ends.** `engine::watch_completion` subscribes to WebView2's
`NavigationCompleted` (wry's page-load handler drops the success flag) and
sends `PageEvent::NavFinished { url, outcome }`. `LoadOutcome::from_web_error`
turns `COREWEBVIEW2_WEB_ERROR_STATUS` into a reason in words; a navigation
cancelled by the next one is `Superseded` and ignored. A failure sets
`TabState::load_error`, is not recorded in history, and leaves WebView2's own
error page showing. An MCP `browser_navigate` is answered from here: its reply
sender waits in `TabState::nav_waiters` until a load that started after the
request ends — an error if it failed — or until `NAVIGATE_WAIT` (30 s) passes.
A page WebView2 reports no URL for (`data:`) keeps the URL it was opened with.

Two more WebView2 events `wry` does not wrap are subscribed in
`engine::watch_url_and_history`:

- **`HistoryChanged`** → `PageEvent::HistoryChanged { back, forward }`, kept in
  `TabState::can_go`. The toolbar greys out a button that can do nothing, and
  MCP `browser_go_back` / `go_forward` answer with an error instead of OK.
  Until the first event both are assumed possible.
- **`SourceChanged`** → `PageEvent::UrlChanged { url, same_document }`. It is
  the only signal for a `#hash` link or a `pushState` route, so it is what
  keeps the address bar right on single-page apps. A same-document change to a
  new URL is recorded in history, as Chrome does; a new document is still
  recorded by `NavFinished`.

`address_to_url` decides what typed input means. A URL with a scheme
(`http`, `https`, `file`, `about`, `data`) is used as it is; `localhost` and
IPv4 addresses get `http://`; a dotted name ending in an alphabetic label
(`docs.rs/serde`, `example.co.uk:8443`) gets `https://`; anything else — a
phrase, a single word, `1.5` — is searched for with the profile's
`search.engine` (DuckDuckGo by default), the query form-encoded. The homepage
setting goes through the same function.

## The AI pipeline

Two stages and four channels per tab, because neither half can be synchronous.
Stage 1 asks the page for its text via a JS callback; stage 2 spawns the Claude
request once that text arrives. Both stages deliver through `poll()`. The full
sequence is in [architecture.md](../architecture.md#2-ai-sidebar--browser-asks-the-model).

## Browser pages

`ferrox://settings`, `ferrox://history` and `ferrox://bookmarks`
(`InternalPage`) are drawn by egui, in `pages.rs`, as a `CentralPanel` added
after every other panel. While one shows, `TabState::internal` is set and the
tab's page view is hidden — nothing egui draws can overlap a page — and the web
page under it is kept: Back (`leave_internal`) or any navigation returns to it.
`title_short`, `live_url`, the status bar and `list_tabs` report the browser
page; page events do not overwrite the address bar while it shows; and
`switch_tab`/`close_tab_at` show a view only when its tab is not on one.

They open from ⚙ in the toolbar, the keys below, the address bar, or the
homepage setting. `open_internal` switches to a tab already showing the page,
else reuses a blank tab or a browser page, else opens a tab. An MCP command
that reads or acts on the page (`acts_on_page`) is refused on a browser page
with an error saying so; `browser_go_back` and `browser_navigate` leave it.

**Settings** edits a copy of the profile (`PagesState::settings`); Save writes
`config.toml` through `apply_settings`, which applies everything that can
change while running — theme, search, homepage, proxy, model and session
restore at once, the download folder through `Engine::set_download_dir`, a
shorter history now pruned. The `[mcp]` policy is shown, not edited: it is
fixed for the life of the process. **History** lists the last 500 visits or
search matches; × removes every visit to an address; Clear all asks once
more. **Bookmarks** filters, renames (Enter or Save) and removes; removing one
empties the star on tabs showing it. Times read as "5 min ago" up to
yesterday, then as a UTC date.

## Tab groups

A group is a name and a colour; a tab belongs to at most one
(`TabState::group_id`). ⊞ or Ctrl+Shift+G names a new group for the active
tab. Right-clicking a tab opens `StripMenu::Tab`: move it to another group, to
a new one (the name field then targets that tab, `group_input_tab`), or out of
any. Right-clicking a group's label opens `StripMenu::Group`: Ungroup keeps the
tabs, Close tabs closes them. The menu is drawn inline at the end of the strip
rather than as a popup, because anything egui draws over the page area is
hidden behind the page's native window. A group left with no tabs — after a
move or a close — is removed (`prune_empty_groups`).

## Downloads

`engine::watch_downloads` subscribes to WebView2's `DownloadStarting`
(`ICoreWebView2_4`) in every view: it sets the save path when the profile
names a folder (`unique_path` avoids overwriting), marks the download handled
so WebView2's own flyout stays hidden, and reports `DownloadEvent::Started`,
`Progress` (`BytesReceivedChanged`) and `Finished` (`StateChanged`, with an
interrupt reason in words) to one channel given to the engine — downloads
belong to the profile, not to a tab. Running operations are kept by id so
`Engine::cancel_download` can stop one.

`BrowserState::poll_downloads` keeps `downloads` (this session only, newest
first) and opens the shelf on a new one. The shelf is a bottom panel of
the layout's `shelf` height above the status bar, and `page_bounds` takes it
out of every page's height, since nothing egui draws can overlap a page. Each item shows
progress and × while running, Show (Explorer with the file selected) when
done; Clear removes finished items, × hides the shelf, and the toolbar's ⬇
(with the running count) brings it back.

A navigation that turns into a download ends in WebView2 as an aborted
navigation, sometimes reported *before* `DownloadStarting`. The view's
`became_download` flag catches the usual order; otherwise the abort is held
for `ABORT_GRACE` (1.5 s) in `TabState::aborted` and settled by whichever comes
first, a download starting (the tab stays on its page, `browser_navigate`
answers OK) or the grace running out (a failure).

## Permissions

A page's permission requests — a second download started without a user
gesture (as the model's clicks are), the camera, the microphone, location,
notifications, the clipboard — are asked of the user, as browsers do.
`engine::watch_permissions` subscribes to WebView2's `PermissionRequested`
in every view, holds each request open with a deferral (kept per view in
`PendingPermissions`, main thread only), and sends
`PageEvent::PermissionAsked { id, kind, uri }`. The tab queues it in
`TabState::permissions`, and the **permission bar** (`Component::Permission`,
40 px under the find bar, in this tab only) says "*site* wants to
*something*" (`permission_site`, `permission_words`) with Allow and Block.
The answer goes back through `PageView::answer_permission`, which sets the
request's state and completes the deferral. A navigation answers Block to
whatever the old page still had waiting. The development tools cannot press
the bar (see *Development tools*). Answers are not remembered: a page asks
again next time.

## Session restore

`keeps_session` is the profile's `startup.restore_session`, false under
`--mcp`. `restore_session` runs once after `BrowserState::new`: it recreates the
groups, opens one hidden view per saved tab with the saved title and URL in
`pending_url`, and loads only the tab that was showing. A tab's `pending_url`
is navigated the first time `switch_tab` shows it, so thirty restored tabs are
thirty views but one page load.

Saving has no per-action hooks. Every `SESSION_SAVE_INTERVAL` (2 s) `poll`
builds `session_snapshot()` — tabs with a real URL, their groups, the active
index — and writes it only if it differs from the last one written; the same
runs on `CloseRequested`. A crash loses at most two seconds of tab changes.

## MCP hosting

`mcp::serve` reads requests and spawns one task each (`serve_on`, generic over
its streams so tests drive it through an in-memory pipe); a single writer task
puts replies on stdout as they finish, so they never interleave. Tasks are
kept by request id for `notifications/cancelled`, and all are aborted when
stdin ends, so their bus senders drop.

With `--mcp`, `run()` creates the `ferrox-api` command bus and spawns the
`ferrox-mcp` OS thread with a current-thread tokio runtime. `about_to_wait`
drains the receiver with `try_recv()` and hands each command to
`dispatch_audited`, which records it (see "Audit log") and calls
`dispatch_command`. When `serve` returns — stdin closed, or a read or write
failed — its sender drops, `is_closed()` turns true, and `about_to_wait` exits
the loop: a `--mcp` browser lives as long as its client.

Most commands answer immediately. Two kinds cannot, because WebView2 answers them
through a callback rather than a return value:

| Command | Path | Registers in |
|---|---|---|
| `GetPageText`, `GetPageHtml`, `ExecuteJs` | `inject_js` | `PendingJsMap` |
| `Screenshot { options }` | `capture_viewport` | `PendingCaptureMap` |

Both register the request first to get an id, then start the work carrying that
id, and both are completed from `poll()`. Results are routed by id, never by
arrival order — see
[llm-integration.md](../llm-integration.md#how-a-command-actually-reaches-the-page).

`resources/subscribe` and `unsubscribe` are answered in the read loop itself
(`subscription`), so a subscription is in place before the next message is
read. A notifier task (`notify_changes`) watches the bus's `EventMark` and
sends `notifications/resources/updated` for subscribed resources, after
200 ms so a burst of events is one notification.

The bus was deliberately created **inside** the shell rather than in `main.rs`,
so nothing outside this crate knows MCP exists.

See [llm-integration.md](../llm-integration.md) for the protocol and the
JS-injection completion path.

## Approvals

`dispatch_audited` checks the tool policy, then the site rules
(`check_sites`, which reads `ToolPolicy::sites`: a navigation by its target, a
page tool by the active tab's `live_url`), then `must_confirm`, which finds the first `approval::Reason` to ask: a tool
in `[mcp] confirm`; a command that `changes_page` on a `confirm_sites` site
(`SitePolicy::asks_on`); or `browser_type` with `submit` under
`confirm_submits`. Anything not yet allowed for the session (`Reason::key`:
the tool, or the tool on that site) goes to `ask_approval` instead of
`dispatch_command`. Under `confirm_submits`, a click or Enter that passed is
held first in `submit_checks` while `submit.js` asks the page whether it
submits a form; `poll_submit_checks` then asks the user or runs it
(`run_marked`), and refuses it if the page does not answer within
`JS_CALLBACK_TIMEOUT` or the active tab changed. `approval::Approvals` queues it
with a summary, the active tab's id and site, and a 60 s deadline. While the
queue is non-empty, `draw_approval_bar` shows its oldest entry and
the page loses the approval bar's height, so the pages are resized to make room.
`decide_approval` applies the answer: a denial is answered with an error; an
allowed command runs through `dispatch_command` only if the active tab and its
site are still the ones asked about. `poll_approvals` refuses what timed out
and repaints the countdown once a second.

## Event log

`events.rs` holds `EventLog`: the last 1000 `BrowserEvent`s, numbered from 1,
and the `browser_events` reads waiting for one. `BrowserState::poll` feeds it:

- **Tabs** — `record_tab_changes` compares the tab ids, the active tab and each
  tab's browser page with what it saw last, and records `tab_opened`,
  `tab_closed`, `tab_activated` and `url_changed`. It runs at the start of
  `poll`, so a tab is opened before its first load, and before an `Events`
  command is answered, so a read sees what the command before it did.
- **Loads** — `TabState::poll` and `settle_abort` push `navigation_started`,
  `navigation_finished` and same-document `url_changed` into the tab's
  `notices`, which `BrowserState::poll` records with the tab's id. A
  superseded load records nothing; an aborted one is recorded once
  `settle_abort` decides it.
- **Downloads** — `poll_downloads` records `download_started` and
  `download_finished`.

`EventLog::start` answers a read at once when there is something to return or
it will not wait, and otherwise holds it; `EventLog::poll` answers held reads
when a matching event arrives or their time is up. After each pass,
`about_to_wait` publishes `EventLog::mark()` through
`CommandReceiver::publish_events` for the MCP notifier.

## Screenshot capture

`capture.rs` reaches past `wry` — which has no capture API in 0.40 — to the
WebView2 controller (`WebViewExtWindows::controller()`) and calls the DevTools
protocol's `Page.captureScreenshot` with `fromSurface: false`. The reply is
JSON with the PNG in base64, which `decode_reply` unpacks.

It used `ICoreWebView2::CapturePreview` until profiling showed why captures
were slow: that call, like the protocol reading the composited surface, waits
for the compositor's next frame, which took from 50 ms to 1.6 s depending on
whether the window was in front. `fromSurface: false` has the renderer paint
the view afresh and takes about 270 ms every time, with the same picture
(animations, scrollbars and all). See [performance.md](../performance.md).

Two things about it are worth knowing before changing it:

- **The completion handler runs on the main thread** — WebView2 delivers it on
  the thread owning the controller. That is why the callback may only forward
  down a channel, exactly like a JS callback, and why `Answer` uses `Rc` rather
  than `Arc`.
- **`done` can be called from two places**: the completion handler, or the early
  return taken when WebView2 refuses the call and so never arms that
  handler. `Answer` is a single-shot cell that lets either win without the caller
  having to supply a clonable closure — dropping the second call rather than
  double-answering a `oneshot`.

It captures the **viewport**, which is the WebView's bounds, which is the content
area below ferrox's chrome. A capture therefore contains the page and nothing of
ferrox. Full-page capture asks for a region beyond the viewport, and element
capture crops one (both below).

### Full-page capture

`full_page` measures the document with a script, then captures that region
beyond the viewport in one call. Two callbacks, so it is a `FullPageJob`
advanced from `poll()` by `poll_full_page`, not a `PendingMap`:

```
Measuring   MEASURE_JS → [scrollHeight, clientWidth]
              → capture::full_page_target picks a height (cap: 4096 px)
Capturing   fits the viewport → capture_png, as an ordinary shot
            taller            → capture_page_png: Page.captureScreenshot with
                                captureBeyondViewport and a clip, from the surface
            → finish_full_page: nudge the view if it went beyond, fit, answer
```

Things worth knowing before changing it:

- **It used to resize the WebView** to the document's height, wait for the
  page to settle, capture and restore. Two things broke that: once viewport
  captures moved to `fromSurface: false` (a fresh paint, much faster), the
  resized area below the first screenful came back black; and content sized
  in `vh` stretched with the viewport, so a `100vh` hero filled the picture.
  The region capture has neither problem, and nothing visibly moves.
- **It needs the surface.** With `fromSurface: false` Chromium ignores the
  clip and returns the viewport. From the surface it takes 1–2 s on a long
  page, against about 0.6 s for the old (broken) resize; a page that fits is
  captured as the viewport and takes the usual 0.25 s.
- **It leaves the page without its scrollbar.** Chromium hides scrollbars for
  the capture and does not show them again; `Emulation.setScrollbarsHidden`
  and `clearDeviceMetricsOverride` answer success and change nothing.
  Resizing the view does, so `finish_full_page` sets it a pixel shorter and
  back (`FullPageJob::beyond` says whether that is needed).
- **The page is neither resized nor scrolled**, so nothing needs restoring
  and the scroll position is untouched (checked: the viewport before and
  after a full-page capture of a scrolled page are pixel-identical).
- **Events are tagged with the job id**, so an answer after a timeout
  (`FULL_PAGE_TIMEOUT`, 20 s) cannot advance the next job. One job at a time;
  a second is refused.

### Sizing

The capture hands back a PNG of whatever the viewport happens to be.
`fit` (in `capture.rs`) turns that into the image a particular request asked for, and it
is the half of `capture.rs` that is not COM — bytes in, bytes out, testable
anywhere the crate builds.

Three limits apply at once, and the smallest wins (`fit_within`):

| Limit | Value | Why |
|---|---|---|
| `max_width` | caller's | The model asking for a cheaper shot |
| `MAX_EDGE` | 1568 px | The Claude API resizes a longer edge anyway |
| `MAX_PIXELS` | 1,150,000 | ~1,500 image tokens; the ceiling nobody can raise |

The 1280×704 viewport is 901k pixels, so an ordinary screenshot is untouched by
all three. The budget exists for the cases that are not ordinary: an unusually
large window, and — nearly always — a full-page capture.

Only ever **shrinks** — a `max_width` above the capture's own width is not an
instruction to upscale. And when nothing needs to change and PNG was asked for,
`fit` returns the original bytes rather than re-encoding them; a re-encode would
cost milliseconds to produce different bytes for the same picture, and is not
reliably smaller.

**What a capture costs is its pixel count, not its byte count.** The two come
apart sharply: on a page of flat colour and text, the 400 px PNG measured 8.3 KB
against 6.0 KB at full width, and JPEG was 34.7 KB — while costing a tenth of the
image tokens at 400 px, and exactly the same as PNG at full width. So
`max_width` is the knob that makes a capture cheap, and JPEG is only for
image-heavy pages. The tool descriptions say this rather than selling JPEG as
the cheap option.

Sizing runs in `PendingCaptureMap::complete` and in
`finish_full_page`, on the main thread during `poll()` — deliberately not in the
completion handler, which runs inside a COM callback and is no place to be
decoding and re-encoding an image.

It is still main-thread work, and for a full-page capture it is not trivial: a
Lanczos3 downscale of a 1280×3427 capture. In a release build that is a
small part of the total. Unoptimised it was ~4 s with the window frozen, so the root
`Cargo.toml` builds `image` and its codecs at `opt-level = 3` even in dev.

### Element capture

`BrowserCommand::ScreenshotElement` starts an `ElementShotJob` in
`BrowserState::element_shots` (`capture_element`), advanced by
`poll_element_shots`: `Measuring` (`element.js`, answered as
`ElementShotEvent::Measured` and read by `parse_element_measure`), `Painting`
for `PAINT_GRACE` only if the script scrolled, `Capturing` (`capture_png`,
answered as `Captured`). Events carry the job id; `ELEMENT_CAPTURE_TIMEOUT`
(10 s) ends a job whose callback never comes. Several may run at once — none
resizes the WebView.

The image work is pure and in `capture.rs`: `element_region` maps the CSS box
onto the capture's pixels (scale = capture width / `innerWidth`, rounded
outwards, clipped to the capture, reporting whether it clipped),
`fit_region` crops then sizes like `fit`, and `fit_element` does both and sets
`CapturedImage::subject` and `notes` for the caption. `resolveTarget` — ref or
selector to element — moved from `action.js` into `page.js` so the capture
resolves exactly as the actions do.

## Element snapshot

`browser_snapshot` is a plain `inject_js` with `JsTransformer::Snapshot`: one
script, one callback, one `PendingMap` entry.

**Page-side scripts are six files** pulled in with `include_str!`:

| File | Const | What |
|---|---|---|
| `src/page.js` | `PAGE_JS` | Shared helpers: the ref registry and `refFor`, `visible`, `roleOf`, `nameOf`, `summary`, `describe` |
| `src/snapshot.js` | `SNAPSHOT_JS` | The snapshot body |
| `src/action.js` | `ACTION_JS` | The click/hover body — see [Element actions](#element-actions) |
| `src/wait.js` | `WAIT_JS` | The `browser_wait_for` probe — see [Waiting](#waiting) |
| `src/element.js` | `ELEMENT_JS` | Element capture's measuring step |
| `src/submit.js` | `SUBMIT_JS` | Whether a click or Enter would submit a form (`[mcp] confirm_submits`) — see [Approvals](#approvals) |
| `src/content.js` | `CONTENT_JS` | Readable page text, whole page or main content, for `browser_get_page_text` (`JsTransformer::Content`) and the AI sidebar — see [llm-integration.md](../llm-integration.md#page-text) |

Each tool file is a function *body*. `page_script(param, arg, body)` wraps
`PAGE_JS` and the body in one strict-mode function and calls it:
`(function (limit) { "use strict"; <page.js> <snapshot.js> })(250)`. Sharing the
helpers is the point — a ref is resolved, and an element named, by the same code
that issued the ref — and the wrapper keeps every helper name out of the page's
global scope. A test checks that no file wraps itself, that `page.js` never
returns, and that each body ends by returning its result.

The split is deliberate: **the page collects, Rust formats.** The script returns
plain JSON (`{url, title, total, elements}`), `JsTransformer::Snapshot` parses it
into `ferrox_api::PageSnapshot`, and `PageSnapshot::render` writes the text. The
JavaScript can only be tested in a live page; the wording can be tested anywhere.
A script that throws comes back from WebView2 as `null`, and that becomes an
error response rather than an empty snapshot.

What the script does, in order:

1. Walks the document, descending into **open** shadow roots, collecting
   anything matching the interactive selector (native controls, ARIA widget
   roles, `contenteditable`, `onclick`, non-negative `tabindex`) plus h1–h3.
2. Drops anything not rendered (`checkVisibility`, then a zero-size box), and
   any role-less `onclick`/`tabindex` wrapper that contains a native control.
3. For each survivor, assigns or reuses a ref, then reads role, name, value,
   input type, placeholder, href and states. Headings get no ref and do not
   count against `limit`.

**The ref registry** is `window.__ferroxRefs` (non-enumerable): a `WeakMap`
from element to ref, so a ref is reused for the same element, and a `Map` from
ref to `WeakRef`, which is what the action tools will resolve against. It
dies with the document, which is the invalidation rule — no Rust-side state, and
nothing to clear on navigation. An action given a ref will still have to check
`isConnected`, since an element removed from the DOM outlives its `WeakRef` until
collected.

Measured: 50–80 ms per snapshot including the MCP round trip, Wikipedia's 1,675
interactive elements included.

## Element actions

`browser_click`, `browser_hover`, `browser_type`, `browser_select` and
`browser_press_key` are `inject_js` with `JsTransformer::Action` and
`action_script(op, target, extra)`. The target and the op's own arguments go
into the page as one **JSON literal** — `{"op":"type","ref":"e4","text":"…"}` —
so a selector or typed text is only ever a string value there, never code;
tests feed both something built to break out. Only `press` may have no target,
and then acts on the deepest `document.activeElement`.

`action.js`, in order: resolve the ref through `window.__ferroxRefs.byRef` (an
unknown ref and a ref on a page never snapshotted get different errors) and
check the element `isConnected`, or run the selector through the document and
open shadow roots; refuse if hidden or, for a click, disabled;
`scrollIntoView` to centre; hit-test the centre with `elementFromPoint`, through
open shadow roots, and refuse if the topmost element is neither the target, inside
it, nor one of its labels; then dispatch the pointer and mouse events and, for a
click, focus. The keyboard ops skip the hit test: `type` checks the element is
a text field and not read-only, puts the caret, and inserts key by key through
`execCommand("insertText")`, falling back to the native value setter;
`select` matches options and fires `input`/`change` only on a change; `press`
parses the combination and performs the key's default unless the page cancels
the keydown (`pressKey`). The tables are in
[llm-integration.md](../llm-integration.md#typing-selecting-keys).

## Waiting

`browser_wait_for` is a `WaitJob` in `BrowserState::waits`, created by
`start_wait` and advanced by `poll_waits` from `poll()`. Each job holds its
probe script (`wait_script`: `wait.js` after `page.js`, the condition as a JSON
literal), its tab by id, a deadline, and a `WaitProbe` — `Due(at)` or
`InFlight(sent)`. `next_wait_action` decides from those and the clock alone:
probe when due, re-probe when one has been in flight for `WAIT_PROBE_LOST` (2 s;
a navigation swallowed it), give up at the deadline even with a probe out.
Answers come back on `wait_tx` tagged with the job id; `parse_wait_probe` reads
them as `Met`, `NotYet` (including `null`, from a probe cut off by a
navigation) or `Failed`. Any number of jobs may run, though the MCP server's
one-request-at-a-time loop means only one ever does today.

**Requests.** A wait with no target also holds for the page's requests
(`WaitJob::settled`, `BrowserState::met`). `dispatch_command` calls
`TabState::watch_network` before any command that marks the tab (`marks_tab`),
so approved commands are covered too; `new_tab` is watched just after the load
starts. `PageView::watch_network` subscribes once per view to
`Network.requestWillBeSent`, `loadingFinished` and `loadingFailed` and sends
`Network.enable` with every buffer zero; the events arrive as `PageEvent::Net`
on the view's own channel, go into `TabState::net` (`netidle.rs`), and cause no
repaint and no extra ticks. `suspend_hidden_tabs` sends `Network.disable`
before suspending, because with the domain on `TrySuspend` frees much less; the
next command enables it again.

Once a probe finds the page settled, the wait is held while a counted request
younger than 5 s is open or one ended under 150 ms ago, for at most 5 s in the
wait's whole life (`WAIT_NET_HOLD`, from `WaitJob::held_since`), probing on, and again at once when the requests allow, as
the gaps on a polling page are shorter than the probe interval. A new document
forgets the requests that were open when its navigation began: a move to
another site ends them without reporting it. Not counted: `Document`, `EventSource`,
`WebSocket`, `Ping`, `Media`, `Prefetch`, CSP reports and `data:`/`blob:`
URLs. At its deadline a wait succeeds if the latest answer was held; a later
"still changing", or a new document committed since (`TabState::documents`,
counted at `NavFinished` loaded or failed, not for a download or a redirect
hop), means it times out. Requests by service workers, dedicated
workers and cross-site iframes are not seen. The reply names a request's host
and path only, never its query string.

`wait.js` probes once and returns: element visibility through the ref registry
or `queryDeep` (moved to `page.js` for this), case-insensitive text in
`body.innerText`, or for settling, a per-document `MutationObserver` stored on
`window.__ferroxQuiet` that records the last change. The replies are built by
`wait_met_message` / `wait_timeout_message`.

`JsTransformer::Action` reads `{ error }` as `BrowserResponse::Error` carrying
the page's sentence unchanged, a report as `BrowserResponse::Action`, and
anything else — `null` from a script that threw — as an error saying the page
did not report what happened.

**`TabState::live_url`** is what `GetUrl` and `ListTabs` report: wry's
`WebView::url()`, i.e. WebView2's `Source`, falling back to `current_url`.
`current_url` is set only on `NavFinished`, which a same-document navigation
(`#hash`, `pushState`) never sends — and those are exactly what clicks cause.
The address bar still reads `url_input`, so it lags in the same case; see
known-issues C10.

Measured: 75–110 ms per action including the MCP round trip.

## PDF text

A PDF tab's document is a wrapper round WebView2's viewer with no text in it.
`content.js` reports `document.contentType`, so ordinary pages pay nothing; a
result saying `application/pdf` is not answered by `PendingJsMap::complete` but
handed to `read_pdf` (`pdf.rs`) with the tab's id and its navigation count,
recorded at dispatch. The sidebar's question takes the same road through
`TabState::pdf_asks`.

The job, advanced by `poll_pdf`:

1. `Page.getFrameTree`. A page can redefine `contentType`, so the job goes on
   only if the engine's `mimeType` is `application/pdf`; otherwise the asker
   gets the ordinary page text. The URL read is the frame's.
2. The bytes. `http(s)`: `Network.loadNetworkResource` with credentials, then
   `IO.read` 1 MiB at a time and `IO.close` however the job ends (one
   whole-file DevTools reply stalls the window for hundreds of milliseconds).
   This may be a second request to the server, and the text says so. `file:`:
   read from disk in `spawn_blocking`. `blob:` and `data:` are refused.
3. `ferrox_pdf::extract` in `spawn_blocking`, with the worker beside
   `ferrox.exe`. A missing worker is an error to whoever asked and nothing else.

A job is for one tab and navigation count. Further askers join it; a
navigation, reload or closed tab ends it; it has 45 s. However it ends,
dropping the job stops its worker. Closing ferrox relies on that: the runtime
waits for blocking tasks, so `rt` is the last field of `BrowserState`, dropped
after the jobs. The text is kept on the
tab (`TabState::pdf`) until the next navigation, so later pages and questions
fetch nothing. A tab with a job is not suspended, and the loop ticks while one
runs.

**Site rules.** A redirect of that second request is followed by WebView2 with
the profile's cookies and reported nowhere — no `Network` event, no
`WebResourceResponseReceived` (checked 2027-01-01) — so the URL actually read
cannot be known. In a profile with `allow_sites` or `deny_sites`, a model is
therefore not given an http(s) PDF (`pdf_site_check`). `file:` PDFs are read,
subject to the rules as ever; the sidebar is the user and is not limited.

Not read: a POST result or one-time URL the server will not send again (the
error names the HTTP status), a PDF in a frame, `blob:` PDFs.

## Rendering the chrome

egui's output is rasterised on the CPU by `egui_software_backend`
(`Ui::renderer`) into the softbuffer, whose `0RGB` pixels it writes as BGRA
bytes. It uses SIMD, turns rectangles into rectangle fills, and caches each
primitive it has drawn, re-rasterising only what changed and blitting only
the tiles that hold anything. A repaint takes about 1.3 ms; the cache costs
about 4 MB, one copy of the window. Its version follows egui's, which is why
egui is on 0.34.

`paint.rs` decides what of a frame reaches the window. `LastFrame` compares
egui's primitives with the last frame's: the same, and nothing is drawn or
copied; different, and only the areas that differ are copied
(`present_with_damage`). All of it is painted when the window's own pixels may
be spoilt: Windows has an area waiting to be repainted (`system_wants_paint`),
the window was resized, moved, focused or uncovered, a texture was replaced,
or the page view moved or changed (`Scene`). **Anything new that draws over or
under the chrome natively must be part of `Scene`**, or it can leave old pixels
behind. `testing.rs` checks on every frame of every chrome test that painting
this way shows the same as painting everything. `RUST_LOG=ferrox_shell::app=trace`
logs what each frame painted.

No GPU, by choice: measured on a window like ferrox's, OpenGL costs 90–100 MB
and wgpu 265–290 MB against softbuffer's 7 MB
([performance.md](../performance.md)).

Since egui 0.34 the UI is built in a root `Ui` (`Context::run_ui`), so
`draw_chrome` and the panel functions take `&mut egui::Ui` and add their
panels with `show_inside`.

### Layout

The chrome is a set of named components (`chrome::Component`: toolbar, tabs,
sidebar, approval bar, shelf, status bar, find bar, permission bar), each placed against one edge of the
window (`Slot`: top, left, right, bottom) by a `Layout`. A layout is data:
which components each slot holds, from the window's edge inwards, and how
thick each one is (`Sizes`). Two things read it:

- `draw_chrome` draws each component that is showing, slot by slot in
  `Slot::DRAW_ORDER` (top, left, right, bottom: the order egui needs), each
  panel built by `Layout::panel` at its slot's edge and its exact size.
- `Layout::page_rect` gives the page view the rest of the window.
  `BrowserState::page_bounds(tab)` calls it with what is showing for that tab
  (`showing`: the sidebar and the find bar belong to a tab, the other bars to
  the window), and `apply_webview_bounds`, `resize_webviews`, new tabs and full-page
  capture all go through it.

Every panel has an exact size, because the WebView is a native window above
egui: a panel that grew past what `page_rect` allowed for would slide under
the page. A test checks every bar for it, pixel by pixel. A frame's stroke counts
towards a panel's height, which once put the permission bar's edge under the
page. (The sidebar used to be resizable to 500 px while the page made room
for 300, so a wider sidebar went under the page; and the find bar was an egui
`Area` over the page's corner, so Ctrl+F opened a bar no one could see. It is
now a component under the toolbar, and the page moves down while it is
open.) Whenever the active page's rectangle changes — a bar opening or
closing, whatever opened it — `draw_chrome` resizes the pages
(`page_shown`). `draw_chrome` rebuilds the layout from the profile's `[ui]` each frame and,
when it changed, resizes the pages, so the sizes can change while the browser
runs. `ui.tabs` places the tabs: `side` (the default) puts them in the left
slot, below the toolbar, `top` in the top slot above it, so the active tab,
raised onto the toolbar's surface, joins it. `draw_chrome` draws the tabs in a
side slot with `draw_tab_list` and in a top or bottom one with
`draw_tab_strip`; both use `tab_item`, and share `apply_tab_actions` and
`group_name_input`.

The side list: a New tab row; each group's name (click to collapse,
right-click for its menu) over its tabs, marked with a stripe of its colour;
the tabs in no group; scrolling when they do not fit. At its foot, in a
bottom panel of its own: a right-click's menu, the group-name input, or New
group.

### Look

`chrome/theme.rs`. Three configured colours (background, text, accent) give
the rest by mixing: a raised `surface` for the toolbar, the active tab and
focused fields; `border`; `hover` and `pressed`; `weak` for secondary text.
`Theme::style` sets egui's visuals, spacing and text sizes from them once a
frame. The panels draw with their own frames on top: the tab strip on `bg`,
the toolbar on `surface`.

- **Icons** are the Phosphor icon font (`egui-phosphor`, regular), added after
  the text fonts, so an icon can sit in any label.
- **The font** is the platform's UI font when `theme.font` is `system`: Segoe
  UI, read from `%WINDIR%\Fonts` rather than bundled. egui's own fonts stay
  behind it for anything it lacks.
- **Shared widgets.** `icon_button` / `icon_toggle`: a flat square with an
  icon, shaded on hover, accent when on; each gives AccessKit a name (Back,
  Reload, Bookmark…), which is what the development tools find it by.
  `segmented`: labels side by side in one rounded track, the selected one
  raised (the sidebar's pane picker); each segment tells AccessKit whether
  it is selected. `row_button`: a flat full-width row with an icon and a
  label in a given colour (New tab, a group's name, a bookmark).
  `tab_item`: icon or spinner, title truncated to fit, close button on the
  active or hovered tab, middle-click closes; the same widget makes a tab in
  the strip and a row in the side list.
- **Where the model is working.** `dispatch_audited` stamps the active tab's
  `model_at` after a command that reads or acts on the page, navigates or
  opens a tab (`marks_tab`; listing tabs and the development tools do not).
  For `MODEL_MARK_FOR` (4 s) afterwards the tab shows an accent dot on its
  icon; `draw_chrome` asks for a repaint when the newest mark is due to go.
- **Text fields that keep focus.** The group-name input asks for focus every
  frame. That takes back the focus Enter gave up, so it checks for Enter
  (`submitted`) *before* asking.
- **The address field** is a rounded frame around a frameless `TextEdit`: a
  padlock (https), globe or magnifier before it; the bookmark star, or a
  spinner while loading, after it. The accent border shows focus. At rest
  its layouter draws the site (`address_parts`: the host, less `www.` and any
  user name) in the text colour and the rest of the address in the weak one,
  so a look-alike such as `paypal.com@evil.test` shows its real site.
- **The model's step.** While the active tab has the model's marker, the
  address field ends with an accent dot and what the model last did there,
  in a few words (`step_words`: "Clicking e12", "Opening example.com"; never
  what it typed).
- **The status bar** shows only while it has a notice, unless `ui.status_bar`
  keeps it. The link under the pointer is WebView2's own status
  bubble, which wry turns off and `show_link_bubble` turns back on.

Repaints are held to one per `POLL_INTERVAL` (`Ui::last_frame`,
`Ui::redraw_owed`): a request that comes sooner, whether from egui animating
the loading spinner or from mouse movement, waits for the slot. Before the
cap, the chrome repainted 250–850 times a second while a page loaded.

It runs only when something changed — see "Event loop" below.

## Development tools

`devtools.rs`, compiled only with the `dev-tools` feature (the root crate's
`dev-tools` turns it on). It adds seven `dev_` tools to the catalogue, listed
in [development.md](../development.md#debugging).

They pass the tool policy, site rules and audit log like any other command:
`dispatch_command` queues a `BrowserCommand::Dev` in `BrowserState::dev_queue`,
and `about_to_wait` hands each to `DevTools::handle` with the window, which
they need and `BrowserState` does not have.

- **Finding widgets.** With the feature on, `Ui::new` calls
  `egui_ctx.enable_accesskit()`, so every frame's output carries egui's
  accessibility tree. `DevTools::read_tree` takes it, before
  `handle_platform_output` consumes it, as a list of `Element`s: id, role,
  name (label, a label's text, or a field's placeholder), value, rectangle in
  points, and whether it takes a click or focus.
- **Acting on them.** A click is an AccessKit `Click` request added to the next
  frame's input; egui treats it as the widget being pressed, so no pointer is
  faked. Typing takes three frames, queued in `DevTools::inject`: focus; then
  Ctrl+A and the text, so it replaces what was there; then Enter, after the
  text has gone in. A command that changes the chrome is answered once the
  frame that carried its last input has been drawn (`frame_done`).
- **The approval and permission bars are out of reach.** `refuse_approval`
  refuses any widget whose rectangle meets either bar's (`guarded_rects`,
  from `Layout::component_rects`), and no tool sends a key that could move
  focus to them. `refuse_setting` keeps `dev_set_setting` off `[mcp]`,
  `name` and `created_at`. Any of these gaps would let a model approve its
  own requests, or give a page what only the user should.
- **The window capture** is Windows' `PrintWindow` with `PW_RENDERFULLCONTENT`
  on the client area, which includes the WebView's DirectComposition content,
  encoded as PNG.
- **Settings** go through `serde_json`: the profile is serialised, the dotted
  key set, and the result read back; a key that does not survive the round
  trip is unknown and refused. Only what is read each frame (the theme) takes
  effect at once.

## Keyboard shortcuts

Handled as raw winit events before egui sees them (`run`, event loop):

| Key | Action |
|---|---|
| Ctrl+L | Focus address bar |
| Ctrl+R | Reload |
| Ctrl+T | New tab |
| Ctrl+W | Close tab |
| Ctrl+D | Toggle bookmark |
| Ctrl+F | Open find bar |
| Ctrl+Shift+G | Name a group for the current tab |
| Ctrl+, | Settings (`ferrox://settings`) |
| Ctrl+H | History (`ferrox://history`) |
| Ctrl+Shift+O | Bookmarks (`ferrox://bookmarks`) |
| Alt+← / Alt+→ | Back / forward |
| Esc | Close the find bar, else cancel the group-name field, else close the tab strip's menu |

Escape resolves against what is open, innermost first, and **never exits**
(`handle_escape`, `:1556`). It used to call `elwt.exit()` when the find bar was
closed, which quit the browser without confirmation and also made
Escape-to-cancel on the group-name field unreachable, since the raw winit handler
runs before egui sees the key. Quitting is the window close button or Alt+F4.

## Testing

209 tests, covering everything here but WebView2 and the event loop. The whole
chrome is drawn, pressed and pictured through `testing.rs` (see
[development.md](../development.md#tests-that-use-the-chrome)). Also: the tool
policy (allow, deny, unknown names, the filtered lists), the audit
log (arguments, outcomes, a command finished or never answered), `address_to_url`,
`page_origin`, `build_visuals` (including the readability guard on
`theme.text_color`), `JsTransformer`, both `PendingMap` aliases, `choose_startup`,
the full-page job's timeout (`full_page_expired`) and script-result parsing,
page-script assembly (bodies wrapped once, targets
JSON-encoded), `JsTransformer::Snapshot` and `::Action`, in `mcp.rs` the tool
catalogue (including that no description has a broken line continuation),
screenshot, snapshot and element-target argument parsing and content-block
encoding, and in `capture.rs` the whole of
sizing and `full_page_target`.

**`capture_png` has no unit tests; `fit` has 13.** Every line of the capture
call itself is COM, so there is nothing to assert that would not just be a mock
of Windows. Sizing is the opposite — pure arithmetic and image bytes — so it is
tested directly, on real PNGs generated in the test, down to the fast path
returning the *same* bytes it was given.

The COM half is covered end to end instead, by driving `--mcp` over stdio,
decoding each returned block and reading its dimensions back out of the encoded
image. That script is not in the repo; it needs a window and a network round
trip, which is exactly what `cargo test --workspace` promises not to need.

What is left untested is WebView2 and the event loop. Keep decisions out of the
event handler: `choose_startup` is the pure half of `resolve_startup_profile`,
which itself only adds the filesystem, and `handle_escape` takes a
`&mut BrowserState`, which a test can make.

## Dependencies

`winit 0.30`, `egui 0.34`, `egui-winit 0.34`, `egui_software_backend 0.0.3`, `softbuffer 0.4`, `wry 0.40`,
`image 0.25` (ico+png for favicons, plus jpeg for cheap captures — and its
resize/encode path is what `capture::fit` is built on), `base64 0.22` (the MCP
image block),
`url 2` (a `file:` URL as a path), plus every other ferrox crate.

Windows-only, under `[target.'cfg(windows)'.dependencies]`: `webview2-com 0.30`
and `windows 0.56`, for `capture.rs`. The `dev-tools` feature adds `windows`
features for the window capture and the process's memory. Both versions deliberately match wry's, so
the tree holds one copy of each rather than two — check `cargo tree -d` if you
bump either.

## Event loop

`run` resolves the startup profile, starts the MCP thread if asked, and hands
an `App` to winit's `run_app`. `App` implements `ApplicationHandler`:

- `resumed` builds the `Ui` — window, softbuffer surface, egui state, and the
  `BrowserState` or the profile picker — the first time it is called. winit
  creates windows only from inside the running loop, through
  `ActiveEventLoop::create_window`. A failure there is kept in `App::failed`,
  the loop exits, and `run` returns it.
- `window_event` handles input, resizing, closing and drawing.
- `about_to_wait` calls `BrowserState::poll` (every channel and MCP job) and
  drains the MCP command bus with `try_recv`, then sleeps. While anything is
  in flight (`BrowserState::needs_ticks`: a callback or capture outstanding,
  a job or wait running, a page loading, an answer streaming, an approval
  counting down, the model's marker fading) it ticks every `POLL_INTERVAL`
  (16 ms); otherwise it sleeps until egui's next repaint, the session check,
  or `IDLE_WAIT` (1 s). Input and WebView2's callbacks are window messages
  and wake it themselves; MCP commands (`CommandSender::with_wake`) and the
  favicon fetch, which run on other threads, call `wake_loop`, which sends
  the loop a user event. A new source of results from another thread must
  call `wake_loop` too, or be covered by `needs_ticks`. It asks for a redraw only when `poll` reports a
  change, a command arrived, input asked for one, or egui's requested repaint
  time has passed, and then no sooner than `POLL_INTERVAL` after the last
  frame (`redraw_owed`).

Two things kept the window painting forever even with nothing requested, and
must stay fixed: egui-winit reports `repaint` for `RedrawRequested` itself, so
`window_event` ignores that flag for that event; and setting the window title
makes Windows repaint, so the title is set only when it changes.

The build has no compiler warnings.
