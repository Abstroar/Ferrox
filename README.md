# ferrox

A browser in Rust, built so a language model can use it.

ferrox is an **MCP server that happens to be a browser**. Connect it to Claude
Desktop and the model drives a real Chromium window — your window, with your
cookies and your logged-in sessions — navigating, reading rendered pages, opening
tabs, and running JavaScript. It also works the other way: a sidebar sends the
current page to Claude and streams the answer back.

Page rendering is delegated to the OS WebView (WebView2 via `wry`). ferrox does
not implement HTML, CSS, or JavaScript, and does not intend to. What it owns is
everything around the page: profiles, tabs, storage, and the command surface a
model talks to.

## Status

Working, early, Windows-only in practice.

**What works:** multi-tab browsing with per-profile isolation (cookies, cache,
history, bookmarks, theme), tab groups, find-in-page, session restore, favicons,
address-bar history suggestions, a streaming Claude sidebar, and a 26-tool MCP
server.

**What doesn't yet:** a model can snapshot the page, screenshot it or one
element of it, click, hover, type, select and press keys by element ref, and wait for
an element, text, or the page settling — but it asks to wait; nothing pushes
page changes to it. No tool
allowlists or confirmation prompts, which is why you should give a model its own
profile rather than the one signed into your bank.

See the [roadmap](docs/roadmap.md) for what's next and why, in that order.

## Quick start

Requires the Rust toolchain and Windows with WebView2 (shipped with Windows 11
and current Windows 10).

```bash
git clone <repo> && cd ferrox
cargo build --release

cargo run                        # profile picker, or your only profile
cargo run -- --profile work      # a named profile
```

### With Claude Desktop

```bash
./target/release/ferrox --mcp-install   # writes the config entry, exits
```

Restart Claude Desktop, then ask it to open a page. It launches
`ferrox --mcp`, which starts the browser window *and* the MCP server — you watch
the model browse.

### With the AI sidebar

Set a key per profile in the sidebar, or export one:

```bash
export ANTHROPIC_API_KEY=sk-ant-...
cargo run
```

## Architecture

```
ferrox (bin)                     CLI, logging, MCP installer
└── ferrox-shell                 window, event loop, chrome, WebViews, MCP server
    ├── ferrox-api               typed command bus  (leaf)
    ├── ferrox-ai ── ferrox-net  Claude Messages API
    ├── ferrox-config            profiles, TOML, sessions
    ├── ferrox-store             per-profile SQLite   (leaf)
    └── ferrox-net               HTTP for favicons    (leaf)
```

The chrome is egui, rasterised on the CPU; the page is a native WebView2 child
window sitting in a hole in that layout. The MCP server runs on its own thread
and reaches the browser only through `ferrox-api`'s command bus, because a
WebView may only be touched from the main thread.

## Documentation

[`docs/`](docs/) — [architecture](docs/architecture.md) ·
[LLM integration](docs/llm-integration.md) ·
[development](docs/development.md) · [performance](docs/performance.md) ·
[roadmap](docs/roadmap.md) ·
[per-module docs](docs/modules/)

## Tests

```bash
cargo test --workspace              # 296, all offline
cargo test --workspace -- --ignored # + 2 that hit the network
```

Coverage is uneven and the docs say so: `ferrox-api` is well tested, while most
of `ferrox-shell` holds a live WebView and cannot be tested without a window.

## License

MIT
