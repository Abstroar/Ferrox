# ferrox-store

**Per-profile SQLite: history, bookmarks, and settings.**

314 lines, `rusqlite` with the `bundled` feature — SQLite is compiled in, so
there is no system library to install. A leaf crate.

It does not decide where the database lives. `Store::open` takes a path;
`ferrox-config::db_path()` computes it and `ferrox-shell` connects the two.

## API

```rust
Store::open(path: &Path) -> Result<Store>
Store::open_in_memory() -> Result<Store>          // tests

// History
store.add_history(url, title)?;
store.recent_history(limit)?     -> Vec<HistoryEntry>
store.search_history(query, limit)? -> Vec<HistoryEntry>

// Bookmarks
store.add_bookmark(url, title)?;                  // INSERT OR IGNORE
store.remove_bookmark(url)?;
store.is_bookmarked(url)?        -> bool
store.bookmarks()?               -> Vec<Bookmark>

// Settings
store.get_api_key()?             -> Option<String>
store.set_api_key(key)?;
```

## Schema

Migrations run on every `open()` and are idempotent (`CREATE TABLE IF NOT
EXISTS`). WAL journalling is on.

```sql
history    (id, url, title, visited_at)      -- + indexes on url, visited_at DESC
bookmarks  (id, url UNIQUE, title, created_at)
settings   (key PRIMARY KEY, value)
http_cache (url PRIMARY KEY, etag, last_modified, body, content_type,
            cached_at, max_age)
```

There is **no migration versioning** — no `user_version`, no numbered steps. New
columns can be added by extending the batch, but nothing can ever be renamed or
dropped without hand-written upgrade logic. Worth fixing before the schema
carries data anyone would miss.

`add_history` inserts a row **per visit**, never deduplicating. A long-lived
profile accumulates one row per page load forever; nothing prunes it. This is
also what makes `search_history` need `GROUP BY url` with `MAX(visited_at)`.

## The `http_cache` table is dead

It, and `cache_get` / `cache_put` / `cache_is_fresh`, are left from when ferrox
fetched and rendered pages itself. WebView2 now owns HTTP caching entirely and
nothing calls any of it. The table is still created on every open.

Retained rather than deleted because a future non-page cache (favicons, feed
polling) would want roughly this shape — but as written it is unreferenced code
that implies a caching layer ferrox does not have. Tracked in
[`_internal/dead-code.md`](../_internal/dead-code.md).

## Settings and the API key

`settings` is a generic key/value table with exactly one key in use,
`anthropic_api_key`, wrapped by `get_api_key`/`set_api_key`.

**The key is stored in plaintext.** SQLite is unencrypted; anything that can read
the profile directory can read the key. The sidebar masks the input field, which
protects it from shoulder-surfing and nothing else. Moving to the Windows
Credential Manager / DPAPI is a roadmap item.

## Failure behaviour

`ferrox-shell` holds `Option<Store>` and carries on when the database cannot be
opened, logging a warning. History, bookmarks, and the stored key silently do
nothing in that state — a corrupt profile database degrades the browser rather
than stopping it. Every call site uses `let _ = store.…` or
`.unwrap_or_default()`, so **storage errors are swallowed, not surfaced**: a
failing write looks exactly like a successful one from the UI.

## Testing

Two tests: a history round trip and a bookmark round trip, both against
`open_in_memory()`.

Thin for a persistence layer. `search_history` — the one method with non-trivial
SQL (`LIKE` escaping, `GROUP BY`, dedup) — is untested, as is the settings table
and the idempotency of `migrate()` across repeated opens.
