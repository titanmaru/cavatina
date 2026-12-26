use std::path::Path;

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::Result;

const MIN_ZOOM: f64 = 0.25;
const MAX_ZOOM: f64 = 5.0;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bookmark {
    pub id: i64,
    pub title: String,
    pub url: String,
    pub folder: String,
    pub is_speed_dial: bool,
    pub position: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub id: i64,
    pub url: String,
    pub title: String,
    pub visit_count: i64,
    pub last_visited: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SitePrefs {
    pub origin: String,
    pub zoom_level: f64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartupSessionState {
    pub crashed: bool,
    pub last_session_json: Option<String>,
}

pub struct Storage {
    conn: Connection,
}

impl Storage {
    /// Opens (or creates) a SQLite database at `path`, enables WAL mode and
    /// foreign keys, and runs idempotent schema migrations.
    pub fn open(path: &Path) -> Result<Self> {
        ensure_private_parent_dir(path)?;

        let conn = Connection::open(path)?;
        set_private_file_permissions(path)?;
        conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA foreign_keys = ON;")?;

        let storage = Self { conn };
        storage.migrate()?;
        Ok(storage)
    }

    /// Opens an in-memory SQLite database and runs idempotent schema migrations.
    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch("PRAGMA foreign_keys = ON;")?;

        let storage = Self { conn };
        storage.migrate()?;
        Ok(storage)
    }

    fn migrate(&self) -> Result<()> {
        self.conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS bookmarks (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                title TEXT NOT NULL,
                url TEXT NOT NULL,
                folder TEXT NOT NULL DEFAULT '',
                is_speed_dial INTEGER NOT NULL DEFAULT 0,
                position INTEGER NOT NULL DEFAULT 0
            );

            CREATE TABLE IF NOT EXISTS history (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                url TEXT NOT NULL UNIQUE,
                title TEXT NOT NULL,
                visit_count INTEGER NOT NULL DEFAULT 1,
                last_visited INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS site_prefs (
                origin TEXT PRIMARY KEY,
                zoom_level REAL NOT NULL DEFAULT 1.0
            );

            CREATE TABLE IF NOT EXISTS sessions (
                id INTEGER PRIMARY KEY CHECK (id = 1),
                payload TEXT NOT NULL,
                updated_at INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS last_session (
                id INTEGER PRIMARY KEY CHECK (id = 1),
                payload TEXT NOT NULL,
                updated_at INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS app_state (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS adblock_allowlist (
                host TEXT PRIMARY KEY
            );
            ",
        )?;
        Ok(())
    }

    /// Adds a bookmark, auto-assigning `position = COALESCE(MAX(position), -1) + 1`.
    pub fn add_bookmark(
        &self,
        title: &str,
        url: &str,
        folder: &str,
        is_speed_dial: bool,
    ) -> Result<i64> {
        self.conn.execute(
            "
            INSERT INTO bookmarks (title, url, folder, is_speed_dial, position)
            VALUES (?1, ?2, ?3, ?4, (SELECT COALESCE(MAX(position), -1) + 1 FROM bookmarks))
            ",
            params![title, url, folder, i64::from(is_speed_dial)],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Lists all bookmarks ordered by `position ASC, id ASC`.
    pub fn list_bookmarks(&self) -> Result<Vec<Bookmark>> {
        let mut stmt = self.conn.prepare(
            "
            SELECT id, title, url, folder, is_speed_dial, position
            FROM bookmarks
            ORDER BY position ASC, id ASC
            ",
        )?;
        let rows = stmt.query_map(params![], row_to_bookmark)?;
        let bookmarks = rows.collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(bookmarks)
    }

    /// Lists speed-dial bookmarks ordered by `position ASC, id ASC`.
    pub fn list_speed_dial(&self) -> Result<Vec<Bookmark>> {
        let mut stmt = self.conn.prepare(
            "
            SELECT id, title, url, folder, is_speed_dial, position
            FROM bookmarks
            WHERE is_speed_dial = 1
            ORDER BY position ASC, id ASC
            ",
        )?;
        let rows = stmt.query_map(params![], row_to_bookmark)?;
        let bookmarks = rows.collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(bookmarks)
    }

    /// Deletes a bookmark by its `id`.
    pub fn delete_bookmark(&self, id: i64) -> Result<()> {
        self.conn
            .execute("DELETE FROM bookmarks WHERE id = ?1", params![id])?;
        Ok(())
    }

    /// Finds the first bookmark matching `url`, ordered by `id ASC`.
    pub fn find_bookmark_by_url(&self, url: &str) -> Result<Option<Bookmark>> {
        let bookmark = self
            .conn
            .query_row(
                "
                SELECT id, title, url, folder, is_speed_dial, position
                FROM bookmarks
                WHERE url = ?1
                ORDER BY id ASC
                LIMIT 1
                ",
                params![url],
                row_to_bookmark,
            )
            .optional()?;
        Ok(bookmark)
    }

    /// Updates the `title` and `is_speed_dial` flag of a bookmark by `id`.
    pub fn update_bookmark(&self, id: i64, title: &str, is_speed_dial: bool) -> Result<()> {
        self.conn.execute(
            "UPDATE bookmarks SET title = ?1, is_speed_dial = ?2 WHERE id = ?3",
            params![title, i64::from(is_speed_dial), id],
        )?;
        Ok(())
    }

    /// Deletes all bookmarks matching `url` and returns whether any row was deleted.
    pub fn delete_bookmark_by_url(&self, url: &str) -> Result<bool> {
        let affected = self
            .conn
            .execute("DELETE FROM bookmarks WHERE url = ?1", params![url])?;
        Ok(affected > 0)
    }

    /// Seeds default speed-dial bookmarks if the bookmarks table is empty.
    pub fn seed_default_speed_dial_if_empty(&self) -> Result<()> {
        let count: i64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM bookmarks", params![], |row| {
                    row.get(0)
                })?;
        if count == 0 {
            const DEFAULTS: [(&str, &str); 5] = [
                ("GitHub", "https://github.com"),
                ("Docs.rs", "https://docs.rs"),
                ("Rust Book", "https://doc.rust-lang.org/book/"),
                ("MDN", "https://developer.mozilla.org"),
                ("WebAuthn.io", "https://webauthn.io"),
            ];
            for (title, url) in DEFAULTS {
                self.add_bookmark(title, url, "", true)?;
            }
        }
        Ok(())
    }

    /// Records a page visit, incrementing `visit_count` and updating `title` and `last_visited`.
    pub fn record_visit(&self, url: &str, title: &str, timestamp: i64) -> Result<()> {
        self.conn.execute(
            "
            INSERT INTO history (url, title, visit_count, last_visited)
            VALUES (?1, ?2, 1, ?3)
            ON CONFLICT(url) DO UPDATE SET
                title = excluded.title,
                visit_count = history.visit_count + 1,
                last_visited = excluded.last_visited
            ",
            params![url, title, timestamp],
        )?;
        Ok(())
    }

    /// Searches history entries whose `url` or `title` match `query` via `LIKE`.
    pub fn search_history(&self, query: &str, limit: usize) -> Result<Vec<HistoryEntry>> {
        if limit == 0 {
            return Ok(Vec::new());
        }

        let escaped = escape_like_pattern(query);
        let pattern = format!("%{escaped}%");
        let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);

        let mut stmt = self.conn.prepare(
            "
            SELECT id, url, title, visit_count, last_visited
            FROM history
            WHERE url LIKE ?1 ESCAPE '\\' OR title LIKE ?1 ESCAPE '\\'
            ORDER BY visit_count DESC, last_visited DESC
            LIMIT ?2
            ",
        )?;
        let rows = stmt.query_map(params![pattern, limit_i64], |row| {
            Ok(HistoryEntry {
                id: row.get(0)?,
                url: row.get(1)?,
                title: row.get(2)?,
                visit_count: row.get(3)?,
                last_visited: row.get(4)?,
            })
        })?;
        let entries = rows.collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(entries)
    }

    /// Deletes a single history entry by its `id`.
    pub fn delete_history_entry(&self, id: i64) -> Result<()> {
        self.conn
            .execute("DELETE FROM history WHERE id = ?1", params![id])?;
        Ok(())
    }

    /// Deletes a history entry matching `url` and returns whether any row was deleted.
    pub fn delete_history_by_url(&self, url: &str) -> Result<bool> {
        let affected = self
            .conn
            .execute("DELETE FROM history WHERE url = ?1", params![url])?;
        Ok(affected > 0)
    }

    /// Deletes all browsing history entries and returns the number of rows removed.
    pub fn clear_history(&self) -> Result<usize> {
        let deleted = self.conn.execute("DELETE FROM history", params![])?;
        Ok(deleted)
    }

    /// Atomically deletes all browsing history entries, `last_session`, and the live
    /// `sessions` snapshot so neither *Reopen Last Session* nor startup promotion can
    /// resurrect cleared URLs.
    pub fn clear_history_and_sessions(&self) -> Result<usize> {
        let tx = TxGuard::begin_immediate(&self.conn)?;
        let deleted = self.clear_history()?;
        self.clear_last_session()?;
        self.clear_session()?;
        tx.commit()?;
        Ok(deleted)
    }

    /// Backwards-compatible alias for [`Self::clear_history_and_sessions`].
    pub fn clear_history_and_last_session(&self) -> Result<usize> {
        self.clear_history_and_sessions()
    }

    /// Retrieves stored preferences for `origin`, if present.
    pub fn get_site_prefs(&self, origin: &str) -> Result<Option<SitePrefs>> {
        let prefs = self
            .conn
            .query_row(
                "SELECT origin, zoom_level FROM site_prefs WHERE origin = ?1",
                params![origin],
                |row| {
                    Ok(SitePrefs {
                        origin: row.get(0)?,
                        zoom_level: row.get(1)?,
                    })
                },
            )
            .optional()?;
        Ok(prefs)
    }

    /// Stores the zoom level for `origin`, clamping to `0.25..=5.0`.
    pub fn set_site_zoom(&self, origin: &str, zoom_level: f64) -> Result<()> {
        let clamped = if zoom_level.is_nan() {
            1.0
        } else {
            zoom_level.clamp(MIN_ZOOM, MAX_ZOOM)
        };
        self.conn.execute(
            "
            INSERT INTO site_prefs (origin, zoom_level)
            VALUES (?1, ?2)
            ON CONFLICT(origin) DO UPDATE SET zoom_level = excluded.zoom_level
            ",
            params![origin, clamped],
        )?;
        Ok(())
    }

    /// Persists the serialized workspace session JSON as row `id = 1`.
    pub fn save_session(&self, json: &str, timestamp: i64) -> Result<()> {
        self.conn.execute(
            "
            INSERT INTO sessions (id, payload, updated_at)
            VALUES (1, ?1, ?2)
            ON CONFLICT(id) DO UPDATE SET
                payload = excluded.payload,
                updated_at = excluded.updated_at
            ",
            params![json, timestamp],
        )?;
        Ok(())
    }

    /// Loads the persisted workspace session JSON, if any.
    pub fn load_session(&self) -> Result<Option<String>> {
        let payload = self
            .conn
            .query_row(
                "SELECT payload FROM sessions WHERE id = 1",
                params![],
                |row| row.get(0),
            )
            .optional()?;
        Ok(payload)
    }

    /// Clears the persisted workspace session snapshot.
    pub fn clear_session(&self) -> Result<()> {
        self.conn.execute("DELETE FROM sessions", params![])?;
        Ok(())
    }

    /// Persists the previous-session JSON snapshot as row `id = 1` in `last_session`.
    pub fn save_last_session(&self, json: &str, timestamp: i64) -> Result<()> {
        self.conn.execute(
            "
            INSERT INTO last_session (id, payload, updated_at)
            VALUES (1, ?1, ?2)
            ON CONFLICT(id) DO UPDATE SET
                payload = excluded.payload,
                updated_at = excluded.updated_at
            ",
            params![json, timestamp],
        )?;
        Ok(())
    }

    /// Loads the previous-session JSON snapshot, if any.
    pub fn load_last_session(&self) -> Result<Option<String>> {
        let payload = self
            .conn
            .query_row(
                "SELECT payload FROM last_session WHERE id = 1",
                params![],
                |row| row.get(0),
            )
            .optional()?;
        Ok(payload)
    }

    /// Clears the saved previous-session snapshot.
    pub fn clear_last_session(&self) -> Result<()> {
        self.conn.execute("DELETE FROM last_session", params![])?;
        Ok(())
    }

    /// Records whether the browser exited cleanly (`"1"`) or is running/unclean (`"0"`).
    pub fn set_clean_exit(&self, clean: bool) -> Result<()> {
        let value = if clean { "1" } else { "0" };
        self.conn.execute(
            "
            INSERT INTO app_state (key, value)
            VALUES (?1, ?2)
            ON CONFLICT(key) DO UPDATE SET value = excluded.value
            ",
            params!["clean_exit", value],
        )?;
        Ok(())
    }

    /// Returns `true` if `clean_exit` is missing or `"1"`, and `false` if `"0"`.
    pub fn was_clean_exit(&self) -> Result<bool> {
        let value: Option<String> = self
            .conn
            .query_row(
                "SELECT value FROM app_state WHERE key = ?1",
                params!["clean_exit"],
                |row| row.get(0),
            )
            .optional()?;
        Ok(value.as_deref() != Some("0"))
    }

    /// Atomically evaluates startup crash state, promotes any non-empty live session into
    /// `last_session`, and marks the current run as unclean until shutdown.
    pub fn begin_session_startup(&self, timestamp: i64) -> Result<StartupSessionState> {
        let tx = TxGuard::begin_immediate(&self.conn)?;

        let crashed = !self.was_clean_exit()?;
        if let Some(current) = self.load_session()?
            && !current.trim().is_empty()
        {
            self.save_last_session(&current, timestamp)?;
        }
        self.set_clean_exit(false)?;
        let last_session_json = self.load_last_session()?;

        tx.commit()?;
        Ok(StartupSessionState {
            crashed,
            last_session_json,
        })
    }

    /// Lists all hosts paused from adblocking, ordered alphabetically.
    pub fn list_adblock_allowlist(&self) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT host FROM adblock_allowlist ORDER BY host ASC")?;
        let rows = stmt.query_map(params![], |row| row.get(0))?;
        let hosts = rows.collect::<std::result::Result<Vec<String>, _>>()?;
        Ok(hosts)
    }

    /// Returns `true` if `host` is currently paused from adblocking.
    pub fn is_adblock_host_paused(&self, host: &str) -> Result<bool> {
        let Some(norm) = normalize_adblock_host(host) else {
            return Ok(false);
        };
        let found: Option<String> = self
            .conn
            .query_row(
                "SELECT host FROM adblock_allowlist WHERE host = ?1",
                params![norm],
                |row| row.get(0),
            )
            .optional()?;
        Ok(found.is_some())
    }

    /// Adds or removes `host` in the per-site adblock allowlist.
    pub fn set_adblock_host_paused(&self, host: &str, paused: bool) -> Result<()> {
        let Some(norm) = normalize_adblock_host(host) else {
            return Ok(());
        };
        if paused {
            self.conn.execute(
                "INSERT OR IGNORE INTO adblock_allowlist (host) VALUES (?1)",
                params![norm],
            )?;
        } else {
            self.conn.execute(
                "DELETE FROM adblock_allowlist WHERE host = ?1",
                params![norm],
            )?;
        }
        Ok(())
    }
}

/// Normalizes a hostname for per-site adblock allowlisting.
///
/// Rejects empty strings, overly long names (>253 bytes), and strings containing
/// whitespace, control characters, or URL delimiters (`/`, `:`, `?`, `#`, `@`, `\`).
pub fn normalize_adblock_host(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches('.').to_ascii_lowercase();
    if trimmed.is_empty() || trimmed.len() > 253 {
        return None;
    }
    if trimmed.chars().any(|ch| {
        ch.is_whitespace() || ch.is_control() || matches!(ch, '/' | ':' | '?' | '#' | '@' | '\\')
    }) {
        return None;
    }
    Some(trimmed)
}

struct TxGuard<'a> {
    conn: &'a Connection,
    committed: bool,
}

impl<'a> TxGuard<'a> {
    fn begin_immediate(conn: &'a Connection) -> Result<Self> {
        conn.execute_batch("BEGIN IMMEDIATE")?;
        Ok(Self {
            conn,
            committed: false,
        })
    }

    fn commit(mut self) -> Result<()> {
        self.conn.execute_batch("COMMIT")?;
        self.committed = true;
        Ok(())
    }
}

impl Drop for TxGuard<'_> {
    fn drop(&mut self) {
        if !self.committed {
            let _ = self.conn.execute_batch("ROLLBACK");
        }
    }
}

fn row_to_bookmark(row: &rusqlite::Row<'_>) -> rusqlite::Result<Bookmark> {
    Ok(Bookmark {
        id: row.get(0)?,
        title: row.get(1)?,
        url: row.get(2)?,
        folder: row.get(3)?,
        is_speed_dial: row.get::<_, i64>(4)? != 0,
        position: row.get(5)?,
    })
}

fn ensure_private_parent_dir(path: &Path) -> std::io::Result<()> {
    let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return Ok(());
    };

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let mut created_dirs = Vec::new();
        let mut current = Some(parent);
        while let Some(dir) = current {
            if dir.exists() {
                break;
            }
            created_dirs.push(dir.to_path_buf());
            current = dir.parent().filter(|p| !p.as_os_str().is_empty());
        }

        std::fs::create_dir_all(parent)?;
        for dir in created_dirs {
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
        }
        if parent != Path::new("/") && parent != Path::new(".") {
            std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
        }
    }

    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(parent)?;
    }

    Ok(())
}

fn set_private_file_permissions(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

fn escape_like_pattern(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        if matches!(ch, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn migrations_are_idempotent() -> TestResult {
        let storage = Storage::open_in_memory()?;
        storage.migrate()?;
        storage.migrate()?;
        assert!(storage.list_bookmarks()?.is_empty());
        Ok(())
    }

    #[test]
    fn open_on_disk_creates_parent_dirs() -> TestResult {
        let dir = tempfile::tempdir()?;
        let db_path = dir.path().join("nested").join("cavatina.sqlite");
        let storage = Storage::open(&db_path)?;
        storage.seed_default_speed_dial_if_empty()?;
        assert_eq!(storage.list_speed_dial()?.len(), 5);
        Ok(())
    }

    #[test]
    fn bookmarks_crud_and_speed_dial_seeding() -> TestResult {
        let storage = Storage::open_in_memory()?;
        storage.seed_default_speed_dial_if_empty()?;

        let speed_dial = storage.list_speed_dial()?;
        assert_eq!(speed_dial.len(), 5);
        assert_eq!(speed_dial[0].title, "GitHub");
        assert_eq!(speed_dial[0].url, "https://github.com");
        assert_eq!(speed_dial[4].title, "WebAuthn.io");
        assert_eq!(speed_dial[4].position, 4);

        // Calling seed again when non-empty must be a no-op.
        storage.seed_default_speed_dial_if_empty()?;
        assert_eq!(storage.list_bookmarks()?.len(), 5);

        let regular_id =
            storage.add_bookmark("Rust Lang", "https://www.rust-lang.org", "Dev", false)?;
        let all = storage.list_bookmarks()?;
        assert_eq!(all.len(), 6);
        assert_eq!(all[5].id, regular_id);
        assert_eq!(all[5].position, 5);
        assert!(!all[5].is_speed_dial);
        assert_eq!(storage.list_speed_dial()?.len(), 5);

        storage.delete_bookmark(regular_id)?;
        assert_eq!(storage.list_bookmarks()?.len(), 5);
        Ok(())
    }

    #[test]
    fn find_update_and_delete_bookmark_by_url() -> TestResult {
        let storage = Storage::open_in_memory()?;

        assert!(
            storage
                .find_bookmark_by_url("https://example.com")?
                .is_none()
        );
        assert!(!storage.delete_bookmark_by_url("https://example.com")?);

        let first_id = storage.add_bookmark("Example", "https://example.com", "Reading", false)?;
        let _second_id = storage.add_bookmark("Example Dup", "https://example.com", "", true)?;

        let found = storage
            .find_bookmark_by_url("https://example.com")?
            .ok_or("expected bookmark to exist")?;
        assert_eq!(found.id, first_id);
        assert_eq!(found.title, "Example");
        assert!(!found.is_speed_dial);

        storage.update_bookmark(first_id, "Example Updated", true)?;
        let updated = storage
            .find_bookmark_by_url("https://example.com")?
            .ok_or("expected updated bookmark")?;
        assert_eq!(updated.id, first_id);
        assert_eq!(updated.title, "Example Updated");
        assert!(updated.is_speed_dial);

        storage.update_bookmark(first_id, "Example Regular", false)?;
        let toggled_back = storage
            .find_bookmark_by_url("https://example.com")?
            .ok_or("expected toggled bookmark")?;
        assert_eq!(toggled_back.title, "Example Regular");
        assert!(!toggled_back.is_speed_dial);

        assert!(storage.delete_bookmark_by_url("https://example.com")?);
        assert!(
            storage
                .find_bookmark_by_url("https://example.com")?
                .is_none()
        );
        assert!(!storage.delete_bookmark_by_url("https://example.com")?);
        Ok(())
    }

    #[test]
    fn history_upsert_and_search() -> TestResult {
        let storage = Storage::open_in_memory()?;

        storage.record_visit("https://docs.rs", "Docs", 100)?;
        storage.record_visit("https://docs.rs", "Docs.rs - Rust", 200)?;
        storage.record_visit("https://github.com/rust-lang", "Rust on GitHub", 300)?;
        storage.record_visit("https://100%_test.example", "Percent_Check", 400)?;

        let docs_results = storage.search_history("docs", 10)?;
        assert_eq!(docs_results.len(), 1);
        assert_eq!(docs_results[0].title, "Docs.rs - Rust");
        assert_eq!(docs_results[0].visit_count, 2);
        assert_eq!(docs_results[0].last_visited, 200);

        let all = storage.search_history("", 2)?;
        assert_eq!(all.len(), 2);
        // Most visited first, then most recently visited.
        assert_eq!(all[0].url, "https://docs.rs");
        assert_eq!(all[1].url, "https://100%_test.example");

        // Special LIKE characters are treated literally.
        let literal = storage.search_history("100%_test", 10)?;
        assert_eq!(literal.len(), 1);
        assert_eq!(literal[0].url, "https://100%_test.example");

        assert!(storage.search_history("docs", 0)?.is_empty());
        Ok(())
    }

    #[test]
    fn site_zoom_clamping_and_upsert() -> TestResult {
        let storage = Storage::open_in_memory()?;
        assert!(storage.get_site_prefs("https://example.com")?.is_none());

        storage.set_site_zoom("https://example.com", 0.05)?;
        let low = storage
            .get_site_prefs("https://example.com")?
            .ok_or("missing site prefs")?;
        assert!((low.zoom_level - 0.25).abs() < f64::EPSILON);

        storage.set_site_zoom("https://example.com", 12.0)?;
        let high = storage
            .get_site_prefs("https://example.com")?
            .ok_or("missing site prefs")?;
        assert!((high.zoom_level - 5.0).abs() < f64::EPSILON);

        storage.set_site_zoom("https://example.com", 1.5)?;
        let normal = storage
            .get_site_prefs("https://example.com")?
            .ok_or("missing site prefs")?;
        assert!((normal.zoom_level - 1.5).abs() < f64::EPSILON);
        Ok(())
    }

    #[test]
    fn session_save_and_load_overwrites_singleton_row() -> TestResult {
        let storage = Storage::open_in_memory()?;
        assert!(storage.load_session()?.is_none());

        storage.save_session(r#"{"version":1}"#, 1_000)?;
        assert_eq!(storage.load_session()?.as_deref(), Some(r#"{"version":1}"#));

        storage.save_session(r#"{"version":2}"#, 2_000)?;
        assert_eq!(storage.load_session()?.as_deref(), Some(r#"{"version":2}"#));
        Ok(())
    }

    #[test]
    fn delete_history_entry_and_by_url() -> TestResult {
        let storage = Storage::open_in_memory()?;
        storage.record_visit("https://one.example", "One", 100)?;
        storage.record_visit("https://two.example", "Two", 200)?;

        let all = storage.search_history("", 10)?;
        assert_eq!(all.len(), 2);

        assert!(storage.delete_history_by_url("https://one.example")?);
        assert!(!storage.delete_history_by_url("https://missing.example")?);

        let remaining = storage.search_history("", 10)?;
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].url, "https://two.example");

        storage.delete_history_entry(remaining[0].id)?;
        assert!(storage.search_history("", 10)?.is_empty());
        Ok(())
    }

    #[test]
    fn clear_history_removes_all_rows_and_returns_count() -> TestResult {
        let storage = Storage::open_in_memory()?;
        assert_eq!(storage.clear_history()?, 0);

        storage.record_visit("https://docs.rs", "Docs.rs", 100)?;
        storage.record_visit("https://github.com", "GitHub", 200)?;
        // Updating existing URL keeps row count at 2.
        storage.record_visit("https://docs.rs", "Docs.rs", 300)?;

        let deleted = storage.clear_history()?;
        assert_eq!(deleted, 2);
        assert!(storage.search_history("", 10)?.is_empty());
        assert_eq!(storage.clear_history()?, 0);
        Ok(())
    }

    #[test]
    fn clear_history_and_last_session_wipes_both_atomically() -> TestResult {
        let storage = Storage::open_in_memory()?;
        storage.record_visit("https://secret.example", "Secret", 10)?;
        storage.save_session(
            r#"{"version":2,"windows":[{"tabs":[{"url":"https://secret.example","title":"Secret","pinned":false}],"active_index":0}],"active_window_index":0}"#,
            15,
        )?;
        storage.save_last_session(r#"{"version":2,"windows":[],"active_window_index":0}"#, 20)?;
        assert!(storage.load_session()?.is_some());
        assert!(storage.load_last_session()?.is_some());

        let deleted = storage.clear_history_and_sessions()?;
        assert_eq!(deleted, 1);
        assert!(storage.search_history("", 10)?.is_empty());
        assert_eq!(storage.load_session()?, None);
        assert_eq!(storage.load_last_session()?, None);

        // Next startup must not promote anything back into last_session.
        let startup = storage.begin_session_startup(30)?;
        assert_eq!(startup.last_session_json, None);
        Ok(())
    }

    #[test]
    fn clear_session_removes_saved_snapshot() -> TestResult {
        let storage = Storage::open_in_memory()?;
        storage.clear_session()?;
        assert!(storage.load_session()?.is_none());

        storage.save_session(r#"{"version":1}"#, 1_000)?;
        assert!(storage.load_session()?.is_some());

        storage.clear_session()?;
        assert!(storage.load_session()?.is_none());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn open_enforces_private_file_permissions() -> TestResult {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir()?;
        let parent = dir.path().join("private");
        let db_path = parent.join("cavatina.sqlite");
        let _storage = Storage::open(&db_path)?;

        let dir_mode = std::fs::metadata(&parent)?.permissions().mode();
        assert_eq!(dir_mode & 0o077, 0);

        let file_mode = std::fs::metadata(&db_path)?.permissions().mode();
        assert_eq!(file_mode & 0o077, 0);
        Ok(())
    }

    #[test]
    fn begin_session_startup_handles_first_run_clean_exit_and_crash() -> TestResult {
        let storage = Storage::open_in_memory()?;

        // First run: no clean_exit row yet -> not crashed, no last_session.
        assert!(storage.was_clean_exit()?);
        let first = storage.begin_session_startup(1_000)?;
        assert_eq!(
            first,
            StartupSessionState {
                crashed: false,
                last_session_json: None,
            }
        );
        assert!(!storage.was_clean_exit()?);

        // Save live session and perform clean shutdown.
        let session_one = r#"{"version":2,"windows":[],"active_window_index":0}"#;
        storage.save_session(session_one, 1_100)?;
        storage.set_clean_exit(true)?;
        assert!(storage.was_clean_exit()?);

        // Next startup after clean shutdown: crashed == false, last_session promoted.
        let second = storage.begin_session_startup(2_000)?;
        assert_eq!(
            second,
            StartupSessionState {
                crashed: false,
                last_session_json: Some(session_one.to_owned()),
            }
        );
        assert!(!storage.was_clean_exit()?);

        // Overwrite live session during second run while last_session preserves session_one.
        let session_two =
            r#"{"version":2,"windows":[{"tabs":[],"active_index":0}],"active_window_index":0}"#;
        storage.save_session(session_two, 2_100)?;
        assert_eq!(storage.load_session()?.as_deref(), Some(session_two));
        assert_eq!(storage.load_last_session()?.as_deref(), Some(session_one));

        // Simulate unexpected quit (do NOT call set_clean_exit(true)).
        let third = storage.begin_session_startup(3_000)?;
        assert_eq!(
            third,
            StartupSessionState {
                crashed: true,
                last_session_json: Some(session_two.to_owned()),
            }
        );

        storage.clear_last_session()?;
        assert!(storage.load_last_session()?.is_none());
        Ok(())
    }

    #[test]
    fn adblock_allowlist_normalizes_and_toggles_hosts() -> TestResult {
        assert_eq!(
            normalize_adblock_host("  Example.COM. "),
            Some("example.com".to_owned())
        );
        assert_eq!(normalize_adblock_host(""), None);
        assert_eq!(normalize_adblock_host("example.com/path"), None);
        assert_eq!(normalize_adblock_host("example.com:8080"), None);
        assert_eq!(normalize_adblock_host("bad\nhost"), None);
        assert_eq!(normalize_adblock_host(&"a".repeat(254)), None);

        let storage = Storage::open_in_memory()?;
        assert!(storage.list_adblock_allowlist()?.is_empty());
        assert!(!storage.is_adblock_host_paused("Example.COM")?);

        storage.set_adblock_host_paused("Example.COM.", true)?;
        storage.set_adblock_host_paused("example.com", true)?;
        storage.set_adblock_host_paused("docs.rs", true)?;
        assert!(storage.is_adblock_host_paused("example.com")?);
        assert_eq!(
            storage.list_adblock_allowlist()?,
            vec!["docs.rs".to_owned(), "example.com".to_owned()]
        );

        storage.set_adblock_host_paused("EXAMPLE.COM", false)?;
        assert!(!storage.is_adblock_host_paused("example.com")?);
        assert_eq!(
            storage.list_adblock_allowlist()?,
            vec!["docs.rs".to_owned()]
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn ensure_private_parent_dir_tightens_existing_permissive_dir() -> TestResult {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir()?;
        let data_dir = dir.path().join("cavatina");
        std::fs::create_dir_all(&data_dir)?;
        std::fs::set_permissions(&data_dir, std::fs::Permissions::from_mode(0o755))?;

        let db_path = data_dir.join("browser.db");
        ensure_private_parent_dir(&db_path)?;

        let mode = std::fs::metadata(&data_dir)?.permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        Ok(())
    }
}
