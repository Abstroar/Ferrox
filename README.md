# ferrox

A web browser written in Rust from scratch — a personal learning project.

Reads web pages and PDFs. Has an optional Claude AI sidebar.

## Status

Phase 1 — in progress. Building the core render pipeline.

## Quick start

```bash
# Prerequisites: Rust toolchain (https://rustup.rs)

git clone <your-repo>
cd ferrox

# Build
cargo build

# Run tests
cargo test

# Run with AI sidebar (requires Anthropic API key)
export ANTHROPIC_API_KEY=sk-ant-...
cargo run
```

## Architecture

```
ferrox-net → ferrox-dom → ferrox-style → ferrox-layout → ferrox-render → screen
                                                        ↑
                                         ferrox-pdf ───┘
                                         ferrox-ai  (sidebar)
                                         ferrox-store (history/bookmarks)
                                         ferrox-shell (window + chrome)
```

See [CLAUDE.md](CLAUDE.md) for full architecture notes and codebase guide.

## License

MIT
