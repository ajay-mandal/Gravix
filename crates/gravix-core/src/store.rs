//! SQLite persistence: downloads, settings and the engine's resume journal.
//!
//! A download row keeps the whole `Download` as JSON in `data`, with `state`,
//! `created_at` and `pid` as real columns for sorting and crash recovery.
//! `engine_state` keeps one JSON journal per direct-file download.

use std::path::Path;
use std::sync::{Mutex, MutexGuard};

use rusqlite::{Connection, OpenFlags, OptionalExtension, params};

use crate::error::{CoreError, ErrorCode, Result};
use crate::model::{Download, DownloadState, Settings};

const SCHEMA_VERSION: i64 = 2;

/// One SQLite connection behind a mutex. Queries are short, so holding a
/// `std` mutex from async code is fine.
pub(crate) struct Store {
    conn: Mutex<Connection>,
}

impl Store {
    /// Open (creating and migrating) the database.
    ///
    /// # Errors
    /// `Storage` when the file can't be opened or migrated.
    pub(crate) fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open(path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        migrate(&conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    /// Open an existing database without writing to it (no migration).
    ///
    /// # Errors
    /// `Storage` when the file can't be opened.
    pub(crate) fn open_read_only(path: &Path) -> Result<Self> {
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    fn conn(&self) -> Result<MutexGuard<'_, Connection>> {
        self.conn
            .lock()
            .map_err(|_| CoreError::new(ErrorCode::Storage, "database lock poisoned"))
    }

    /// Insert or replace a download.
    ///
    /// # Errors
    /// `Storage`.
    pub(crate) fn save(&self, d: &Download) -> Result<()> {
        let data = serde_json::to_string(d)?;
        self.conn()?.execute(
            "INSERT INTO downloads (id, state, created_at, data) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(id) DO UPDATE SET state = excluded.state, data = excluded.data",
            params![d.id, state_str(d.state), d.created_at, data],
        )?;
        Ok(())
    }

    /// One download, if it exists.
    ///
    /// # Errors
    /// `Storage`.
    pub(crate) fn get(&self, id: &str) -> Result<Option<Download>> {
        let data: Option<String> = self
            .conn()?
            .query_row("SELECT data FROM downloads WHERE id = ?1", [id], |r| r.get(0))
            .optional()?;
        data.map(|d| serde_json::from_str(&d).map_err(CoreError::from))
            .transpose()
    }

    /// Every download, newest first.
    ///
    /// # Errors
    /// `Storage`.
    pub(crate) fn list(&self) -> Result<Vec<Download>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare("SELECT data FROM downloads ORDER BY created_at DESC, rowid DESC")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        rows.map(|r| Ok(serde_json::from_str(&r?)?)).collect()
    }

    /// Delete a download's row.
    ///
    /// # Errors
    /// `Storage`.
    pub(crate) fn delete(&self, id: &str) -> Result<()> {
        self.conn()?
            .execute("DELETE FROM downloads WHERE id = ?1", [id])?;
        Ok(())
    }

    /// Record (or clear) the process group running a download, for crash recovery.
    ///
    /// # Errors
    /// `Storage`.
    pub(crate) fn set_pid(&self, id: &str, pid: Option<u32>) -> Result<()> {
        self.conn()?
            .execute("UPDATE downloads SET pid = ?2 WHERE id = ?1", params![id, pid])?;
        Ok(())
    }

    /// Downloads that were queued or running when the last process ended,
    /// with the pid recorded for each.
    ///
    /// # Errors
    /// `Storage`.
    pub(crate) fn interrupted(&self) -> Result<Vec<(Download, Option<u32>)>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT data, pid FROM downloads WHERE state IN ('queued', 'starting', 'downloading', 'processing')",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<u32>>(1)?)))?;
        rows.map(|r| {
            let (data, pid) = r?;
            Ok((serde_json::from_str(&data)?, pid))
        })
        .collect()
    }

    /// Save a download's engine journal (JSON).
    ///
    /// # Errors
    /// `Storage`.
    pub(crate) fn save_journal(&self, id: &str, json: &str) -> Result<()> {
        self.conn()?.execute(
            "INSERT INTO engine_state (id, data) VALUES (?1, ?2)
             ON CONFLICT(id) DO UPDATE SET data = excluded.data",
            [id, json],
        )?;
        Ok(())
    }

    /// A download's engine journal, if it has one.
    ///
    /// # Errors
    /// `Storage`.
    pub(crate) fn load_journal(&self, id: &str) -> Result<Option<String>> {
        Ok(self
            .conn()?
            .query_row("SELECT data FROM engine_state WHERE id = ?1", [id], |r| r.get(0))
            .optional()?)
    }

    /// Forget a download's engine journal.
    ///
    /// # Errors
    /// `Storage`.
    pub(crate) fn delete_journal(&self, id: &str) -> Result<()> {
        self.conn()?
            .execute("DELETE FROM engine_state WHERE id = ?1", [id])?;
        Ok(())
    }

    /// Saved settings, if any.
    ///
    /// # Errors
    /// `Storage`.
    pub(crate) fn load_settings(&self) -> Result<Option<Settings>> {
        let value: Option<String> = self
            .conn()?
            .query_row("SELECT value FROM settings WHERE key = 'settings'", [], |r| {
                r.get(0)
            })
            .optional()?;
        value
            .map(|v| serde_json::from_str(&v).map_err(CoreError::from))
            .transpose()
    }

    /// Save settings.
    ///
    /// # Errors
    /// `Storage`.
    pub(crate) fn save_settings(&self, s: &Settings) -> Result<()> {
        let value = serde_json::to_string(s)?;
        self.conn()?.execute(
            "INSERT INTO settings (key, value) VALUES ('settings', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [value],
        )?;
        Ok(())
    }
}

fn migrate(conn: &Connection) -> Result<()> {
    let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if version < 1 {
        conn.execute_batch(
            "BEGIN;
             CREATE TABLE IF NOT EXISTS downloads (
                 id TEXT PRIMARY KEY,
                 state TEXT NOT NULL,
                 created_at INTEGER NOT NULL,
                 pid INTEGER,
                 data TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS downloads_created ON downloads (created_at);
             CREATE TABLE IF NOT EXISTS settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             PRAGMA user_version = 1;
             COMMIT;",
        )?;
    }
    if version < 2 {
        conn.execute_batch(
            "BEGIN;
             CREATE TABLE IF NOT EXISTS engine_state (id TEXT PRIMARY KEY, data TEXT NOT NULL);
             PRAGMA user_version = 2;
             COMMIT;",
        )?;
    }
    if version > SCHEMA_VERSION {
        return Err(CoreError::new(
            ErrorCode::Storage,
            format!("database schema {version} is newer than this version of Gravix supports"),
        ));
    }
    Ok(())
}

/// The state as stored in the `state` column (same spelling as the JSON).
fn state_str(s: DownloadState) -> &'static str {
    match s {
        DownloadState::Queued => "queued",
        DownloadState::Starting => "starting",
        DownloadState::Downloading => "downloading",
        DownloadState::Processing => "processing",
        DownloadState::Paused => "paused",
        DownloadState::Completed => "completed",
        DownloadState::Failed => "failed",
        DownloadState::Canceled => "canceled",
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    fn download(id: &str, created_at: i64, state: DownloadState) -> Download {
        Download::sample(id, created_at, state)
    }

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("gravix.db")).unwrap();
        (dir, store)
    }

    #[test]
    fn saved_download_reads_back_equal() {
        let (_dir, s) = store();
        let d = download("a", 1, DownloadState::Queued);
        s.save(&d).unwrap();

        assert_eq!(s.get("a").unwrap(), Some(d));
    }

    /// Rows saved before a field existed still load, with its default (no
    /// limit, certificates checked, no category, the stored folder kept, in no
    /// queue).
    #[rstest]
    #[case("speedLimit")]
    #[case("ignoreCertificateErrors")]
    #[case("category")]
    #[case("folderPending")]
    #[case("queue")]
    fn download_saved_without_a_later_field_loads_with_its_default(#[case] field: &str) {
        let (_dir, s) = store();
        let d = download("a", 1, DownloadState::Paused);
        s.save(&d).unwrap();
        let conn = s.conn().unwrap();
        conn.execute(
            "UPDATE downloads SET data = json_remove(data, '$.' || ?1)",
            [field],
        )
        .unwrap();
        drop(conn);

        assert_eq!(s.get("a").unwrap(), Some(d));
    }

    /// Settings saved before a field existed load with its default (XDM's
    /// 60 s timeout, sleep prevented).
    #[rstest]
    #[case("networkTimeout")]
    #[case("preventSleep")]
    fn settings_saved_without_a_later_field_load_with_its_default(#[case] field: &str) {
        let (_dir, s) = store();
        s.save_settings(&Settings::default()).unwrap();
        let conn = s.conn().unwrap();
        conn.execute(
            "UPDATE settings SET value = json_remove(value, '$.' || ?1)",
            [field],
        )
        .unwrap();
        drop(conn);

        assert_eq!(s.load_settings().unwrap(), Some(Settings::default()));
    }

    #[test]
    fn save_replaces_existing_row() {
        let (_dir, s) = store();
        s.save(&download("a", 1, DownloadState::Queued)).unwrap();

        s.save(&download("a", 1, DownloadState::Paused)).unwrap();

        assert_eq!(s.list().unwrap().len(), 1);
    }

    #[test]
    fn get_missing_is_none() {
        let (_dir, s) = store();

        assert_eq!(s.get("nope").unwrap(), None);
    }

    #[test]
    fn list_is_newest_first() {
        let (_dir, s) = store();
        s.save(&download("old", 1, DownloadState::Completed)).unwrap();
        s.save(&download("new", 2, DownloadState::Completed)).unwrap();

        let ids: Vec<String> = s.list().unwrap().into_iter().map(|d| d.id).collect();

        assert_eq!(ids, ["new", "old"]);
    }

    #[test]
    fn delete_removes_row() {
        let (_dir, s) = store();
        s.save(&download("a", 1, DownloadState::Completed)).unwrap();

        s.delete("a").unwrap();

        assert_eq!(s.get("a").unwrap(), None);
    }

    #[rstest]
    #[case(DownloadState::Queued, true)]
    #[case(DownloadState::Starting, true)]
    #[case(DownloadState::Downloading, true)]
    #[case(DownloadState::Processing, true)]
    #[case(DownloadState::Paused, false)]
    #[case(DownloadState::Completed, false)]
    #[case(DownloadState::Failed, false)]
    #[case(DownloadState::Canceled, false)]
    fn interrupted_lists_queued_and_active_rows(#[case] state: DownloadState, #[case] listed: bool) {
        let (_dir, s) = store();
        s.save(&download("a", 1, state)).unwrap();

        assert_eq!(s.interrupted().unwrap().len(), usize::from(listed));
    }

    #[test]
    fn interrupted_carries_recorded_pid() {
        let (_dir, s) = store();
        s.save(&download("a", 1, DownloadState::Downloading)).unwrap();
        s.set_pid("a", Some(4242)).unwrap();

        assert_eq!(s.interrupted().unwrap()[0].1, Some(4242));
    }

    #[test]
    fn state_column_matches_json_spelling() {
        for state in [
            DownloadState::Queued,
            DownloadState::Starting,
            DownloadState::Downloading,
            DownloadState::Processing,
            DownloadState::Paused,
            DownloadState::Completed,
            DownloadState::Failed,
            DownloadState::Canceled,
        ] {
            assert_eq!(
                serde_json::to_value(state).unwrap(),
                state_str(state),
                "{state:?}"
            );
        }
    }

    #[test]
    fn settings_round_trip() {
        let (_dir, s) = store();
        let settings = Settings {
            max_concurrent: 5,
            ..Settings::default()
        };
        s.save_settings(&settings).unwrap();

        assert_eq!(s.load_settings().unwrap(), Some(settings));
    }

    #[test]
    fn settings_missing_is_none() {
        let (_dir, s) = store();

        assert_eq!(s.load_settings().unwrap(), None);
    }

    #[test]
    fn journal_round_trip() {
        let (_dir, s) = store();
        s.save_journal("a", "{\"x\":1}").unwrap();

        assert_eq!(s.load_journal("a").unwrap().as_deref(), Some("{\"x\":1}"));
    }

    #[test]
    fn journal_save_replaces() {
        let (_dir, s) = store();
        s.save_journal("a", "1").unwrap();
        s.save_journal("a", "2").unwrap();

        assert_eq!(s.load_journal("a").unwrap().as_deref(), Some("2"));
    }

    #[test]
    fn journal_missing_is_none() {
        let (_dir, s) = store();

        assert_eq!(s.load_journal("a").unwrap(), None);
    }

    #[test]
    fn journal_delete_removes_it() {
        let (_dir, s) = store();
        s.save_journal("a", "1").unwrap();
        s.delete_journal("a").unwrap();

        assert_eq!(s.load_journal("a").unwrap(), None);
    }

    #[test]
    fn version_one_database_gains_the_journal_table() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gravix.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE downloads (id TEXT); CREATE TABLE settings (key TEXT); PRAGMA user_version = 1;",
        )
        .unwrap();
        drop(conn);

        let s = Store::open(&path).unwrap();

        assert!(s.save_journal("a", "1").is_ok());
    }

    #[test]
    fn reopening_keeps_data() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gravix.db");
        Store::open(&path)
            .unwrap()
            .save(&download("a", 1, DownloadState::Paused))
            .unwrap();

        let reopened = Store::open_read_only(&path).unwrap();

        assert_eq!(reopened.list().unwrap().len(), 1);
    }
}
