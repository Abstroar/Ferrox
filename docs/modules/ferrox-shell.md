# ferrox-shell

**Window, event loop, browser chrome, WebView hosting, and the MCP server.**

The only crate with a real public API surface of one function, and by far the
largest: ~1,700 lines in `lib.rs` plus ~370 in `mcp.rs`. Everything that is not
pure data lives here.

```rust
pub fn run(profile_name: Option<String>, mcp: bool) -> anyhow::Result<()>
```

That is the entire public API. It returns when the window closes.

## Responsibilities

- Owns the winit event loop and the single OS window
- Rasterises the egui chrome on the CPU and blits it with softbuffer
- Creates and positions one `wry` WebView2 child window per tab
- Holds the tokio runtime that background work runs on
- Owns `BrowserState`, the whole of a browsing session
- Hosts the MCP server thread and applies its commands (`mcp.rs`)

It does **not** render pages, parse HTML, or speak HTTP for page loads. Those
belong to WebView2.

## Source map

| Region | Lines | What |
|---|---|---|
| Layout constants | 42–53 | Panel heights, sidebar width, initial viewport |
| `JsTransformer` | 63–79 | Raw JS string → the right `BrowserResponse` |
| `TabGroup`, `GROUP_COLORS` | 81–97 | Tab grouping |
| `PageEvent`, `AiStreamEvent` | 100–117 | Callback → main-thread relays |
| `TabState` | 120–345 | Per-tab state, navigation, AI stage 1, `poll()` |
| `build_webview` | 348–385 | WebView construction, lifecycle callbacks |
| `BrowserState` | 388–770 | Session state, tabs, groups, bookmarks, MCP dispatch |
| `build_visuals` | 787 | `ThemeConfig` → `egui::Visuals` |
| `draw_chrome` | 804–1176 | The whole UI, in one function |
| `page_origin`, `normalise_url` | 1189, 1199 | URL helpers |
| Software rasteriser | 1206–1368 | egui triangles → pixel buffer |
| Profile picker | 1370–1442 | Startup profile resolution and splash |
| `run` | 1459–end | Event loop |

## State model

Two structs, nested.

**`TabState`** (`:120`) — one per tab. Holds the `wry::WebView` itself, the
receiver for its lifecycle callbacks, both AI pipeline channels, the favicon
channel, and all per-tab UI state (URL input, sidebar open, find bar, group
membership). Notably per-tab rather than global: sidebar visibility, AI
conversation, and the find bar — switching tabs switches all three.

**`BrowserState`** (`:388`) — the session. Owns the tokio runtime, the optional
store, the profile config, the profile's single `wry::WebContext`, the window
`Arc`, the tab vector, tab groups, the bookmark cache, and the MCP pending-JS
queue.

`store` is `Option<ferrox_store::Store>` — **ferrox runs without persistence if
the database cannot be opened** (`open_store_for_profile`, `:774`, logs a
warning and returns `None`). History, bookmarks, and the stored API key silently
do nothing in that state. Deliberate: a corrupt profile database should not stop
you browsing.

## Tab lifecycle

Every tab is a real WebView2 child window. Only the active one is visible;
switching flips `set_visible` on both (`switch_tab`, `:486`).

Closing the **last** tab does not close the window — it blanks the tab in place
(`close_tab`, `:467`), so `tabs` is never empty and `tabs[active_tab]` is always
valid. That invariant is what lets `tab()`/`tab_mut()` index without bounds
checks.

Tab ids come from a monotonically increasing counter (`next_tab_id`) and are
formatted `tab-N`. They are stable within a session, never reused, and mean
nothing after a restart.

## Navigation

`navigate` calls `webview.load_url()`. Back, forward, and reload do **not**:

```rust
fn go_back(&mut self)  { let _ = self.webview.evaluate_script("history.back()"); }
```

This injects JavaScript rather than using wry's native navigation. It works on
ordinary pages and is fragile in the ways you would expect — a page with a
strict CSP, or one that has overridden `history`, can defeat it, and it gives no
way to know whether history is empty (so the back/forward buttons are always
enabled, whether or not they can do anything). Replacing this with wry's native
back/forward is on the roadmap.

`normalise_url` (`:1199`) turns bare input into a URL: something with no dot
becomes `https://<input>.com`, anything else gets an `https://` prefix. There is
no search-engine fallback — typing a phrase produces a nonsense domain.

## The AI pipeline

Two stages and four channels per tab, because neither half can be synchronous.
Stage 1 asks the page for its text via a JS callback; stage 2 spawns the Claude
request once that text arrives. Both stages deliver through `poll()`. The full
sequence is in [architecture.md](../architecture.md#2-ai-sidebar--browser-asks-the-model).

## MCP hosting

With `--mcp`, `run()` creates the `ferrox-api` command bus and spawns the
`ferrox-mcp` OS thread with a current-thread tokio runtime. `Event::AboutToWait`
drains the receiver with `try_recv()` and hands each command to
`dispatch_command` (`:635`).

The bus was deliberately created **inside** the shell rather than in `main.rs`,
so nothing outside this crate knows MCP exists.

See [llm-integration.md](../llm-integration.md) for the protocol and the
JS-injection completion path.

## Rendering the chrome

egui is rasterised by hand (`paint_egui_software`, `:1265`): walk each clipped
primitive, scan-convert every triangle, interpolate barycentric colour, sample
the font atlas, alpha-blend into the softbuffer. Scalar Rust, no SIMD, no GPU.

It is correct and it is the frame-time floor. A GPU path existed once but was
welded to the deleted render pipeline and has been removed; re-adding one via
`egui-wgpu` is a roadmap item, and would be a clean rewrite rather than a
restoration.

`AboutToWait` requests a redraw unconditionally, so this runs continuously
whether or not anything changed.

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
| Alt+← / Alt+→ | Back / forward |
| Esc | Close find bar, **or quit the application** |

That last row is a real bug: Escape with the find bar closed calls `elwt.exit()`
and quits. It also shadows Escape-to-cancel on the group-name field, which
therefore cannot be cancelled. See
[`_internal/known-issues.md`](../_internal/known-issues.md).

## Testing

**There are none.** Zero tests in 1,700 lines — the least-tested and
highest-complexity crate in the workspace.

The obstacle is real: nearly everything here needs a window, a WebView, or an
event loop. But several pieces are pure and testable today with no
infrastructure at all — `normalise_url`, `page_origin`, `build_visuals`,
`JsTransformer::apply`, and `resolve_startup_profile`. Those are the obvious
first tests and are on the roadmap.

## Dependencies

`winit 0.30`, `egui 0.29`, `egui-winit 0.29`, `softbuffer 0.4`, `wry 0.40`,
`image 0.25` (ico+png only, for favicons), plus every other ferrox crate except
`ferrox-pdf`.

Two deprecation warnings remain from the winit 0.29→0.30 migration:
`EventLoop::create_window` and `EventLoop::run` should become
`ActiveEventLoop::create_window` and `run_app`, which means moving to the
`ApplicationHandler` trait. Roadmapped, not urgent.
