# ferrox-config

**Profile directories, TOML configuration, and session persistence.**

467 lines. Depends on `serde`, `toml`, `dirs`, `thiserror`. Nominally sits above
`ferrox-store` in the dependency order, but has no code dependency on it — it
only computes the path where the store's database should live.

## Profiles on disk

```
%APPDATA%\ferrox\profiles\<name>\        (Windows)
~/Library/Application Support/ferrox/profiles/<name>/   (macOS)
~/.local/share/ferrox/profiles/<name>/   (Linux)
  ├── config.toml   this crate
  ├── session.toml  this crate
  ├── data.db       ferrox-store
  └── EBWebView/    wry WebContext — cookies, cache, localStorage
```

Path helpers: `profiles_base_dir()`, `profile_dir(name)`, `config_path(name)`,
`db_path(name)`, `session_path(name)`.

## API

```rust
list_profiles()                -> Result<Vec<String>>
load_profile(name)             -> Result<ProfileConfig>
create_profile(name)           -> Result<ProfileConfig>
load_or_create_profile(name)   -> Result<ProfileConfig>
save_profile(&cfg)             -> Result<()>
delete_profile(name)           -> Result<()>

save_session(name, &[String])  -> Result<()>
load_session(name)             -> Result<Vec<String>>
```

`ConfigError` covers `NotFound`, `AlreadyExists`, and `InvalidName`.

Profile names are validated to alphanumerics, `-`, and `_` (`validate_name`),
which is what keeps a name from escaping the profiles directory — the name goes
straight into a path.

`list_profiles` only counts a directory as a profile if it contains a
`config.toml`, so a stray directory under `profiles/` is ignored rather than
offered in the picker.

## `config.toml`

```toml
name = "work"
created_at = 1750000000

[theme]
primary_color = "#1a73e8"
background    = "#f1f3f4"
text_color    = "#202124"
radius        = 6         # corner rounding, 0-16
font_size     = 13        # 9-24
font          = "system"  # or "builtin"

[ui]
tabs           = "side"   # or "top"
side_width     = 240      # the tab list, when tabs = "side"
toolbar_height = 44       # each size clamped to a usable range
tab_height     = 36       # the tab strip, when tabs = "top"
sidebar_width  = 320
status_height  = 22
status_bar     = false    # true keeps it showing; off, it shows only for a notice

[network]
# proxy = "http://proxy.corp:8080"

[startup]
homepage        = ""
restore_session = true    # reopen last session's tabs; never under --mcp

[ai]
# model = "claude-sonnet-5-5"

[history]
keep_days = 90      # 0 keeps history forever

[tabs]
suspend_after_minutes = 10   # 0 never suspends a hidden tab

[search]
engine = "duckduckgo"   # "google", "bing", or a URL with %s for the query

[downloads]
dir = ""                # empty: the user's Downloads folder

[mcp]
# allow = ["browser_navigate", "browser_get_page_text"]
# deny  = ["browser_execute_js"]
# confirm = ["browser_execute_js"]   # the default; [] asks for nothing
# allow_sites = ["example.com"]       # unset: every site
# deny_sites  = ["admin.example.com"]
# confirm_sites = ["bank.example"]    # ask before changing a page there
# confirm_submits = true              # ask before submitting any form
```

Every field is `#[serde(default)]`, so a hand-written file may contain nothing
but `name` and still load. Unknown keys are ignored, so a file written before
`toolbar_position` was removed still loads.

### What each setting does

Every setting in this file is read by something. That was not true until
recently — four of them parsed, validated, and changed nothing, which is the
worst kind of configuration bug because there is no error to notice.

| Setting | Effect |
|---|---|
| `theme.primary_color` | The accent: the focused address field, the active state of the toolbar's toggles, selection, the Allow button. |
| `theme.background` | Behind the tab strip and the bars; its luminance picks light or dark, and the raised surface, borders and hover shades are mixed from it. |
| `theme.text_color` | Chrome text — **when it is legible on `background`**, see below. |
| `theme.radius` | Corner rounding of buttons, fields and tabs, 0–16. |
| `theme.font_size` | The chrome's text size, 9–24. |
| `theme.font` | `system` (default): the platform's UI font where there is one (Segoe UI on Windows, read from the system, not bundled); `builtin`: egui's own. |
| `ui.tabs` | `side` (default): a list down the left, below the toolbar; `top`: a strip above the toolbar. Anything else is `side`, with a warning, rather than a profile that will not open. |
| `ui.status_bar` | `false` (default): the status bar shows only for a notice (a storage failure, a tool policy that could not be read), and the link under the pointer shows in WebView2's bubble over the page. `true`: always there, with the page's address. |
| `ui.side_width`, `ui.toolbar_height`, `ui.tab_height`, `ui.status_height`, `ui.sidebar_width` | The chrome's sizes, in logical pixels, each clamped to a usable range (`UiConfig::clamped`). |
| `network.proxy` | Proxy for the HTTP requests ferrox makes itself: favicons (`ferrox-net`) and Claude API calls (`ferrox-ai`). Not page loads — WebView2 fetches those and takes its proxy from Windows. |
| `startup.homepage` | Opened in the first tab at launch and in every new tab. Bare input is normalised like address-bar input; a browser page such as `ferrox://bookmarks` works too. Empty leaves tabs blank. |
| `startup.restore_session` | Reopen the last session's tabs and groups at launch (default `true`). A `--mcp` browser neither restores nor saves. The older `restore_tabs` key is ignored. |
| `ai.model` | The Claude model the AI sidebar asks. Unset means the default (`claude-opus-5-5`). Written by the sidebar's model picker; any model id may be set by hand. |
| `downloads.dir` | Folder downloads are saved in. Empty (default) leaves the choice to WebView2, which uses the user's Downloads folder. A name already taken gets ` (1)`, ` (2)`… |
| `search.engine` | What the address bar searches with when the input is not a URL: `duckduckgo` (default), `google`, `bing`, or a template like `https://kagi.com/search?q=%s`. An unknown name without `%s` falls back to DuckDuckGo. |
| `tabs.suspend_after_minutes` | A tab out of sight this long is suspended: its page stops and most of its memory is freed until it is shown. Default 10; `0` never suspends. |
| `history.keep_days` | Visits older than this are deleted when the profile opens. Default 90; `0` keeps everything. |
| `mcp.allow` | The only MCP tools this profile offers. Unset means all. |
| `mcp.confirm_sites` | Sites (each with its subdomains) where the model changing a page — click, type, select, key, script — asks the user first. Default none. |
| `mcp.confirm_submits` | Ask before any action that submits a form, on any site. Default `false`. |
| `mcp.confirm` | MCP tools that ask the user in the window before each use; default `["browser_execute_js"]`, written to the file only when changed, so `[]` is kept — see [llm-integration.md](../llm-integration.md#asking-the-user-first). |
| `mcp.allow_sites` | The only sites (host names, covering subdomains) the model may navigate to or use the page on. Unset means all — see [llm-integration.md](../llm-integration.md#limiting-the-sites). |
| `mcp.deny_sites` | Sites the model may never use, even when `allow_sites` covers them. An entry that is not a host name makes the profile offer no tools. |
| `mcp.deny` | MCP tools never offered, even when `allow` names them. A name the shell does not know, in either list, makes the profile offer no tools at all and says so in the status bar — see [llm-integration.md](../llm-integration.md#limiting-the-tools). |
| `created_at` | Recorded, never displayed. |

`theme.toolbar_position` used to sit here with three placements — `top`,
`bottom`, `left` — against a toolbar hardcoded to the top. It has been deleted
rather than implemented: offering a choice that does nothing is worse than not
offering it.

## Sessions

`session.json` holds the tabs and groups open when the profile was last used:

```json
{ "tabs": [ { "url": "https://docs.rs/", "title": "Docs.rs", "group": 4 } ],
  "active": 0,
  "groups": [ { "id": 4, "name": "Work", "color": [26, 140, 232], "collapsed": false } ] }
```

`save_session` writes `session.json.tmp`, moves the current file to
`session.prev.json`, then moves the new one into place, so a crash at any
moment leaves one whole file. `load_session` reads `session.json`, falls back
to `session.prev.json` when that is missing or damaged, and last reads the
`session.toml` URL list older versions wrote. Neither knows when to run:
`ferrox-shell` decides that (see its module doc).

Not saved: back/forward history within a tab (WebView2 cannot be given one),
scroll position, form contents, AI conversations. Cookies and logins are not
in the session at all — they live in the profile's `EBWebView` folder and
persist on their own.

## Theme application

`ferrox-shell`'s `chrome::Theme::from_config` turns `ThemeConfig` into the
chrome's colours: the background's perceptual luminance
(`0.299r + 0.587g + 0.114b`) picks light or dark around 128, and the raised
surface, border, hover and pressed shades and the secondary text are mixed
from the background and text colours, so any background gets a matching set.
`Theme::style` makes egui's whole style from that (visuals, spacing, text
sizes). Both run on **every frame**, from the top of `draw_chrome`, as does
`Layout::from_ui` for `[ui]`, so a setting changed while the browser runs
applies at once — the development tools' `dev_set_setting` does that. The
font is read when the profile opens.

`text_color` is applied only when its luminance differs from the
background's by at least 64. Someone who darkens `background` and leaves
`text_color` at its near-black default would otherwise get black text on a black
chrome, with no way to fix it from inside the app — there being no settings UI.
Below the threshold, egui's own light/dark text wins.

## Testing

Eleven tests: config round trip, the optional `ai.model`, hex parsing (6-digit, 3-digit, invalid), name
validation both ways, theme RGB conversion, unknown keys being ignored, homepage
parsing, and optional proxy parsing.

Good coverage of the pure logic. Untested: everything that touches the
filesystem — `create_profile`, `delete_profile`, `list_profiles`, and the session
round trip. Those need a temp-directory fixture, since the path helpers read the
real `dirs::data_dir()` with no override.
