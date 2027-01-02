# ferrox documentation

ferrox is a Rust browser built so that a language model can *use* it — not a
browser with an AI feature bolted on. Two directions of traffic define the
project:

- **Browser → model.** The AI sidebar sends the current page's text to Claude
  and streams the answer back.
- **Model → browser.** ferrox is itself an MCP server. Claude Desktop or Claude
  Code connects over stdio and drives a real, logged-in, profile-isolated browser: navigate,
  read the page, open tabs, run JavaScript, search history.

The second direction is the interesting one, and it is the reason ferrox does
not ship a rendering engine. Page rendering is delegated to the OS WebView
(WebView2 on Windows, via `wry`). What ferrox owns is everything *around* the
page: profiles, tabs, storage, and the command surface a model talks to.

## Start here

| Document | What it answers |
|---|---|
| [architecture.md](architecture.md) | How the pieces fit, what runs on which thread, how data flows |
| [llm-integration.md](llm-integration.md) | The MCP tool surface, the AI sidebar, how a model drives the browser |
| [development.md](development.md) | Build, run, test, and the conventions the code follows |
| [performance.md](performance.md) | How to profile, the last measurements, what to speed up next |
| [roadmap.md](roadmap.md) | Where this is going and in what order |

## Module documentation

One document per crate, each describing **what exists today**, not what was
planned. Every claim in these files was checked against the source.

| Module | Role | State |
|---|---|---|
| [ferrox (binary)](modules/ferrox-bin.md) | Entry point, CLI flags, MCP installer | Stable |
| [ferrox-shell](modules/ferrox-shell.md) | Window, event loop, chrome, WebViews, MCP host | Working, largest, thinly tested |
| [ferrox-api](modules/ferrox-api.md) | Typed command bus between MCP and the event loop | Stable, well tested |
| [ferrox-ai](modules/ferrox-ai.md) | Claude Messages API client, SSE streaming | Working |
| [ferrox-store](modules/ferrox-store.md) | Per-profile SQLite: history, bookmarks, settings | Working; failures are surfaced |
| [ferrox-config](modules/ferrox-config.md) | Profile directories, TOML config, sessions | Working; every setting is applied |
| [ferrox-net](modules/ferrox-net.md) | HTTP for non-page requests (favicons) | Working, small — the page-fetching layer is gone |
| [ferrox-pdf](modules/ferrox-pdf.md) | A PDF's text, read by a worker program | Working |

## A note on honesty

These documents distinguish three things, and say which is which:

- **Implemented** — the code path exists and runs.
- **Present but unreachable** — the code exists, compiles, and nothing calls it.
- **Planned** — it is in [roadmap.md](roadmap.md) and nowhere else.

The previous generation of docs in this repo did not draw that line, and drifted
far enough from the source to be misleading. If you change behaviour, change the
module document in the same commit.

## `_internal/`

`docs/_internal/` is git-ignored working material — the honest state of the
code, the dead-code inventory, known bugs, and the decision log. It is written
for whoever is building ferrox, not for whoever is evaluating it. Nothing in
`_internal/` should be needed to understand the published docs.
