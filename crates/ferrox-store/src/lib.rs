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
use rusqlite::{Connection, params};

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
        self.conn.execute_batch("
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

            CREATE TABLE IF NOT EXISTS http_cache (
                url           TEXT    PRIMARY KEY,
                etag          TEXT,
                last_modified TEXT,
                body          BLOB    NOT NULL,
                content_type  TEXT    NOT NULL,
                cached_at     INTEGER NOT NULL,  -- Unix timestamp
                max_age       INTEGER             -- Cache-Control max-age in seconds
            );

            CREATE TABLE IF NOT EXISTS settings (
                key   TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );
        ")?;
        Ok(())
    }

    // ── Settings ──────────────────────────────────────────────────────────────

    fn get_setting(&self, key: &str) -> Result<Option<String>> {
        let mut stmt = self.conn.prepare("SELECT value FROM settings WHERE key = ?1")?;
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

    /// Return the most recent N history entries.
    pub fn recent_history(&self, limit: u32) -> Result<Vec<HistoryEntry>> {
        let mut stmt = self.conn.prepare(
            "SELECT url, title, visited_at FROM history
             ORDER BY visited_at DESC LIMIT ?1"
        )?;

        let rows = stmt.query_map(params![limit], |row| {
            Ok(HistoryEntry {
                url:        row.get(0)?,
                title:      row.get(1)?,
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
             LIMIT ?2"
        )?;

        let rows = stmt.query_map(params![pattern, limit], |row| {
            Ok(HistoryEntry {
                url:        row.get(0)?,
                title:      row.get(1)?,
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
        self.conn.execute("DELETE FROM bookmarks WHERE url = ?1", params![url])?;
        Ok(())
    }

    // ── HTTP cache ────────────────────────────────────────────────────────────

    /// Look up a cached response. Returns `None` if not cached.
    pub fn cache_get(&self, url: &str) -> Result<Option<CachedResponse>> {
        let mut stmt = self.conn.prepare(
            "SELECT etag, last_modified, body, content_type, cached_at, max_age FROM http_cache WHERE url = ?1"
        )?;
        let mut rows = stmt.query_map(params![url], |row| {
            Ok(CachedResponse {
                etag:          row.get(0)?,
                last_modified: row.get(1)?,
                body:          row.get(2)?,
                content_type:  row.get(3)?,
                cached_at:     row.get(4)?,
                max_age:       row.get(5)?,
            })
        })?;
        Ok(rows.next().transpose()?)
    }

    /// Store or refresh a cached response.
    pub fn cache_put(
        &self,
        url:          &str,
        etag:         Option<&str>,
        last_modified: Option<&str>,
        body:         &[u8],
        content_type: &str,
        max_age:      Option<u32>,
    ) -> Result<()> {
        let now = unix_now();
        self.conn.execute(
            "INSERT OR REPLACE INTO http_cache
             (url, etag, last_modified, body, content_type, cached_at, max_age)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![url, etag, last_modified, body, content_type, now, max_age],
        )?;
        Ok(())
    }

    /// Check if a cached response is still fresh (within max-age).
    pub fn cache_is_fresh(cached: &CachedResponse) -> bool {
        if let Some(max_age) = cached.max_age {
            let now = unix_now();
            let age = (now - cached.cached_at).max(0) as u64;
            age < max_age as u64
        } else {
            false
        }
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
        let mut stmt = self.conn.prepare(
            "SELECT url, title, created_at FROM bookmarks ORDER BY created_at DESC"
        )?;

        let rows = stmt.query_map([], |row| {
            Ok(Bookmark {
                url:        row.get(0)?,
                title:      row.get(1)?,
                created_at: row.get(2)?,
            })
        })?;

        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }
}

// ── Data types ────────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct HistoryEntry {
    pub url:        String,
    pub title:      Option<String>,
    pub visited_at: i64,
}

#[derive(Debug, Clone)]
pub struct Bookmark {
    pub url:        String,
    pub title:      Option<String>,
    pub created_at: i64,
}

/// A cached HTTP response body + validators.
#[derive(Debug, Clone)]
pub struct CachedResponse {
    pub etag:          Option<String>,
    pub last_modified: Option<String>,
    pub body:          Vec<u8>,
    pub content_type:  String,
    pub cached_at:     i64,
    pub max_age:       Option<u32>,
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
        store.add_history("https://example.com", Some("Example")).unwrap();
        let entries = store.recent_history(10).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].url, "https://example.com");
    }

    #[test]
    fn bookmark_roundtrip() {
        let store = Store::open_in_memory().unwrap();
        store.add_bookmark("https://example.com", Some("Example")).unwrap();
        let bookmarks = store.bookmarks().unwrap();
        assert_eq!(bookmarks.len(), 1);

        store.remove_bookmark("https://example.com").unwrap();
        let bookmarks = store.bookmarks().unwrap();
        assert_eq!(bookmarks.len(), 0);
    }
}
