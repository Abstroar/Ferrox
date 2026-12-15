# ferrox-store

**Per-profile SQLite: history, bookmarks, and settings.**

435 lines, `rusqlite` with the `bundled` feature — SQLite is compiled in, so
there is no system library to install, and on Windows `windows` for DPAPI. A
leaf crate.

It does not decide where the database lives. `Store::open` takes a path;
`ferrox-config::db_path()` computes it and `ferrox-shell` connects the two.

## API

```rust
Store::open(path: &Path) -> Result<Store>        // migrates; refuses a newer schema
Store::open_in_memory() -> Result<Store>          // tests
store.schema_version()?          -> u32           // SQLite's user_version
SCHEMA_VERSION                                    // what this build writes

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

// Audit log (MCP commands)
store.begin_audit(tool, args)?   -> i64           // a 'pending' row
store.finish_audit(id, outcome, detail, duration_ms)?;
store.recent_audit(limit)?       -> Vec<AuditEntry>   // newest first
store.tidy_audit(keep)?          -> usize         // pending → interrupted; trim

// Settings
store.get_api_key()?             -> Option<String>
store.set_api_key(key)?;
```

## Schema

The schema is `MIGRATIONS`, a list of numbered SQL steps; the database's
version is SQLite's `user_version`. `open()` runs every step past the stored
version, each in a transaction together with its version bump, so a failed
step leaves the database at the last version that completed. WAL journalling is
on.

A database whose version is *higher* than `SCHEMA_VERSION` — written by a newer
ferrox — is refused with an error rather than read with a schema this build
does not know. The shell treats that like any other failure to open: the
profile runs without storage and the status bar says so.

**Append steps; never edit one that has shipped.** A profile that ran it will
not run it again. Step 1 is the schema as it stood before versioning, written
with `IF NOT EXISTS` so the profiles that predate versioning (all at version 0)
take it without losing anything.

| Version | Step |
|---:|---|
| 1 | `history`, `bookmarks`, `settings`, the two history indexes; drops `http_cache` |
| 2 | `audit`, indexed on `started_at` |

```sql
history    (id, url, title, visited_at)      -- + indexes on url, visited_at DESC
bookmarks  (id, url UNIQUE, title, created_at)
settings   (key PRIMARY KEY, value)
audit      (id, started_at ms, tool, args, outcome, detail, duration_ms)
```

`audit.outcome` is `pending`, `ok`, `error` or `interrupted`
(`AuditOutcome`). The shell decides what goes in it — see the audit log in
[ferrox-shell.md](ferrox-shell.md). It is plaintext: arguments include
anything a model typed into a page.

`add_history` inserts a row **per visit**, never deduplicating, which is what
makes `search_history` need `GROUP BY url` with `MAX(visited_at)`.
`delete_history_url(url)` drops every visit to one URL and `clear_history()` all of them (bookmarks untouched); `set_bookmark_title(url, title)` renames a bookmark, an empty title clearing it. `prune_history(days)` deletes visits older than `days` (0 keeps everything);
the shell calls it when a profile opens, with the profile's
`history.keep_days` (90 by default, as in Chrome). Bookmarks are never pruned.

The shell records a visit when its navigation finishes, with the title the page
reported since that navigation started, if any. A title that arrives later —
most of them, and every retitle by a single-page app — goes to
`set_latest_history_title`, which updates the newest row for that URL rather
than adding one. `about:` and `data:` URLs are not recorded.

## Settings and the API key

`settings` is a generic key/value table with exactly one key in use,
`anthropic_api_key`, wrapped by `get_api_key`/`set_api_key`/`has_api_key`.

**The key is sealed with Windows DPAPI** (`secret.rs`): `CryptProtectData`
with the current user's credentials and a fixed entropy string, stored as
`dpapi:` and the blob in hex. Only the Windows user who saved it can open it;
a copy of the database elsewhere cannot. Code running as that same user can,
as it could read anything else of theirs. `has_api_key` says whether a key that
opens is stored — a key sealed by another user counts as none, so the sidebar
offers to enter a new one — and remembers the answer until the key is set,
because the sidebar asks every frame.

A value without the prefix is a plaintext key from before sealing:
`get_api_key` returns it and seals it in place, with `secure_delete` on for the
write and a `wal_checkpoint(TRUNCATE)` after, so the plaintext is not left in
the file's free space or its log. A sealed key that will not open — the
database came from another user or computer — is an error saying to enter the
key again. An older ferrox build reads a sealed key as the literal `dpapi:…`
text, which the API rejects. On other platforms keys stay as they are.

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

Twelve tests, all in memory: history and bookmark round trips, late titles,
the audit log's begin/finish and its tidying, history pruning,
`search_history` (URL or title, one row per URL, `%` and `_` stripped), the
API-key setting, and the migrations — a new database lands at the current
version, an unversioned one with data is upgraded without losing it, migrating
twice changes nothing, and a newer database is refused.
