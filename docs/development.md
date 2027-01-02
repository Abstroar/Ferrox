# Development

## Requirements

- Rust stable, 2021 edition ([rustup.rs](https://rustup.rs))
- **Windows with WebView2** — shipped with Windows 11 and current Windows 10

ferrox is Windows-only in practice today. `wry` supports WebKitGTK on Linux and
WKWebView on macOS, and nothing in the codebase is deliberately Windows-specific
except `--mcp-install`, but no other platform has been built or tested. Treat
non-Windows as unverified rather than unsupported.

No system SQLite is needed — `rusqlite`'s `bundled` feature compiles it in.

## Commands

```bash
cargo build                        # debug build: ferrox and ferrox-pdf-worker
cargo run                          # run, profile picker or single profile
cargo run -- --profile work        # a named profile
cargo run -- --mcp                 # browser + MCP server on stdio

cargo test --workspace             # 439 tests, all offline
cargo test --workspace --features dev-tools   # 439, with the development tools
cargo test --workspace -- --ignored   # + 2 network tests (needs ANTHROPIC_API_KEY)

cargo check --workspace --all-targets
cargo clippy --workspace -- -D warnings

RUST_LOG=ferrox=debug cargo run    # verbose; logs go to stderr

python tools/perf/run.py --compare tools/perf/baseline.json   # profile

cargo run --features dev-tools -- --mcp   # + the dev_ tools, to see and drive the chrome
```

Before and after a change that could cost time or memory, run the profiling
script; [performance.md](performance.md) explains it and the other tools.

The first build takes a while — `rusqlite` compiles SQLite from C and `wry`
pulls the WebView2 bindings.

## Environment

| Variable | Purpose |
|---|---|
| `ANTHROPIC_API_KEY` | Fallback Claude key. The profile's stored key wins if set. |
| `RUST_LOG` | Log filter. Default `ferrox=info`. |
| `FERROX_TRACE` | In a `--features profiling` build, write a timing trace to this file. |

Outbound HTTP — favicons and Claude requests — goes through the profile's
`network.proxy` setting, not through `HTTP_PROXY`. Page loads take their proxy
from Windows, because WebView2 fetches them.

## Where a profile lives

```
%APPDATA%\ferrox\profiles\<name>\
```

Delete that directory to reset a profile completely — config, history,
bookmarks, cookies, and the stored API key.

## Conventions

These are the rules the code actually follows. Where it does not, it is noted.

- **Async is tokio, everywhere.** One runtime, owned by `BrowserState`. No other
  executor.
- **Errors: `anyhow` for applications, `thiserror` for libraries.** `ConfigError`
  is the only typed error enum; everything else uses `anyhow::Result` with
  `.context()`.
- **Logging is `tracing`. No `println!`** — except `--help`, `--version` and
  `--mcp-install`, which print user-facing output and exit without starting
  any server. Logs go to
  stderr; see [modules/ferrox-bin.md](modules/ferrox-bin.md) for why that matters.
- **No `unwrap()` outside tests.** Mostly held. The exceptions are the winit /
  softbuffer setup path in `ferrox-shell::run`, where `expect()` is used for
  unrecoverable startup failures, and `NetClient::default()`, which is never
  called. Worth cleaning up.
- **One TLS stack.** `native-tls`, so ferrox trusts the OS certificate store.
  `ferrox-ai` used to build a `rustls` client; both crates now use the same one.
- **Unit tests live beside the code** in `#[cfg(test)] mod tests`. The one
  integration test, `tests/pdf_worker.rs`, is there because it runs the built
  worker binary.
- **Never touch a `wry::WebView` off the main thread.** The hard one. WebView2
  requires it. Work goes out to tokio and comes back over a channel that `poll()`
  drains each frame.
- **Never block the winit event loop.** `try_recv()`, never `recv()`, in
  `about_to_wait`.
- **`ferrox-api` stays a leaf.** It must never import `ferrox-shell`.

## Adding an MCP tool

Five edits, in order — see
[modules/ferrox-api.md](modules/ferrox-api.md#extending-it) for detail:

1. `ferrox-api` — a `BrowserCommand` variant
2. `ferrox-shell/src/mcp.rs` — a `catalogue()` entry with its JSON schema
3. `ferrox-shell/src/mcp.rs` — a `parse_command` arm
4. `ferrox-shell/src/dispatch.rs` — a `dispatch_command` arm
5. `ferrox-shell/src/audit.rs` — a `tool_name` arm (the compiler insists)

If the tool needs a value out of the page, it must go through the JS-injection
path (`inject_js`, completing from `poll()`), not a direct return.

## Testing reality

439 offline tests, unevenly distributed (444 with `--features dev-tools`):

| Crate | Tests | |
|---|---:|---|
| `ferrox-shell` | 297 (+5 with `dev-tools`) | screenshots of the chrome and its widgets, pressing the chrome's buttons, menus, sidebar panes and browser pages, the page's room beside the bars, what each frame repaints, the chrome layout and page rectangle, the theme's colours and ranges, the development tools' element lookup, approval-bar refusal and settings, MCP framing, resource subscriptions, the event log, approvals, site rules, browser-page addresses, relative times, tool policy, audit logging, page-text rendering, sidebar conversation, storage health, URL helpers, theme, callback routing, open requests and settled waits, same-document moves, capture decoding and sizing, the full-page timeout, page-script assembly and parsing, MCP catalogue, argument parsing and encoding, the PDF job on a stand-in page |
| `ferrox-api` | 40 | Command bus and its waker, event marks, event serialisation and filters |
| `ferrox-ai` | 28 | Token estimate and truncation, prompt and history building, stop reasons, SSE parser |
| `ferrox-config` | 22 | Defaults and parsing; session save, backup fallback and legacy import against a temp dir |
| `ferrox-net` | 4 | Client options; one `#[ignore]`d network test |
| `ferrox-pdf` | 11 | Reply paging, a hung, missing, cancelled or endlessly writing worker, partial results, the memory limit |
| `ferrox-store` | 22 | Round trips, search, settings, schema migrations, audit log, sealing the API key with DPAPI (on Windows) |
| `ferrox` (binary) | 6 | Command-line parsing, installed server arguments |
| `ferrox` (`tests/pdf_worker.rs`) | 9 | The real PDF worker on generated and hostile files; about 20 s, mostly waiting for deadlines |

What cannot be tested offline is WebView2 itself (`engine.rs`, the capture
calls) and the winit event loop. Keep decisions out of both, as `choose_startup`
and `handle_escape` are out of the event handler, and `capture::fit` is out of
the COM call that feeds it.

### Tests that use the chrome

`testing.rs` makes a whole browser without a window: a real `BrowserState` on
a stand-in window and engine and an in-memory store, with the chrome drawn in a
headless egui context. `Browser::click("New tab")` finds a widget by its
accessible name and presses it with the pointer; `Browser::view(i)` says what
the `i`th page was told (URLs, scripts, bounds, permission answers). Tests of
what the chrome does are in `chrome/tests.rs` (the bars), `chrome/menu_tests.rs`
(tab and group menus, closing tabs), `chrome/sidebar_tests.rs` (the sidebar's
panes) and `chrome/page_tests.rs` (the `ferrox://` pages and the profile
picker). Page scripts never answer there. Saving a profile does not write it:
what would have been written is in `Browser::saves`.

### Screenshot tests

`chrome/snapshot.rs` draws the chrome's own widgets — icon buttons, tabs in
a strip and rows in a list, a row button, the segmented control — on a light
and a dark theme, in a headless egui context, rasterises them with the same
CPU backend the window uses, and compares them with
`crates/ferrox-shell/tests/snapshots/*.png`. egui's built-in fonts stand in
for the system's, so the pictures do not depend on the machine. A channel
may differ by 24 and 0.01% of pixels may differ, for SIMD rounding on
another CPU; a one-pixel change to the model's marker fails.

A failing test writes what it drew to `target/snapshots/`. When the change
is meant, look at it, then keep it:

```bash
UPDATE_SNAPSHOTS=1 cargo test -p ferrox-shell snapshot
```

Three more pictures are of the whole window, drawn by `testing.rs`: at rest,
and with every bar open, with the tabs down the side on the light theme and
along the top on a dark one. Nothing in them may depend on the time or the
machine. Not pictured: the `ferrox://` pages, whose settings page shows a path
on this machine, and the profile picker.

Still untested anywhere: everything touching the filesystem in `ferrox-config`
(`create_profile`, `list_profiles`, the session round trip), which needs a
temp-directory fixture, since the path helpers read the real `dirs::data_dir()`
with no override.

## Debugging

**MCP.** Run `cargo run -- --mcp` in a terminal and type JSON-RPC by hand, or
watch `RUST_LOG=ferrox=debug` — every message is logged in both directions.
Remember stdout is the transport; read the logs on stderr.

**WebView.** ferrox does not expose devtools. Reach the page through
`browser_execute_js` over MCP, or add `.with_devtools(true)` to the builder in
`build_webview` while debugging.

**Chrome layout.** The WebView is a native child window sitting in a hole in the
egui layout. If the page overlaps the chrome or leaves a gap, the bug is in the
layout (`chrome/layout.rs`: `page_rect`, and what `BrowserState::showing` says
is showing) or in a panel that does not use `Layout::panel` — not in egui.

**The chrome, live.** Build with `--features dev-tools` and the MCP server adds
seven `dev_` tools, so a model (or a script) can check a change to the chrome
in the running app:

| Tool | What it does |
|---|---|
| `dev_window_screenshot` | The whole window, chrome and page, as the user sees it |
| `dev_chrome_layout` | Each component's slot and rectangle, and the page's |
| `dev_chrome_elements` | The chrome's widgets (id, role, name, value, rectangle, actions), from egui's accessibility tree |
| `dev_chrome_click` | Press a widget by id or name |
| `dev_chrome_type` | Focus a text field, replace its text, optionally press Enter |
| `dev_set_setting` | Change a profile setting for the session (`theme.background`), not saved |
| `dev_perf` | Recent frame times, and the ferrox process's own memory |

They go through the same tool policy and audit log as every other tool. Two
things they will not do, in any build: press anything in the approval bar, and
change `[mcp]` settings — either would let a model approve its own requests.
No build without the feature contains them. See
[modules/ferrox-shell.md](modules/ferrox-shell.md#development-tools).

## Repository layout

```
ferrox/
├── Cargo.toml            workspace + binary
├── src/main.rs           entry point
├── src/pdf_worker.rs     the PDF worker binary
├── crates/               the seven library crates
├── docs/                 published documentation (this directory)
│   ├── modules/          one document per crate
│   └── _internal/        git-ignored working notes
├── CLAUDE.md             agent context (git-ignored)
└── README.md
```

`Cargo.lock` is committed. ferrox ships a binary, so the lock file is what makes
a build of a given commit reproducible.
