//! Forward-compatible SQLite WAL connection and `PRAGMA user_version` migration runner.

use opentunes_model::{AppError, AppResult, identity::SCHEMA_USER_VERSION};
use rusqlite::{Connection, params};
use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};
use tracing::{info, warn};

pub const CURRENT_SCHEMA_VERSION: u32 = SCHEMA_USER_VERSION;
pub const ROOT_PLAYLIST_ID: &str = "all-downloaded-songs";
pub const ROOT_PLAYLIST_TITLE: &str = "All Downloaded Songs";

/// Single versioned schema migration step.
#[derive(Debug, Clone, Copy)]
pub struct Migration {
    pub version: u32,
    pub name: &'static str,
    pub apply: fn(&Connection) -> AppResult<()>,
}

const BUILTIN_MIGRATIONS: &[Migration] = &[Migration {
    version: 1,
    name: "initial_v1_library_schema",
    apply: apply_v1_schema,
}];

fn map_sqlite_err(err: rusqlite::Error) -> AppError {
    AppError::Storage(err.to_string())
}

pub(crate) fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Opens a SQLite connection configured with WAL mode and foreign keys, running pending migrations.
pub fn open_wal_connection(db_path: &Path) -> AppResult<Connection> {
    if let Some(parent) = db_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    let conn = Connection::open(db_path).map_err(map_sqlite_err)?;
    configure_connection(&conn, true)?;
    run_migrations(&conn)?;
    Ok(conn)
}

/// Opens an in-memory SQLite connection with foreign keys enabled and schema migrated.
pub fn open_in_memory_connection() -> AppResult<Connection> {
    let conn = Connection::open_in_memory().map_err(map_sqlite_err)?;
    configure_connection(&conn, false)?;
    run_migrations(&conn)?;
    Ok(conn)
}

fn configure_connection(conn: &Connection, enable_wal: bool) -> AppResult<()> {
    conn.pragma_update(None, "foreign_keys", "ON")
        .map_err(map_sqlite_err)?;
    conn.pragma_update(None, "busy_timeout", 5000i64)
        .map_err(map_sqlite_err)?;
    // Cap SQLite page cache (~2 MiB) and use FILE temp_store + zero mmap to keep Working Set minimal.
    conn.pragma_update(None, "cache_size", -2000i64)
        .map_err(map_sqlite_err)?;
    conn.pragma_update(None, "mmap_size", 0i64)
        .map_err(map_sqlite_err)?;
    conn.pragma_update(None, "temp_store", "FILE")
        .map_err(map_sqlite_err)?;
    if enable_wal {
        let mode: String = conn
            .pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get(0))
            .map_err(map_sqlite_err)?;
        if !mode.eq_ignore_ascii_case("wal") {
            warn!(journal_mode = %mode, "SQLite did not enter WAL mode");
        }
        conn.pragma_update(None, "synchronous", "NORMAL")
            .map_err(map_sqlite_err)?;
    }
    Ok(())
}

/// Runs all built-in forward migrations up to [`CURRENT_SCHEMA_VERSION`].
pub fn run_migrations(conn: &Connection) -> AppResult<u32> {
    let version = run_migrations_with(conn, BUILTIN_MIGRATIONS)?;
    if version >= 1 && version <= CURRENT_SCHEMA_VERSION {
        ensure_v1_indexes(conn)?;
    }
    Ok(version)
}

fn ensure_v1_indexes(conn: &Connection) -> AppResult<()> {
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_playlist_tracks_order
            ON playlist_tracks(playlist_id, position);
         CREATE INDEX IF NOT EXISTS idx_playlist_tracks_track_id
            ON playlist_tracks(track_id);",
    )
    .map_err(map_sqlite_err)?;
    Ok(())
}

/// Runs the supplied migration slice against `conn` using `PRAGMA user_version`.
pub fn run_migrations_with(conn: &Connection, migrations: &[Migration]) -> AppResult<u32> {
    let mut current_version: u32 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(map_sqlite_err)?;

    let max_known = migrations
        .iter()
        .map(|m| m.version)
        .max()
        .unwrap_or(CURRENT_SCHEMA_VERSION);

    if current_version > max_known {
        warn!(
            current_version,
            max_known,
            "Database user_version is newer than known migrations; preserving existing schema"
        );
        return Ok(current_version);
    }

    let mut pending: Vec<Migration> = migrations
        .iter()
        .copied()
        .filter(|m| m.version > current_version)
        .collect();
    pending.sort_by_key(|m| m.version);

    for migration in pending {
        let tx = conn.unchecked_transaction().map_err(map_sqlite_err)?;
        (migration.apply)(&tx)?;
        tx.pragma_update(None, "user_version", migration.version)
            .map_err(map_sqlite_err)?;
        let now_ms = now_epoch_ms();
        tx.execute(
            "INSERT INTO schema_meta (key, value, updated_at_ms)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at_ms = excluded.updated_at_ms",
            params!["schema_version", migration.version.to_string(), now_ms],
        )
        .map_err(map_sqlite_err)?;
        tx.execute(
            "INSERT INTO schema_meta (key, value, updated_at_ms)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at_ms = excluded.updated_at_ms",
            params![format!("migration_{}", migration.version), migration.name, now_ms],
        )
        .map_err(map_sqlite_err)?;
        tx.commit().map_err(map_sqlite_err)?;
        current_version = migration.version;
        info!(
            version = migration.version,
            name = migration.name,
            "Applied SQLite library schema migration"
        );
    }

    Ok(current_version)
}

fn apply_v1_schema(conn: &Connection) -> AppResult<()> {
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS tracks (
            id TEXT PRIMARY KEY,
            canonical_key TEXT NOT NULL UNIQUE,
            signature_key TEXT NOT NULL,
            title TEXT NOT NULL,
            artists_json TEXT NOT NULL,
            album TEXT NOT NULL DEFAULT 'Unknown Album',
            album_artist TEXT NOT NULL DEFAULT '',
            duration_seconds REAL NOT NULL DEFAULT 0.0,
            track_number INTEGER NOT NULL DEFAULT 1,
            total_tracks INTEGER NOT NULL DEFAULT 1,
            disc_number INTEGER NOT NULL DEFAULT 1,
            release_year TEXT,
            isrc TEXT,
            genre TEXT,
            cover_url TEXT,
            lyrics TEXT,
            source_url TEXT,
            source_id TEXT,
            source_provider TEXT NOT NULL DEFAULT 'catalog',
            stream_id TEXT,
            local_path TEXT UNIQUE,
            lrc_path TEXT,
            file_mtime_ns INTEGER,
            file_size INTEGER,
            created_at_ms INTEGER NOT NULL,
            updated_at_ms INTEGER NOT NULL
        );

        CREATE INDEX IF NOT EXISTS idx_tracks_signature_key ON tracks(signature_key);
        CREATE INDEX IF NOT EXISTS idx_tracks_source_url ON tracks(source_url);
        CREATE INDEX IF NOT EXISTS idx_tracks_stream_id ON tracks(stream_id);
        CREATE INDEX IF NOT EXISTS idx_tracks_source_id ON tracks(source_provider, source_id);

        CREATE TABLE IF NOT EXISTS playlists (
            id TEXT PRIMARY KEY,
            title TEXT NOT NULL,
            is_user_created INTEGER NOT NULL DEFAULT 1,
            is_root INTEGER NOT NULL DEFAULT 0,
            source_url TEXT,
            source_type TEXT NOT NULL DEFAULT 'playlist',
            created_at_ms INTEGER NOT NULL,
            updated_at_ms INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS playlist_tracks (
            playlist_id TEXT NOT NULL REFERENCES playlists(id) ON DELETE CASCADE,
            track_id TEXT NOT NULL REFERENCES tracks(id) ON DELETE CASCADE,
            position INTEGER NOT NULL,
            added_at_ms INTEGER NOT NULL,
            PRIMARY KEY (playlist_id, track_id)
        );

        CREATE INDEX IF NOT EXISTS idx_playlist_tracks_order
            ON playlist_tracks(playlist_id, position);
        CREATE INDEX IF NOT EXISTS idx_playlist_tracks_track_id
            ON playlist_tracks(track_id);

        CREATE TABLE IF NOT EXISTS playlist_exclusions (
            playlist_id TEXT NOT NULL REFERENCES playlists(id) ON DELETE CASCADE,
            track_key TEXT NOT NULL,
            excluded_at_ms INTEGER NOT NULL,
            PRIMARY KEY (playlist_id, track_key)
        );

        CREATE TABLE IF NOT EXISTS play_stats (
            track_id TEXT PRIMARY KEY REFERENCES tracks(id) ON DELETE CASCADE,
            repeat_count INTEGER NOT NULL DEFAULT 0,
            last_played_ms INTEGER NOT NULL,
            updated_at_ms INTEGER NOT NULL
        );

        CREATE INDEX IF NOT EXISTS idx_play_stats_rank
            ON play_stats(repeat_count DESC, last_played_ms DESC);

        CREATE TABLE IF NOT EXISTS recent_playlists (
            playlist_id TEXT PRIMARY KEY REFERENCES playlists(id) ON DELETE CASCADE,
            last_played_ms INTEGER NOT NULL,
            play_count INTEGER NOT NULL DEFAULT 1
        );

        CREATE INDEX IF NOT EXISTS idx_recent_playlists_played
            ON recent_playlists(last_played_ms DESC);

        CREATE TABLE IF NOT EXISTS app_settings (
            key TEXT PRIMARY KEY,
            value_json TEXT NOT NULL,
            updated_at_ms INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS schema_meta (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL,
            updated_at_ms INTEGER NOT NULL
        );
        "#,
    )
    .map_err(map_sqlite_err)?;

    let now_ms = now_epoch_ms();
    conn.execute(
        "INSERT OR IGNORE INTO playlists (id, title, is_user_created, is_root, source_type, created_at_ms, updated_at_ms)
         VALUES (?1, ?2, 0, 1, 'library', ?3, ?3)",
        params![ROOT_PLAYLIST_ID, ROOT_PLAYLIST_TITLE, now_ms],
    )
    .map_err(map_sqlite_err)?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use uuid::Uuid;

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(prefix: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("opentunes-{prefix}-{}", Uuid::new_v4()));
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn opens_wal_db_with_foreign_keys_and_creates_all_v1_tables() {
        let dir = TempDirGuard::new("mig-v1");
        let db_path = dir.0.join("nested").join("library.db");
        let conn = open_wal_connection(&db_path).expect("open wal connection");

        let journal_mode: String = conn
            .pragma_query_value(None, "journal_mode", |r| r.get(0))
            .expect("journal_mode");
        assert_eq!(journal_mode.to_ascii_lowercase(), "wal");

        let fk_enabled: i64 = conn
            .pragma_query_value(None, "foreign_keys", |r| r.get(0))
            .expect("foreign_keys");
        assert_eq!(fk_enabled, 1);

        let user_version: u32 = conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .expect("user_version");
        assert_eq!(user_version, CURRENT_SCHEMA_VERSION);

        for table in [
            "tracks",
            "playlists",
            "playlist_tracks",
            "playlist_exclusions",
            "play_stats",
            "recent_playlists",
            "app_settings",
            "schema_meta",
        ] {
            let exists: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
                    [table],
                    |r| r.get(0),
                )
                .expect("table lookup");
            assert_eq!(exists, 1, "missing expected table `{table}`");
        }

        let idx_exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = 'idx_playlist_tracks_track_id'",
                [],
                |r| r.get(0),
            )
            .expect("index lookup");
        assert_eq!(idx_exists, 1, "missing idx_playlist_tracks_track_id");
    }

    #[test]
    fn reopening_v1_db_preserves_existing_data_and_forward_migration_preserves_v1_rows() {
        let dir = TempDirGuard::new("mig-preserve");
        let db_path = dir.0.join("library.db");

        {
            let conn = open_wal_connection(&db_path).expect("initial open");
            conn.execute(
                "INSERT INTO tracks (id, canonical_key, signature_key, title, artists_json, created_at_ms, updated_at_ms)
                 VALUES ('t1', 'url:https://catalog.example.org/1', 'song::artist', 'Song', '[\"Artist\"]', 100, 100)",
                [],
            )
            .expect("insert v1 track");
            conn.execute(
                "INSERT INTO playlists (id, title, is_user_created, is_root, created_at_ms, updated_at_ms)
                 VALUES ('p1', 'Roadtrip', 1, 0, 100, 100)",
                [],
            )
            .expect("insert v1 playlist");
            conn.execute(
                "INSERT INTO playlist_tracks (playlist_id, track_id, position, added_at_ms)
                 VALUES ('p1', 't1', 0, 100)",
                [],
            )
            .expect("insert v1 playlist_track");
            conn.execute(
                "INSERT INTO play_stats (track_id, repeat_count, last_played_ms, updated_at_ms)
                 VALUES ('t1', 4, 200, 200)",
                [],
            )
            .expect("insert v1 stats");
            conn.execute(
                "INSERT INTO app_settings (key, value_json, updated_at_ms)
                 VALUES ('config', '{\"saveLrc\":true}', 100)",
                [],
            )
            .expect("insert v1 setting");
        }

        // Re-opening at v1 preserves everything
        let conn = open_wal_connection(&db_path).expect("reopen v1");
        let track_title: String = conn
            .query_row("SELECT title FROM tracks WHERE id = 't1'", [], |r| r.get(0))
            .expect("read v1 track");
        assert_eq!(track_title, "Song");

        // Simulated v1 -> v2 upgrade preserves all v1 rows
        fn apply_v2(c: &Connection) -> AppResult<()> {
            c.execute_batch("ALTER TABLE playlists ADD COLUMN notes TEXT NOT NULL DEFAULT '';")
                .map_err(|e| AppError::Storage(e.to_string()))?;
            Ok(())
        }
        let v2_migrations = [Migration {
            version: 2,
            name: "add_playlist_notes",
            apply: apply_v2,
        }];
        let version_after = run_migrations_with(&conn, &v2_migrations).expect("run v2 migration");
        assert_eq!(version_after, 2);

        let user_version: u32 = conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .expect("user_version");
        assert_eq!(user_version, 2);

        let repeat_count: u32 = conn
            .query_row(
                "SELECT repeat_count FROM play_stats WHERE track_id = 't1'",
                [],
                |r| r.get(0),
            )
            .expect("preserved play_stats");
        assert_eq!(repeat_count, 4);

        let playlist_title: String = conn
            .query_row("SELECT title FROM playlists WHERE id = 'p1'", [], |r| {
                r.get(0)
            })
            .expect("preserved playlist");
        assert_eq!(playlist_title, "Roadtrip");
    }

    #[test]
    fn future_schema_version_is_preserved_without_error() {
        let conn = open_in_memory_connection().expect("open in-memory");
        conn.pragma_update(None, "user_version", 99u32)
            .expect("set future version");
        let version = run_migrations(&conn).expect("forward-compatible check");
        assert_eq!(version, 99);
    }

    #[test]
    fn reopening_legacy_v1_db_backfills_missing_playlist_track_id_index() {
        let dir = TempDirGuard::new("mig-backfill-idx");
        let db_path = dir.0.join("library.db");
        {
            let conn = open_wal_connection(&db_path).expect("initial open");
            conn.execute("DROP INDEX IF EXISTS idx_playlist_tracks_track_id", [])
                .expect("drop index to simulate earlier v1 db");
        }

        let reopened = open_wal_connection(&db_path).expect("reopen v1 db");
        let idx_exists: i64 = reopened
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = 'idx_playlist_tracks_track_id'",
                [],
                |r| r.get(0),
            )
            .expect("index lookup");
        assert_eq!(idx_exists, 1);
    }
}
