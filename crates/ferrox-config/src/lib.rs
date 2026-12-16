//! ferrox-config — user profile management
//!
//! A profile is a fully isolated browsing context: its own history, bookmarks,
//! cookies, cache, and UI theme. Profiles live at:
//!
//! ```text
//! Windows:  %APPDATA%\ferrox\profiles\<name>\
//! macOS:    ~/Library/Application Support/ferrox/profiles/<name>/
//! Linux:    ~/.local/share/ferrox/profiles/<name>/
//! ```
//!
//! Each profile directory contains:
//! - `config.toml`  — profile settings (this crate reads/writes this)
//! - `data.db`      — SQLite store: history, bookmarks, cache (ferrox-store)

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

// ── Error type ────────────────────────────────────────────────────────────────

/// Errors specific to profile operations.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("profile '{0}' not found")]
    NotFound(String),

    #[error("profile '{0}' already exists")]
    AlreadyExists(String),

    #[error(
        "invalid profile name '{0}': only letters, digits, hyphens, and underscores are allowed"
    )]
    InvalidName(String),
}

// ── Theme ──────────────────────────────────────────────────────────────────────

/// Visual theme settings for the browser chrome.
///
/// Every field here is read by `ferrox-shell::build_visuals` on each frame.
/// There is deliberately no `toolbar_position`: it parsed and validated three
/// placements while the toolbar stayed a hardcoded top panel, which is a worse
/// failure than not offering the setting at all. Unknown keys in `config.toml`
/// are ignored, so files that still carry one keep loading.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThemeConfig {
    /// Accent color used for active tabs, buttons, and highlights. Hex `#rrggbb`.
    #[serde(default = "default_primary_color")]
    pub primary_color: String,

    /// Background color for the chrome (toolbar, tab bar). Hex `#rrggbb`.
    #[serde(default = "default_background")]
    pub background: String,

    /// Text color in the chrome. Hex `#rrggbb`. Ignored when it would be
    /// unreadable against `background` — see `build_visuals`.
    #[serde(default = "default_text_color")]
    pub text_color: String,

    /// Corner rounding of buttons, fields and tabs, in logical pixels.
    #[serde(default = "default_radius")]
    pub radius: u8,

    /// Size of the chrome's text, in logical pixels.
    #[serde(default = "default_font_size")]
    pub font_size: u8,

    /// The chrome's font: `"system"` (the default) uses the platform's UI
    /// font (Segoe UI on Windows) where there is one, `"builtin"` egui's own.
    #[serde(default = "default_font")]
    pub font: String,
}

fn default_radius() -> u8 {
    6
}
fn default_font_size() -> u8 {
    13
}
fn default_font() -> String {
    "system".to_string()
}

fn default_primary_color() -> String {
    "#1a73e8".to_string()
}
fn default_background() -> String {
    "#f1f3f4".to_string()
}
fn default_text_color() -> String {
    "#202124".to_string()
}

impl Default for ThemeConfig {
    fn default() -> Self {
        Self {
            primary_color: default_primary_color(),
            background: default_background(),
            text_color: default_text_color(),
            radius: default_radius(),
            font_size: default_font_size(),
            font: default_font(),
        }
    }
}

impl ThemeConfig {
    /// Parse `primary_color` as an `[r, g, b]` triple (0–255). Returns blue on error.
    pub fn primary_rgb(&self) -> [u8; 3] {
        parse_hex_color(&self.primary_color).unwrap_or([0x1a, 0x73, 0xe8])
    }

    /// Parse `background` as an `[r, g, b]` triple (0–255). Returns light-gray on error.
    pub fn background_rgb(&self) -> [u8; 3] {
        parse_hex_color(&self.background).unwrap_or([0xf1, 0xf3, 0xf4])
    }

    /// Parse `text_color` as an `[r, g, b]` triple (0–255). Returns near-black on error.
    pub fn text_rgb(&self) -> [u8; 3] {
        parse_hex_color(&self.text_color).unwrap_or([0x20, 0x21, 0x24])
    }
}

// ── UI layout ─────────────────────────────────────────────────────────────────

/// Where the tabs go.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TabPlacement {
    /// A list down the left side, below the toolbar.
    #[default]
    Side,
    /// A strip along the top, above the toolbar.
    Top,
}

/// How the chrome is laid out: where the tabs go, and the size of each bar,
/// in logical pixels.
///
/// Read when the profile opens. Each size is clamped to a usable range by
/// [`UiConfig::clamped`], so a typo cannot hide a bar or swallow the page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiConfig {
    /// Where the tabs go: `"side"` (default) or `"top"`. Anything else is
    /// the default, with a warning, rather than a profile that will not open.
    #[serde(default, deserialize_with = "lenient_tabs")]
    pub tabs: TabPlacement,
    /// Width of the tab list, when the tabs are down the side.
    #[serde(default = "default_side_width")]
    pub side_width: u32,
    /// Height of the toolbar (back, forward, the address bar).
    #[serde(default = "default_toolbar_height")]
    pub toolbar_height: u32,
    /// Height of the tab strip, when the tabs are along the top.
    #[serde(default = "default_tab_height")]
    pub tab_height: u32,
    /// Width of the AI / bookmarks / activity sidebar.
    #[serde(default = "default_sidebar_width")]
    pub sidebar_width: u32,
    /// Height of the status bar.
    #[serde(default = "default_status_height")]
    pub status_height: u32,
    /// Keep the status bar, with the page's address, at the bottom all the
    /// time. Off (default), it shows only for a notice — a storage failure,
    /// a tool policy that could not be read — and the link under the pointer
    /// shows in a small bubble over the page instead.
    #[serde(default)]
    pub status_bar: bool,
}

fn lenient_tabs<'de, D: serde::Deserializer<'de>>(d: D) -> Result<TabPlacement, D::Error> {
    let raw = String::deserialize(d)?;
    Ok(match raw.as_str() {
        "side" => TabPlacement::Side,
        "top" => TabPlacement::Top,
        other => {
            tracing::warn!("[ui] tabs = \"{other}\" is not side or top; using side");
            TabPlacement::Side
        }
    })
}

fn default_side_width() -> u32 {
    240
}
fn default_toolbar_height() -> u32 {
    44
}
fn default_tab_height() -> u32 {
    36
}
fn default_sidebar_width() -> u32 {
    320
}
fn default_status_height() -> u32 {
    22
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            tabs: TabPlacement::default(),
            status_bar: false,
            side_width: default_side_width(),
            toolbar_height: default_toolbar_height(),
            tab_height: default_tab_height(),
            sidebar_width: default_sidebar_width(),
            status_height: default_status_height(),
        }
    }
}

impl UiConfig {
    /// Every size within a range the chrome can be drawn in.
    pub fn clamped(&self) -> Self {
        Self {
            tabs: self.tabs,
            status_bar: self.status_bar,
            side_width: self.side_width.clamp(160, 480),
            toolbar_height: self.toolbar_height.clamp(32, 80),
            tab_height: self.tab_height.clamp(24, 60),
            sidebar_width: self.sidebar_width.clamp(200, 800),
            status_height: self.status_height.clamp(16, 40),
        }
    }
}

// ── Network ───────────────────────────────────────────────────────────────────

/// Per-profile network settings.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkConfig {
    /// Optional HTTP/HTTPS proxy URL, e.g. `"http://proxy.corp:8080"`.
    ///
    /// Applies to the requests ferrox makes itself — favicon fetches
    /// (`ferrox-net`) and Claude API calls (`ferrox-ai`). It does **not** reach
    /// page loads: WebView2 fetches those and takes its proxy from the Windows
    /// system settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy: Option<String>,
}

// ── AI ────────────────────────────────────────────────────────────────────────

/// Per-profile settings for the AI sidebar.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiConfig {
    /// The Claude model id the sidebar asks, e.g. `"claude-sonnet-5-5"`.
    /// Unset means the shell's default. Not checked against a list: any id
    /// the API accepts works, and one it rejects fails with the API's error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

// ── Downloads ─────────────────────────────────────────────────────────────────

/// Where downloads go.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadsConfig {
    /// A folder to save downloads in. Empty — the default — uses the folder
    /// WebView2 picks, which is the user's Downloads folder.
    #[serde(default)]
    pub dir: String,
}

// ── Search ────────────────────────────────────────────────────────────────────

/// What the address bar does with input that is not a URL.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchConfig {
    /// `"duckduckgo"` (the default), `"google"`, `"bing"`, or a URL template
    /// with `%s` where the query goes, e.g. `"https://kagi.com/search?q=%s"`.
    #[serde(default = "default_engine")]
    pub engine: String,
}

fn default_engine() -> String {
    "duckduckgo".into()
}

impl Default for SearchConfig {
    fn default() -> Self {
        Self {
            engine: default_engine(),
        }
    }
}

impl SearchConfig {
    /// The search URL template, with `%s` for the encoded query. A name it
    /// does not know, without a `%s`, falls back to DuckDuckGo.
    pub fn template(&self) -> &str {
        match self.engine.trim().to_ascii_lowercase().as_str() {
            "google" => "https://www.google.com/search?q=%s",
            "bing" => "https://www.bing.com/search?q=%s",
            "duckduckgo" | "ddg" => DUCKDUCKGO,
            _ if self.engine.contains("%s") => self.engine.trim(),
            _ => DUCKDUCKGO,
        }
    }
}

const DUCKDUCKGO: &str = "https://duckduckgo.com/?q=%s";

// ── Tabs ──────────────────────────────────────────────────────────────────────

/// What happens to tabs out of sight.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TabsConfig {
    /// A tab hidden this many minutes is suspended: its page stops running
    /// and most of its renderer's memory is freed, until it is shown again.
    /// `0` never suspends.
    #[serde(default = "default_suspend_after_minutes")]
    pub suspend_after_minutes: u32,
}

fn default_suspend_after_minutes() -> u32 {
    10
}

impl Default for TabsConfig {
    fn default() -> Self {
        Self {
            suspend_after_minutes: default_suspend_after_minutes(),
        }
    }
}

// ── History ───────────────────────────────────────────────────────────────────

/// How long browsing history is kept.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryConfig {
    /// Visits older than this many days are deleted when the profile opens.
    /// `0` keeps history forever. Chrome's default is the same 90 days.
    #[serde(default = "default_keep_days")]
    pub keep_days: u32,
}

fn default_keep_days() -> u32 {
    90
}

impl Default for HistoryConfig {
    fn default() -> Self {
        Self {
            keep_days: default_keep_days(),
        }
    }
}

// ── MCP ───────────────────────────────────────────────────────────────────────

/// Which MCP tools this profile offers a model. Unset offers all of them.
///
/// Names are the MCP tool names, like `"browser_execute_js"`. The shell checks
/// them against its catalogue: a name it does not know is an error, and the
/// profile then offers no tools at all until it is fixed — a misspelt `deny`
/// must not quietly leave the tool open.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpConfig {
    /// The only tools offered. Unset means every tool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow: Option<Vec<String>>,
    /// Tools never offered, even when `allow` names them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deny: Vec<String>,
    /// Tools that ask the user in the browser window before each use, and are
    /// refused if the user says no or does not answer. Defaults to
    /// `["browser_execute_js"]`, the one tool that can do anything a page can;
    /// `confirm = []` asks for nothing.
    #[serde(
        default = "default_confirm",
        skip_serializing_if = "is_default_confirm"
    )]
    pub confirm: Vec<String>,
    /// The only sites the model may use, by host name; each covers its
    /// subdomains. Unset means every site.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_sites: Option<Vec<String>>,
    /// Sites the model may never use, even when `allow_sites` covers them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deny_sites: Vec<String>,
    /// Sites where the user is asked before the model changes anything: a
    /// click, typing, choosing an option, a key, a script. Each covers its
    /// subdomains. Reading the page is not asked about.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub confirm_sites: Vec<String>,
    /// Ask the user before an action that submits a form, on any site: a
    /// click on a submit button, Enter in a form's field, typing with
    /// `submit`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub confirm_submits: bool,
}

impl Default for McpConfig {
    fn default() -> Self {
        Self {
            allow: None,
            deny: Vec::new(),
            confirm: default_confirm(),
            allow_sites: None,
            deny_sites: Vec::new(),
            confirm_sites: Vec::new(),
            confirm_submits: false,
        }
    }
}

fn default_confirm() -> Vec<String> {
    vec!["browser_execute_js".to_string()]
}

fn is_default_confirm(v: &[String]) -> bool {
    v == default_confirm().as_slice()
}

// ── Startup ───────────────────────────────────────────────────────────────────

/// Behaviour when the profile is first opened.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartupConfig {
    /// URL opened in the first tab at launch and in every new tab. An empty
    /// string — the default — leaves new tabs blank. Bare input like
    /// `example.com` is normalised the same way the address bar normalises it.
    #[serde(default = "default_homepage")]
    pub homepage: String,

    /// Reopen the previous session's tabs and groups at launch. On by default.
    /// A browser started with `--mcp` neither restores nor saves a session.
    ///
    /// This replaced `restore_tabs`, which every profile had written as
    /// `false` whether or not anyone chose it; that key is now ignored, so the
    /// new default reaches existing profiles too.
    #[serde(default = "default_restore_session")]
    pub restore_session: bool,
}

fn default_restore_session() -> bool {
    true
}

fn default_homepage() -> String {
    String::new()
}

impl Default for StartupConfig {
    fn default() -> Self {
        Self {
            homepage: default_homepage(),
            restore_session: default_restore_session(),
        }
    }
}

// ── Profile config ────────────────────────────────────────────────────────────

/// Top-level profile configuration, serialized as `config.toml` inside the
/// profile directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileConfig {
    /// Human-readable display name (same as the directory name).
    pub name: String,

    /// Unix timestamp (seconds) when the profile was created.
    #[serde(default)]
    pub created_at: i64,

    /// Visual theme for the browser chrome.
    #[serde(default)]
    pub theme: ThemeConfig,

    /// The chrome's layout.
    #[serde(default)]
    pub ui: UiConfig,

    /// Network / proxy settings.
    #[serde(default)]
    pub network: NetworkConfig,

    /// Startup behaviour.
    #[serde(default)]
    pub startup: StartupConfig,

    /// AI sidebar settings.
    #[serde(default)]
    pub ai: AiConfig,

    /// Which MCP tools a model may use in this profile.
    #[serde(default)]
    pub mcp: McpConfig,

    /// How long history is kept.
    #[serde(default)]
    pub history: HistoryConfig,

    /// What happens to tabs out of sight.
    #[serde(default)]
    pub tabs: TabsConfig,

    /// The address bar's search engine.
    #[serde(default)]
    pub search: SearchConfig,

    /// Where downloads are saved.
    #[serde(default)]
    pub downloads: DownloadsConfig,
}

impl ProfileConfig {
    /// Create a new profile config with sensible defaults.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            created_at: unix_now(),
            theme: ThemeConfig::default(),
            ui: UiConfig::default(),
            network: NetworkConfig::default(),
            startup: StartupConfig::default(),
            ai: AiConfig::default(),
            mcp: McpConfig::default(),
            history: HistoryConfig::default(),
            tabs: TabsConfig::default(),
            search: SearchConfig::default(),
            downloads: DownloadsConfig::default(),
        }
    }
}

// ── Filesystem helpers ────────────────────────────────────────────────────────

/// Return the base directory that contains all ferrox profile directories.
///
/// | Platform | Path                                          |
/// |----------|-----------------------------------------------|
/// | Windows  | `%APPDATA%\ferrox\profiles`                   |
/// | macOS    | `~/Library/Application Support/ferrox/profiles` |
/// | Linux    | `~/.local/share/ferrox/profiles`              |
pub fn profiles_base_dir() -> Result<PathBuf> {
    let data_dir = dirs::data_dir().context("could not determine the platform data directory")?;
    Ok(data_dir.join("ferrox").join("profiles"))
}

/// Return the directory for a specific named profile.
pub fn profile_dir(name: &str) -> Result<PathBuf> {
    Ok(profiles_base_dir()?.join(name))
}

/// Return the path to a profile's `config.toml`.
pub fn config_path(name: &str) -> Result<PathBuf> {
    Ok(profile_dir(name)?.join("config.toml"))
}

/// Return the path to a profile's `data.db` (for `ferrox-store`).
pub fn db_path(name: &str) -> Result<PathBuf> {
    Ok(profile_dir(name)?.join("data.db"))
}

// ── Session persistence ───────────────────────────────────────────────────────

/// The tabs and groups open when the profile was last used, as saved in
/// `session.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Session {
    #[serde(default)]
    pub tabs: Vec<SessionTab>,
    /// Index into `tabs` of the tab that was showing.
    #[serde(default)]
    pub active: usize,
    #[serde(default)]
    pub groups: Vec<SessionGroup>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionTab {
    pub url: String,
    /// Shown on the tab before the page has loaded again.
    #[serde(default)]
    pub title: String,
    /// The `id` of its group in `groups`, if it is in one.
    #[serde(default)]
    pub group: Option<usize>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionGroup {
    pub id: usize,
    pub name: String,
    pub color: [u8; 3],
    #[serde(default)]
    pub collapsed: bool,
}

/// Return the path to a profile's saved session.
pub fn session_path(name: &str) -> Result<PathBuf> {
    Ok(profile_dir(name)?.join("session.json"))
}

/// Save the session, safely: written to `session.json.tmp`, the current file
/// kept as `session.prev.json`, then the new one moved into place. Whatever
/// moment a crash comes, one of the two files is whole.
pub fn save_session(name: &str, session: &Session) -> Result<()> {
    save_session_in(&profile_dir(name)?, session)
}

/// The profile's saved session: `session.json`, or its backup if that is
/// missing or damaged, or the URL list of the `session.toml` that came before
/// both. `None` when there is none.
pub fn load_session(name: &str) -> Result<Option<Session>> {
    load_session_from(&profile_dir(name)?)
}

fn save_session_in(dir: &std::path::Path, session: &Session) -> Result<()> {
    let path = dir.join("session.json");
    let tmp = dir.join("session.json.tmp");
    let prev = dir.join("session.prev.json");
    let text = serde_json::to_string_pretty(session).context("serializing session")?;
    std::fs::write(&tmp, text).with_context(|| format!("writing {}", tmp.display()))?;
    if path.exists() {
        std::fs::rename(&path, &prev)
            .with_context(|| format!("keeping {} as a backup", path.display()))?;
    }
    std::fs::rename(&tmp, &path).with_context(|| format!("replacing {}", path.display()))?;
    Ok(())
}

fn load_session_from(dir: &std::path::Path) -> Result<Option<Session>> {
    for file in ["session.json", "session.prev.json"] {
        let path = dir.join(file);
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        match serde_json::from_str::<Session>(&text) {
            Ok(session) => return Ok(Some(session)),
            Err(e) => tracing::warn!(
                "session: {} is unreadable ({e}); trying the next",
                path.display()
            ),
        }
    }
    // The format before session.json: a list of URLs, nothing else.
    #[derive(Deserialize)]
    struct Legacy {
        #[serde(default)]
        urls: Vec<String>,
    }
    let legacy = dir.join("session.toml");
    if let Ok(text) = std::fs::read_to_string(&legacy) {
        let old: Legacy =
            toml::from_str(&text).with_context(|| format!("parsing {}", legacy.display()))?;
        return Ok(Some(Session {
            tabs: old
                .urls
                .into_iter()
                .map(|url| SessionTab {
                    url,
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }));
    }
    Ok(None)
}

// ── Profile CRUD ──────────────────────────────────────────────────────────────

/// Return the names of all existing profiles (directory names under the base dir).
/// Returns an empty vec if the base directory does not exist yet.
pub fn list_profiles() -> Result<Vec<String>> {
    let base = profiles_base_dir()?;
    if !base.exists() {
        return Ok(Vec::new());
    }
    let mut names = Vec::new();
    for entry in std::fs::read_dir(&base)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            if let Some(name) = entry.file_name().to_str() {
                // Only include directories that have a config.toml
                if entry.path().join("config.toml").exists() {
                    names.push(name.to_string());
                }
            }
        }
    }
    names.sort();
    Ok(names)
}

/// Load a profile's config from disk.
///
/// Returns [`ConfigError::NotFound`] if the profile directory or `config.toml`
/// does not exist.
pub fn load_profile(name: &str) -> Result<ProfileConfig> {
    let path = config_path(name)?;
    if !path.exists() {
        return Err(ConfigError::NotFound(name.to_string()).into());
    }
    let text =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let cfg: ProfileConfig =
        toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    Ok(cfg)
}

/// Create a new profile with default settings.
///
/// Returns [`ConfigError::AlreadyExists`] if the profile already exists.
/// Returns [`ConfigError::InvalidName`] if the name contains disallowed characters.
pub fn create_profile(name: &str) -> Result<ProfileConfig> {
    validate_name(name)?;
    let dir = profile_dir(name)?;
    if dir.exists() {
        return Err(ConfigError::AlreadyExists(name.to_string()).into());
    }
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("creating profile directory {}", dir.display()))?;
    let cfg = ProfileConfig::new(name);
    save_profile(&cfg)?;
    tracing::info!("created profile '{name}' at {}", dir.display());
    Ok(cfg)
}

/// Persist a profile's config to `config.toml`.
pub fn save_profile(cfg: &ProfileConfig) -> Result<()> {
    let path = config_path(&cfg.name)?;
    let text = toml::to_string_pretty(cfg).context("serializing profile config")?;
    std::fs::write(&path, text).with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

/// Delete a profile and all its data (config + database).
///
/// Returns [`ConfigError::NotFound`] if the profile does not exist.
pub fn delete_profile(name: &str) -> Result<()> {
    let dir = profile_dir(name)?;
    if !dir.exists() {
        return Err(ConfigError::NotFound(name.to_string()).into());
    }
    std::fs::remove_dir_all(&dir)
        .with_context(|| format!("removing profile directory {}", dir.display()))?;
    tracing::info!("deleted profile '{name}'");
    Ok(())
}

/// Load an existing profile, or create it with defaults if it does not exist.
pub fn load_or_create_profile(name: &str) -> Result<ProfileConfig> {
    match load_profile(name) {
        Ok(cfg) => Ok(cfg),
        Err(_) => create_profile(name),
    }
}

// ── Internal helpers ──────────────────────────────────────────────────────────

fn validate_name(name: &str) -> Result<()> {
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_alphanumeric() || c == '-' || c == '_')
    {
        return Err(ConfigError::InvalidName(name.to_string()).into());
    }
    Ok(())
}

fn unix_now() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

/// Parse a CSS-style hex color string (`#rrggbb` or `#rgb`) into `[r, g, b]`.
fn parse_hex_color(hex: &str) -> Option<[u8; 3]> {
    let s = hex.trim().trim_start_matches('#');
    match s.len() {
        6 => {
            let r = u8::from_str_radix(&s[0..2], 16).ok()?;
            let g = u8::from_str_radix(&s[2..4], 16).ok()?;
            let b = u8::from_str_radix(&s[4..6], 16).ok()?;
            Some([r, g, b])
        }
        3 => {
            let r = u8::from_str_radix(&s[0..1], 16).ok()? * 17;
            let g = u8::from_str_radix(&s[1..2], 16).ok()? * 17;
            let b = u8::from_str_radix(&s[2..3], 16).ok()? * 17;
            Some([r, g, b])
        }
        _ => None,
    }
}

// ── Tests ──────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_profile_roundtrip() {
        let cfg = ProfileConfig::new("test-profile");
        let text = toml::to_string_pretty(&cfg).unwrap();
        let back: ProfileConfig = toml::from_str(&text).unwrap();
        assert_eq!(back.name, "test-profile");
        assert_eq!(back.theme.primary_color, "#1a73e8");
        assert_eq!(back.theme.text_color, "#202124");
        assert_eq!(back.startup.homepage, "");
    }

    #[test]
    fn parse_hex_color_6digit() {
        assert_eq!(parse_hex_color("#1a73e8"), Some([0x1a, 0x73, 0xe8]));
        assert_eq!(parse_hex_color("ffffff"), Some([255, 255, 255]));
    }

    #[test]
    fn parse_hex_color_3digit() {
        assert_eq!(parse_hex_color("#fff"), Some([255, 255, 255]));
        assert_eq!(parse_hex_color("#000"), Some([0, 0, 0]));
    }

    #[test]
    fn parse_hex_color_invalid() {
        assert_eq!(parse_hex_color("nope"), None);
        assert_eq!(parse_hex_color("#gg0000"), None);
    }

    #[test]
    fn validate_name_allows_valid() {
        assert!(validate_name("Work").is_ok());
        assert!(validate_name("my-profile").is_ok());
        assert!(validate_name("profile_1").is_ok());
    }

    #[test]
    fn validate_name_rejects_invalid() {
        assert!(validate_name("").is_err());
        assert!(validate_name("has space").is_err());
        assert!(validate_name("has/slash").is_err());
        assert!(validate_name("has.dot").is_err());
    }

    #[test]
    fn theme_rgb_parsing() {
        let theme = ThemeConfig {
            primary_color: "#ff0000".to_string(),
            ..Default::default()
        };
        assert_eq!(theme.primary_rgb(), [255, 0, 0]);
    }

    #[test]
    fn unknown_theme_keys_are_ignored() {
        // A config written before `toolbar_position` was removed must still load.
        let toml_str = r##"
            name = "p"
            [theme]
            toolbar_position = "bottom"
            text_color       = "#ffffff"
        "##;
        let cfg: ProfileConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(cfg.theme.text_color, "#ffffff");
    }

    #[test]
    fn an_old_config_gets_the_default_look_and_layout() {
        let cfg: ProfileConfig =
            toml::from_str("name = \"old\"\n[theme]\nbackground = \"#202124\"\n").unwrap();
        assert_eq!(cfg.theme.background, "#202124");
        assert_eq!(cfg.theme.radius, 6);
        assert_eq!(cfg.theme.font_size, 13);
        assert_eq!(cfg.theme.font, "system");
        assert_eq!(cfg.ui, UiConfig::default());
    }

    #[test]
    fn ui_sizes_load_and_are_kept_usable() {
        let cfg: ProfileConfig =
            toml::from_str("name = \"p\"\n[ui]\ntoolbar_height = 52\nsidebar_width = 5\n").unwrap();
        assert_eq!(cfg.ui.toolbar_height, 52);
        assert_eq!(cfg.ui.tab_height, 36);
        let ui = cfg.ui.clamped();
        assert_eq!(ui.toolbar_height, 52);
        assert_eq!(ui.sidebar_width, 200);
    }

    #[test]
    fn hidden_tabs_are_suspended_after_ten_minutes_unless_the_profile_says() {
        let p: ProfileConfig = toml::from_str("name = \"p\"\n").unwrap();
        assert_eq!(p.tabs.suspend_after_minutes, 10);
        let never: ProfileConfig =
            toml::from_str("name = \"p\"\n[tabs]\nsuspend_after_minutes = 0\n").unwrap();
        assert_eq!(never.tabs.suspend_after_minutes, 0);
    }

    #[test]
    fn tabs_go_down_the_side_unless_the_profile_says_top() {
        let side: ProfileConfig = toml::from_str("name = \"p\"\n").unwrap();
        assert_eq!(side.ui.tabs, TabPlacement::Side);
        // The status bar is off unless asked for: notices bring it back.
        assert!(!side.ui.status_bar);
        let kept: ProfileConfig =
            toml::from_str("name = \"p\"\n[ui]\nstatus_bar = true\n").unwrap();
        assert!(kept.ui.status_bar);
        let top: ProfileConfig = toml::from_str("name = \"p\"\n[ui]\ntabs = \"top\"\n").unwrap();
        assert_eq!(top.ui.tabs, TabPlacement::Top);
        let typo: ProfileConfig = toml::from_str("name = \"p\"\n[ui]\ntabs = \"left\"\n").unwrap();
        assert_eq!(typo.ui.tabs, TabPlacement::Side);
    }

    #[test]
    fn homepage_round_trips() {
        let toml_str = r#"
            name = "p"
            [startup]
            homepage = "example.com"
        "#;
        let cfg: ProfileConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(cfg.startup.homepage, "example.com");
        assert!(cfg.startup.restore_session, "restoring is the default");
        // The old key, written as false into every profile, no longer counts.
        let old: ProfileConfig =
            toml::from_str("name = \"p\"\n[startup]\nrestore_tabs = false\n").unwrap();
        assert!(old.startup.restore_session);
    }

    /// A fresh directory under the system temp dir, for file tests.
    fn scratch_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("ferrox-test-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sample_session(url: &str) -> Session {
        Session {
            tabs: vec![
                SessionTab {
                    url: url.into(),
                    title: "A".into(),
                    group: Some(3),
                },
                SessionTab {
                    url: "https://b.test/".into(),
                    ..Default::default()
                },
            ],
            active: 1,
            groups: vec![SessionGroup {
                id: 3,
                name: "Work".into(),
                color: [1, 2, 3],
                collapsed: true,
            }],
        }
    }

    #[test]
    fn a_session_round_trips_and_keeps_the_previous_one() {
        let dir = scratch_dir("session");
        assert_eq!(load_session_from(&dir).unwrap(), None);
        save_session_in(&dir, &sample_session("https://first.test/")).unwrap();
        save_session_in(&dir, &sample_session("https://second.test/")).unwrap();
        assert_eq!(
            load_session_from(&dir).unwrap(),
            Some(sample_session("https://second.test/"))
        );
        assert!(dir.join("session.prev.json").exists());
        assert!(!dir.join("session.json.tmp").exists());

        // A damaged session falls back to the one before it.
        std::fs::write(dir.join("session.json"), "{ not json").unwrap();
        assert_eq!(
            load_session_from(&dir).unwrap(),
            Some(sample_session("https://first.test/"))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_old_session_toml_is_read_as_its_urls() {
        let dir = scratch_dir("legacy");
        std::fs::write(
            dir.join("session.toml"),
            "urls = [\"https://a.test/\", \"https://b.test/\"]\n",
        )
        .unwrap();
        let session = load_session_from(&dir).unwrap().unwrap();
        let urls: Vec<_> = session.tabs.iter().map(|t| t.url.as_str()).collect();
        assert_eq!(urls, ["https://a.test/", "https://b.test/"]);
        assert!(session.groups.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn network_config_optional_proxy() {
        let toml_no_proxy = r#"name = "p""#;
        let cfg: ProfileConfig = toml::from_str(toml_no_proxy).unwrap();
        assert!(cfg.network.proxy.is_none());

        let toml_proxy = r#"
            name = "p"
            [network]
            proxy = "http://proxy:8080"
        "#;
        let cfg2: ProfileConfig = toml::from_str(toml_proxy).unwrap();
        assert_eq!(cfg2.network.proxy.as_deref(), Some("http://proxy:8080"));
    }

    #[test]
    fn ai_model_round_trips_and_is_optional() {
        let mut cfg = ProfileConfig::new("work");
        let text = toml::to_string_pretty(&cfg).unwrap();
        assert!(
            !text.contains("model"),
            "unset model is not written: {text}"
        );

        cfg.ai.model = Some("claude-sonnet-5-5".into());
        let text = toml::to_string_pretty(&cfg).unwrap();
        let back: ProfileConfig = toml::from_str(&text).unwrap();
        assert_eq!(back.ai.model.as_deref(), Some("claude-sonnet-5-5"));

        // A config written before the field existed still loads.
        let old: ProfileConfig = toml::from_str("name = \"old\"\n").unwrap();
        assert_eq!(old.ai, AiConfig::default());
    }

    #[test]
    fn search_engines_by_name_or_template() {
        let engine = |e: &str| SearchConfig { engine: e.into() };
        assert_eq!(SearchConfig::default().template(), DUCKDUCKGO);
        assert_eq!(
            engine("Google").template(),
            "https://www.google.com/search?q=%s"
        );
        assert_eq!(
            engine("https://kagi.com/search?q=%s").template(),
            "https://kagi.com/search?q=%s"
        );
        assert_eq!(engine("altavista").template(), DUCKDUCKGO);
    }

    #[test]
    fn history_is_kept_ninety_days_unless_set() {
        let old: ProfileConfig = toml::from_str("name = \"old\"\n").unwrap();
        assert_eq!(old.history.keep_days, 90);
        let cfg: ProfileConfig =
            toml::from_str("name = \"x\"\n[history]\nkeep_days = 0\n").unwrap();
        assert_eq!(cfg.history.keep_days, 0);
    }

    #[test]
    fn mcp_tool_lists_load_and_default_to_everything() {
        let old: ProfileConfig = toml::from_str("name = \"old\"\n").unwrap();
        assert_eq!(old.mcp, McpConfig::default());
        assert_eq!(old.mcp.allow, None);

        let cfg: ProfileConfig = toml::from_str(
            "name = \"research\"\n[mcp]\nallow = [\"browser_navigate\"]\ndeny = [\"browser_execute_js\"]\n",
        )
        .unwrap();
        assert_eq!(
            cfg.mcp.allow.as_deref(),
            Some(&["browser_navigate".to_string()][..])
        );
        assert_eq!(cfg.mcp.deny, ["browser_execute_js"]);

        // Nothing set, nothing written.
        let text = toml::to_string_pretty(&ProfileConfig::new("w")).unwrap();
        assert!(!text.contains("allow") && !text.contains("deny"), "{text}");
    }

    #[test]
    fn confirming_by_site_and_by_form_submission_is_off_unless_asked_for() {
        let cfg = McpConfig::default();
        assert!(cfg.confirm_sites.is_empty() && !cfg.confirm_submits);
        assert!(!toml::to_string(&cfg).unwrap().contains("confirm_s"));
        let on: McpConfig =
            toml::from_str("confirm_sites = [\"bank.example\"]\nconfirm_submits = true").unwrap();
        assert_eq!(on.confirm_sites, ["bank.example"]);
        assert!(on.confirm_submits);
    }

    #[test]
    fn mcp_confirm_defaults_to_javascript_and_an_empty_list_is_kept() {
        let cfg: McpConfig = toml::from_str("").unwrap();
        assert_eq!(cfg.confirm, ["browser_execute_js"]);
        assert_eq!(cfg, McpConfig::default());
        assert!(!toml::to_string(&cfg).unwrap().contains("confirm"));

        let none: McpConfig = toml::from_str("confirm = []").unwrap();
        assert!(none.confirm.is_empty());
        let written = toml::to_string(&none).unwrap();
        let back: McpConfig = toml::from_str(&written).unwrap();
        assert!(
            back.confirm.is_empty(),
            "an empty list survives a save: {written}"
        );
    }
}
