//! SQLite WAL-backed library store for config, tracks, playlists, safe deletion, and snapshots.

use crate::migrations::{now_epoch_ms, open_wal_connection, ROOT_PLAYLIST_ID, ROOT_PLAYLIST_TITLE};
use crate::scanner::{LibraryScanner, ScanReport};
use crate::speed_dial::SpeedDialPlanner;
use crate::stats::query_most_repeated;
use opentunes_model::{
    AppError, AppResult, AudioFormat, DownloadOptions, LibrarySnapshot, PlaylistDeletionPlan,
    PlaylistInfo, PlaylistRecord, TrackMetadata,
};
use parking_lot::{Mutex, RwLock};
use rusqlite::{params, Connection, OptionalExtension, Row};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use thiserror::Error;
use tracing::{debug, warn};
use uuid::Uuid;

pub use crate::migrations::{
    ROOT_PLAYLIST_ID as ALL_DOWNLOADED_PLAYLIST_ID,
    ROOT_PLAYLIST_TITLE as ALL_DOWNLOADED_PLAYLIST_TITLE,
};

pub(crate) const TRACK_SELECT_COLS: &str = "
    t.id, t.title, t.artists_json, t.album, t.album_artist, t.duration_seconds,
    t.track_number, t.total_tracks, t.disc_number, t.release_year, t.isrc, t.genre,
    t.cover_url, t.lyrics, t.source_url, t.source_id, t.source_provider, t.stream_id,
    t.local_path, t.lrc_path, t.file_mtime_ns, t.file_size
";

const DELETABLE_MEDIA_EXTENSIONS: &[&str] = &[
    "mp3", "flac", "m4a", "ogg", "opus", "wav", "aac", "webm", "lrc", "part",
];

#[derive(Debug, Error)]
pub(crate) enum LibraryDbError {
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("serialization error: {0}")]
    Json(#[from] serde_json::Error),
}

impl From<LibraryDbError> for AppError {
    fn from(err: LibraryDbError) -> Self {
        AppError::Storage(err.to_string())
    }
}

/// Filesystem locations used by the OpenTunes desktop library.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryPaths {
    pub data_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub output_dir: PathBuf,
    pub db_path: PathBuf,
}

impl LibraryPaths {
    /// Resolves OS-standard user paths via `dirs`.
    pub fn default_paths() -> Self {
        let data_dir = dirs::data_local_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("OpenTunes");
        let cache_dir = dirs::cache_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("OpenTunes");
        let output_dir = dirs::audio_dir()
            .or_else(|| dirs::home_dir().map(|h| h.join("Music")))
            .unwrap_or_else(|| PathBuf::from("."))
            .join("OpenTunes");
        let db_path = data_dir.join("library.db");
        Self {
            data_dir,
            cache_dir,
            output_dir,
            db_path,
        }
    }

    /// Creates isolated paths rooted inside `base` (ideal for tests and portable mode).
    pub fn with_base_dir(base: impl AsRef<Path>) -> Self {
        let base = base.as_ref();
        let data_dir = base.join("data");
        let cache_dir = base.join("cache");
        let output_dir = base.join("music");
        let db_path = data_dir.join("library.db");
        Self {
            data_dir,
            cache_dir,
            output_dir,
            db_path,
        }
    }

    pub fn covers_dir(&self) -> PathBuf {
        self.cache_dir.join("covers")
    }

    /// Canonical per-track thumbnail cache directory (`%LOCALAPPDATA%/OpenTunes/cache/artwork`).
    pub fn artwork_cache_dir(&self) -> PathBuf {
        self.cache_dir.join("artwork")
    }
}

/// Persistent application and download configuration (no appearance toggle bloat).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AppConfig {
    #[serde(default)]
    pub format: AudioFormat,
    #[serde(default = "default_bitrate")]
    pub bitrate: String,
    #[serde(default)]
    pub output_dir: String,
    #[serde(default = "default_true")]
    pub sequential_naming: bool,
    #[serde(default = "default_true")]
    pub fetch_lyrics: bool,
    #[serde(default = "default_true")]
    pub save_lrc: bool,
    #[serde(default = "default_true")]
    pub embed_cover: bool,
    #[serde(default)]
    pub overwrite: bool,
    #[serde(default = "default_concurrency")]
    pub concurrent_downloads: u8,
    #[serde(default = "default_quality")]
    pub audio_quality: String,
    #[serde(default)]
    pub rate_limit_delay_ms: u64,
}

fn default_bitrate() -> String {
    "320k".to_string()
}

fn default_true() -> bool {
    true
}

fn default_concurrency() -> u8 {
    3
}

fn default_quality() -> String {
    "high".to_string()
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            format: AudioFormat::Mp3,
            bitrate: default_bitrate(),
            output_dir: String::new(),
            sequential_naming: true,
            fetch_lyrics: true,
            save_lrc: true,
            embed_cover: true,
            overwrite: false,
            concurrent_downloads: 3,
            audio_quality: default_quality(),
            rate_limit_delay_ms: 0,
        }
    }
}

impl AppConfig {
    pub fn normalized(mut self) -> Self {
        self.concurrent_downloads = self.concurrent_downloads.clamp(1, 5);
        self.bitrate = match self.bitrate.trim().to_ascii_lowercase().as_str() {
            "128" | "128k" => "128k".to_string(),
            "192" | "192k" => "192k".to_string(),
            "256" | "256k" => "256k".to_string(),
            _ => "320k".to_string(),
        };
        self.audio_quality = self.audio_quality.trim().to_string();
        if self.audio_quality.is_empty() {
            self.audio_quality = default_quality();
        }
        self.output_dir = self.output_dir.trim().to_string();
        self
    }

    pub fn effective_bitrate_label(&self) -> &str {
        if self.format.uses_selectable_bitrate() {
            &self.bitrate
        } else {
            self.format.default_bitrate()
        }
    }

    pub fn to_download_options(&self) -> DownloadOptions {
        DownloadOptions {
            format: self.format,
            bitrate: self.bitrate.clone(),
            output_dir: self.output_dir.clone(),
            sequential_naming: self.sequential_naming,
            fetch_lyrics: self.fetch_lyrics,
            save_lrc: self.save_lrc,
            embed_cover: self.embed_cover,
            overwrite: self.overwrite,
            concurrent_downloads: self.concurrent_downloads.clamp(1, 5),
            audio_quality: self.audio_quality.clone(),
            rate_limit_delay_ms: self.rate_limit_delay_ms,
        }
    }

    pub fn from_download_options(opts: &DownloadOptions) -> Self {
        Self {
            format: opts.format,
            bitrate: opts.bitrate.clone(),
            output_dir: opts.output_dir.clone(),
            sequential_naming: opts.sequential_naming,
            fetch_lyrics: opts.fetch_lyrics,
            save_lrc: opts.save_lrc,
            embed_cover: opts.embed_cover,
            overwrite: opts.overwrite,
            concurrent_downloads: opts.concurrent_downloads.clamp(1, 5),
            audio_quality: opts.audio_quality.clone(),
            rate_limit_delay_ms: opts.rate_limit_delay_ms,
        }
        .normalized()
    }
}

/// Plan returned when adding a track to selected playlists and/or downloading it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AddAndDownloadPlan {
    pub track: TrackMetadata,
    pub target_playlist_ids: Vec<String>,
    pub uses_root_fallback: bool,
    pub fallback_label: String,
    pub already_downloaded: bool,
    pub local_match: Option<TrackMetadata>,
}

/// Atomic result returned by [`LibraryStore::delete_track_guarded`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DeleteTrackReport {
    pub track: TrackMetadata,
    pub deleted_from_library: bool,
    pub removed_from_playlist_id: Option<String>,
    pub shared_elsewhere: bool,
    pub updated_playlist_tracks: Option<Vec<TrackMetadata>>,
}

/// Cached file stamp used by [`LibraryScanner`] to skip unchanged audio files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CachedFileStamp {
    pub track_id: String,
    pub mtime_ns: Option<i64>,
    pub file_size: Option<i64>,
    pub lrc_path: Option<String>,
    pub cover_url: Option<String>,
}

/// Thread-safe handle to the SQLite WAL library store.
#[derive(Clone)]
pub struct LibraryStore {
    conn: Arc<Mutex<Connection>>,
    paths: LibraryPaths,
    allowed_roots: Arc<RwLock<Vec<PathBuf>>>,
}

impl LibraryStore {
    pub fn open(paths: LibraryPaths) -> AppResult<Self> {
        fs::create_dir_all(&paths.data_dir)?;
        fs::create_dir_all(paths.covers_dir())?;
        fs::create_dir_all(paths.artwork_cache_dir())?;
        let conn = open_wal_connection(&paths.db_path)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            paths,
            allowed_roots: Arc::new(RwLock::new(Vec::new())),
        })
    }

    /// Configures strict canonical directory confinement for filesystem deletion.
    ///
    /// When non-empty, `delete_files_safely` refuses any file whose canonical parent falls
    /// outside these directories. When empty, relative `..` escapes, symlinks, non-regular
    /// files, and disallowed extensions are still rejected.
    pub fn set_allowed_roots(&self, roots: Vec<PathBuf>) {
        let mut normalized = Vec::new();
        for root in roots {
            if let Some(canon) = normalize_allowed_root(&root) {
                if !normalized.contains(&canon) {
                    normalized.push(canon);
                }
            }
        }
        *self.allowed_roots.write() = normalized;
    }

    /// Adds a single canonical directory root to the deletion confinement allowlist.
    pub fn add_allowed_root(&self, root: impl AsRef<Path>) {
        if let Some(canon) = normalize_allowed_root(root.as_ref()) {
            let mut guard = self.allowed_roots.write();
            if !guard.contains(&canon) {
                guard.push(canon);
            }
        }
    }

    /// Returns the currently configured canonical deletion roots.
    pub fn allowed_roots(&self) -> Vec<PathBuf> {
        self.allowed_roots.read().clone()
    }

    pub fn open_at_db(
        db_path: impl AsRef<Path>,
        cache_dir: impl AsRef<Path>,
        output_dir: impl AsRef<Path>,
    ) -> AppResult<Self> {
        let db_path = db_path.as_ref().to_path_buf();
        let data_dir = db_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        Self::open(LibraryPaths {
            data_dir,
            cache_dir: cache_dir.as_ref().to_path_buf(),
            output_dir: output_dir.as_ref().to_path_buf(),
            db_path,
        })
    }

    pub fn paths(&self) -> &LibraryPaths {
        &self.paths
    }

    /// Flushes SQLite WAL frames cleanly back into the main DB file before updater restarts.
    pub fn checkpoint_wal(&self) -> AppResult<()> {
        let conn = self.conn.lock();
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .map_err(LibraryDbError::from)?;
        Ok(())
    }

    pub(crate) fn conn(&self) -> &Arc<Mutex<Connection>> {
        &self.conn
    }

    /// Loads persisted [`AppConfig`], defaulting `save_lrc: true` and `concurrent_downloads: 3` (clamped 1..=5).
    pub fn load_config(&self) -> AppResult<AppConfig> {
        let conn = self.conn.lock();
        let raw: Option<String> = conn
            .query_row(
                "SELECT value_json FROM app_settings WHERE key = 'config'",
                [],
                |row| row.get(0),
            )
            .optional()
            .map_err(LibraryDbError::from)?;

        let mut cfg = match raw {
            Some(json) => serde_json::from_str::<AppConfig>(&json)
                .map_err(LibraryDbError::from)?
                .normalized(),
            None => AppConfig::default().normalized(),
        };

        if cfg.output_dir.is_empty() {
            cfg.output_dir = self.paths.output_dir.to_string_lossy().to_string();
        }
        Ok(cfg)
    }

    /// Normalizes and persists [`AppConfig`] to SQLite.
    pub fn save_config(&self, config: &AppConfig) -> AppResult<AppConfig> {
        let mut normalized = config.clone().normalized();
        if normalized.output_dir.is_empty() {
            normalized.output_dir = self.paths.output_dir.to_string_lossy().to_string();
        }
        let json = serde_json::to_string(&normalized).map_err(LibraryDbError::from)?;
        let now_ms = now_epoch_ms();
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO app_settings (key, value_json, updated_at_ms)
             VALUES ('config', ?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json, updated_at_ms = excluded.updated_at_ms",
            params![json, now_ms],
        )
        .map_err(LibraryDbError::from)?;
        Ok(normalized)
    }

    /// Inserts or updates a track record, seamlessly upgrading streamed entries when local files arrive.
    pub fn upsert_track(&self, track: &TrackMetadata) -> AppResult<TrackMetadata> {
        let conn = self.conn.lock();
        let tx = conn.unchecked_transaction().map_err(LibraryDbError::from)?;
        let saved = upsert_track_conn(&tx, track, None, None, false)?;
        tx.commit().map_err(LibraryDbError::from)?;
        Ok(saved)
    }

    pub(crate) fn upsert_scanned_track(
        &self,
        track: &TrackMetadata,
        mtime_ns: Option<i64>,
        file_size: Option<i64>,
    ) -> AppResult<TrackMetadata> {
        let conn = self.conn.lock();
        let tx = conn.unchecked_transaction().map_err(LibraryDbError::from)?;
        let saved = upsert_track_conn(&tx, track, mtime_ns, file_size, true)?;
        tx.commit().map_err(LibraryDbError::from)?;
        Ok(saved)
    }

    pub(crate) fn list_scanned_stamps(&self) -> AppResult<HashMap<String, CachedFileStamp>> {
        let conn = self.conn.lock();
        let mut stmt = conn
            .prepare(
                "SELECT id, local_path, file_mtime_ns, file_size, lrc_path, cover_url
                 FROM tracks
                 WHERE local_path IS NOT NULL AND TRIM(local_path) != ''",
            )
            .map_err(LibraryDbError::from)?;
        let rows = stmt
            .query_map([], |row| {
                let id: String = row.get(0)?;
                let local_path: String = row.get(1)?;
                let mtime_ns: Option<i64> = row.get(2)?;
                let file_size: Option<i64> = row.get(3)?;
                let lrc_path: Option<String> = row.get(4)?;
                let cover_url: Option<String> = row.get(5)?;
                Ok((
                    local_path,
                    CachedFileStamp {
                        track_id: id,
                        mtime_ns,
                        file_size,
                        lrc_path,
                        cover_url,
                    },
                ))
            })
            .map_err(LibraryDbError::from)?;

        let mut map = HashMap::new();
        for row in rows {
            let (path, stamp) = row.map_err(LibraryDbError::from)?;
            map.insert(path, stamp);
        }
        Ok(map)
    }

    pub(crate) fn update_lrc_path_for_track(
        &self,
        track_id: &str,
        lrc_path: Option<&str>,
    ) -> AppResult<()> {
        let conn = self.conn.lock();
        let now_ms = now_epoch_ms();
        conn.execute(
            "UPDATE tracks SET lrc_path = ?1, updated_at_ms = ?2 WHERE id = ?3",
            params![lrc_path, now_ms, track_id],
        )
        .map_err(LibraryDbError::from)?;
        Ok(())
    }

    /// Updates a track's persisted remote cover URL in SQLite when self-healing an expired URL.
    pub fn update_track_cover_url(
        &self,
        track_id: &str,
        cover_url: &str,
    ) -> AppResult<()> {
        let trimmed = cover_url.trim();
        if trimmed.is_empty() {
            return Ok(());
        }
        let conn = self.conn.lock();
        let now_ms = now_epoch_ms();
        conn.execute(
            "UPDATE tracks SET cover_url = ?1, updated_at_ms = ?2 WHERE id = ?3",
            params![trimmed, now_ms, track_id],
        )
        .map_err(LibraryDbError::from)?;
        Ok(())
    }

    pub(crate) fn ensure_folder_playlist_association(
        &self,
        folder_title: &str,
        track: &TrackMetadata,
    ) -> AppResult<()> {
        let title = folder_title.trim();
        if title.is_empty() || title.eq_ignore_ascii_case(ROOT_PLAYLIST_TITLE) {
            return Ok(());
        }

        let conn = self.conn.lock();
        let tx = conn.unchecked_transaction().map_err(LibraryDbError::from)?;
        let now_ms = now_epoch_ms();

        let existing_pid: Option<String> = tx
            .query_row(
                "SELECT id FROM playlists WHERE is_root = 0 AND LOWER(TRIM(title)) = LOWER(?1) LIMIT 1",
                [title],
                |row| row.get(0),
            )
            .optional()
            .map_err(LibraryDbError::from)?;

        let pid = match existing_pid {
            Some(id) => id,
            None => {
                let id = Uuid::new_v4().to_string();
                tx.execute(
                    "INSERT INTO playlists (id, title, is_user_created, is_root, source_type, created_at_ms, updated_at_ms)
                     VALUES (?1, ?2, 0, 0, 'folder', ?3, ?3)",
                    params![id, title, now_ms],
                )
                .map_err(LibraryDbError::from)?;
                id
            }
        };

        let canonical = track.canonical_key();
        let excluded: bool = tx
            .query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM playlist_exclusions
                    WHERE playlist_id = ?1 AND (track_key = ?2 OR track_key = ?3)
                )",
                params![pid, track.id, canonical],
                |row| row.get(0),
            )
            .map_err(LibraryDbError::from)?;
        if excluded {
            tx.commit().map_err(LibraryDbError::from)?;
            return Ok(());
        }

        let already_present: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM playlist_tracks WHERE playlist_id = ?1 AND track_id = ?2)",
                params![pid, track.id],
                |row| row.get(0),
            )
            .map_err(LibraryDbError::from)?;
        if !already_present {
            let next_pos: i64 = tx
                .query_row(
                    "SELECT COALESCE(MAX(position), -1) + 1 FROM playlist_tracks WHERE playlist_id = ?1",
                    [&pid],
                    |row| row.get(0),
                )
                .map_err(LibraryDbError::from)?;
            tx.execute(
                "INSERT INTO playlist_tracks (playlist_id, track_id, position, added_at_ms)
                 VALUES (?1, ?2, ?3, ?4)",
                params![pid, track.id, next_pos, now_ms],
            )
            .map_err(LibraryDbError::from)?;
            tx.execute(
                "UPDATE playlists SET updated_at_ms = ?1 WHERE id = ?2",
                params![now_ms, pid],
            )
            .map_err(LibraryDbError::from)?;
        }

        tx.commit().map_err(LibraryDbError::from)?;
        Ok(())
    }

    pub(crate) fn prune_missing_scanned_files(
        &self,
        dir: &Path,
        present_paths: &HashSet<String>,
    ) -> AppResult<usize> {
        let dir_prefix = dir.to_string_lossy().to_string();
        let conn = self.conn.lock();
        let tx = conn.unchecked_transaction().map_err(LibraryDbError::from)?;

        let mut stmt = tx
            .prepare(
                "SELECT id, local_path FROM tracks
                 WHERE local_path IS NOT NULL AND TRIM(local_path) != ''",
            )
            .map_err(LibraryDbError::from)?;
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(LibraryDbError::from)?;

        let mut missing_ids = Vec::new();
        for item in rows {
            let (id, local_path) = item.map_err(LibraryDbError::from)?;
            let under_dir = Path::new(&local_path).starts_with(dir)
                || local_path.starts_with(&dir_prefix);
            if under_dir && !present_paths.contains(&local_path) {
                missing_ids.push(id);
            }
        }
        drop(stmt);

        let mut affected_folder_playlists = HashSet::new();
        let mut pruned = 0usize;
        for id in missing_ids {
            let mut folder_stmt = tx
                .prepare(
                    "SELECT pt.playlist_id FROM playlist_tracks pt
                     JOIN playlists p ON p.id = pt.playlist_id
                     WHERE pt.track_id = ?1 AND p.source_type = 'folder' AND p.is_root = 0",
                )
                .map_err(LibraryDbError::from)?;
            let folder_pids: Vec<String> = folder_stmt
                .query_map([&id], |row| row.get(0))
                .map_err(LibraryDbError::from)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(LibraryDbError::from)?;
            drop(folder_stmt);

            for pid in folder_pids {
                tx.execute(
                    "DELETE FROM playlist_tracks WHERE playlist_id = ?1 AND track_id = ?2",
                    params![pid, id],
                )
                .map_err(LibraryDbError::from)?;
                affected_folder_playlists.insert(pid);
            }

            let in_playlist: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM playlist_tracks WHERE track_id = ?1)",
                    [&id],
                    |row| row.get(0),
                )
                .map_err(LibraryDbError::from)?;
            let has_remote: bool = tx
                .query_row(
                    "SELECT (source_url IS NOT NULL OR stream_id IS NOT NULL OR source_id IS NOT NULL)
                     FROM tracks WHERE id = ?1",
                    [&id],
                    |row| row.get(0),
                )
                .map_err(LibraryDbError::from)?;

            if in_playlist || has_remote {
                tx.execute(
                    "UPDATE tracks
                     SET local_path = NULL, lrc_path = NULL, file_mtime_ns = NULL, file_size = NULL, updated_at_ms = ?1
                     WHERE id = ?2",
                    params![now_epoch_ms(), id],
                )
                .map_err(LibraryDbError::from)?;
            } else {
                tx.execute("DELETE FROM tracks WHERE id = ?1", [&id])
                    .map_err(LibraryDbError::from)?;
            }
            pruned += 1;
        }

        for pid in affected_folder_playlists {
            let remaining: i64 = tx
                .query_row(
                    "SELECT COUNT(*) FROM playlist_tracks WHERE playlist_id = ?1",
                    [&pid],
                    |row| row.get(0),
                )
                .map_err(LibraryDbError::from)?;
            if remaining == 0 {
                tx.execute("DELETE FROM recent_playlists WHERE playlist_id = ?1", [&pid])
                    .map_err(LibraryDbError::from)?;
                tx.execute(
                    "DELETE FROM playlists WHERE id = ?1 AND source_type = 'folder' AND is_root = 0",
                    [&pid],
                )
                .map_err(LibraryDbError::from)?;
            } else {
                recompact_playlist_positions_conn(&tx, &pid)?;
            }
        }

        tx.commit().map_err(LibraryDbError::from)?;
        Ok(pruned)
    }

    pub fn get_track(&self, track_id: &str) -> AppResult<Option<TrackMetadata>> {
        let conn = self.conn.lock();
        get_track_conn(&conn, track_id)
    }

    /// Resolves an offline downloaded track matching `track` by `source_url`, `stream_id`, `source_id`, or `signature_key`.
    pub fn find_local_match(&self, track: &TrackMetadata) -> AppResult<Option<TrackMetadata>> {
        let conn = self.conn.lock();
        find_local_match_conn(&conn, track)
    }

    pub fn list_downloaded_tracks(&self) -> AppResult<Vec<TrackMetadata>> {
        let conn = self.conn.lock();
        list_downloaded_tracks_conn(&conn)
    }

    /// Creates a user playlist after validating against empty, reserved, and case-insensitive duplicate titles.
    pub fn create_playlist(&self, title: &str) -> AppResult<PlaylistRecord> {
        let clean_title = validate_playlist_title(title)?;
        let conn = self.conn.lock();
        ensure_unique_playlist_title(&conn, clean_title, None)?;

        let id = Uuid::new_v4().to_string();
        let now_ms = now_epoch_ms();
        conn.execute(
            "INSERT INTO playlists (id, title, is_user_created, is_root, source_type, created_at_ms, updated_at_ms)
             VALUES (?1, ?2, 1, 0, 'playlist', ?3, ?3)",
            params![id, clean_title, now_ms],
        )
        .map_err(LibraryDbError::from)?;

        get_playlist_conn(&conn, &id)?
            .ok_or_else(|| AppError::Storage("failed to load newly created playlist".into()))
    }

    /// Renames an existing non-root playlist with duplicate & empty-name validation.
    pub fn rename_playlist(&self, playlist_id: &str, new_title: &str) -> AppResult<PlaylistRecord> {
        if playlist_id == ROOT_PLAYLIST_ID {
            return Err(AppError::Validation(
                "Root library playlist cannot be renamed".into(),
            ));
        }
        let clean_title = validate_playlist_title(new_title)?;
        let conn = self.conn.lock();
        let exists = playlist_exists_conn(&conn, playlist_id)?;
        if !exists {
            return Err(AppError::NotFound(format!(
                "Playlist '{playlist_id}' not found"
            )));
        }
        ensure_unique_playlist_title(&conn, clean_title, Some(playlist_id))?;

        let now_ms = now_epoch_ms();
        conn.execute(
            "UPDATE playlists SET title = ?1, updated_at_ms = ?2 WHERE id = ?3 AND is_root = 0",
            params![clean_title, now_ms, playlist_id],
        )
        .map_err(LibraryDbError::from)?;

        get_playlist_conn(&conn, playlist_id)?
            .ok_or_else(|| AppError::NotFound(format!("Playlist '{playlist_id}' not found")))
    }

    pub fn get_playlist(&self, playlist_id: &str) -> AppResult<Option<PlaylistRecord>> {
        let conn = self.conn.lock();
        get_playlist_conn(&conn, playlist_id)
    }

    pub fn list_playlists(&self) -> AppResult<Vec<PlaylistRecord>> {
        let conn = self.conn.lock();
        list_playlists_conn(&conn)
    }

    /// Imports or syncs an external playlist (`PlaylistInfo`), matching offline tracks and respecting `playlist_exclusions`.
    pub fn import_playlist(&self, info: &PlaylistInfo) -> AppResult<PlaylistRecord> {
        let base_title = info.title.trim();
        let clean_title = if base_title.is_empty() {
            "Imported Playlist".to_string()
        } else if base_title.eq_ignore_ascii_case(ROOT_PLAYLIST_TITLE) {
            format!("{base_title} (Imported)")
        } else {
            base_title.to_string()
        };

        let conn = self.conn.lock();
        let tx = conn.unchecked_transaction().map_err(LibraryDbError::from)?;
        let now_ms = now_epoch_ms();

        let existing_by_url: Option<String> = non_empty(Some(&info.source_url))
            .map(|url| {
                tx.query_row(
                    "SELECT id FROM playlists WHERE source_url = ?1 AND is_root = 0 LIMIT 1",
                    [url],
                    |row| row.get(0),
                )
                .optional()
            })
            .transpose()
            .map_err(LibraryDbError::from)?
            .flatten();

        let playlist_id = if let Some(pid) = existing_by_url {
            tx.execute(
                "UPDATE playlists SET title = ?1, updated_at_ms = ?2 WHERE id = ?3",
                params![clean_title, now_ms, pid],
            )
            .map_err(LibraryDbError::from)?;
            pid
        } else {
            let final_title = allocate_unique_title(&tx, &clean_title)?;
            let pid = if info.id.trim().is_empty() || info.id == ROOT_PLAYLIST_ID {
                Uuid::new_v4().to_string()
            } else {
                let id_taken: bool = tx
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM playlists WHERE id = ?1)",
                        [info.id.trim()],
                        |row| row.get(0),
                    )
                    .map_err(LibraryDbError::from)?;
                if id_taken {
                    Uuid::new_v4().to_string()
                } else {
                    info.id.trim().to_string()
                }
            };
            let source_url = non_empty(Some(&info.source_url)).map(ToString::to_string);
            let source_type = non_empty(Some(&info.source_type)).unwrap_or("playlist");
            tx.execute(
                "INSERT INTO playlists (id, title, is_user_created, is_root, source_url, source_type, created_at_ms, updated_at_ms)
                 VALUES (?1, ?2, 0, 0, ?3, ?4, ?5, ?5)",
                params![pid, final_title, source_url, source_type, now_ms],
            )
            .map_err(LibraryDbError::from)?;
            pid
        };

        let mut next_pos: i64 = tx
            .query_row(
                "SELECT COALESCE(MAX(position), -1) + 1 FROM playlist_tracks WHERE playlist_id = ?1",
                [&playlist_id],
                |row| row.get(0),
            )
            .map_err(LibraryDbError::from)?;

        for track in &info.tracks {
            let saved = upsert_track_conn(&tx, track, None, None, false)?;
            let excluded: bool = tx
                .query_row(
                    "SELECT EXISTS(
                        SELECT 1 FROM playlist_exclusions
                        WHERE playlist_id = ?1 AND (track_key = ?2 OR track_key = ?3)
                    )",
                    params![playlist_id, saved.id, saved.canonical_key()],
                    |row| row.get(0),
                )
                .map_err(LibraryDbError::from)?;
            if excluded {
                continue;
            }
            let inserted = tx
                .execute(
                    "INSERT OR IGNORE INTO playlist_tracks (playlist_id, track_id, position, added_at_ms)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![playlist_id, saved.id, next_pos, now_ms],
                )
                .map_err(LibraryDbError::from)?;
            if inserted > 0 {
                next_pos += 1;
            }
        }

        tx.commit().map_err(LibraryDbError::from)?;
        get_playlist_conn(&conn, &playlist_id)?
            .ok_or_else(|| AppError::Storage("failed to load imported playlist".into()))
    }

    /// Upserts `track` and attaches it to each specified playlist (ignoring `ROOT_PLAYLIST_ID`).
    pub fn add_track_to_playlists(
        &self,
        track: &TrackMetadata,
        playlist_ids: &[String],
    ) -> AppResult<TrackMetadata> {
        let conn = self.conn.lock();
        let tx = conn.unchecked_transaction().map_err(LibraryDbError::from)?;
        let saved = upsert_track_conn(&tx, track, None, None, false)?;
        let now_ms = now_epoch_ms();
        let canonical = saved.canonical_key();

        let mut seen = HashSet::new();
        for raw_pid in playlist_ids {
            let pid = raw_pid.trim();
            if pid.is_empty() || pid == ROOT_PLAYLIST_ID || !seen.insert(pid.to_string()) {
                continue;
            }
            if !playlist_exists_conn(&tx, pid)? {
                return Err(AppError::NotFound(format!("Playlist '{pid}' not found")));
            }
            tx.execute(
                "DELETE FROM playlist_exclusions
                 WHERE playlist_id = ?1 AND (track_key = ?2 OR track_key = ?3)",
                params![pid, saved.id, canonical],
            )
            .map_err(LibraryDbError::from)?;

            let already_present: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM playlist_tracks WHERE playlist_id = ?1 AND track_id = ?2)",
                    params![pid, saved.id],
                    |row| row.get(0),
                )
                .map_err(LibraryDbError::from)?;

            if !already_present {
                let next_pos: i64 = tx
                    .query_row(
                        "SELECT COALESCE(MAX(position), -1) + 1 FROM playlist_tracks WHERE playlist_id = ?1",
                        [pid],
                        |row| row.get(0),
                    )
                    .map_err(LibraryDbError::from)?;
                tx.execute(
                    "INSERT INTO playlist_tracks (playlist_id, track_id, position, added_at_ms)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![pid, saved.id, next_pos, now_ms],
                )
                .map_err(LibraryDbError::from)?;
                tx.execute(
                    "UPDATE playlists SET updated_at_ms = ?1 WHERE id = ?2",
                    params![now_ms, pid],
                )
                .map_err(LibraryDbError::from)?;
            }
        }

        tx.commit().map_err(LibraryDbError::from)?;
        Ok(saved)
    }

    /// Resolves target playlists for Add & Download, falling back to root `All Downloaded Songs` when 0 playlists are selected.
    pub fn resolve_add_and_download_plan(
        &self,
        track: &TrackMetadata,
        selected_playlist_ids: &[String],
    ) -> AppResult<AddAndDownloadPlan> {
        let conn = self.conn.lock();
        let mut target_playlist_ids = Vec::new();
        let mut seen = HashSet::new();

        for raw in selected_playlist_ids {
            let pid = raw.trim();
            if pid.is_empty() || pid == ROOT_PLAYLIST_ID {
                continue;
            }
            if !playlist_exists_conn(&conn, pid)? {
                return Err(AppError::NotFound(format!("Playlist '{pid}' not found")));
            }
            if seen.insert(pid.to_string()) {
                target_playlist_ids.push(pid.to_string());
            }
        }

        let uses_root_fallback = target_playlist_ids.is_empty();
        if uses_root_fallback {
            target_playlist_ids.push(ROOT_PLAYLIST_ID.to_string());
        }

        let local_match = find_local_match_conn(&conn, track)?;
        let already_downloaded = local_match.is_some();

        Ok(AddAndDownloadPlan {
            track: track.clone(),
            target_playlist_ids,
            uses_root_fallback,
            fallback_label: ROOT_PLAYLIST_TITLE.to_string(),
            already_downloaded,
            local_match,
        })
    }

    /// Removes a track from a playlist, re-compacts positions, and records an exclusion.
    pub fn remove_track_from_playlist(&self, playlist_id: &str, track_id: &str) -> AppResult<()> {
        if playlist_id == ROOT_PLAYLIST_ID {
            return Err(AppError::Validation(
                "Use delete_track to remove a track from All Downloaded Songs".into(),
            ));
        }
        let conn = self.conn.lock();
        let tx = conn.unchecked_transaction().map_err(LibraryDbError::from)?;
        if !playlist_exists_conn(&tx, playlist_id)? {
            return Err(AppError::NotFound(format!(
                "Playlist '{playlist_id}' not found"
            )));
        }

        remove_track_from_playlist_conn(&tx, playlist_id, track_id)?;
        tx.commit().map_err(LibraryDbError::from)?;
        Ok(())
    }

    /// Persists exact drag-and-drop track order for `playlist_id` and returns the ordered tracks.
    pub fn reorder_playlist_tracks(
        &self,
        playlist_id: &str,
        ordered_track_ids: &[String],
    ) -> AppResult<Vec<TrackMetadata>> {
        if playlist_id == ROOT_PLAYLIST_ID {
            return Err(AppError::Validation(
                "Root library playlist cannot be manually reordered".into(),
            ));
        }
        let conn = self.conn.lock();
        let tx = conn.unchecked_transaction().map_err(LibraryDbError::from)?;
        if !playlist_exists_conn(&tx, playlist_id)? {
            return Err(AppError::NotFound(format!(
                "Playlist '{playlist_id}' not found"
            )));
        }

        let existing_ids = list_playlist_track_ids_conn(&tx, playlist_id)?;
        if existing_ids.len() != ordered_track_ids.len() {
            return Err(AppError::Validation(format!(
                "Reorder list length {} does not match playlist track count {}",
                ordered_track_ids.len(),
                existing_ids.len()
            )));
        }

        let existing_set: HashSet<&str> = existing_ids.iter().map(String::as_str).collect();
        let mut seen = HashSet::with_capacity(ordered_track_ids.len());
        for tid in ordered_track_ids {
            if !existing_set.contains(tid.as_str()) {
                return Err(AppError::Validation(format!(
                    "Track '{tid}' does not belong to playlist '{playlist_id}'"
                )));
            }
            if !seen.insert(tid.as_str()) {
                return Err(AppError::Validation(format!(
                    "Duplicate track id '{tid}' in reorder request"
                )));
            }
        }

        for (pos, tid) in ordered_track_ids.iter().enumerate() {
            tx.execute(
                "UPDATE playlist_tracks SET position = ?1 WHERE playlist_id = ?2 AND track_id = ?3",
                params![pos as i64, playlist_id, tid],
            )
            .map_err(LibraryDbError::from)?;
        }

        tx.execute(
            "UPDATE playlists SET updated_at_ms = ?1 WHERE id = ?2",
            params![now_epoch_ms(), playlist_id],
        )
        .map_err(LibraryDbError::from)?;

        tx.commit().map_err(LibraryDbError::from)?;
        load_playlist_tracks_conn(&conn, playlist_id)
    }

    /// Computes a safe deletion plan distinguishing unshared local files from shared tracks kept by other playlists.
    pub fn preview_delete_playlist(&self, playlist_id: &str) -> AppResult<PlaylistDeletionPlan> {
        if playlist_id == ROOT_PLAYLIST_ID {
            return Err(AppError::Validation(
                "Root library playlist cannot be deleted".into(),
            ));
        }
        let conn = self.conn.lock();
        compute_deletion_plan_conn(&conn, playlist_id)
    }

    /// Deletes a playlist and its unshared audio + `.lrc` files while keeping shared tracks and pruning orphan stats/recents.
    pub fn delete_playlist(&self, playlist_id: &str) -> AppResult<PlaylistDeletionPlan> {
        if playlist_id == ROOT_PLAYLIST_ID {
            return Err(AppError::Validation(
                "Root library playlist cannot be deleted".into(),
            ));
        }

        let allowed_roots = self.allowed_roots();
        let (plan, paths_to_unlink) = {
            let conn = self.conn.lock();
            let tx = conn.unchecked_transaction().map_err(LibraryDbError::from)?;
            let plan = compute_deletion_plan_conn(&tx, playlist_id)?;

            tx.execute(
                "DELETE FROM recent_playlists WHERE playlist_id = ?1",
                [playlist_id],
            )
            .map_err(LibraryDbError::from)?;
            tx.execute(
                "DELETE FROM playlists WHERE id = ?1 AND is_root = 0",
                [playlist_id],
            )
            .map_err(LibraryDbError::from)?;

            let mut candidate_paths = Vec::new();
            for track in &plan.downloaded_tracks_to_delete {
                tx.execute("DELETE FROM tracks WHERE id = ?1", [&track.id])
                    .map_err(LibraryDbError::from)?;
                if let Some(local) = track.local_path.as_deref().filter(|p| !p.trim().is_empty()) {
                    let still_referenced: bool = tx
                        .query_row(
                            "SELECT EXISTS(SELECT 1 FROM tracks WHERE local_path = ?1)",
                            [local],
                            |row| row.get(0),
                        )
                        .map_err(LibraryDbError::from)?;
                    if !still_referenced {
                        candidate_paths.push(local.to_string());
                    }
                }
            }

            for track in &plan.stream_only_tracks {
                tx.execute("DELETE FROM tracks WHERE id = ?1", [&track.id])
                    .map_err(LibraryDbError::from)?;
            }

            for lrc in &plan.lrc_paths_to_delete {
                candidate_paths.push(lrc.clone());
            }

            tx.execute(
                "DELETE FROM play_stats WHERE track_id NOT IN (SELECT id FROM tracks)",
                [],
            )
            .map_err(LibraryDbError::from)?;
            tx.execute(
                "DELETE FROM recent_playlists WHERE playlist_id NOT IN (SELECT id FROM playlists WHERE is_root = 0)",
                [],
            )
            .map_err(LibraryDbError::from)?;

            validate_deletable_paths(&candidate_paths, &allowed_roots)?;
            tx.commit().map_err(LibraryDbError::from)?;
            (plan, candidate_paths)
        };

        delete_files_safely(&paths_to_unlink, &allowed_roots)?;
        Ok(plan)
    }

    /// Atomically checks track ownership/sharing and either removes it from `scoped_playlist_id`
    /// or deletes the track + unreferenced local audio/LRC files inside a single SQLite transaction.
    pub fn delete_track_guarded(
        &self,
        track_id: &str,
        scoped_playlist_id: Option<&str>,
    ) -> AppResult<DeleteTrackReport> {
        let allowed_roots = self.allowed_roots();
        let scoped_pid = non_empty(scoped_playlist_id).filter(|p| *p != ROOT_PLAYLIST_ID);

        enum TxOutcome {
            DeletedLibrary {
                track: TrackMetadata,
                removed_from_playlist_id: Option<String>,
                files_to_delete: Vec<String>,
            },
            RemovedFromPlaylist {
                track: TrackMetadata,
                playlist_id: String,
                shared_elsewhere: bool,
                updated_playlist_tracks: Vec<TrackMetadata>,
            },
        }

        let outcome = {
            let conn = self.conn.lock();
            let tx = conn.unchecked_transaction().map_err(LibraryDbError::from)?;

            let track = get_track_conn(&tx, track_id)?
                .ok_or_else(|| AppError::NotFound(format!("Track '{track_id}' not found")))?;

            let out = if let Some(pid) = scoped_pid {
                if !playlist_exists_conn(&tx, pid)? {
                    return Err(AppError::NotFound(format!("Playlist '{pid}' not found")));
                }
                let shared_elsewhere: bool = tx
                    .query_row(
                        "SELECT EXISTS(
                            SELECT 1 FROM playlist_tracks pt
                            JOIN playlists p ON p.id = pt.playlist_id
                            WHERE pt.track_id = ?1 AND pt.playlist_id != ?2 AND p.is_root = 0
                        )",
                        params![track_id, pid],
                        |row| row.get(0),
                    )
                    .map_err(LibraryDbError::from)?;

                if track.is_downloaded() && !shared_elsewhere {
                    let files_to_delete = delete_track_tx(&tx, track_id, &track)?;
                    validate_deletable_paths(&files_to_delete, &allowed_roots)?;
                    TxOutcome::DeletedLibrary {
                        track,
                        removed_from_playlist_id: Some(pid.to_string()),
                        files_to_delete,
                    }
                } else {
                    remove_track_from_playlist_conn(&tx, pid, track_id)?;
                    let updated_playlist_tracks = load_playlist_tracks_conn(&tx, pid)?;
                    TxOutcome::RemovedFromPlaylist {
                        track,
                        playlist_id: pid.to_string(),
                        shared_elsewhere,
                        updated_playlist_tracks,
                    }
                }
            } else {
                let files_to_delete = delete_track_tx(&tx, track_id, &track)?;
                validate_deletable_paths(&files_to_delete, &allowed_roots)?;
                TxOutcome::DeletedLibrary {
                    track,
                    removed_from_playlist_id: None,
                    files_to_delete,
                }
            };

            tx.commit().map_err(LibraryDbError::from)?;
            out
        };

        match outcome {
            TxOutcome::DeletedLibrary {
                track,
                removed_from_playlist_id,
                files_to_delete,
            } => {
                delete_files_safely(&files_to_delete, &allowed_roots)?;
                Ok(DeleteTrackReport {
                    track,
                    deleted_from_library: true,
                    removed_from_playlist_id,
                    shared_elsewhere: false,
                    updated_playlist_tracks: None,
                })
            }
            TxOutcome::RemovedFromPlaylist {
                track,
                playlist_id,
                shared_elsewhere,
                updated_playlist_tracks,
            } => Ok(DeleteTrackReport {
                track,
                deleted_from_library: false,
                removed_from_playlist_id: Some(playlist_id),
                shared_elsewhere,
                updated_playlist_tracks: Some(updated_playlist_tracks),
            }),
        }
    }

    /// Deletes a single track's local audio + `.lrc` sidecar and DB records, compacting affected playlist positions.
    pub fn delete_track(&self, track_id: &str) -> AppResult<TrackMetadata> {
        self.delete_track_guarded(track_id, None)
            .map(|report| report.track)
    }

    /// Records playlist playback in `recent_playlists` for Speed Dial top-left prioritization.
    pub fn record_playlist_play(&self, playlist_id: &str, played_at_ms: i64) -> AppResult<()> {
        if playlist_id == ROOT_PLAYLIST_ID {
            return Ok(());
        }
        let conn = self.conn.lock();
        if !playlist_exists_conn(&conn, playlist_id)? {
            return Err(AppError::NotFound(format!(
                "Playlist '{playlist_id}' not found"
            )));
        }
        conn.execute(
            "INSERT INTO recent_playlists (playlist_id, last_played_ms, play_count)
             VALUES (?1, ?2, 1)
             ON CONFLICT(playlist_id) DO UPDATE SET
                 last_played_ms = MAX(recent_playlists.last_played_ms, excluded.last_played_ms),
                 play_count = recent_playlists.play_count + 1",
            params![playlist_id, played_at_ms],
        )
        .map_err(LibraryDbError::from)?;
        Ok(())
    }

    pub fn list_recent_playlists(&self, limit: usize) -> AppResult<Vec<PlaylistRecord>> {
        let conn = self.conn.lock();
        list_recent_playlists_conn(&conn, limit)
    }

    /// Scans `output_dir` (or the configured `output_dir` / default `paths.output_dir`) for local audio & `.lrc` files.
    pub fn scan_library(&self, output_dir: Option<&Path>) -> AppResult<ScanReport> {
        let dir = match output_dir {
            Some(p) => p.to_path_buf(),
            None => {
                let cfg = self.load_config()?;
                if cfg.output_dir.trim().is_empty() {
                    self.paths.output_dir.clone()
                } else {
                    PathBuf::from(cfg.output_dir)
                }
            }
        };
        LibraryScanner::new(&self.paths.cache_dir).scan(self, &dir)
    }

    /// Async wrapper executing [`Self::scan_library`] on Tokio's blocking pool.
    pub async fn scan_library_async(&self, output_dir: Option<PathBuf>) -> AppResult<ScanReport> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || store.scan_library(output_dir.as_deref()))
            .await
            .map_err(|e| AppError::Storage(format!("scan task join error: {e}")))?
    }

    /// Returns a complete UI snapshot of downloaded tracks, playlists, Speed Dial, and Most Repeated.
    pub fn snapshot(&self) -> AppResult<LibrarySnapshot> {
        self.snapshot_with_recommendations(&[])
    }

    /// Returns a UI snapshot incorporating optional remote recommendation tracks into Speed Dial.
    pub fn snapshot_with_recommendations(
        &self,
        recommendations: &[TrackMetadata],
    ) -> AppResult<LibrarySnapshot> {
        let conn = self.conn.lock();
        let downloaded_tracks = list_downloaded_tracks_conn(&conn)?;
        let playlists = list_playlists_conn(&conn)?;
        let recent_playlists = list_recent_playlists_conn(&conn, 12)?;
        let recent_tracks = list_recent_tracks_conn(&conn, 27)?;
        let most_repeated = query_most_repeated(&conn, 30)?;
        let speed_dial_pages = SpeedDialPlanner::build_pages(
            &recent_playlists,
            &recent_tracks,
            &downloaded_tracks,
            recommendations,
        );

        Ok(LibrarySnapshot {
            downloaded_tracks,
            playlists,
            speed_dial_pages,
            most_repeated,
        })
    }
}

fn non_empty(raw: Option<&str>) -> Option<&str> {
    raw.map(str::trim).filter(|s| !s.is_empty())
}

fn validate_playlist_title(raw: &str) -> AppResult<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(AppError::Validation(
            "Playlist name cannot be empty".into(),
        ));
    }
    if trimmed.eq_ignore_ascii_case(ROOT_PLAYLIST_TITLE) {
        return Err(AppError::Validation(format!(
            "Playlist name '{ROOT_PLAYLIST_TITLE}' is reserved"
        )));
    }
    Ok(trimmed)
}

fn ensure_unique_playlist_title(
    conn: &Connection,
    title: &str,
    exclude_id: Option<&str>,
) -> AppResult<()> {
    let duplicate: bool = match exclude_id {
        Some(excl) => conn
            .query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM playlists
                    WHERE is_root = 0 AND id != ?1 AND LOWER(TRIM(title)) = LOWER(?2)
                )",
                params![excl, title],
                |row| row.get(0),
            )
            .map_err(LibraryDbError::from)?,
        None => conn
            .query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM playlists
                    WHERE is_root = 0 AND LOWER(TRIM(title)) = LOWER(?1)
                )",
                [title],
                |row| row.get(0),
            )
            .map_err(LibraryDbError::from)?,
    };
    if duplicate {
        return Err(AppError::Validation(format!(
            "Playlist '{title}' already exists"
        )));
    }
    Ok(())
}

fn allocate_unique_title(conn: &Connection, base: &str) -> AppResult<String> {
    if ensure_unique_playlist_title(conn, base, None).is_ok() {
        return Ok(base.to_string());
    }
    for i in 2..=999 {
        let candidate = format!("{base} ({i})");
        if ensure_unique_playlist_title(conn, &candidate, None).is_ok() {
            return Ok(candidate);
        }
    }
    Ok(format!("{base} ({})", Uuid::new_v4()))
}

fn playlist_exists_conn(conn: &Connection, playlist_id: &str) -> AppResult<bool> {
    let exists: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM playlists WHERE id = ?1 AND is_root = 0)",
            [playlist_id],
            |row| row.get(0),
        )
        .map_err(LibraryDbError::from)?;
    Ok(exists)
}

pub(crate) fn row_to_track(row: &Row<'_>) -> rusqlite::Result<TrackMetadata> {
    row_to_track_offset(row, 0)
}

fn row_to_track_offset(row: &Row<'_>, offset: usize) -> rusqlite::Result<TrackMetadata> {
    let artists_json: String = row.get(offset + 2)?;
    let artists: Vec<String> = serde_json::from_str(&artists_json).unwrap_or_default();
    Ok(TrackMetadata {
        id: row.get(offset)?,
        title: row.get(offset + 1)?,
        artists,
        album: row.get(offset + 3)?,
        album_artist: row.get(offset + 4)?,
        duration_seconds: row.get(offset + 5)?,
        track_number: row.get(offset + 6)?,
        total_tracks: row.get(offset + 7)?,
        disc_number: row.get(offset + 8)?,
        release_year: row.get(offset + 9)?,
        isrc: row.get(offset + 10)?,
        genre: row.get(offset + 11)?,
        cover_url: row.get(offset + 12)?,
        lyrics: row.get(offset + 13)?,
        source_url: row.get(offset + 14)?,
        source_id: row.get(offset + 15)?,
        source_provider: row.get(offset + 16)?,
        stream_id: row.get(offset + 17)?,
        local_path: row.get(offset + 18)?,
        lrc_path: row.get(offset + 19)?,
    })
}

fn get_track_conn(conn: &Connection, track_id: &str) -> AppResult<Option<TrackMetadata>> {
    let sql = format!("SELECT {TRACK_SELECT_COLS} FROM tracks t WHERE t.id = ?1");
    let track = conn
        .query_row(&sql, [track_id], row_to_track)
        .optional()
        .map_err(LibraryDbError::from)?;
    Ok(track)
}

fn query_single_track(
    conn: &Connection,
    where_clause: &str,
    params: &[&dyn rusqlite::ToSql],
) -> AppResult<Option<TrackMetadata>> {
    let sql = format!("SELECT {TRACK_SELECT_COLS} FROM tracks t WHERE {where_clause} LIMIT 1");
    let track = conn
        .query_row(&sql, params, row_to_track)
        .optional()
        .map_err(LibraryDbError::from)?;
    Ok(track)
}

pub(crate) fn find_local_match_conn(
    conn: &Connection,
    track: &TrackMetadata,
) -> AppResult<Option<TrackMetadata>> {
    if let Some(url) = non_empty(track.source_url.as_deref()) {
        if let Some(hit) = query_single_track(
            conn,
            "t.local_path IS NOT NULL AND TRIM(t.local_path) != '' AND t.source_url = ?1",
            &[&url],
        )? {
            return Ok(Some(hit));
        }
    }

    if let Some(sid) = non_empty(track.stream_id.as_deref()) {
        if let Some(hit) = query_single_track(
            conn,
            "t.local_path IS NOT NULL AND TRIM(t.local_path) != '' AND t.stream_id = ?1",
            &[&sid],
        )? {
            return Ok(Some(hit));
        }
    }

    if let Some(src_id) = non_empty(track.source_id.as_deref()) {
        if let Some(hit) = query_single_track(
            conn,
            "t.local_path IS NOT NULL AND TRIM(t.local_path) != '' AND t.source_id = ?1 AND t.source_provider = ?2",
            &[&src_id, &track.source_provider],
        )? {
            return Ok(Some(hit));
        }
        if let Some(hit) = query_single_track(
            conn,
            "t.local_path IS NOT NULL AND TRIM(t.local_path) != '' AND t.source_id = ?1",
            &[&src_id],
        )? {
            return Ok(Some(hit));
        }
    }

    let sig = track.signature_key();
    if !sig.trim().is_empty() && sig != "::" {
        if let Some(hit) = query_single_track(
            conn,
            "t.local_path IS NOT NULL AND TRIM(t.local_path) != '' AND t.signature_key = ?1",
            &[&sig],
        )? {
            return Ok(Some(hit));
        }
    }

    Ok(None)
}

pub(crate) fn find_matching_streamed_tracks_conn(
    conn: &Connection,
    track: &TrackMetadata,
) -> AppResult<Vec<String>> {
    let mut ids = Vec::new();
    let mut seen = HashSet::new();

    let mut collect = |where_clause: &str, params: &[&dyn rusqlite::ToSql]| -> AppResult<()> {
        let sql = format!(
            "SELECT id FROM tracks WHERE (local_path IS NULL OR TRIM(local_path) = '') AND ({where_clause})"
        );
        let mut stmt = conn.prepare(&sql).map_err(LibraryDbError::from)?;
        let rows = stmt
            .query_map(params, |r| r.get::<_, String>(0))
            .map_err(LibraryDbError::from)?;
        for item in rows {
            let id = item.map_err(LibraryDbError::from)?;
            if seen.insert(id.clone()) {
                ids.push(id);
            }
        }
        Ok(())
    };

    if let Some(url) = non_empty(track.source_url.as_deref()) {
        collect("source_url = ?1", &[&url])?;
    }
    if let Some(sid) = non_empty(track.stream_id.as_deref()) {
        collect("stream_id = ?1", &[&sid])?;
    }
    if let Some(src_id) = non_empty(track.source_id.as_deref()) {
        collect(
            "source_id = ?1 AND source_provider = ?2",
            &[&src_id, &track.source_provider],
        )?;
    }
    let sig = track.signature_key();
    if !sig.trim().is_empty() && sig != "::" {
        collect("signature_key = ?1", &[&sig])?;
    }

    Ok(ids)
}

pub(crate) fn merge_streamed_into_offline_conn(
    conn: &Connection,
    streamed_id: &str,
    offline_id: &str,
) -> AppResult<bool> {
    if streamed_id == offline_id {
        return Ok(false);
    }
    let streamed_stats: Option<(u32, i64)> = conn
        .query_row(
            "SELECT repeat_count, last_played_ms FROM play_stats WHERE track_id = ?1",
            [streamed_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(LibraryDbError::from)?;

    if let Some((cnt, last_ms)) = streamed_stats {
        let now_ms = now_epoch_ms();
        conn.execute(
            "INSERT INTO play_stats (track_id, repeat_count, last_played_ms, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(track_id) DO UPDATE SET
                 repeat_count = play_stats.repeat_count + excluded.repeat_count,
                 last_played_ms = MAX(play_stats.last_played_ms, excluded.last_played_ms),
                 updated_at_ms = excluded.updated_at_ms",
            params![offline_id, cnt, last_ms, now_ms],
        )
        .map_err(LibraryDbError::from)?;
    }

    // Transfer playlist memberships if offline_id isn't already in that playlist.
    let mut stmt = conn
        .prepare("SELECT playlist_id, position, added_at_ms FROM playlist_tracks WHERE track_id = ?1")
        .map_err(LibraryDbError::from)?;
    let memberships: Vec<(String, i64, i64)> = stmt
        .query_map([streamed_id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .map_err(LibraryDbError::from)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(LibraryDbError::from)?;
    drop(stmt);

    for (pid, pos, added_at_ms) in memberships {
        let already_in: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM playlist_tracks WHERE playlist_id = ?1 AND track_id = ?2)",
                params![pid, offline_id],
                |row| row.get(0),
            )
            .map_err(LibraryDbError::from)?;
        if !already_in {
            conn.execute(
                "INSERT INTO playlist_tracks (playlist_id, track_id, position, added_at_ms)
                 VALUES (?1, ?2, ?3, ?4)",
                params![pid, offline_id, pos, added_at_ms],
            )
            .map_err(LibraryDbError::from)?;
        }
        conn.execute(
            "DELETE FROM playlist_tracks WHERE playlist_id = ?1 AND track_id = ?2",
            params![pid, streamed_id],
        )
        .map_err(LibraryDbError::from)?;
        recompact_playlist_positions_conn(conn, &pid)?;
    }

    // Preserve any remote metadata from streamed track that offline track lacked.
    if let Some(streamed) = get_track_conn(conn, streamed_id)? {
        if let Some(offline) = get_track_conn(conn, offline_id)? {
            let source_url = offline.source_url.or(streamed.source_url);
            let source_id = offline.source_id.or(streamed.source_id);
            let stream_id = offline.stream_id.or(streamed.stream_id);
            let cover_url = offline.cover_url.or(streamed.cover_url);
            let lyrics = offline.lyrics.or(streamed.lyrics);
            conn.execute(
                "UPDATE tracks SET source_url = ?1, source_id = ?2, stream_id = ?3, cover_url = ?4, lyrics = ?5
                 WHERE id = ?6",
                params![source_url, source_id, stream_id, cover_url, lyrics, offline_id],
            )
            .map_err(LibraryDbError::from)?;
        }
    }

    conn.execute("DELETE FROM tracks WHERE id = ?1", [streamed_id])
        .map_err(LibraryDbError::from)?;
    Ok(true)
}

fn find_existing_for_upsert_conn(
    conn: &Connection,
    track: &TrackMetadata,
    canonical_key: &str,
) -> AppResult<Option<TrackMetadata>> {
    if let Some(local) = non_empty(track.local_path.as_deref()) {
        if let Some(hit) = query_single_track(conn, "t.local_path = ?1", &[&local])? {
            return Ok(Some(hit));
        }
    }
    if let Some(id) = non_empty(Some(&track.id)) {
        if let Some(hit) = query_single_track(conn, "t.id = ?1", &[&id])? {
            return Ok(Some(hit));
        }
    }
    if let Some(hit) = query_single_track(conn, "t.canonical_key = ?1", &[&canonical_key])? {
        return Ok(Some(hit));
    }
    if let Some(url) = non_empty(track.source_url.as_deref()) {
        if let Some(hit) = query_single_track(conn, "t.source_url = ?1", &[&url])? {
            return Ok(Some(hit));
        }
    }
    if let Some(sid) = non_empty(track.stream_id.as_deref()) {
        if let Some(hit) = query_single_track(conn, "t.stream_id = ?1", &[&sid])? {
            return Ok(Some(hit));
        }
    }
    if let Some(src_id) = non_empty(track.source_id.as_deref()) {
        if let Some(hit) = query_single_track(
            conn,
            "t.source_id = ?1 AND t.source_provider = ?2",
            &[&src_id, &track.source_provider],
        )? {
            return Ok(Some(hit));
        }
    }

    if track.is_downloaded() {
        let sig = track.signature_key();
        if !sig.trim().is_empty() && sig != "::" {
            if let Some(hit) = query_single_track(
                conn,
                "(t.local_path IS NULL OR TRIM(t.local_path) = '') AND t.signature_key = ?1",
                &[&sig],
            )? {
                return Ok(Some(hit));
            }
        }
    } else if let Some(local_hit) = find_local_match_conn(conn, track)? {
        return Ok(Some(local_hit));
    }

    Ok(None)
}

pub(crate) fn upsert_track_conn(
    conn: &Connection,
    track: &TrackMetadata,
    mtime_ns: Option<i64>,
    file_size: Option<i64>,
    is_filesystem_scan: bool,
) -> AppResult<TrackMetadata> {
    let mut normalized = track.clone();
    if normalized.id.trim().is_empty() {
        normalized.id = Uuid::new_v4().to_string();
    }
    if normalized.artists.is_empty() {
        normalized.artists = vec!["Unknown Artist".to_string()];
    }
    if normalized.album.trim().is_empty() {
        normalized.album = "Unknown Album".to_string();
    }
    if normalized.source_provider.trim().is_empty() {
        normalized.source_provider = "catalog".to_string();
    }

    let initial_canonical = normalized.canonical_key();
    let now_ms = now_epoch_ms();

    if let Some(existing) = find_existing_for_upsert_conn(conn, &normalized, &initial_canonical)? {
        let target_id = existing.id.clone();

        let local_path = non_empty(normalized.local_path.as_deref())
            .map(ToString::to_string)
            .or(existing.local_path);

        let lrc_path = if is_filesystem_scan {
            non_empty(normalized.lrc_path.as_deref()).map(ToString::to_string)
        } else {
            non_empty(normalized.lrc_path.as_deref())
                .map(ToString::to_string)
                .or(existing.lrc_path)
        };

        let merged = TrackMetadata {
            id: target_id.clone(),
            title: if normalized.title.trim().is_empty() {
                existing.title
            } else {
                normalized.title.trim().to_string()
            },
            artists: if normalized.artists == vec!["Unknown Artist".to_string()]
                && !existing.artists.is_empty()
            {
                existing.artists
            } else {
                normalized.artists
            },
            album: if normalized.album == "Unknown Album" && !existing.album.is_empty() {
                existing.album
            } else {
                normalized.album
            },
            album_artist: if normalized.album_artist.trim().is_empty() {
                existing.album_artist
            } else {
                normalized.album_artist
            },
            duration_seconds: if normalized.duration_seconds > 0.0 {
                normalized.duration_seconds
            } else {
                existing.duration_seconds
            },
            track_number: if normalized.track_number > 0 {
                normalized.track_number
            } else {
                existing.track_number
            },
            total_tracks: normalized.total_tracks.max(existing.total_tracks).max(1),
            disc_number: normalized.disc_number.max(1),
            release_year: normalized.release_year.or(existing.release_year),
            isrc: normalized.isrc.or(existing.isrc),
            genre: normalized.genre.or(existing.genre),
            cover_url: non_empty(normalized.cover_url.as_deref())
                .map(ToString::to_string)
                .or(existing.cover_url),
            lyrics: normalized.lyrics.or(existing.lyrics),
            source_url: non_empty(normalized.source_url.as_deref())
                .map(ToString::to_string)
                .or(existing.source_url),
            source_id: non_empty(normalized.source_id.as_deref())
                .map(ToString::to_string)
                .or(existing.source_id),
            source_provider: if existing.source_provider != "local"
                && normalized.source_provider == "local"
            {
                existing.source_provider
            } else {
                normalized.source_provider
            },
            stream_id: non_empty(normalized.stream_id.as_deref())
                .map(ToString::to_string)
                .or(existing.stream_id),
            local_path,
            lrc_path,
        };

        // If this track is now downloaded, merge any remaining streamed stub tracks matching it.
        if merged.is_downloaded() {
            let extra_streamed = find_matching_streamed_tracks_conn(conn, &merged)?;
            for sid in extra_streamed {
                if sid != target_id {
                    merge_streamed_into_offline_conn(conn, &sid, &target_id)?;
                }
            }
        }

        let mut canonical_key = merged.canonical_key();
        let canonical_conflict: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM tracks WHERE canonical_key = ?1 AND id != ?2)",
                params![canonical_key, target_id],
                |row| row.get(0),
            )
            .map_err(LibraryDbError::from)?;
        if canonical_conflict {
            canonical_key = target_id.clone();
        }

        let artists_json = serde_json::to_string(&merged.artists).map_err(LibraryDbError::from)?;
        let signature_key = merged.signature_key();

        conn.execute(
            "UPDATE tracks SET
                canonical_key = ?1, signature_key = ?2, title = ?3, artists_json = ?4,
                album = ?5, album_artist = ?6, duration_seconds = ?7,
                track_number = ?8, total_tracks = ?9, disc_number = ?10,
                release_year = ?11, isrc = ?12, genre = ?13, cover_url = ?14,
                lyrics = ?15, source_url = ?16, source_id = ?17, source_provider = ?18,
                stream_id = ?19, local_path = ?20, lrc_path = ?21,
                file_mtime_ns = COALESCE(?22, file_mtime_ns),
                file_size = COALESCE(?23, file_size),
                updated_at_ms = ?24
             WHERE id = ?25",
            params![
                canonical_key,
                signature_key,
                merged.title,
                artists_json,
                merged.album,
                merged.album_artist,
                merged.duration_seconds,
                merged.track_number,
                merged.total_tracks,
                merged.disc_number,
                merged.release_year,
                merged.isrc,
                merged.genre,
                merged.cover_url,
                merged.lyrics,
                merged.source_url,
                merged.source_id,
                merged.source_provider,
                merged.stream_id,
                merged.local_path,
                merged.lrc_path,
                mtime_ns,
                file_size,
                now_ms,
                target_id
            ],
        )
        .map_err(LibraryDbError::from)?;

        return get_track_conn(conn, &target_id)?
            .ok_or_else(|| AppError::Storage("updated track missing".into()));
    }

    let artists_json = serde_json::to_string(&normalized.artists).map_err(LibraryDbError::from)?;
    let signature_key = normalized.signature_key();
    let canonical_key = normalized.canonical_key();

    conn.execute(
        "INSERT INTO tracks (
            id, canonical_key, signature_key, title, artists_json, album, album_artist,
            duration_seconds, track_number, total_tracks, disc_number, release_year, isrc,
            genre, cover_url, lyrics, source_url, source_id, source_provider, stream_id,
            local_path, lrc_path, file_mtime_ns, file_size, created_at_ms, updated_at_ms
         ) VALUES (
            ?1, ?2, ?3, ?4, ?5, ?6, ?7,
            ?8, ?9, ?10, ?11, ?12, ?13,
            ?14, ?15, ?16, ?17, ?18, ?19, ?20,
            ?21, ?22, ?23, ?24, ?25, ?25
         )",
        params![
            normalized.id,
            canonical_key,
            signature_key,
            normalized.title.trim(),
            artists_json,
            normalized.album,
            normalized.album_artist,
            normalized.duration_seconds,
            normalized.track_number,
            normalized.total_tracks,
            normalized.disc_number,
            normalized.release_year,
            normalized.isrc,
            normalized.genre,
            non_empty(normalized.cover_url.as_deref()),
            normalized.lyrics,
            non_empty(normalized.source_url.as_deref()),
            non_empty(normalized.source_id.as_deref()),
            normalized.source_provider,
            non_empty(normalized.stream_id.as_deref()),
            non_empty(normalized.local_path.as_deref()),
            non_empty(normalized.lrc_path.as_deref()),
            mtime_ns,
            file_size,
            now_ms
        ],
    )
    .map_err(LibraryDbError::from)?;

    get_track_conn(conn, &normalized.id)?
        .ok_or_else(|| AppError::Storage("inserted track missing".into()))
}

fn list_downloaded_tracks_conn(conn: &Connection) -> AppResult<Vec<TrackMetadata>> {
    let sql = format!(
        "SELECT {TRACK_SELECT_COLS}
         FROM tracks t
         WHERE t.local_path IS NOT NULL AND TRIM(t.local_path) != ''
         ORDER BY t.updated_at_ms DESC, t.title COLLATE NOCASE ASC"
    );
    let mut stmt = conn.prepare(&sql).map_err(LibraryDbError::from)?;
    let rows = stmt
        .query_map([], row_to_track)
        .map_err(LibraryDbError::from)?;
    let mut tracks = Vec::new();
    for item in rows {
        tracks.push(item.map_err(LibraryDbError::from)?);
    }
    Ok(tracks)
}

fn load_playlist_tracks_conn(conn: &Connection, playlist_id: &str) -> AppResult<Vec<TrackMetadata>> {
    let sql = format!(
        "SELECT {TRACK_SELECT_COLS}
         FROM playlist_tracks pt
         JOIN tracks t ON t.id = pt.track_id
         WHERE pt.playlist_id = ?1
         ORDER BY pt.position ASC, pt.added_at_ms ASC"
    );
    let mut stmt = conn.prepare(&sql).map_err(LibraryDbError::from)?;
    let rows = stmt
        .query_map([playlist_id], row_to_track)
        .map_err(LibraryDbError::from)?;
    let mut tracks = Vec::new();
    for item in rows {
        tracks.push(item.map_err(LibraryDbError::from)?);
    }
    Ok(tracks)
}

fn list_playlist_track_ids_conn(conn: &Connection, playlist_id: &str) -> AppResult<Vec<String>> {
    let mut stmt = conn
        .prepare("SELECT track_id FROM playlist_tracks WHERE playlist_id = ?1 ORDER BY position ASC")
        .map_err(LibraryDbError::from)?;
    let rows = stmt
        .query_map([playlist_id], |row| row.get(0))
        .map_err(LibraryDbError::from)?;
    let mut ids = Vec::new();
    for item in rows {
        ids.push(item.map_err(LibraryDbError::from)?);
    }
    Ok(ids)
}

fn recompact_playlist_positions_conn(conn: &Connection, playlist_id: &str) -> AppResult<()> {
    let ids = list_playlist_track_ids_conn(conn, playlist_id)?;
    for (pos, tid) in ids.iter().enumerate() {
        conn.execute(
            "UPDATE playlist_tracks SET position = ?1 WHERE playlist_id = ?2 AND track_id = ?3",
            params![pos as i64, playlist_id, tid],
        )
        .map_err(LibraryDbError::from)?;
    }
    Ok(())
}

fn remove_track_from_playlist_conn(
    tx: &Connection,
    playlist_id: &str,
    track_id: &str,
) -> AppResult<()> {
    let now_ms = now_epoch_ms();
    tx.execute(
        "DELETE FROM playlist_tracks WHERE playlist_id = ?1 AND track_id = ?2",
        params![playlist_id, track_id],
    )
    .map_err(LibraryDbError::from)?;

    recompact_playlist_positions_conn(tx, playlist_id)?;
    tx.execute(
        "INSERT INTO playlist_exclusions (playlist_id, track_key, excluded_at_ms)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(playlist_id, track_key) DO UPDATE SET excluded_at_ms = excluded.excluded_at_ms",
        params![playlist_id, track_id, now_ms],
    )
    .map_err(LibraryDbError::from)?;
    tx.execute(
        "UPDATE playlists SET updated_at_ms = ?1 WHERE id = ?2",
        params![now_ms, playlist_id],
    )
    .map_err(LibraryDbError::from)?;
    Ok(())
}

fn delete_track_tx(
    tx: &Connection,
    track_id: &str,
    track: &TrackMetadata,
) -> AppResult<Vec<String>> {
    let mut stmt = tx
        .prepare("SELECT playlist_id FROM playlist_tracks WHERE track_id = ?1")
        .map_err(LibraryDbError::from)?;
    let affected_playlists: Vec<String> = stmt
        .query_map([track_id], |row| row.get(0))
        .map_err(LibraryDbError::from)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(LibraryDbError::from)?;
    drop(stmt);

    tx.execute("DELETE FROM tracks WHERE id = ?1", [track_id])
        .map_err(LibraryDbError::from)?;

    let now_ms = now_epoch_ms();
    for pid in affected_playlists {
        recompact_playlist_positions_conn(tx, &pid)?;
        tx.execute(
            "UPDATE playlists SET updated_at_ms = ?1 WHERE id = ?2",
            params![now_ms, pid],
        )
        .map_err(LibraryDbError::from)?;
    }

    tx.execute(
        "DELETE FROM play_stats WHERE track_id NOT IN (SELECT id FROM tracks)",
        [],
    )
    .map_err(LibraryDbError::from)?;

    let mut paths = Vec::new();
    if let Some(local) = track.local_path.as_deref().filter(|p| !p.trim().is_empty()) {
        let still_referenced: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM tracks WHERE local_path = ?1)",
                [local],
                |row| row.get(0),
            )
            .map_err(LibraryDbError::from)?;
        if !still_referenced {
            paths.push(local.to_string());
            let sidecar = Path::new(local).with_extension("lrc");
            if sidecar.exists() {
                paths.push(sidecar.to_string_lossy().to_string());
            }
        }
    }
    if let Some(lrc) = track.lrc_path.as_deref().filter(|p| !p.trim().is_empty()) {
        if !paths.iter().any(|p| p == lrc) {
            paths.push(lrc.to_string());
        }
    }
    Ok(paths)
}

fn load_tracks_by_playlist_conn(
    conn: &Connection,
) -> AppResult<HashMap<String, Vec<TrackMetadata>>> {
    let sql = format!(
        "SELECT pt.playlist_id, {TRACK_SELECT_COLS}
         FROM playlist_tracks pt
         JOIN tracks t ON t.id = pt.track_id
         ORDER BY pt.playlist_id ASC, pt.position ASC, pt.added_at_ms ASC"
    );
    let mut stmt = conn.prepare(&sql).map_err(LibraryDbError::from)?;
    let rows = stmt
        .query_map([], |row| {
            let pid: String = row.get(0)?;
            let track = row_to_track_offset(row, 1)?;
            Ok((pid, track))
        })
        .map_err(LibraryDbError::from)?;
    let mut map: HashMap<String, Vec<TrackMetadata>> = HashMap::new();
    for item in rows {
        let (pid, track) = item.map_err(LibraryDbError::from)?;
        map.entry(pid).or_default().push(track);
    }
    Ok(map)
}

fn build_playlist_record_from_tracks(
    id: String,
    title: String,
    is_user_created: bool,
    updated_at_ms: i64,
    tracks: Vec<TrackMetadata>,
) -> PlaylistRecord {
    let downloaded_count = tracks.iter().filter(|t| t.is_downloaded()).count();
    let mut cover_urls = Vec::new();
    let mut seen_covers = HashSet::new();
    for t in &tracks {
        if let Some(cover) = non_empty(t.cover_url.as_deref()) {
            if seen_covers.insert(cover.to_string()) {
                cover_urls.push(cover.to_string());
                if cover_urls.len() >= 4 {
                    break;
                }
            }
        }
    }
    PlaylistRecord {
        id,
        title,
        is_user_created,
        cover_urls,
        track_count: tracks.len(),
        downloaded_count,
        tracks,
        updated_at_ms,
    }
}

fn get_playlist_conn(conn: &Connection, playlist_id: &str) -> AppResult<Option<PlaylistRecord>> {
    let meta: Option<(String, String, bool, i64)> = conn
        .query_row(
            "SELECT id, title, is_user_created, updated_at_ms
             FROM playlists
             WHERE id = ?1 AND is_root = 0",
            [playlist_id],
            |row| {
                let is_user: i64 = row.get(2)?;
                Ok((row.get(0)?, row.get(1)?, is_user != 0, row.get(3)?))
            },
        )
        .optional()
        .map_err(LibraryDbError::from)?;

    match meta {
        Some((id, title, is_user, updated_at_ms)) => {
            let tracks = load_playlist_tracks_conn(conn, &id)?;
            Ok(Some(build_playlist_record_from_tracks(
                id,
                title,
                is_user,
                updated_at_ms,
                tracks,
            )))
        }
        None => Ok(None),
    }
}

fn list_playlists_conn(conn: &Connection) -> AppResult<Vec<PlaylistRecord>> {
    let mut stmt = conn
        .prepare(
            "SELECT id, title, is_user_created, updated_at_ms
             FROM playlists
             WHERE is_root = 0
             ORDER BY updated_at_ms DESC, created_at_ms DESC",
        )
        .map_err(LibraryDbError::from)?;
    let rows: Vec<(String, String, bool, i64)> = stmt
        .query_map([], |row| {
            let is_user: i64 = row.get(2)?;
            Ok((row.get(0)?, row.get(1)?, is_user != 0, row.get(3)?))
        })
        .map_err(LibraryDbError::from)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(LibraryDbError::from)?;

    let mut tracks_by_pid = load_tracks_by_playlist_conn(conn)?;
    let mut out = Vec::with_capacity(rows.len());
    for (id, title, is_user, updated_at_ms) in rows {
        let tracks = tracks_by_pid.remove(&id).unwrap_or_default();
        out.push(build_playlist_record_from_tracks(
            id,
            title,
            is_user,
            updated_at_ms,
            tracks,
        ));
    }
    Ok(out)
}

fn list_recent_playlists_conn(conn: &Connection, limit: usize) -> AppResult<Vec<PlaylistRecord>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let mut stmt = conn
        .prepare(
            "SELECT p.id, p.title, p.is_user_created, p.updated_at_ms
             FROM recent_playlists rp
             JOIN playlists p ON p.id = rp.playlist_id
             WHERE p.is_root = 0
             ORDER BY rp.last_played_ms DESC
             LIMIT ?1",
        )
        .map_err(LibraryDbError::from)?;
    let rows: Vec<(String, String, bool, i64)> = stmt
        .query_map([limit as i64], |row| {
            let is_user: i64 = row.get(2)?;
            Ok((row.get(0)?, row.get(1)?, is_user != 0, row.get(3)?))
        })
        .map_err(LibraryDbError::from)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(LibraryDbError::from)?;

    let mut tracks_by_pid = load_tracks_by_playlist_conn(conn)?;
    let mut out = Vec::with_capacity(rows.len());
    for (id, title, is_user, updated_at_ms) in rows {
        let tracks = tracks_by_pid.remove(&id).unwrap_or_default();
        out.push(build_playlist_record_from_tracks(
            id,
            title,
            is_user,
            updated_at_ms,
            tracks,
        ));
    }
    Ok(out)
}

fn list_recent_tracks_conn(conn: &Connection, limit: usize) -> AppResult<Vec<TrackMetadata>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let sql = format!(
        "SELECT {TRACK_SELECT_COLS}
         FROM play_stats ps
         JOIN tracks t ON t.id = ps.track_id
         ORDER BY ps.last_played_ms DESC
         LIMIT ?1"
    );
    let mut stmt = conn.prepare(&sql).map_err(LibraryDbError::from)?;
    let rows = stmt
        .query_map([limit as i64], row_to_track)
        .map_err(LibraryDbError::from)?;
    let mut out = Vec::new();
    for item in rows {
        out.push(item.map_err(LibraryDbError::from)?);
    }
    Ok(out)
}

fn compute_deletion_plan_conn(
    conn: &Connection,
    playlist_id: &str,
) -> AppResult<PlaylistDeletionPlan> {
    let playlist_title: String = conn
        .query_row(
            "SELECT title FROM playlists WHERE id = ?1 AND is_root = 0",
            [playlist_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(LibraryDbError::from)?
        .ok_or_else(|| AppError::NotFound(format!("Playlist '{playlist_id}' not found")))?;

    let tracks = load_playlist_tracks_conn(conn, playlist_id)?;
    let mut shared_stmt = conn
        .prepare(
            "SELECT DISTINCT pt.track_id
             FROM playlist_tracks pt
             JOIN playlists p ON p.id = pt.playlist_id
             WHERE pt.playlist_id != ?1 AND p.is_root = 0
               AND pt.track_id IN (SELECT track_id FROM playlist_tracks WHERE playlist_id = ?1)",
        )
        .map_err(LibraryDbError::from)?;
    let shared_ids: HashSet<String> = shared_stmt
        .query_map([playlist_id], |row| row.get(0))
        .map_err(LibraryDbError::from)?
        .collect::<Result<HashSet<_>, _>>()
        .map_err(LibraryDbError::from)?;

    let mut downloaded_tracks_to_delete = Vec::new();
    let mut shared_tracks_kept = Vec::new();
    let mut stream_only_tracks = Vec::new();
    let mut lrc_paths_to_delete = Vec::new();
    let mut seen_lrcs = HashSet::new();

    for track in tracks {
        if shared_ids.contains(&track.id) {
            shared_tracks_kept.push(track);
            continue;
        }

        if track.is_downloaded() {
            if let Some(lrc) = non_empty(track.lrc_path.as_deref()) {
                if seen_lrcs.insert(lrc.to_string()) {
                    lrc_paths_to_delete.push(lrc.to_string());
                }
            }
            if let Some(local) = non_empty(track.local_path.as_deref()) {
                let sidecar = Path::new(local).with_extension("lrc");
                if sidecar.exists() {
                    let sidecar_str = sidecar.to_string_lossy().to_string();
                    if seen_lrcs.insert(sidecar_str.clone()) {
                        lrc_paths_to_delete.push(sidecar_str);
                    }
                }
            }
            downloaded_tracks_to_delete.push(track);
        } else {
            stream_only_tracks.push(track);
        }
    }

    Ok(PlaylistDeletionPlan {
        playlist_id: playlist_id.to_string(),
        playlist_title,
        downloaded_tracks_to_delete,
        shared_tracks_kept,
        stream_only_tracks,
        lrc_paths_to_delete,
    })
}

fn canonicalize_with_ancestor(path: &Path) -> Option<PathBuf> {
    if path.as_os_str().is_empty()
        || path.components().any(|c| matches!(c, Component::ParentDir))
    {
        return None;
    }
    if let Ok(canon) = fs::canonicalize(path) {
        return Some(canon);
    }
    let mut pending = Vec::new();
    let mut cur = path;
    while !cur.exists() {
        if let Some(name) = cur.file_name() {
            pending.push(name.to_os_string());
        } else {
            break;
        }
        match cur.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => cur = parent,
            _ => {
                cur = Path::new(".");
                break;
            }
        }
    }
    let base = fs::canonicalize(cur).ok()?;
    let mut resolved = base;
    for seg in pending.into_iter().rev() {
        resolved.push(seg);
    }
    Some(resolved)
}

fn normalize_allowed_root(path: &Path) -> Option<PathBuf> {
    canonicalize_with_ancestor(path)
}

fn validate_deletable_path(raw_path: &str, allowed_roots: &[PathBuf]) -> AppResult<Option<PathBuf>> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let target = Path::new(trimmed);
    if target.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(AppError::Validation(format!(
            "Refusing to delete path containing '..' segment: {}",
            target.display()
        )));
    }

    let ext = target
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    if !DELETABLE_MEDIA_EXTENSIONS.contains(&ext.as_str()) {
        return Err(AppError::Validation(format!(
            "Refusing to delete file with disallowed extension: {}",
            target.display()
        )));
    }

    if !allowed_roots.is_empty() {
        let parent = target
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let canonical_parent = canonicalize_with_ancestor(parent).ok_or_else(|| {
            AppError::Validation(format!(
                "Refusing to delete unresolvable path: {}",
                target.display()
            ))
        })?;
        let confined = allowed_roots.iter().any(|root| {
            let canon_root = canonicalize_with_ancestor(root).unwrap_or_else(|| root.clone());
            canonical_parent.starts_with(&canon_root)
        });
        if !confined {
            return Err(AppError::Validation(format!(
                "Refusing to delete path outside allowed directories: {}",
                target.display()
            )));
        }
    }

    match fs::symlink_metadata(target) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(AppError::Validation(format!(
                    "Refusing to delete symlink target: {}",
                    target.display()
                )));
            }
            if !meta.file_type().is_file() {
                return Err(AppError::Validation(format!(
                    "Refusing to delete non-regular file: {}",
                    target.display()
                )));
            }
            Ok(Some(target.to_path_buf()))
        }
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(AppError::Io(err)),
    }
}

fn validate_deletable_paths(paths: &[String], allowed_roots: &[PathBuf]) -> AppResult<Vec<PathBuf>> {
    let mut validated = Vec::new();
    for raw_path in paths {
        if let Some(safe) = validate_deletable_path(raw_path, allowed_roots)? {
            validated.push(safe);
        }
    }
    Ok(validated)
}

pub(crate) fn delete_files_safely(paths: &[String], allowed_roots: &[PathBuf]) -> AppResult<()> {
    let safe_paths = validate_deletable_paths(paths, allowed_roots)?;
    for path in safe_paths {
        match fs::remove_file(&path) {
            Ok(()) => debug!(path = %path.display(), "Deleted unshared media/sidecar file"),
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => {
                warn!(path = %path.display(), error = %err, "Failed deleting file");
                return Err(AppError::Io(err));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stats::MostRepeatedTracker;
    use opentunes_model::SpeedDialTileKind;
    use std::fs;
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

    fn make_track(id: &str, title: &str, artist: &str, local_dir: Option<&Path>) -> TrackMetadata {
        let local_path = local_dir.map(|d| d.join(format!("{id}.mp3")).to_string_lossy().to_string());
        let lrc_path = local_dir.map(|d| d.join(format!("{id}.lrc")).to_string_lossy().to_string());
        TrackMetadata {
            id: id.to_string(),
            title: title.to_string(),
            artists: vec![artist.to_string()],
            album: "Test Album".to_string(),
            album_artist: artist.to_string(),
            duration_seconds: 200.0,
            track_number: 1,
            total_tracks: 1,
            disc_number: 1,
            release_year: Some("2025".to_string()),
            isrc: None,
            genre: None,
            cover_url: None,
            lyrics: None,
            source_url: Some(format!("https://catalog.example.org/track/{id}")),
            source_id: Some(id.to_string()),
            source_provider: "catalog".to_string(),
            stream_id: Some(format!("stream-{id}")),
            local_path,
            lrc_path,
        }
    }

    #[test]
    fn config_defaults_and_concurrency_clamping_roundtrip() {
        let dir = TempDirGuard::new("store-cfg");
        let store = LibraryStore::open(LibraryPaths::with_base_dir(&dir.0)).expect("open store");

        let default_cfg = store.load_config().expect("load default config");
        assert!(default_cfg.save_lrc);
        assert_eq!(default_cfg.concurrent_downloads, 3);
        assert!(!default_cfg.output_dir.is_empty());

        let saved_low = store
            .save_config(&AppConfig {
                concurrent_downloads: 0,
                save_lrc: false,
                ..default_cfg.clone()
            })
            .expect("save low");
        assert_eq!(saved_low.concurrent_downloads, 1);
        assert!(!saved_low.save_lrc);

        let saved_high = store
            .save_config(&AppConfig {
                concurrent_downloads: 42,
                save_lrc: true,
                ..default_cfg
            })
            .expect("save high");
        assert_eq!(saved_high.concurrent_downloads, 5);
        assert!(saved_high.save_lrc);

        let reloaded = store.load_config().expect("reload");
        assert_eq!(reloaded.concurrent_downloads, 5);
        assert!(reloaded.save_lrc);
    }

    #[test]
    fn offline_match_resolves_by_url_stream_source_and_signature() {
        let dir = TempDirGuard::new("store-match");
        let store = LibraryStore::open(LibraryPaths::with_base_dir(&dir.0)).expect("open store");

        let local = TrackMetadata {
            id: "local-1".to_string(),
            title: "Starlight".to_string(),
            artists: vec!["Muse".to_string()],
            album: "Black Holes".to_string(),
            album_artist: "Muse".to_string(),
            duration_seconds: 240.0,
            track_number: 1,
            total_tracks: 1,
            disc_number: 1,
            release_year: None,
            isrc: None,
            genre: None,
            cover_url: None,
            lyrics: None,
            source_url: Some("https://catalog.example.org/track/muse-starlight".to_string()),
            source_id: Some("src-starlight".to_string()),
            source_provider: "catalog".to_string(),
            stream_id: Some("stream-starlight".to_string()),
            local_path: Some(dir.0.join("music/Starlight.mp3").to_string_lossy().to_string()),
            lrc_path: None,
        };
        store.upsert_track(&local).expect("upsert local");

        // By source_url
        let by_url = TrackMetadata {
            id: "q1".into(),
            title: "Other".into(),
            artists: vec!["Other".into()],
            source_url: local.source_url.clone(),
            source_id: None,
            stream_id: None,
            local_path: None,
            ..local.clone()
        };
        assert_eq!(
            store.find_local_match(&by_url).expect("match url").map(|t| t.id),
            Some("local-1".to_string())
        );

        // By stream_id
        let by_stream = TrackMetadata {
            id: "q2".into(),
            title: "Other".into(),
            artists: vec!["Other".into()],
            source_url: None,
            source_id: None,
            stream_id: local.stream_id.clone(),
            local_path: None,
            ..local.clone()
        };
        assert_eq!(
            store.find_local_match(&by_stream).expect("match stream").map(|t| t.id),
            Some("local-1".to_string())
        );

        // By source_id
        let by_source_id = TrackMetadata {
            id: "q3".into(),
            title: "Other".into(),
            artists: vec!["Other".into()],
            source_url: None,
            stream_id: None,
            source_id: local.source_id.clone(),
            local_path: None,
            ..local.clone()
        };
        assert_eq!(
            store.find_local_match(&by_source_id).expect("match src_id").map(|t| t.id),
            Some("local-1".to_string())
        );

        // By normalized signature_key
        let by_sig = TrackMetadata {
            id: "q4".into(),
            title: "Starlight (Official Audio)".into(),
            artists: vec!["Muse - Topic".into()],
            source_url: None,
            stream_id: None,
            source_id: None,
            local_path: None,
            ..local
        };
        assert_eq!(
            store.find_local_match(&by_sig).expect("match sig").map(|t| t.id),
            Some("local-1".to_string())
        );
    }

    #[test]
    fn playlist_create_validates_empty_duplicate_and_reserved_names() {
        let dir = TempDirGuard::new("store-pl-create");
        let store = LibraryStore::open(LibraryPaths::with_base_dir(&dir.0)).expect("open store");

        assert!(matches!(
            store.create_playlist("   "),
            Err(AppError::Validation(_))
        ));
        assert!(matches!(
            store.create_playlist("All Downloaded Songs"),
            Err(AppError::Validation(_))
        ));

        let created = store.create_playlist("  Night Drive  ").expect("create");
        assert_eq!(created.title, "Night Drive");
        assert!(created.is_user_created);

        // Case-insensitive duplicate blocked
        assert!(matches!(
            store.create_playlist("night drive"),
            Err(AppError::Validation(_))
        ));
    }

    #[test]
    fn add_and_download_plan_falls_back_to_root_when_zero_playlists_selected() {
        let dir = TempDirGuard::new("store-plan");
        let store = LibraryStore::open(LibraryPaths::with_base_dir(&dir.0)).expect("open store");

        let t = make_track("t1", "Midnight", "Artist", None);
        let fallback_plan = store
            .resolve_add_and_download_plan(&t, &[])
            .expect("resolve fallback");
        assert!(fallback_plan.uses_root_fallback);
        assert_eq!(fallback_plan.target_playlist_ids, vec![ROOT_PLAYLIST_ID.to_string()]);
        assert_eq!(fallback_plan.fallback_label, ROOT_PLAYLIST_TITLE);
        assert!(!fallback_plan.already_downloaded);

        let pl = store.create_playlist("Favorites").expect("create pl");
        let explicit_plan = store
            .resolve_add_and_download_plan(&t, &[pl.id.clone()])
            .expect("resolve explicit");
        assert!(!explicit_plan.uses_root_fallback);
        assert_eq!(explicit_plan.target_playlist_ids, vec![pl.id]);
    }

    #[test]
    fn playlist_drag_reorder_persists_across_reopen() {
        let dir = TempDirGuard::new("store-reorder");
        let paths = LibraryPaths::with_base_dir(&dir.0);

        let pl_id;
        {
            let store = LibraryStore::open(paths.clone()).expect("open store");
            let pl = store.create_playlist("Workout").expect("create");
            pl_id = pl.id.clone();

            for id in ["t1", "t2", "t3"] {
                let t = make_track(id, &format!("Track {id}"), "Artist", None);
                store
                    .add_track_to_playlists(&t, &[pl.id.clone()])
                    .expect("add track");
            }

            let reordered = store
                .reorder_playlist_tracks(&pl_id, &["t3".into(), "t1".into(), "t2".into()])
                .expect("reorder");
            let order: Vec<&str> = reordered.iter().map(|t| t.id.as_str()).collect();
            assert_eq!(order, vec!["t3", "t1", "t2"]);
        }

        // Reopen database from disk and verify exact drag order persisted
        let reopened = LibraryStore::open(paths).expect("reopen");
        let pl = reopened.get_playlist(&pl_id).expect("get").expect("exists");
        let persisted: Vec<&str> = pl.tracks.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(persisted, vec!["t3", "t1", "t2"]);
    }

    #[test]
    fn delete_playlist_removes_unshared_audio_and_lrc_keeps_shared_and_prunes_orphans() {
        let dir = TempDirGuard::new("store-delete-pl");
        let paths = LibraryPaths::with_base_dir(&dir.0);
        let music_dir = paths.output_dir.clone();
        fs::create_dir_all(&music_dir).expect("mkdir music");

        let store = LibraryStore::open(paths).expect("open store");
        let tracker = MostRepeatedTracker::new(store.clone());

        let pl_a = store.create_playlist("Playlist A").expect("create A");
        let pl_b = store.create_playlist("Playlist B").expect("create B");

        let unshared = make_track("unshared", "Only A", "Artist", Some(&music_dir));
        let shared = make_track("shared", "In Both", "Artist", Some(&music_dir));
        let stream_only = make_track("stream-only", "Remote Only", "Artist", None);

        // Create real audio + .lrc files on disk
        fs::write(unshared.local_path.as_deref().unwrap(), b"audio-a").unwrap();
        fs::write(unshared.lrc_path.as_deref().unwrap(), b"[00:01.00] hi").unwrap();
        fs::write(shared.local_path.as_deref().unwrap(), b"audio-shared").unwrap();
        fs::write(shared.lrc_path.as_deref().unwrap(), b"[00:01.00] shared").unwrap();

        store
            .add_track_to_playlists(&unshared, &[pl_a.id.clone()])
            .unwrap();
        store
            .add_track_to_playlists(&shared, &[pl_a.id.clone(), pl_b.id.clone()])
            .unwrap();
        store
            .add_track_to_playlists(&stream_only, &[pl_a.id.clone()])
            .unwrap();

        // Populate play_stats & recent_playlists for orphan pruning check
        for _ in 0..3 {
            tracker.record_play(&unshared, 100).unwrap();
            tracker.record_play(&shared, 200).unwrap();
            tracker.record_play(&stream_only, 300).unwrap();
        }
        store.record_playlist_play(&pl_a.id, 1000).unwrap();
        store.record_playlist_play(&pl_b.id, 900).unwrap();

        // Preview plan first
        let preview = store.preview_delete_playlist(&pl_a.id).expect("preview");
        assert_eq!(preview.downloaded_tracks_to_delete.len(), 1);
        assert_eq!(preview.downloaded_tracks_to_delete[0].id, "unshared");
        assert_eq!(preview.shared_tracks_kept.len(), 1);
        assert_eq!(preview.shared_tracks_kept[0].id, "shared");
        assert_eq!(preview.stream_only_tracks.len(), 1);
        assert_eq!(preview.stream_only_tracks[0].id, "stream-only");
        assert_eq!(preview.lrc_paths_to_delete.len(), 1);

        // Execute delete
        store.delete_playlist(&pl_a.id).expect("delete playlist A");

        // Unshared files deleted from disk
        assert!(!Path::new(unshared.local_path.as_deref().unwrap()).exists());
        assert!(!Path::new(unshared.lrc_path.as_deref().unwrap()).exists());

        // Shared files preserved on disk and still in Playlist B
        assert!(Path::new(shared.local_path.as_deref().unwrap()).exists());
        assert!(Path::new(shared.lrc_path.as_deref().unwrap()).exists());
        let b_after = store.get_playlist(&pl_b.id).unwrap().unwrap();
        assert_eq!(b_after.tracks.len(), 1);
        assert_eq!(b_after.tracks[0].id, "shared");

        // Orphan play_stats & recent_playlists pruned
        let most = tracker.list_most_repeated(10).unwrap();
        assert_eq!(most.len(), 1);
        assert_eq!(most[0].track.id, "shared");

        let recents = store.list_recent_playlists(10).unwrap();
        assert_eq!(recents.len(), 1);
        assert_eq!(recents[0].id, pl_b.id);
    }

    #[test]
    fn delete_track_removes_audio_lrc_and_compacts_playlist_positions() {
        let dir = TempDirGuard::new("store-delete-track");
        let paths = LibraryPaths::with_base_dir(&dir.0);
        fs::create_dir_all(&paths.output_dir).unwrap();
        let store = LibraryStore::open(paths.clone()).unwrap();

        let pl = store.create_playlist("Mix").unwrap();
        let t1 = make_track("t1", "First", "A", Some(&paths.output_dir));
        let t2 = make_track("t2", "Second", "A", Some(&paths.output_dir));
        let t3 = make_track("t3", "Third", "A", Some(&paths.output_dir));

        for t in [&t1, &t2, &t3] {
            fs::write(t.local_path.as_deref().unwrap(), b"audio").unwrap();
            fs::write(t.lrc_path.as_deref().unwrap(), b"lyrics").unwrap();
            store.add_track_to_playlists(t, &[pl.id.clone()]).unwrap();
        }

        store.delete_track("t2").expect("delete t2");
        assert!(!Path::new(t2.local_path.as_deref().unwrap()).exists());
        assert!(!Path::new(t2.lrc_path.as_deref().unwrap()).exists());
        assert!(store.get_track("t2").unwrap().is_none());

        let pl_after = store.get_playlist(&pl.id).unwrap().unwrap();
        let ids: Vec<&str> = pl_after.tracks.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, vec!["t1", "t3"]);
    }

    #[test]
    fn snapshot_combines_downloaded_tracks_playlists_speed_dial_and_most_repeated() {
        let dir = TempDirGuard::new("store-snapshot");
        let paths = LibraryPaths::with_base_dir(&dir.0);
        let store = LibraryStore::open(paths.clone()).unwrap();
        let tracker = MostRepeatedTracker::new(store.clone());

        let pl = store.create_playlist("Evening").unwrap();
        let t1 = make_track("t1", "Alpha", "Artist", Some(&paths.output_dir));
        let t2 = make_track("t2", "Beta", "Artist", Some(&paths.output_dir));
        store.add_track_to_playlists(&t1, &[pl.id.clone()]).unwrap();
        store.add_track_to_playlists(&t2, &[pl.id.clone()]).unwrap();
        store.record_playlist_play(&pl.id, 500).unwrap();
        tracker.record_play(&t1, 100).unwrap();
        tracker.record_play(&t1, 200).unwrap();
        tracker.record_play(&t2, 150).unwrap(); // repeat_count = 1 -> excluded

        let snap = store.snapshot().expect("snapshot");
        assert_eq!(snap.downloaded_tracks.len(), 2);
        assert_eq!(snap.playlists.len(), 1);
        assert_eq!(snap.most_repeated.len(), 1);
        assert_eq!(snap.most_repeated[0].track.id, "t1");
        assert!(!snap.speed_dial_pages.is_empty());
        assert_eq!(snap.speed_dial_pages[0].tiles[0].kind, SpeedDialTileKind::Playlist);
    }

    #[test]
    fn delete_files_safely_refuses_traversal_disallowed_extensions_and_outside_roots() {
        let dir = TempDirGuard::new("store-delete-guard");
        let allowed_root = dir.0.join("music");
        let outside_dir = dir.0.join("outside");
        fs::create_dir_all(&allowed_root).unwrap();
        fs::create_dir_all(&outside_dir).unwrap();

        let outside_txt = outside_dir.join("notes.txt");
        let outside_db = outside_dir.join("library.db");
        let outside_exe = outside_dir.join("app.exe");
        let outside_mp3 = outside_dir.join("secret.mp3");
        let inside_txt = allowed_root.join("readme.txt");
        let inside_mp3 = allowed_root.join("ok.mp3");
        let inside_lrc = allowed_root.join("ok.lrc");
        let inside_part = allowed_root.join("ok.part");

        for p in [
            &outside_txt,
            &outside_db,
            &outside_exe,
            &outside_mp3,
            &inside_txt,
            &inside_mp3,
            &inside_lrc,
            &inside_part,
        ] {
            fs::write(p, b"data").unwrap();
        }

        // Even without allowed_roots configured, '..' and disallowed extensions are refused
        let traversal = allowed_root.join("../outside/secret.mp3");
        assert!(matches!(
            delete_files_safely(&[traversal.to_string_lossy().to_string()], &[]),
            Err(AppError::Validation(_))
        ));
        assert!(matches!(
            delete_files_safely(&[inside_txt.to_string_lossy().to_string()], &[]),
            Err(AppError::Validation(_))
        ));
        assert!(matches!(
            delete_files_safely(&[outside_db.to_string_lossy().to_string()], &[]),
            Err(AppError::Validation(_))
        ));
        assert!(matches!(
            delete_files_safely(&[outside_exe.to_string_lossy().to_string()], &[]),
            Err(AppError::Validation(_))
        ));

        // With allowed_roots configured, files outside root are refused even with .mp3 extension
        let roots = vec![fs::canonicalize(&allowed_root).unwrap()];
        assert!(matches!(
            delete_files_safely(&[outside_mp3.to_string_lossy().to_string()], &roots),
            Err(AppError::Validation(_))
        ));
        assert!(outside_mp3.exists());
        assert!(outside_txt.exists());

        // Allowed extensions inside allowed_root succeed
        delete_files_safely(
            &[
                inside_mp3.to_string_lossy().to_string(),
                inside_lrc.to_string_lossy().to_string(),
                inside_part.to_string_lossy().to_string(),
            ],
            &roots,
        )
        .expect("allowed media files inside root deleted");
        assert!(!inside_mp3.exists());
        assert!(!inside_lrc.exists());
        assert!(!inside_part.exists());
    }

    #[cfg(unix)]
    #[test]
    fn delete_files_safely_refuses_symlinks_and_parent_symlink_escapes() {
        let dir = TempDirGuard::new("store-symlink-guard");
        let allowed_root = dir.0.join("music");
        let outside_dir = dir.0.join("outside");
        fs::create_dir_all(&allowed_root).unwrap();
        fs::create_dir_all(&outside_dir).unwrap();

        let outside_mp3 = outside_dir.join("target.mp3");
        fs::write(&outside_mp3, b"audio").unwrap();

        // Direct file symlink inside allowed_root pointing outside
        let file_link = allowed_root.join("escape.mp3");
        std::os::unix::fs::symlink(&outside_mp3, &file_link).unwrap();

        // Directory symlink inside allowed_root pointing outside
        let dir_link = allowed_root.join("escaped_dir");
        std::os::unix::fs::symlink(&outside_dir, &dir_link).unwrap();
        let via_dir_link = dir_link.join("target.mp3");

        let roots = vec![fs::canonicalize(&allowed_root).unwrap()];
        assert!(matches!(
            delete_files_safely(&[file_link.to_string_lossy().to_string()], &roots),
            Err(AppError::Validation(_))
        ));
        assert!(matches!(
            delete_files_safely(&[via_dir_link.to_string_lossy().to_string()], &roots),
            Err(AppError::Validation(_))
        ));
        assert!(outside_mp3.exists());
    }

    #[test]
    fn delete_track_guarded_respects_shared_tracks_and_allowed_roots_atomically() {
        let dir = TempDirGuard::new("store-guarded-delete");
        let paths = LibraryPaths::with_base_dir(&dir.0);
        fs::create_dir_all(&paths.output_dir).unwrap();
        let store = LibraryStore::open(paths.clone()).unwrap();
        store.set_allowed_roots(vec![paths.output_dir.clone()]);

        let pl_a = store.create_playlist("A").unwrap();
        let pl_b = store.create_playlist("B").unwrap();

        let shared = make_track("shared", "Shared", "Artist", Some(&paths.output_dir));
        let solo = make_track("solo", "Solo", "Artist", Some(&paths.output_dir));
        for t in [&shared, &solo] {
            fs::write(t.local_path.as_deref().unwrap(), b"audio").unwrap();
            fs::write(t.lrc_path.as_deref().unwrap(), b"lrc").unwrap();
        }
        store
            .add_track_to_playlists(&shared, &[pl_a.id.clone(), pl_b.id.clone()])
            .unwrap();
        store
            .add_track_to_playlists(&solo, &[pl_a.id.clone()])
            .unwrap();

        // Removing shared track scoped to pl_a keeps file on disk and keeps pl_b intact
        let shared_report = store
            .delete_track_guarded(&shared.id, Some(&pl_a.id))
            .expect("guarded delete shared");
        assert!(!shared_report.deleted_from_library);
        assert!(shared_report.shared_elsewhere);
        assert!(Path::new(shared.local_path.as_deref().unwrap()).exists());
        assert_eq!(store.get_playlist(&pl_b.id).unwrap().unwrap().track_count, 1);

        // Removing unshared downloaded track scoped to pl_a deletes DB row and local files
        let solo_report = store
            .delete_track_guarded(&solo.id, Some(&pl_a.id))
            .expect("guarded delete solo");
        assert!(solo_report.deleted_from_library);
        assert!(!solo_report.shared_elsewhere);
        assert!(!Path::new(solo.local_path.as_deref().unwrap()).exists());
        assert!(!Path::new(solo.lrc_path.as_deref().unwrap()).exists());
        assert!(store.get_track(&solo.id).unwrap().is_none());

        // Path confinement refuses deleting a track pointing outside allowed_roots without corrupting DB
        let outside_dir = dir.0.join("outside");
        fs::create_dir_all(&outside_dir).unwrap();
        let outside_track = make_track("ext", "External", "Artist", Some(&outside_dir));
        fs::write(outside_track.local_path.as_deref().unwrap(), b"audio").unwrap();
        store.upsert_track(&outside_track).unwrap();
        assert!(matches!(
            store.delete_track_guarded(&outside_track.id, None),
            Err(AppError::Validation(_))
        ));
        assert!(Path::new(outside_track.local_path.as_deref().unwrap()).exists());
        assert!(store.get_track(&outside_track.id).unwrap().is_some());
    }
}
