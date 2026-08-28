# Roadmap

## Where this is going

ferrox's thesis is that the interesting artifact is not a browser with an AI
feature — it is **a browser built to be operated by a model**, where the model
gets a real, logged-in, rendered page and a control surface over it.

Measured against that, the current state is: the plumbing works and the surface
is thin. A model can navigate, read text, open tabs, and run JavaScript. It
cannot see, cannot click without raw JS, cannot be told when something changed,
and cannot be constrained. The next year of work is closing that gap and making
the resulting power safe to hand out.

Everything below is ordered by that priority. Items marked **·** are chores that
came out of the documentation pass and are cheap to clear.

---

## Now — cleanup and correctness

Small, verified, unblocking. Most are a few lines each.

- **· Fix the FIFO JS-result race.** `mcp_pending_js` pairs the *n*-th WebView
  callback with the *n*-th pending request, and WebView2 guarantees no ordering.
  Two concurrent JS commands can swap answers. Carry a request id through the
  injected script and key a map on it. This is a correctness bug in the headline
  feature and should go first.
- **· Escape quits the app.** With the find bar closed, Escape calls
  `elwt.exit()`. It also shadows Escape-to-cancel on the group-name field. Scope
  Escape to whatever has focus.
- **· Decide `TakeScreenshot`.** It is in `BrowserCommand`, not in the tool
  catalogue, and returns "not yet implemented". Implement or delete — right now
  the enum overstates what ferrox can do.
- **· Resolve the double TLS stack.** `ferrox-net` uses `native-tls`,
  `ferrox-ai` uses `rustls`. Two stacks, one binary. Pick one.
- **· Commit `Cargo.lock`.** It is git-ignored. For a binary crate, that costs
  reproducible builds for nothing.
- **· Wire up or delete the inert config.** `theme.text_color`,
  `theme.toolbar_position`, `network.proxy`, and `startup.homepage` parse,
  validate, and do nothing. Silent no-op settings are worse than missing ones.
- **· Add request timeouts to `ferrox-net`.** None configured today.
- **Test the pure parts of `ferrox-shell`.** `normalise_url`, `page_origin`,
  `build_visuals`, `JsTransformer::apply`, `resolve_startup_profile` need no
  window. 1,700 lines at zero tests is the workspace's weakest point.
- **Test the SSE parser** in `ferrox-ai` against canned chunk sequences,
  including splits mid-line and mid-UTF-8.

---

## Next — make the model's control surface real

This is the substance of the project.

### Vision

**Screenshots.** The single largest missing capability. Without pixels the model
is reading a text transcript of a visual medium — it cannot tell what is on
screen, what is obscured, or what a page looks like. `BrowserCommand::Screenshot`
already exists as a stub; the work is capturing the WebView2 surface and
returning it as an MCP image content block.

### Structured interaction

**`browser_click`, `browser_type`, `browser_select`** against CSS selectors, and
an **accessibility-tree or element-snapshot tool** so the model can see what is
interactable without guessing selectors from raw HTML.

Today the answer to all of this is `browser_execute_js`, which works and is the
wrong primitive: it gives the model unbounded power for tasks that need a
narrow one, and it produces brittle, unreviewable actions.

### Notification

**Page-change events pushed to the model** — navigation completed, DOM settled,
network idle. Every interaction is currently a poll. A model waiting for a page
to load has no signal but to keep asking.

### Better page context

- Token-aware truncation instead of a flat 8,000-byte cut
- Readability-style main-content extraction instead of whole-body `innerText`
- **PDF text** — decide `ferrox-pdf`'s fate (see
  [modules/ferrox-pdf.md](modules/ferrox-pdf.md)). Right now asking Claude about
  an open PDF silently sends no context at all.
- Multi-turn sidebar conversations; today every question is single-turn with no
  memory
- Per-profile model selection; `claude-sonnet-4-5` is hardcoded

---

## Then — safety, and making this usable by other people

The capabilities above make ferrox genuinely powerful. Shipping them without
this section would be irresponsible.

- **Tool allowlists per profile.** Let a profile declare which MCP tools are
  reachable. A research profile has no business calling `browser_execute_js`.
- **Confirmation for consequential actions.** Nothing currently asks the user
  before a tool runs. Navigation and reading are fine; form submission, JS
  execution, and anything on an authenticated origin are not.
- **An audit log** of every MCP command, per profile, visible in the UI. If a
  model is acting as you, you should be able to see what it did.
- **API key out of plaintext SQLite** and into Windows Credential Manager /
  DPAPI.
- **Origin policy** — let a profile restrict which sites MCP tools may touch.

Profile isolation is currently ferrox's only containment boundary. It is a good
one, and it should not be the only one.

---

## Later — product

- **Settings UI.** `config.toml` is edited by hand; nothing in the app can change
  a setting.
- **Move tabs between groups and profiles.** Groups exist; membership is
  assign-once at creation.
- **Richer session restore** — group definitions, active tab, ordering, and a
  save that survives a crash rather than only a clean close.
- **Search-engine fallback** in the address bar. Typing a phrase currently
  produces a nonsense domain.
- **Friendly error pages** for DNS failure, offline, and TLS errors.
- **Downloads UI.** WebView2 handles downloads; ferrox shows nothing.
- **History and bookmark management UI** beyond the sidebar list.
- **Prune history.** One row per visit, forever, with nothing to trim it.

---

## Engineering debt

Not urgent, but it compounds.

- **Split `draw_chrome`.** 375 lines doing layout, input, and mutation together,
  with deferred-mutation dances throughout to satisfy the borrow checker. One
  function per panel would make the whole file navigable.
- **Migrate to winit's `ApplicationHandler`.** `EventLoop::create_window` and
  `EventLoop::run` are deprecated; these are the last two warnings in the build.
- **A GPU chrome path.** egui is rasterised by scalar CPU code
  (`paint_egui_software`). The old wgpu backend was welded to the deleted render
  pipeline and has been removed — a new one via `egui-wgpu` would be a clean
  rewrite, not a restoration.
- **Redraw only when something changed.** `AboutToWait` requests a redraw
  unconditionally, so ferrox rasterises continuously at idle.
- **Native back/forward.** Currently `evaluate_script("history.back()")`, which a
  strict CSP can defeat and which gives no way to know whether history is empty
  — so the buttons are always enabled whether or not they do anything.
- **Schema versioning in `ferrox-store`.** No `user_version`, so nothing can be
  renamed or dropped without hand-written upgrade logic.
- **Storage errors are swallowed.** Every call site is `let _ = store…`; a failed
  write is indistinguishable from a successful one.
- **Delete the dead HTTP-cache layer** — `http_cache` plus
  `fetch_conditional`/`fetch_file` are two halves of a caching layer WebView2
  made unnecessary. Inventory in
  [`_internal/dead-code.md`](_internal/dead-code.md).
- **Real CLI parsing.** Hand-rolled scanning silently ignores unknown flags and
  offers no `--help`.

---

## Done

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
  17-tool MCP stdio server inside `ferrox-shell`, three `browser://` resources,
  and `--mcp-install` for Claude Desktop. Built by hand on `serde_json` rather
  than with `rmcp`.
- **Documentation pass.** These documents; deleted the broken `gpu` feature and
  its 589-line dead module; fixed a UTF-8 truncation panic; moved logging to
  stderr so it cannot corrupt the MCP transport. Details in
  [`_internal/decisions.md`](_internal/decisions.md).
