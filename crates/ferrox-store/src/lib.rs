//! ferrox-store — per-profile persistent storage
//!
//! One SQLite database per profile, holding history, bookmarks, and a settings
//! key/value table (currently just the profile's Claude API key).
//!
//! This crate does not decide *where* the database lives — it opens whatever
//! path it is handed. `ferrox-config::db_path()` resolves the per-profile
//! location, and `ferrox-shell` wires the two together at startup.
//!
//! # Security
//!
//! The API key in the `settings` table is stored in plaintext. Anything that
//! can read the profile directory can read the key. See
//! `docs/_internal/known-issues.md`.

use anyhow::Result;
use rusqlite::{params, Connection};

// ── Database ──────────────────────────────────────────────────────────────────

pub struct Store {
    conn: Connection,
}

impl Store {
    /// Open (or create) the store at the given path.
    pub fn open(path: &std::path::Path) -> Result<Self> {
        let conn = Connection::open(path)?;
        let store = Self { conn };
        store.migrate()?;
        Ok(store)
    }

    /// Open an in-memory database. Useful for testing.
    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        let store = Self { conn };
        store.migrate()?;
        Ok(store)
    }

    /// Run schema migrations. Safe to call every startup (idempotent).
    fn migrate(&self) -> Result<()> {
        self.conn.execute_batch(
            "
            PRAGMA journal_mode=WAL;

            CREATE TABLE IF NOT EXISTS history (
                id         INTEGER PRIMARY KEY AUTOINCREMENT,
                url        TEXT    NOT NULL,
                title      TEXT,
                visited_at INTEGER NOT NULL  -- Unix timestamp
            );

            CREATE TABLE IF NOT EXISTS bookmarks (
                id         INTEGER PRIMARY KEY AUTOINCREMENT,
                url        TEXT    NOT NULL UNIQUE,
                title      TEXT,
                created_at INTEGER NOT NULL
            );

            CREATE INDEX IF NOT EXISTS history_url     ON history(url);
            CREATE INDEX IF NOT EXISTS history_visited ON history(visited_at DESC);

            -- An HTTP cache from before WebView2 fetched pages. It was created
            -- on every open and never read or written, so it is always empty.
            DROP TABLE IF EXISTS http_cache;

            CREATE TABLE IF NOT EXISTS settings (
                key   TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );
        ",
        )?;
        Ok(())
    }

    // ── Settings ──────────────────────────────────────────────────────────────

    fn get_setting(&self, key: &str) -> Result<Option<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT value FROM settings WHERE key = ?1")?;
        let mut rows = stmt.query_map(params![key], |row| row.get(0))?;
        Ok(rows.next().transpose()?)
    }

    fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO settings (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    /// Return this profile's stored Claude API key, if one has been set.
    pub fn get_api_key(&self) -> Result<Option<String>> {
        self.get_setting("anthropic_api_key")
    }

    /// Store a Claude API key for this profile, overwriting any existing key.
    pub fn set_api_key(&self, key: &str) -> Result<()> {
        self.set_setting("anthropic_api_key", key)
    }

    // ── History ───────────────────────────────────────────────────────────────

    /// Record a page visit.
    pub fn add_history(&self, url: &str, title: Option<&str>) -> Result<()> {
        let now = unix_now();
        self.conn.execute(
            "INSERT INTO history (url, title, visited_at) VALUES (?1, ?2, ?3)",
            params![url, title, now],
        )?;
        Ok(())
    }

    /// Set the title of the most recent visit to `url`, for a title that arrives
    /// after the visit was recorded. Does nothing when `url` was never visited.
    pub fn set_latest_history_title(&self, url: &str, title: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE history SET title = ?2
             WHERE id = (SELECT id FROM history WHERE url = ?1 ORDER BY id DESC LIMIT 1)",
            params![url, title],
        )?;
        Ok(())
    }

    /// Return the most recent N history entries.
    pub fn recent_history(&self, limit: u32) -> Result<Vec<HistoryEntry>> {
        let mut stmt = self.conn.prepare(
            "SELECT url, title, visited_at FROM history
             ORDER BY visited_at DESC LIMIT ?1",
        )?;

        let rows = stmt.query_map(params![limit], |row| {
            Ok(HistoryEntry {
                url: row.get(0)?,
                title: row.get(1)?,
                visited_at: row.get(2)?,
            })
        })?;

        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    /// Fuzzy-match recent history by URL or title substring, most recent first.
    /// Deduplicates by URL (keeping the most recent visit).
    pub fn search_history(&self, query: &str, limit: u32) -> Result<Vec<HistoryEntry>> {
        let pattern = format!("%{}%", query.replace('%', "").replace('_', ""));
        let mut stmt = self.conn.prepare(
            "SELECT url, title, MAX(visited_at) AS visited_at
             FROM history
             WHERE url LIKE ?1 OR title LIKE ?1
             GROUP BY url
             ORDER BY visited_at DESC
             LIMIT ?2",
        )?;

        let rows = stmt.query_map(params![pattern, limit], |row| {
            Ok(HistoryEntry {
                url: row.get(0)?,
                title: row.get(1)?,
                visited_at: row.get(2)?,
            })
        })?;

        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    // ── Bookmarks ─────────────────────────────────────────────────────────────

    /// Save a bookmark. No-op if the URL is already bookmarked.
    pub fn add_bookmark(&self, url: &str, title: Option<&str>) -> Result<()> {
        let now = unix_now();
        self.conn.execute(
            "INSERT OR IGNORE INTO bookmarks (url, title, created_at) VALUES (?1, ?2, ?3)",
            params![url, title, now],
        )?;
        Ok(())
    }

    /// Remove a bookmark by URL.
    pub fn remove_bookmark(&self, url: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM bookmarks WHERE url = ?1", params![url])?;
        Ok(())
    }

    /// Check whether a URL is currently bookmarked.
    pub fn is_bookmarked(&self, url: &str) -> Result<bool> {
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM bookmarks WHERE url = ?1",
            params![url],
            |row| row.get(0),
        )?;
        Ok(count > 0)
    }

    /// Return all bookmarks, newest first.
    pub fn bookmarks(&self) -> Result<Vec<Bookmark>> {
        let mut stmt = self
            .conn
            .prepare("SELECT url, title, created_at FROM bookmarks ORDER BY created_at DESC")?;

        let rows = stmt.query_map([], |row| {
            Ok(Bookmark {
                url: row.get(0)?,
                title: row.get(1)?,
                created_at: row.get(2)?,
            })
        })?;

        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }
}

// ── Data types ────────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct HistoryEntry {
    pub url: String,
    pub title: Option<String>,
    pub visited_at: i64,
}

#[derive(Debug, Clone)]
pub struct Bookmark {
    pub url: String,
    pub title: Option<String>,
    pub created_at: i64,
}

fn unix_now() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_roundtrip() {
        let store = Store::open_in_memory().unwrap();
        store
            .add_history("https://example.com", Some("Example"))
            .unwrap();
        let entries = store.recent_history(10).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].url, "https://example.com");
    }

    #[test]
    fn a_late_title_updates_only_the_latest_visit() {
        let store = Store::open_in_memory().unwrap();
        store.add_history("https://a.test/", Some("Old")).unwrap();
        store.add_history("https://b.test/", None).unwrap();
        store.add_history("https://a.test/", None).unwrap();

        store
            .set_latest_history_title("https://a.test/", "New")
            .unwrap();
        // Never visited: nothing to update, and not an error.
        store
            .set_latest_history_title("https://c.test/", "Nope")
            .unwrap();

        let mut titles: Vec<(String, Option<String>)> = store
            .conn
            .prepare("SELECT url, title FROM history ORDER BY id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(titles.len(), 3);
        assert_eq!(titles.remove(0).1.as_deref(), Some("Old"));
        assert_eq!(titles.remove(0).1, None);
        assert_eq!(titles.remove(0).1.as_deref(), Some("New"));
    }

    #[test]
    fn bookmark_roundtrip() {
        let store = Store::open_in_memory().unwrap();
        store
            .add_bookmark("https://example.com", Some("Example"))
            .unwrap();
        let bookmarks = store.bookmarks().unwrap();
        assert_eq!(bookmarks.len(), 1);

        store.remove_bookmark("https://example.com").unwrap();
        let bookmarks = store.bookmarks().unwrap();
        assert_eq!(bookmarks.len(), 0);
    }

    /// A profile database from before the cache was deleted still has the
    /// table; opening it drops the table and leaves everything else.
    #[test]
    fn opening_drops_the_old_http_cache_table() {
        let store = Store::open_in_memory().unwrap();
        store
            .conn
            .execute_batch("CREATE TABLE http_cache (url TEXT PRIMARY KEY)")
            .unwrap();
        store.add_bookmark("https://example.com", None).unwrap();
        store.migrate().unwrap();

        let tables: i64 = store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'http_cache'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(tables, 0);
        assert_eq!(store.bookmarks().unwrap().len(), 1);
    }
}
