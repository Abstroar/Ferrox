// ferrox — entry point
// Parses the command line, boots the logger, then hands control to the shell.

use anyhow::{bail, Context, Result};

const USAGE: &str = "\
ferrox — a browser built for a language model to operate

Usage: ferrox [--profile <name>] [--mcp]
       ferrox --mcp-install [--profile <name>]

Options:
  --profile <name>  Open this profile, creating it if it does not exist.
                    Without it, ferrox opens the only profile or shows a picker.
  --mcp             Also serve MCP on stdin/stdout, so an MCP client such as
                    Claude Desktop or Claude Code can drive the browser.
  --mcp-install     Add ferrox to Claude Desktop's MCP servers and exit. With
                    --profile, the installed server opens that profile.
  -h, --help        Print this help and exit.
  -V, --version     Print the version and exit.

Environment:
  RUST_LOG           Log filter (default ferrox=info); logs go to stderr.
  ANTHROPIC_API_KEY  Claude API key for the AI sidebar, when the profile has none.
";

/// What the command line asks for.
#[derive(Debug, PartialEq, Eq)]
enum Command {
    /// Run the browser.
    Run {
        profile: Option<String>,
        mcp: bool,
    },
    /// Write the Claude Desktop config entry and exit.
    McpInstall {
        profile: Option<String>,
    },
    Help,
    Version,
}

/// Parse the arguments after the program name. `--profile` takes its value as
/// the next argument or after `=`. Anything unrecognised is an error rather
/// than ignored, so a mistyped flag is not silently dropped.
fn parse_args<I>(args: I) -> std::result::Result<Command, String>
where
    I: IntoIterator<Item = String>,
{
    let mut profile: Option<String> = None;
    let mut mcp = false;
    let mut install = false;
    let mut args = args.into_iter();

    while let Some(arg) = args.next() {
        let name = match arg.as_str() {
            "--mcp" => {
                mcp = true;
                continue;
            }
            "--mcp-install" => {
                install = true;
                continue;
            }
            "-h" | "--help" => return Ok(Command::Help),
            "-V" | "--version" => return Ok(Command::Version),
            "--profile" => args.next().filter(|v| !v.starts_with('-')),
            other => match other.strip_prefix("--profile=") {
                Some(v) => Some(v.to_string()),
                None => return Err(format!("unknown argument: {arg}")),
            },
        };
        let name = name
            .filter(|n| !n.trim().is_empty())
            .ok_or("--profile needs a profile name")?;
        if profile.replace(name).is_some() {
            return Err("--profile given more than once".into());
        }
    }

    if install {
        if mcp {
            return Err("--mcp-install installs the server and exits; leave out --mcp".into());
        }
        return Ok(Command::McpInstall { profile });
    }
    Ok(Command::Run { profile, mcp })
}

fn main() -> Result<()> {
    let command = match parse_args(std::env::args().skip(1)) {
        Ok(command) => command,
        Err(e) => {
            eprintln!("ferrox: {e}\n\n{USAGE}");
            std::process::exit(2);
        }
    };

    // Help, version and --mcp-install print to stdout, which is fine: none of
    // them runs the MCP server. Everything else must keep stdout clean.
    match command {
        Command::Help => {
            print!("{USAGE}");
            return Ok(());
        }
        Command::Version => {
            println!("ferrox {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        _ => {}
    }

    // Logs go to stderr, never stdout. With `--mcp`, stdout carries the
    // JSON-RPC transport: a single log line written there corrupts it and the
    // MCP client drops the connection. stderr is also simply the right place
    // for diagnostics, so this holds in every mode.
    let _trace = init_logging();

    match command {
        Command::McpInstall { profile } => install_mcp_config(profile.as_deref()),
        Command::Run { profile, mcp } => {
            tracing::info!(
                "ferrox starting (profile: {}, mcp: {mcp})",
                profile.as_deref().unwrap_or("<none>"),
            );
            ferrox_shell::run(profile, mcp)
        }
        Command::Help | Command::Version => Ok(()),
    }
}

/// Send logs to stderr and, in a `profiling` build with `FERROX_TRACE` set, a
/// timing trace to that file. The trace is written out as the returned guard
/// drops, so `main` holds it until the browser has closed.
fn init_logging() -> Option<Box<dyn std::any::Any>> {
    use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt, Layer, Registry};

    #[allow(unused_mut)]
    let mut layers: Vec<Box<dyn Layer<Registry> + Send + Sync>> =
        vec![tracing_subscriber::fmt::layer()
            .with_writer(std::io::stderr)
            .with_filter(
                tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| "ferrox=info".into()),
            )
            .boxed()];
    #[allow(unused_mut)]
    let mut guard: Option<Box<dyn std::any::Any>> = None;
    #[cfg(feature = "profiling")]
    if let Some(path) = std::env::var_os("FERROX_TRACE").filter(|p| !p.is_empty()) {
        let (layer, flush) = tracing_chrome::ChromeLayerBuilder::new()
            .file(path)
            .include_args(true)
            .build();
        // Every span of ferrox's own, at every level; nothing from libraries.
        let ours = tracing_subscriber::filter::Targets::new()
            .with_target("ferrox", tracing::Level::TRACE)
            .with_target("ferrox_shell", tracing::Level::TRACE)
            .with_target("ferrox_ai", tracing::Level::TRACE)
            .with_target("ferrox_store", tracing::Level::TRACE)
            .with_target("ferrox_net", tracing::Level::TRACE);
        layers.push(layer.with_filter(ours).boxed());
        guard = Some(Box::new(flush));
    }
    tracing_subscriber::registry().with(layers).init();
    guard
}

/// The arguments the installed MCP server is started with.
fn server_args(profile: Option<&str>) -> Vec<&str> {
    let mut args = vec!["--mcp"];
    if let Some(p) = profile {
        args.extend(["--profile", p]);
    }
    args
}

/// Write the ferrox MCP server entry into Claude Desktop's config file.
fn install_mcp_config(profile: Option<&str>) -> Result<()> {
    // `serde_json` escapes the backslashes; escaping them here as well wrote a
    // path with every separator doubled.
    let exe = std::env::current_exe().context("could not determine executable path")?;

    // Claude Desktop stores its config at %APPDATA%\Claude\claude_desktop_config.json
    let appdata = std::env::var("APPDATA")
        .context("APPDATA environment variable not set — are you on Windows?")?;
    let config_dir = std::path::PathBuf::from(appdata).join("Claude");
    let config_path = config_dir.join("claude_desktop_config.json");

    std::fs::create_dir_all(&config_dir).context("could not create Claude config directory")?;

    // Load the existing config. One that does not parse is left alone: it is
    // the user's file, and replacing it would lose every other server in it.
    let mut root: serde_json::Value = if config_path.exists() {
        let text = std::fs::read_to_string(&config_path)
            .context("could not read existing Claude config")?;
        match serde_json::from_str(&text) {
            Ok(v) => v,
            Err(e) => bail!(
                "{} is not valid JSON ({e}); fix or remove it, then run --mcp-install again",
                config_path.display()
            ),
        }
    } else {
        serde_json::json!({})
    };
    if !root.is_object() {
        bail!(
            "{} does not hold a JSON object; fix or remove it, then run --mcp-install again",
            config_path.display()
        );
    }

    // Ensure mcpServers key is an object
    if !root["mcpServers"].is_object() {
        root["mcpServers"] = serde_json::json!({});
    }

    // Insert (or overwrite) the ferrox entry
    root["mcpServers"]["ferrox"] = serde_json::json!({
        "command": exe.to_string_lossy(),
        "args":    server_args(profile),
    });

    let pretty = serde_json::to_string_pretty(&root).context("could not serialize config")?;
    std::fs::write(&config_path, &pretty).context("could not write Claude config")?;

    println!("Installed ferrox MCP server.");
    println!("Config: {}", config_path.display());
    println!("Executable: {}", exe.display());
    if let Some(p) = profile {
        println!("Profile: {p}");
    }
    println!("\nRestart Claude Desktop to pick up the change.");
    println!("Then ask Claude: \"Open example.com in ferrox.\"");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> std::result::Result<Command, String> {
        parse_args(args.iter().map(|a| a.to_string()))
    }

    #[test]
    fn no_arguments_runs_the_browser() {
        assert_eq!(
            parse(&[]),
            Ok(Command::Run {
                profile: None,
                mcp: false
            })
        );
    }

    #[test]
    fn profile_takes_the_next_argument_or_an_equals_value() {
        let want = Ok(Command::Run {
            profile: Some("work".into()),
            mcp: true,
        });
        assert_eq!(parse(&["--profile", "work", "--mcp"]), want);
        assert_eq!(parse(&["--mcp", "--profile=work"]), want);
    }

    #[test]
    fn profile_without_a_name_is_an_error() {
        assert!(parse(&["--profile"]).is_err());
        assert!(parse(&["--profile", "--mcp"]).is_err());
        assert!(parse(&["--profile="]).is_err());
        assert!(parse(&["--profile", "a", "--profile", "b"]).is_err());
    }

    #[test]
    fn unknown_arguments_are_errors_not_ignored() {
        let err = parse(&["--mpc"]).expect_err("typo");
        assert!(err.contains("--mpc"), "got {err}");
        assert!(parse(&["work"]).is_err());
        assert!(parse(&["--profiles", "x"]).is_err());
    }

    #[test]
    fn help_and_version_win_over_everything_else() {
        assert_eq!(parse(&["--mcp", "--help"]), Ok(Command::Help));
        assert_eq!(parse(&["-h"]), Ok(Command::Help));
        assert_eq!(parse(&["-V"]), Ok(Command::Version));
    }

    #[test]
    fn mcp_install_carries_the_profile_into_the_server_args() {
        assert_eq!(
            parse(&["--mcp-install", "--profile", "agent"]),
            Ok(Command::McpInstall {
                profile: Some("agent".into())
            })
        );
        assert_eq!(server_args(Some("agent")), ["--mcp", "--profile", "agent"]);
        assert_eq!(server_args(None), ["--mcp"]);
        assert!(parse(&["--mcp-install", "--mcp"]).is_err());
    }
}
