//! `MostRepeated` play-count tracker and streamed-to-offline record upgrade logic.

use crate::migrations::now_epoch_ms;
use crate::store::{
    find_matching_streamed_tracks_conn, merge_streamed_into_offline_conn, row_to_track,
    upsert_track_conn, LibraryDbError, LibraryStore, TRACK_SELECT_COLS,
};
use opentunes_model::{AppResult, MostRepeatedTrack, TrackMetadata};
use rusqlite::{params, Connection, OptionalExtension};

pub const MOST_REPEATED_MIN_COUNT: u32 = 2;

/// Tracks play counts in `play_stats`, filters `repeat_count >= 2`, and upgrades streamed records to offline matches.
#[derive(Clone)]
pub struct MostRepeatedTracker {
    store: LibraryStore,
}

impl MostRepeatedTracker {
    pub fn new(store: LibraryStore) -> Self {
        Self { store }
    }

    /// Increments `repeat_count` for `track` and updates `last_played_ms`, returning the new count.
    pub fn record_play(&self, track: &TrackMetadata, played_at_ms: i64) -> AppResult<u32> {
        let conn_arc = self.store.conn().clone();
        let conn = conn_arc.lock();
        let tx = conn.unchecked_transaction().map_err(LibraryDbError::from)?;

        let canonical = upsert_track_conn(&tx, track, None, None, false)?;
        let now_ms = now_epoch_ms();
        tx.execute(
            "INSERT INTO play_stats (track_id, repeat_count, last_played_ms, updated_at_ms)
             VALUES (?1, 1, ?2, ?3)
             ON CONFLICT(track_id) DO UPDATE SET
                 repeat_count = play_stats.repeat_count + 1,
                 last_played_ms = MAX(play_stats.last_played_ms, excluded.last_played_ms),
                 updated_at_ms = excluded.updated_at_ms",
            params![canonical.id, played_at_ms, now_ms],
        )
        .map_err(LibraryDbError::from)?;

        let count: u32 = tx
            .query_row(
                "SELECT repeat_count FROM play_stats WHERE track_id = ?1",
                [&canonical.id],
                |row| row.get(0),
            )
            .map_err(LibraryDbError::from)?;

        tx.commit().map_err(LibraryDbError::from)?;
        Ok(count)
    }

    /// Convenience wrapper recording a play at the current wall-clock epoch millisecond.
    pub fn record_play_now(&self, track: &TrackMetadata) -> AppResult<u32> {
        self.record_play(track, now_epoch_ms())
    }

    /// Returns tracks with `repeat_count >= 2` sorted by `repeat_count DESC, last_played_ms DESC`.
    pub fn list_most_repeated(&self, limit: usize) -> AppResult<Vec<MostRepeatedTrack>> {
        let conn = self.store.conn().lock();
        query_most_repeated(&conn, limit)
    }

    /// Upgrades any streamed (`local_path IS NULL`) records matching `offline_track` to the local file,
    /// merging `play_stats` and `playlist_tracks` cleanly.
    pub fn upgrade_streamed_to_offline(&self, offline_track: &TrackMetadata) -> AppResult<usize> {
        let conn_arc = self.store.conn().clone();
        let conn = conn_arc.lock();
        let tx = conn.unchecked_transaction().map_err(LibraryDbError::from)?;

        let canonical = upsert_track_conn(&tx, offline_track, None, None, false)?;
        let streamed_ids = find_matching_streamed_tracks_conn(&tx, &canonical)?;
        let mut upgraded = 0usize;
        for streamed_id in streamed_ids {
            if streamed_id != canonical.id
                && merge_streamed_into_offline_conn(&tx, &streamed_id, &canonical.id)?
            {
                upgraded += 1;
            }
        }

        // Also handle in-place upgraded tracks (same id that previously had no local_path or already merged above).
        if upgraded == 0 && canonical.is_downloaded() {
            let has_stats: Option<u32> = tx
                .query_row(
                    "SELECT repeat_count FROM play_stats WHERE track_id = ?1",
                    [&canonical.id],
                    |row| row.get(0),
                )
                .optional()
                .map_err(LibraryDbError::from)?;
            if has_stats.is_some() {
                upgraded = 1;
            }
        }

        tx.commit().map_err(LibraryDbError::from)?;
        Ok(upgraded)
    }

    /// Removes any orphan rows from `play_stats` or `recent_playlists`.
    pub fn prune_orphans(&self) -> AppResult<usize> {
        let conn = self.store.conn().lock();
        let stats_pruned = conn
            .execute(
                "DELETE FROM play_stats WHERE track_id NOT IN (SELECT id FROM tracks)",
                [],
            )
            .map_err(LibraryDbError::from)?;
        let recents_pruned = conn
            .execute(
                "DELETE FROM recent_playlists WHERE playlist_id NOT IN (SELECT id FROM playlists WHERE is_root = 0)",
                [],
            )
            .map_err(LibraryDbError::from)?;
        Ok(stats_pruned + recents_pruned)
    }
}

pub(crate) fn query_most_repeated(
    conn: &Connection,
    limit: usize,
) -> AppResult<Vec<MostRepeatedTrack>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let sql = format!(
        "SELECT {TRACK_SELECT_COLS}, ps.repeat_count, ps.last_played_ms
         FROM play_stats ps
         JOIN tracks t ON t.id = ps.track_id
         WHERE ps.repeat_count >= ?1
         ORDER BY ps.repeat_count DESC, ps.last_played_ms DESC
         LIMIT ?2"
    );
    let mut stmt = conn.prepare(&sql).map_err(LibraryDbError::from)?;
    let rows = stmt
        .query_map(params![MOST_REPEATED_MIN_COUNT, limit as i64], |row| {
            let track = row_to_track(row)?;
            let repeat_count: u32 = row.get(22)?;
            let last_played_ms: i64 = row.get(23)?;
            Ok(MostRepeatedTrack {
                track,
                repeat_count,
                last_played_ms,
            })
        })
        .map_err(LibraryDbError::from)?;

    let mut out = Vec::new();
    for item in rows {
        out.push(item.map_err(LibraryDbError::from)?);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::LibraryPaths;
    use std::fs;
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

    fn remote_track(id: &str, title: &str, artist: &str) -> TrackMetadata {
        TrackMetadata {
            id: id.to_string(),
            title: title.to_string(),
            artists: vec![artist.to_string()],
            album: "Unknown Album".to_string(),
            album_artist: String::new(),
            duration_seconds: 210.0,
            track_number: 1,
            total_tracks: 1,
            disc_number: 1,
            release_year: None,
            isrc: None,
            genre: None,
            cover_url: None,
            lyrics: None,
            source_url: Some(format!("https://catalog.example.org/track/{id}")),
            source_id: Some(id.to_string()),
            source_provider: "catalog".to_string(),
            stream_id: Some(format!("stream-{id}")),
            local_path: None,
            lrc_path: None,
        }
    }

    #[test]
    fn filters_repeat_count_at_least_two_and_sorts_highest_then_recent() {
        let dir = TempDirGuard::new("stats-sort");
        let store = LibraryStore::open(LibraryPaths::with_base_dir(&dir.0)).expect("open store");
        let tracker = MostRepeatedTracker::new(store);

        let t1 = remote_track("1", "One Play", "Artist A");
        let t2 = remote_track("2", "Two Plays Newer", "Artist B");
        let t3 = remote_track("3", "Two Plays Older", "Artist C");
        let t4 = remote_track("4", "Four Plays", "Artist D");

        assert_eq!(tracker.record_play(&t1, 100).expect("play t1"), 1);

        tracker.record_play(&t3, 100).expect("play t3 #1");
        tracker.record_play(&t3, 200).expect("play t3 #2");

        tracker.record_play(&t2, 150).expect("play t2 #1");
        tracker.record_play(&t2, 500).expect("play t2 #2");

        for ts in [10, 20, 30, 40] {
            tracker.record_play(&t4, ts).expect("play t4");
        }

        let top = tracker.list_most_repeated(20).expect("list most repeated");
        let ids: Vec<&str> = top.iter().map(|m| m.track.id.as_str()).collect();
        // t1 has count=1 so excluded; t4 (4) > t2 (2, ts=500) > t3 (2, ts=200)
        assert_eq!(ids, vec!["4", "2", "3"]);
        assert_eq!(top[0].repeat_count, 4);
        assert_eq!(top[1].repeat_count, 2);
        assert_eq!(top[1].last_played_ms, 500);
        assert_eq!(top[2].last_played_ms, 200);
    }

    #[test]
    fn upgrades_streamed_records_to_offline_match_preserving_play_counts() {
        let dir = TempDirGuard::new("stats-upgrade");
        let store = LibraryStore::open(LibraryPaths::with_base_dir(&dir.0)).expect("open store");
        let tracker = MostRepeatedTracker::new(store.clone());

        let streamed = remote_track("rem-42", "Midnight City (Official Audio)", "M83 - Topic");
        tracker.record_play(&streamed, 1000).expect("play 1");
        tracker.record_play(&streamed, 2000).expect("play 2");
        tracker.record_play(&streamed, 3000).expect("play 3");

        let before = tracker.list_most_repeated(10).expect("before upgrade");
        assert_eq!(before.len(), 1);
        assert!(!before[0].track.is_downloaded());

        // Offline file scanned later only carries clean ID3 tags (no source_url/stream_id)
        let local = TrackMetadata {
            id: "local-scan-99".to_string(),
            title: "Midnight City".to_string(),
            artists: vec!["M83".to_string()],
            album: "Hurry Up, We're Dreaming".to_string(),
            album_artist: "M83".to_string(),
            duration_seconds: 244.0,
            track_number: 1,
            total_tracks: 1,
            disc_number: 1,
            release_year: Some("2011".to_string()),
            isrc: None,
            genre: None,
            cover_url: Some("/covers/m83.jpg".to_string()),
            lyrics: None,
            source_url: None,
            source_id: None,
            source_provider: "local".to_string(),
            stream_id: None,
            local_path: Some(dir.0.join("music/Midnight City.mp3").to_string_lossy().to_string()),
            lrc_path: Some(dir.0.join("music/Midnight City.lrc").to_string_lossy().to_string()),
        };

        let upgraded = tracker
            .upgrade_streamed_to_offline(&local)
            .expect("upgrade streamed to offline");
        assert_eq!(upgraded, 1);

        let after = tracker.list_most_repeated(10).expect("after upgrade");
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].repeat_count, 3);
        assert!(after[0].track.is_downloaded());
        assert_eq!(after[0].track.local_path, local.local_path);
        assert_eq!(after[0].track.lrc_path, local.lrc_path);
    }
}
