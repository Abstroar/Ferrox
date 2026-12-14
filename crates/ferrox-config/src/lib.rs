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
#[derive(Debug, Clone, Serialize, Deserialize)]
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

// ── Network ───────────────────────────────────────────────────────────────────

/// Per-profile network settings.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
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
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpConfig {
    /// The only tools offered. Unset means every tool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow: Option<Vec<String>>,
    /// Tools never offered, even when `allow` names them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deny: Vec<String>,
}

// ── Startup ───────────────────────────────────────────────────────────────────

/// Behaviour when the profile is first opened.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StartupConfig {
    /// URL opened in the first tab at launch and in every new tab. An empty
    /// string — the default — leaves new tabs blank. Bare input like
    /// `example.com` is normalised the same way the address bar normalises it.
    #[serde(default = "default_homepage")]
    pub homepage: String,

    /// Restore the previous session's tabs on launch.
    #[serde(default)]
    pub restore_tabs: bool,
}

fn default_homepage() -> String {
    String::new()
}

impl Default for StartupConfig {
    fn default() -> Self {
        Self {
            homepage: default_homepage(),
            restore_tabs: false,
        }
    }
}

// ── Profile config ────────────────────────────────────────────────────────────

/// Top-level profile configuration, serialized as `config.toml` inside the
/// profile directory.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProfileConfig {
    /// Human-readable display name (same as the directory name).
    pub name: String,

    /// Unix timestamp (seconds) when the profile was created.
    #[serde(default)]
    pub created_at: i64,

    /// Visual theme for the browser chrome.
    #[serde(default)]
    pub theme: ThemeConfig,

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

    /// The address bar's search engine.
    #[serde(default)]
    pub search: SearchConfig,
}

impl ProfileConfig {
    /// Create a new profile config with sensible defaults.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            created_at: unix_now(),
            theme: ThemeConfig::default(),
            network: NetworkConfig::default(),
            startup: StartupConfig::default(),
            ai: AiConfig::default(),
            mcp: McpConfig::default(),
            history: HistoryConfig::default(),
            search: SearchConfig::default(),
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

/// A saved set of tab URLs from the previous session, restored on next launch
/// when [`StartupConfig::restore_tabs`] is enabled.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct SessionFile {
    #[serde(default)]
    urls: Vec<String>,
}

/// Return the path to a profile's saved session file.
pub fn session_path(name: &str) -> Result<PathBuf> {
    Ok(profile_dir(name)?.join("session.toml"))
}

/// Persist the given tab URLs as the profile's session, overwriting any previous save.
pub fn save_session(name: &str, urls: &[String]) -> Result<()> {
    let path = session_path(name)?;
    let text = toml::to_string_pretty(&SessionFile {
        urls: urls.to_vec(),
    })
    .context("serializing session")?;
    std::fs::write(&path, text).with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

/// Load the profile's saved session URLs, if any. Returns an empty vec if no
/// session was ever saved.
pub fn load_session(name: &str) -> Result<Vec<String>> {
    let path = session_path(name)?;
    if !path.exists() {
        return Ok(Vec::new());
    }
    let text =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let session: SessionFile =
        toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    Ok(session.urls)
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
        let mut theme = ThemeConfig::default();
        theme.primary_color = "#ff0000".to_string();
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
    fn homepage_round_trips() {
        let toml_str = r#"
            name = "p"
            [startup]
            homepage = "example.com"
        "#;
        let cfg: ProfileConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(cfg.startup.homepage, "example.com");
        assert!(!cfg.startup.restore_tabs);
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
}
