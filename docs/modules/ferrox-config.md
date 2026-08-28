# ferrox-config

**Profile directories, TOML configuration, and session persistence.**

458 lines. Depends on `serde`, `toml`, `dirs`, `thiserror`. Nominally sits above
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
primary_color    = "#1a73e8"
background       = "#f1f3f4"
text_color       = "#202124"
toolbar_position = "top"

[network]
# proxy = "http://proxy.corp:8080"

[startup]
homepage     = ""
restore_tabs = false
```

Every field is `#[serde(default)]`, so a hand-written file may contain nothing
but `name` and still load.

### Most of this file does nothing

This is the important thing to know about `ferrox-config`, and it is not obvious
from reading the struct definitions. Of the eight settings above, **two have any
effect**:

| Setting | Effect |
|---|---|
| `theme.primary_color` | **Live.** Selection, active and hover widget fills. |
| `theme.background` | **Live.** Panel and window fill; its luminance also picks the light or dark egui base. |
| `startup.restore_tabs` | **Live.** Gates session save and restore. |
| `theme.text_color` | **Inert.** `text_rgb()` is never called; `build_visuals` does not set text colour. |
| `theme.toolbar_position` | **Inert.** Parsed, validated, ignored — the toolbar is a hardcoded `TopBottomPanel::top`. |
| `network.proxy` | **Inert.** Never read. No HTTP client in ferrox is configured from it. |
| `startup.homepage` | **Inert.** Never read. New tabs open `about:blank`. |
| `created_at` | Recorded, never displayed. |

A user editing `toolbar_position = "left"` or setting a proxy gets a file that
parses cleanly, validates, and changes nothing — the worst kind of configuration
bug, because there is no error to notice. Wiring these up (or removing them) is a
roadmap item; the inventory is in
[`_internal/dead-code.md`](../_internal/dead-code.md).

## Sessions

`session.toml` holds a flat list of tab URLs:

```toml
urls = ["https://example.com", "https://docs.rs"]
```

`ferrox-shell` writes it on `CloseRequested` and reads it after `BrowserState`
construction, both gated on `startup.restore_tabs`. Empty URLs are filtered out,
so blank tabs do not accumulate.

What is *not* saved: tab order relative to groups, group definitions themselves,
which tab was active, scroll position, or form state. Restoring a session gives
you the same pages in the same order and nothing else. `save_session` also runs
only on a clean window close — a crash or a kill loses the session.

## Theme application

`ferrox-shell::build_visuals` (`lib.rs:787`) converts `ThemeConfig` into
`egui::Visuals`: it computes the background's perceptual luminance
(`0.299r + 0.587g + 0.114b`), picks `Visuals::light()` or `Visuals::dark()` above
or below 128, then overrides panel fill, window fill, selection, and the active
and hovered widget fills. It runs on **every frame**, from the top of
`draw_chrome`, so a config change would apply live — if anything could change the
config at runtime, which nothing can. There is no settings UI; `config.toml` is
edited by hand and read once at startup.

## Testing

Nine tests: config round trip, hex parsing (6-digit, 3-digit, invalid), name
validation both ways, theme RGB conversion, `toolbar_position` serde, and
optional proxy parsing.

Good coverage of the pure logic. Untested: everything that touches the
filesystem — `create_profile`, `delete_profile`, `list_profiles`, and the session
round trip. Those need a temp-directory fixture, since the path helpers read the
real `dirs::data_dir()` with no override.
