# ferrox (binary)

**Entry point: logging, CLI flags, and the Claude Desktop installer.**

`src/main.rs`, 84 lines. It does as little as possible — parse arguments, set up
`tracing`, and hand off to `ferrox_shell::run()`.

The package builds a second binary, `ferrox-pdf-worker`
(`src/pdf_worker.rs`, [ferrox-pdf](ferrox-pdf.md)); `cargo build` makes both
and `cargo run` runs ferrox.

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
| `--profile <name>` / `--profile=<name>` | Open that profile, creating it if it does not exist. Skips the picker. |
| `--mcp` | Also run the MCP stdio server. Opens the browser window as usual. |
| `--mcp-install` | Write the Claude Desktop config entry and exit. Windows only. With `--profile`, the installed server opens that profile. |
| `-h`, `--help` | Print usage and exit. |
| `-V`, `--version` | Print the version and exit. |

Parsing is `parse_args` in `src/main.rs`, hand-written rather than `clap` for
five flags, and tested. An unknown argument, a `--profile` with no name, a
repeated `--profile`, or `--mcp-install` with `--mcp` prints the error and the
usage to stderr and exits with status 2 — a mistyped flag used to be ignored
silently. Help, version and `--mcp-install` print to stdout; none of them runs
the MCP server, so the stdout rule below is not at risk.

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

`--mcp-install --profile agent` writes `"args": ["--mcp", "--profile", "agent"]`,
which is how to give the model its own profile.

Details worth knowing: the current executable path is resolved at install time,
so **moving or rebuilding the binary to a different path breaks the entry** and
it must be re-run. (It used to be backslash-escaped by hand and then again by
`serde_json`, writing every separator doubled.) An existing `ferrox` entry is
overwritten. A config file that exists but is not a JSON object is left alone
and the install fails with a message saying so — it used to be silently
replaced, losing every other server in it.

It is Windows-only: it requires `%APPDATA%` and errors out elsewhere.

## Logging

`tracing` throughout; `RUST_LOG` overrides the `ferrox=info` default.

```bash
RUST_LOG=ferrox=debug cargo run          # ferrox internals
RUST_LOG=debug cargo run                 # everything, including dependencies
```

`ferrox=debug` is what to use when debugging MCP: every JSON-RPC message is
logged in both directions (in `mcp.rs`).

**Logs go to stderr, deliberately.** Under `--mcp`, stdout *is* the JSON-RPC
transport — `tracing_subscriber::fmt()` defaults to stdout, and a single log line
written there lands between two messages and corrupts the stream. The
log layer is pinned to stderr so this cannot happen in any mode. Keep it that
way, and keep `println!` out of everything except `--mcp-install`, which runs
before any server starts.

### The profiling trace

`init_logging` builds the subscriber from layers: the stderr log, filtered by
`RUST_LOG`, and, in a build with the `profiling` feature and `FERROX_TRACE`
set to a file, a `tracing-chrome` layer that records every span of ferrox's
own crates at every level, whatever `RUST_LOG` says. The trace is written as
the guard `main` holds drops, when the browser exits. Without the feature the
dependency is not compiled at all. See [performance.md](../performance.md).
