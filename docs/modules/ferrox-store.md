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
store.set_latest_history_title(url, title)?;      // a title that came later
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
```

`open()` also runs `DROP TABLE IF EXISTS http_cache`, removing the always-empty
table older profiles were created with.

There is **no migration versioning** — no `user_version`, no numbered steps. New
columns can be added by extending the batch, but nothing can ever be renamed or
dropped without hand-written upgrade logic. Worth fixing before the schema
carries data anyone would miss.

`add_history` inserts a row **per visit**, never deduplicating. A long-lived
profile accumulates one row per page load forever; nothing prunes it. This is
also what makes `search_history` need `GROUP BY url` with `MAX(visited_at)`.

The shell records a visit when its navigation finishes, with the title the page
reported since that navigation started, if any. A title that arrives later —
most of them, and every retitle by a single-page app — goes to
`set_latest_history_title`, which updates the newest row for that URL rather
than adding one. `about:` and `data:` URLs are not recorded.

## Settings and the API key

`settings` is a generic key/value table with exactly one key in use,
`anthropic_api_key`, wrapped by `get_api_key`/`set_api_key`.

**The key is stored in plaintext.** SQLite is unencrypted; anything that can read
the profile directory can read the key. The sidebar masks the input field, which
protects it from shoulder-surfing and nothing else. Moving to the Windows
Credential Manager / DPAPI is a roadmap item.

## Failure behaviour

`ferrox-shell` holds `Option<Store>` and carries on when the database cannot be
opened — a corrupt profile database degrades the browser rather than stopping
it.

Failures are not hidden. Every store call goes through the shell's
`StorageHealth::check`, which logs the error and keeps the latest one; the
status bar shows it, in the warning colour, until the user dismisses it. That
includes failing to open the database at all, so a profile whose history is not
being saved says so. MCP commands reply with an error — `browser_add_bookmark`
no longer answers OK for a bookmark it did not save, and `browser_get_history`
/ `browser_get_bookmarks` no longer answer a failed read with an empty list.

The one exception is address-bar suggestions: they are read every frame while
typing, so a failure there means no suggestions and is not recorded.

## Testing

Three tests: a history round trip, a bookmark round trip, and dropping the
old `http_cache` table, all against `open_in_memory()`.

Thin for a persistence layer. `search_history` — the one method with non-trivial
SQL (`LIKE` escaping, `GROUP BY`, dedup) — is untested, as is the settings table
and the idempotency of `migrate()` across repeated opens.
