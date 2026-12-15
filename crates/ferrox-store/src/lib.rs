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
//! The API key in the `settings` table is sealed with Windows DPAPI (see
//! [`secret`](crate::secret)): readable only by the Windows user who saved
//! it. A key saved in plaintext by an older version is sealed the first time
//! it is read.

mod secret;

use anyhow::Result;
use rusqlite::{params, Connection};

// ── Database ──────────────────────────────────────────────────────────────────

/// The settings key the API key is stored under.
const API_KEY: &str = "anthropic_api_key";

pub struct Store {
    conn: Connection,
    /// Whether a usable API key is stored, once asked: `has_api_key` is asked
    /// every frame and unsealing is not free. Cleared when the key is set.
    key_usable: std::cell::Cell<Option<bool>>,
}

/// The schema, as numbered steps. Step *n* takes a database from version
/// *n − 1* to *n*; the version lives in SQLite's `user_version`. Append steps,
/// never edit one that has shipped: a profile that already ran it will not run
/// it again.
///
/// Step 1 is the schema as it stood before versioning, written to be safe on a
/// database that already has it (every profile before versioning is at 0).
const MIGRATIONS: &[&str] = &[
    "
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

    -- An HTTP cache from before WebView2 fetched pages. It was created on
    -- every open and never read or written, so it is always empty.
    DROP TABLE IF EXISTS http_cache;

    CREATE TABLE IF NOT EXISTS settings (
        key   TEXT PRIMARY KEY,
        value TEXT NOT NULL
    );
",
    "
    -- Every MCP command run in this profile. A row is written when the command
    -- starts, as 'pending', and finished when it is answered, so a command
    -- that never finished still shows.
    CREATE TABLE audit (
        id          INTEGER PRIMARY KEY AUTOINCREMENT,
        started_at  INTEGER NOT NULL,           -- Unix time, milliseconds
        tool        TEXT    NOT NULL,           -- the MCP tool name
        args        TEXT    NOT NULL,
        outcome     TEXT    NOT NULL DEFAULT 'pending',
        detail      TEXT,                       -- the error, or what came back
        duration_ms INTEGER
    );
    CREATE INDEX audit_started ON audit(started_at DESC);
",
];

/// The schema version this build writes: the number of [`MIGRATIONS`].
pub const SCHEMA_VERSION: u32 = MIGRATIONS.len() as u32;

impl Store {
    /// Open (or create) the store at the given path, bringing its schema up to
    /// [`SCHEMA_VERSION`]. Refuses a database written by a newer ferrox rather
    /// than guess at a schema it does not know.
    pub fn open(path: &std::path::Path) -> Result<Self> {
        Self::with_connection(Connection::open(path)?)
    }

    /// Open an in-memory database. Useful for testing.
    pub fn open_in_memory() -> Result<Self> {
        Self::with_connection(Connection::open_in_memory()?)
    }

    fn with_connection(conn: Connection) -> Result<Self> {
        let mut store = Self {
            conn,
            key_usable: Default::default(),
        };
        store.migrate()?;
        Ok(store)
    }

    /// The database's schema version.
    pub fn schema_version(&self) -> Result<u32> {
        Ok(self
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))?)
    }

    /// Run every step the database has not had, each in its own transaction
    /// together with the version bump, so a failed step leaves the database at
    /// the last version that completed. Safe to call on every open.
    fn migrate(&mut self) -> Result<()> {
        self.conn.execute_batch("PRAGMA journal_mode=WAL;")?;
        let current = self.schema_version()?;
        if current > SCHEMA_VERSION {
            anyhow::bail!(
                "this profile's database is at schema version {current}, written by a \
                 newer ferrox; this build knows up to version {SCHEMA_VERSION}"
            );
        }
        for (step, sql) in MIGRATIONS.iter().enumerate().skip(current as usize) {
            let version = step + 1;
            let tx = self.conn.transaction()?;
            tx.execute_batch(sql)
                .map_err(|e| anyhow::anyhow!("schema step {version} failed: {e}"))?;
            tx.pragma_update(None, "user_version", version)?;
            tx.commit()?;
            tracing::info!("profile database upgraded to schema version {version}");
        }
        Ok(())
    }

    // ── Audit log ─────────────────────────────────────────────────────────────

    /// Record that a command has started; returns the row to finish.
    pub fn begin_audit(&self, tool: &str, args: &str) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO audit (started_at, tool, args) VALUES (?1, ?2, ?3)",
            params![unix_now_ms(), tool, args],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Record how a command ended.
    pub fn finish_audit(
        &self,
        id: i64,
        outcome: AuditOutcome,
        detail: &str,
        duration_ms: u64,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE audit SET outcome = ?2, detail = ?3, duration_ms = ?4 WHERE id = ?1",
            params![
                id,
                outcome.as_str(),
                detail,
                i64::try_from(duration_ms).unwrap_or(i64::MAX)
            ],
        )?;
        Ok(())
    }

    /// The most recent `limit` commands, newest first.
    pub fn recent_audit(&self, limit: u32) -> Result<Vec<AuditEntry>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, started_at, tool, args, outcome, detail, duration_ms FROM audit
             ORDER BY id DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit], |row| {
            Ok(AuditEntry {
                id: row.get(0)?,
                started_at_ms: row.get(1)?,
                tool: row.get(2)?,
                args: row.get(3)?,
                outcome: AuditOutcome::parse(&row.get::<_, String>(4)?),
                detail: row.get(5)?,
                duration_ms: row.get(6)?,
            })
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    /// Housekeeping for a profile being opened: mark commands a previous run
    /// never finished as interrupted, and keep only the newest `keep` rows.
    /// Returns how many were marked interrupted.
    pub fn tidy_audit(&self, keep: u32) -> Result<usize> {
        let interrupted = self.conn.execute(
            "UPDATE audit SET outcome = 'interrupted' WHERE outcome = 'pending'",
            [],
        )?;
        self.conn.execute(
            "DELETE FROM audit WHERE id <= (SELECT id FROM audit ORDER BY id DESC LIMIT 1 OFFSET ?1)",
            params![keep],
        )?;
        Ok(interrupted)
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
    ///
    /// A key stored in plaintext, by a version before sealing, is sealed now,
    /// and the plaintext scrubbed from the database file and its log.
    pub fn get_api_key(&self) -> Result<Option<String>> {
        let Some(stored) = self.get_setting(API_KEY)? else {
            return Ok(None);
        };
        let key = secret::open(&stored)?;
        if !secret::is_sealed(&stored) && cfg!(windows) {
            match self.store_api_key(&key, true) {
                Ok(()) => tracing::info!("the stored API key is now sealed with DPAPI"),
                Err(e) => tracing::warn!("could not seal the stored API key: {e:#}"),
            }
        }
        Ok(Some(key))
    }

    /// Whether a key is stored that can be used. A sealed key that will not
    /// open — the database came from another Windows user — is no key, so
    /// the sidebar offers to enter one. Remembered until the key is set, so
    /// it is cheap enough to ask every frame.
    pub fn has_api_key(&self) -> Result<bool> {
        if let Some(usable) = self.key_usable.get() {
            return Ok(usable);
        }
        let usable = match self.get_setting(API_KEY)? {
            None => false,
            Some(stored) => match secret::open(&stored) {
                Ok(_) => true,
                Err(e) => {
                    tracing::warn!("{e:#}");
                    false
                }
            },
        };
        self.key_usable.set(Some(usable));
        Ok(usable)
    }

    /// Store a Claude API key for this profile, sealed, overwriting any
    /// existing key.
    pub fn set_api_key(&self, key: &str) -> Result<()> {
        self.store_api_key(key, false)
    }

    /// Seal and save `key`. `scrub` also zeroes the space the old value
    /// leaves and checkpoints the log, so a plaintext key being replaced is
    /// not left behind in the file.
    fn store_api_key(&self, key: &str, scrub: bool) -> Result<()> {
        self.key_usable.set(None);
        let sealed = secret::seal(key)?;
        if scrub {
            self.conn.pragma_update(None, "secure_delete", true)?;
        }
        let saved = self.set_setting(API_KEY, &sealed);
        if scrub {
            self.conn.pragma_update(None, "secure_delete", false)?;
            saved?;
            self.conn
                .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
            return Ok(());
        }
        saved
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

    /// Delete visits older than `days` days; `0` deletes nothing. Returns how
    /// many were deleted. Bookmarks are not touched.
    pub fn prune_history(&self, days: u32) -> Result<usize> {
        if days == 0 {
            return Ok(0);
        }
        let cutoff = unix_now() - i64::from(days) * 86_400;
        Ok(self
            .conn
            .execute("DELETE FROM history WHERE visited_at < ?1", params![cutoff])?)
    }

    /// Delete every visit to `url`. Returns how many were deleted.
    pub fn delete_history_url(&self, url: &str) -> Result<usize> {
        Ok(self
            .conn
            .execute("DELETE FROM history WHERE url = ?1", params![url])?)
    }

    /// Delete all history. Bookmarks are not touched. Returns how many visits
    /// were deleted.
    pub fn clear_history(&self) -> Result<usize> {
        Ok(self.conn.execute("DELETE FROM history", [])?)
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

    /// Rename a bookmark; an empty title clears it. Does nothing when `url`
    /// is not bookmarked.
    pub fn set_bookmark_title(&self, url: &str, title: &str) -> Result<()> {
        let title = Some(title.trim()).filter(|t| !t.is_empty());
        self.conn.execute(
            "UPDATE bookmarks SET title = ?2 WHERE url = ?1",
            params![url, title],
        )?;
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

/// How an audited command ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuditOutcome {
    /// Started and not yet answered.
    Pending,
    Ok,
    Error,
    /// Still pending when the browser last stopped: it never finished.
    Interrupted,
}

impl AuditOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Ok => "ok",
            Self::Error => "error",
            Self::Interrupted => "interrupted",
        }
    }

    /// Anything unrecognised reads as an error, the cautious reading.
    fn parse(s: &str) -> Self {
        match s {
            "pending" => Self::Pending,
            "ok" => Self::Ok,
            "interrupted" => Self::Interrupted,
            _ => Self::Error,
        }
    }
}

/// One command from the audit log.
#[derive(Debug, Clone)]
pub struct AuditEntry {
    pub id: i64,
    pub started_at_ms: i64,
    pub tool: String,
    pub args: String,
    pub outcome: AuditOutcome,
    pub detail: Option<String>,
    pub duration_ms: Option<i64>,
}

fn unix_now_ms() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or_default()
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

    /// A database as every profile had it before versioning: the tables, at
    /// `user_version` 0, with the old cache table and some data.
    fn unversioned() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE history (id INTEGER PRIMARY KEY AUTOINCREMENT, url TEXT NOT NULL,
                                   title TEXT, visited_at INTEGER NOT NULL);
             CREATE TABLE bookmarks (id INTEGER PRIMARY KEY AUTOINCREMENT,
                                     url TEXT NOT NULL UNIQUE, title TEXT,
                                     created_at INTEGER NOT NULL);
             CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE http_cache (url TEXT PRIMARY KEY);
             INSERT INTO bookmarks (url, title, created_at) VALUES ('https://kept.test/', 'Kept', 1);
             INSERT INTO settings VALUES ('anthropic_api_key', 'sk-test');",
        )
        .unwrap();
        conn
    }

    #[test]
    fn a_new_database_is_at_the_current_version() {
        let store = Store::open_in_memory().unwrap();
        assert_eq!(store.schema_version().unwrap(), SCHEMA_VERSION);
    }

    #[test]
    fn an_unversioned_database_is_upgraded_and_keeps_its_data() {
        let store = Store::with_connection(unversioned()).unwrap();
        assert_eq!(store.schema_version().unwrap(), SCHEMA_VERSION);
        assert_eq!(store.bookmarks().unwrap()[0].url, "https://kept.test/");
        assert_eq!(store.get_api_key().unwrap().as_deref(), Some("sk-test"));
        let caches: i64 = store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'http_cache'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(caches, 0, "the old cache table is dropped");
    }

    #[test]
    fn migrating_twice_changes_nothing() {
        let mut store = Store::open_in_memory().unwrap();
        store.add_bookmark("https://a.test/", None).unwrap();
        store.migrate().unwrap();
        assert_eq!(store.schema_version().unwrap(), SCHEMA_VERSION);
        assert_eq!(store.bookmarks().unwrap().len(), 1);
    }

    #[test]
    fn a_database_from_a_newer_build_is_refused() {
        let conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "user_version", SCHEMA_VERSION + 1)
            .unwrap();
        let err = Store::with_connection(conn).err().expect("refused");
        assert!(err.to_string().contains("newer ferrox"), "{err}");
    }

    #[test]
    fn search_history_matches_url_or_title_once_per_url() {
        let store = Store::open_in_memory().unwrap();
        store
            .add_history("https://rust-lang.org/", Some("Rust"))
            .unwrap();
        store
            .add_history("https://rust-lang.org/", Some("Rust"))
            .unwrap();
        store
            .add_history("https://example.com/", Some("About rust"))
            .unwrap();
        store
            .add_history("https://other.test/", Some("Other"))
            .unwrap();
        let mut urls: Vec<String> = store
            .search_history("rust", 10)
            .unwrap()
            .into_iter()
            .map(|e| e.url)
            .collect();
        urls.sort();
        assert_eq!(urls, ["https://example.com/", "https://rust-lang.org/"]);
        // `%` and `_` are stripped, not treated as wildcards.
        assert!(store.search_history("%", 10).unwrap().len() == 3);
        // As a wildcard `r_st` would match "rust"; stripped, it is "rst".
        assert!(store.search_history("r_st", 10).unwrap().is_empty());
    }

    #[test]
    fn an_audited_command_is_recorded_then_finished() {
        let store = Store::open_in_memory().unwrap();
        let id = store
            .begin_audit("browser_navigate", r#"{ url: "https://a.test/" }"#)
            .unwrap();
        let pending = &store.recent_audit(10).unwrap()[0];
        assert_eq!(pending.outcome, AuditOutcome::Pending);
        assert_eq!(pending.duration_ms, None);

        store.finish_audit(id, AuditOutcome::Ok, "Ok", 12).unwrap();
        let done = &store.recent_audit(10).unwrap()[0];
        assert_eq!(done.tool, "browser_navigate");
        assert_eq!(done.outcome, AuditOutcome::Ok);
        assert_eq!(done.detail.as_deref(), Some("Ok"));
        assert_eq!(done.duration_ms, Some(12));
        assert!(done.started_at_ms > 1_600_000_000_000, "milliseconds");
    }

    #[test]
    fn tidying_marks_the_unfinished_and_keeps_the_newest() {
        let store = Store::open_in_memory().unwrap();
        for i in 0..5 {
            let id = store.begin_audit("browser_get_url", "").unwrap();
            if i != 4 {
                store.finish_audit(id, AuditOutcome::Ok, "", 1).unwrap();
            }
        }
        assert_eq!(store.tidy_audit(3).unwrap(), 1);
        let rows = store.recent_audit(10).unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].outcome, AuditOutcome::Interrupted);
        assert!(rows.windows(2).all(|w| w[0].id > w[1].id), "newest first");
        // Fewer rows than `keep`: nothing deleted.
        assert_eq!(store.tidy_audit(100).unwrap(), 0);
        assert_eq!(store.recent_audit(10).unwrap().len(), 3);
    }

    #[test]
    fn history_can_be_deleted_by_url_or_all_at_once() {
        let store = Store::open_in_memory().unwrap();
        store.add_history("https://a.test/", Some("A")).unwrap();
        store.add_history("https://a.test/", Some("A")).unwrap();
        store.add_history("https://b.test/", None).unwrap();
        store.add_bookmark("https://a.test/", Some("A")).unwrap();

        assert_eq!(store.delete_history_url("https://a.test/").unwrap(), 2);
        let left: Vec<_> = store
            .recent_history(10)
            .unwrap()
            .into_iter()
            .map(|h| h.url)
            .collect();
        assert_eq!(left, ["https://b.test/"]);

        assert_eq!(store.clear_history().unwrap(), 1);
        assert!(store.recent_history(10).unwrap().is_empty());
        assert!(
            store.is_bookmarked("https://a.test/").unwrap(),
            "bookmarks stay"
        );
    }

    #[test]
    fn a_bookmark_can_be_renamed() {
        let store = Store::open_in_memory().unwrap();
        store.add_bookmark("https://a.test/", Some("Old")).unwrap();
        store
            .set_bookmark_title("https://a.test/", " New ")
            .unwrap();
        assert_eq!(store.bookmarks().unwrap()[0].title.as_deref(), Some("New"));
        store.set_bookmark_title("https://a.test/", "  ").unwrap();
        assert_eq!(store.bookmarks().unwrap()[0].title, None);
    }

    #[test]
    fn pruning_deletes_only_visits_older_than_the_cutoff() {
        let store = Store::open_in_memory().unwrap();
        let now = unix_now();
        for (url, age_days) in [("https://old.test/", 100), ("https://new.test/", 10)] {
            store
                .conn
                .execute(
                    "INSERT INTO history (url, title, visited_at) VALUES (?1, NULL, ?2)",
                    params![url, now - age_days * 86_400],
                )
                .unwrap();
        }
        store.add_bookmark("https://old.test/", None).unwrap();
        assert_eq!(store.prune_history(0).unwrap(), 0, "0 keeps everything");
        assert_eq!(store.prune_history(90).unwrap(), 1);
        let left = store.recent_history(10).unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].url, "https://new.test/");
        assert_eq!(store.bookmarks().unwrap().len(), 1, "bookmarks untouched");
    }

    #[test]
    fn the_api_key_is_set_and_replaced() {
        let store = Store::open_in_memory().unwrap();
        assert_eq!(store.get_api_key().unwrap(), None);
        store.set_api_key("one").unwrap();
        store.set_api_key("two").unwrap();
        assert_eq!(store.get_api_key().unwrap().as_deref(), Some("two"));
        assert!(store.has_api_key().unwrap());
    }

    fn stored_key(store: &Store) -> String {
        store
            .conn
            .query_row(
                "SELECT value FROM settings WHERE key = 'anthropic_api_key'",
                [],
                |r| r.get(0),
            )
            .unwrap()
    }

    #[test]
    fn a_key_that_will_not_open_counts_as_none_so_a_new_one_can_be_entered() {
        let store = Store::open_in_memory().unwrap();
        store
            .conn
            .execute(
                "INSERT INTO settings VALUES ('anthropic_api_key', 'dpapi:00ff')",
                [],
            )
            .unwrap();
        assert!(!store.has_api_key().unwrap());
        assert!(store.get_api_key().is_err());
        store.set_api_key("sk-ant-new").unwrap();
        assert!(
            store.has_api_key().unwrap(),
            "setting a key clears the cached answer"
        );
    }

    #[cfg(windows)]
    #[test]
    fn the_api_key_is_stored_sealed() {
        let store = Store::open_in_memory().unwrap();
        store.set_api_key("sk-ant-secret").unwrap();
        let stored = stored_key(&store);
        assert!(stored.starts_with("dpapi:"), "{stored}");
        assert!(!stored.contains("sk-ant"));
    }

    #[cfg(windows)]
    #[test]
    fn a_plaintext_key_from_before_is_sealed_when_read() {
        let store = Store::open_in_memory().unwrap();
        store
            .conn
            .execute(
                "INSERT INTO settings VALUES ('anthropic_api_key', 'sk-ant-old')",
                [],
            )
            .unwrap();
        assert_eq!(store.get_api_key().unwrap().as_deref(), Some("sk-ant-old"));
        assert!(stored_key(&store).starts_with("dpapi:"));
        assert_eq!(store.get_api_key().unwrap().as_deref(), Some("sk-ant-old"));
    }

    #[cfg(windows)]
    #[test]
    fn sealing_an_old_key_leaves_no_plaintext_in_the_files() {
        let dir = std::env::temp_dir().join(format!("ferrox-store-seal-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("data.db");
        let secret = "sk-ant-PLAINTEXT-MARKER-0123456789";
        {
            let store = Store::open(&path).unwrap();
            store
                .add_history("https://example.com/", Some("filler"))
                .unwrap();
            store
                .conn
                .execute(
                    "INSERT INTO settings VALUES ('anthropic_api_key', ?1)",
                    params![secret],
                )
                .unwrap();
            store
                .conn
                .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
                .unwrap();
            assert_eq!(store.get_api_key().unwrap().as_deref(), Some(secret));
            // While the store is open: closing it would checkpoint the log
            // anyway, hiding a missing scrub.
            for entry in std::fs::read_dir(&dir).unwrap() {
                let file = entry.unwrap().path();
                let bytes = std::fs::read(&file).unwrap();
                assert!(
                    !bytes.windows(secret.len()).any(|w| w == secret.as_bytes()),
                    "the plaintext key is still in {}",
                    file.display()
                );
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
