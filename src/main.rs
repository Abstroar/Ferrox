// ferrox — entry point
// Boots the logger, then hands control to the shell.

use anyhow::Result;

fn main() -> Result<()> {
    // Init structured logging. Set RUST_LOG=debug to see verbose output.
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "ferrox=info".into()),
        )
        .init();

    // Parse --profile <name> from CLI args.
    // Usage: ferrox --profile Work
    let profile_name = parse_profile_arg();

    tracing::info!("ferrox starting (profile: {})", profile_name.as_deref().unwrap_or("<none>"));

    ferrox_shell::run(profile_name)
}

/// Extract the value of `--profile <name>` from `std::env::args()`.
/// Returns `None` if the flag is absent.
fn parse_profile_arg() -> Option<String> {
    let args: Vec<String> = std::env::args().collect();
    let pos = args.iter().position(|a| a == "--profile")?;
    args.get(pos + 1).cloned()
}
