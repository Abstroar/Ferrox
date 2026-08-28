// ferrox — entry point
// Boots the logger, then hands control to the shell.

use anyhow::{Context, Result};

fn main() -> Result<()> {
    // Logs go to stderr, never stdout. With `--mcp`, stdout carries the
    // JSON-RPC transport: a single log line written there corrupts the framing
    // and the MCP client drops the connection. stderr is also simply the right
    // place for diagnostics, so this holds in every mode.
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "ferrox=info".into()),
        )
        .init();

    let args: Vec<String> = std::env::args().collect();

    // One-shot subcommands that don't start the browser UI
    if args.contains(&"--mcp-install".to_string()) {
        return install_mcp_config();
    }

    let profile_name = flag_value(&args, "--profile");
    let mcp          = args.contains(&"--mcp".to_string());

    tracing::info!(
        "ferrox starting (profile: {}, mcp: {mcp})",
        profile_name.as_deref().unwrap_or("<none>"),
    );

    ferrox_shell::run(profile_name, mcp)
}

/// Write the ferrox MCP server entry into Claude Desktop's config file.
fn install_mcp_config() -> Result<()> {
    let exe = std::env::current_exe()
        .context("could not determine executable path")?
        .to_string_lossy()
        .replace('\\', "\\\\");  // JSON-safe Windows path

    // Claude Desktop stores its config at %APPDATA%\Claude\claude_desktop_config.json
    let appdata = std::env::var("APPDATA")
        .context("APPDATA environment variable not set — are you on Windows?")?;
    let config_dir  = std::path::PathBuf::from(appdata).join("Claude");
    let config_path = config_dir.join("claude_desktop_config.json");

    std::fs::create_dir_all(&config_dir)
        .context("could not create Claude config directory")?;

    // Load existing config or start fresh
    let mut root: serde_json::Value = if config_path.exists() {
        let text = std::fs::read_to_string(&config_path)
            .context("could not read existing Claude config")?;
        serde_json::from_str(&text).unwrap_or(serde_json::json!({}))
    } else {
        serde_json::json!({})
    };

    // Ensure mcpServers key is an object
    if !root["mcpServers"].is_object() {
        root["mcpServers"] = serde_json::json!({});
    }

    // Insert (or overwrite) the ferrox entry
    root["mcpServers"]["ferrox"] = serde_json::json!({
        "command": exe,
        "args":    ["--mcp"]
    });

    let pretty = serde_json::to_string_pretty(&root)
        .context("could not serialize config")?;
    std::fs::write(&config_path, &pretty)
        .context("could not write Claude config")?;

    println!("Installed ferrox MCP server.");
    println!("Config: {}", config_path.display());
    println!("Executable: {}", std::env::current_exe().unwrap_or_default().display());
    println!("\nRestart Claude Desktop to pick up the change.");
    println!("Then ask Claude: \"Open example.com in ferrox.\"");
    Ok(())
}

fn flag_value(args: &[String], flag: &str) -> Option<String> {
    let pos = args.iter().position(|a| a == flag)?;
    args.get(pos + 1).cloned()
}
