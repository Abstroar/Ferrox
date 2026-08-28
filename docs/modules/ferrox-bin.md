# ferrox (binary)

**Entry point: logging, CLI flags, and the Claude Desktop installer.**

`src/main.rs`, 84 lines. It does as little as possible — parse arguments, set up
`tracing`, and hand off to `ferrox_shell::run()`.

## Startup

```rust
fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| "ferrox=info".into()))
        .init();
    // …
    ferrox_shell::run(profile_name, mcp)
}
```

`--mcp-install` is handled before anything else and returns without opening a
window.

## Flags

| Flag | Effect |
|---|---|
| `--profile <name>` | Open that profile, creating it if it does not exist. Skips the picker. |
| `--mcp` | Also run the MCP stdio server. Opens the browser window as usual. |
| `--mcp-install` | Write the Claude Desktop config entry and exit. Windows only. |

Argument parsing is hand-rolled `Vec<String>` scanning (`flag_value`, `:81`) —
no `clap`. It is 4 lines and adequate at three flags, with two consequences worth
knowing: unrecognised flags are **silently ignored**, and there is no `--help`
or `--version`.

## Profile resolution

With no `--profile`, `ferrox-shell::resolve_startup_profile` decides:

| Existing profiles | Behaviour |
|---|---|
| 0 | Create and open `default` |
| 1 | Open it |
| 2+ | Show the profile picker splash |

`--profile <name>` bypasses all of it via `load_or_create_profile`, so a typo
creates a new empty profile rather than erroring. If loading fails for any other
reason, it logs a warning and continues with in-memory defaults rather than
exiting.

## `--mcp-install`

Merges a `ferrox` entry into `%APPDATA%\Claude\claude_desktop_config.json`,
preserving any other servers already configured:

```json
{ "mcpServers": { "ferrox": { "command": "<current exe>", "args": ["--mcp"] } } }
```

Details worth knowing: the current executable path is resolved at install time
and backslash-escaped for JSON, so **moving or rebuilding the binary to a
different path breaks the entry** and it must be re-run. An existing `ferrox`
entry is overwritten. A config file that exists but does not parse as JSON is
replaced with a fresh object — the only genuinely destructive path in the
program, and it is silent.

It is Windows-only: it requires `%APPDATA%` and errors out elsewhere.

## Logging

`tracing` throughout; `RUST_LOG` overrides the `ferrox=info` default.

```bash
RUST_LOG=ferrox=debug cargo run          # ferrox internals
RUST_LOG=debug cargo run                 # everything, including dependencies
```

`ferrox=debug` is what to use when debugging MCP: every JSON-RPC message is
logged in both directions (`mcp.rs:73`, `:82`).

**Logs go to stderr, deliberately.** Under `--mcp`, stdout *is* the JSON-RPC
transport — `tracing_subscriber::fmt()` defaults to stdout, and a single log line
written there lands between `Content-Length` frames and corrupts the stream. The
subscriber is pinned to stderr so this cannot happen in any mode. Keep it that
way, and keep `println!` out of everything except `--mcp-install`, which runs
before any server starts.
