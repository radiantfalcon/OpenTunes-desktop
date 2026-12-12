//! Speed Dial 3x3 paged grid planner (max 3 pages / 27 tiles).

use opentunes_model::{
    PlaylistRecord, SpeedDialPage, SpeedDialTile, SpeedDialTileKind, TrackMetadata,
};
use std::collections::HashSet;

pub const MAX_SPEED_DIAL_PAGES: usize = 3;
pub const TILES_PER_PAGE: usize = 9;
pub const MAX_SPEED_DIAL_TILES: usize = MAX_SPEED_DIAL_PAGES * TILES_PER_PAGE;

/// Plans up to 3 pages (9 tiles/page, <= 27 total) of Speed Dial tiles for the Home view.
#[derive(Debug, Clone, Copy, Default)]
pub struct SpeedDialPlanner;

impl SpeedDialPlanner {
    /// Builds Speed Dial pages placing previously played playlists top-left, track tiles next,
    /// and a `RandomDice` tile in the bottom-right slot of page 1 (or trailing slot when page 1 has < 9 tiles).
    pub fn build_pages(
        recent_playlists: &[PlaylistRecord],
        recent_tracks: &[TrackMetadata],
        library_tracks: &[TrackMetadata],
        recommendations: &[TrackMetadata],
    ) -> Vec<SpeedDialPage> {
        let max_content_tiles = MAX_SPEED_DIAL_TILES - 1;
        let mut content: Vec<SpeedDialTile> = Vec::with_capacity(max_content_tiles);

        let mut seen_playlists = HashSet::new();
        for playlist in recent_playlists {
            if content.len() >= max_content_tiles {
                break;
            }
            if !seen_playlists.insert(playlist.id.clone()) {
                continue;
            }
            content.push(playlist_tile(playlist));
        }

        let mut seen_tracks = HashSet::new();
        for track in recent_tracks
            .iter()
            .chain(library_tracks.iter())
            .chain(recommendations.iter())
        {
            if content.len() >= max_content_tiles {
                break;
            }
            let dedup_key = track.canonical_key();
            if !seen_tracks.insert(dedup_key) {
                continue;
            }
            if !track.id.trim().is_empty() {
                seen_tracks.insert(track.id.trim().to_string());
            }
            content.push(track_tile(track));
        }

        let page1_content_count = content.len().min(TILES_PER_PAGE - 1);
        let mut page1_tiles = content[..page1_content_count].to_vec();
        page1_tiles.push(random_dice_tile());

        let mut pages = vec![SpeedDialPage {
            page_index: 0,
            tiles: page1_tiles,
        }];

        for (idx, chunk) in content[page1_content_count..]
            .chunks(TILES_PER_PAGE)
            .take(MAX_SPEED_DIAL_PAGES - 1)
            .enumerate()
        {
            pages.push(SpeedDialPage {
                page_index: idx + 1,
                tiles: chunk.to_vec(),
            });
        }

        pages
    }
}

fn playlist_tile(playlist: &PlaylistRecord) -> SpeedDialTile {
    let subtitle = if playlist.track_count == 1 {
        "1 song".to_string()
    } else {
        format!("{} songs", playlist.track_count)
    };
    SpeedDialTile {
        id: format!("playlist:{}", playlist.id),
        kind: SpeedDialTileKind::Playlist,
        title: playlist.title.clone(),
        subtitle,
        cover_urls: playlist.cover_urls.iter().take(4).cloned().collect(),
        playlist_id: Some(playlist.id.clone()),
        track: None,
    }
}

fn track_tile(track: &TrackMetadata) -> SpeedDialTile {
    let cover_urls = track
        .cover_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| vec![s.to_string()])
        .unwrap_or_default();

    SpeedDialTile {
        id: format!("track:{}", track.canonical_key()),
        kind: SpeedDialTileKind::Track,
        title: track.title.clone(),
        subtitle: track.artist_str(),
        cover_urls,
        playlist_id: None,
        track: Some(track.clone()),
    }
}

/// Convenience helper constructing a single `RandomDice` tile.
pub fn random_dice_tile() -> SpeedDialTile {
    SpeedDialTile {
        id: "random-dice".to_string(),
        kind: SpeedDialTileKind::RandomDice,
        title: "Random Play".to_string(),
        subtitle: "Play something random".to_string(),
        cover_urls: Vec::new(),
        playlist_id: None,
        track: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_track(id: &str, title: &str, artist: &str) -> TrackMetadata {
        TrackMetadata {
            id: id.to_string(),
            title: title.to_string(),
            artists: vec![artist.to_string()],
            album: "Test Album".to_string(),
            album_artist: artist.to_string(),
            duration_seconds: 180.0,
            track_number: 1,
            total_tracks: 1,
            disc_number: 1,
            release_year: None,
            isrc: None,
            genre: None,
            cover_url: Some(format!("/covers/{id}.jpg")),
            lyrics: None,
            source_url: Some(format!("https://catalog.example.org/track/{id}")),
            source_id: Some(id.to_string()),
            source_provider: "catalog".to_string(),
            stream_id: None,
            local_path: Some(format!("/music/{id}.mp3")),
            lrc_path: None,
        }
    }

    fn make_playlist(id: &str, title: &str, count: usize) -> PlaylistRecord {
        PlaylistRecord {
            id: id.to_string(),
            title: title.to_string(),
            is_user_created: true,
            cover_urls: vec![format!("/covers/{id}.jpg")],
            track_count: count,
            downloaded_count: count,
            tracks: Vec::new(),
            updated_at_ms: 100,
        }
    }

    #[test]
    fn puts_recent_playlists_top_left_and_random_dice_in_trailing_slot_when_small() {
        let playlists = vec![
            make_playlist("pl-1", "Night Drive", 8),
            make_playlist("pl-2", "Focus", 5),
        ];
        let recent = vec![make_track("t1", "Song 1", "Artist A")];
        let library = vec![
            make_track("t1", "Song 1", "Artist A"), // duplicate should be deduplicated
            make_track("t2", "Song 2", "Artist B"),
        ];

        let pages = SpeedDialPlanner::build_pages(&playlists, &recent, &library, &[]);
        assert_eq!(pages.len(), 1);
        let page1 = &pages[0];
        assert_eq!(page1.page_index, 0);
        // 2 playlists + 2 unique tracks + 1 RandomDice = 5 tiles
        assert_eq!(page1.tiles.len(), 5);
        assert_eq!(page1.tiles[0].kind, SpeedDialTileKind::Playlist);
        assert_eq!(page1.tiles[0].playlist_id.as_deref(), Some("pl-1"));
        assert_eq!(page1.tiles[1].kind, SpeedDialTileKind::Playlist);
        assert_eq!(page1.tiles[1].playlist_id.as_deref(), Some("pl-2"));
        assert_eq!(page1.tiles[2].kind, SpeedDialTileKind::Track);
        assert_eq!(page1.tiles[3].kind, SpeedDialTileKind::Track);
        assert_eq!(page1.tiles[4].kind, SpeedDialTileKind::RandomDice);
    }

    #[test]
    fn caps_at_three_pages_27_tiles_with_random_dice_bottom_right_on_page_one() {
        let playlists = vec![
            make_playlist("pl-a", "Favorites", 12),
            make_playlist("pl-b", "Chill", 7),
        ];
        let recents: Vec<TrackMetadata> = (0..10)
            .map(|i| make_track(&format!("r-{i}"), &format!("Recent {i}"), "Artist"))
            .collect();
        let library: Vec<TrackMetadata> = (0..25)
            .map(|i| make_track(&format!("l-{i}"), &format!("Library {i}"), "Artist"))
            .collect();
        let recs: Vec<TrackMetadata> = (0..15)
            .map(|i| make_track(&format!("rec-{i}"), &format!("Rec {i}"), "Artist"))
            .collect();

        let pages = SpeedDialPlanner::build_pages(&playlists, &recents, &library, &recs);
        assert_eq!(pages.len(), 3);

        let total_tiles: usize = pages.iter().map(|p| p.tiles.len()).sum();
        assert_eq!(total_tiles, 27);
        assert!(pages.iter().all(|p| p.tiles.len() <= 9));

        // Top-left playlists on page 1
        assert_eq!(pages[0].tiles[0].playlist_id.as_deref(), Some("pl-a"));
        assert_eq!(pages[0].tiles[1].playlist_id.as_deref(), Some("pl-b"));

        // Bottom-right (index 8) of page 1 must be RandomDice
        assert_eq!(pages[0].tiles.len(), 9);
        assert_eq!(pages[0].tiles[8].kind, SpeedDialTileKind::RandomDice);

        // No duplicate RandomDice on pages 2 or 3
        for page in &pages[1..] {
            assert!(page
                .tiles
                .iter()
                .all(|t| t.kind != SpeedDialTileKind::RandomDice));
        }
    }

    #[test]
    fn empty_library_still_produces_single_page_with_random_dice_trailing() {
        let pages = SpeedDialPlanner::build_pages(&[], &[], &[], &[]);
        assert_eq!(pages.len(), 1);
        assert_eq!(pages[0].tiles.len(), 1);
        assert_eq!(pages[0].tiles[0].kind, SpeedDialTileKind::RandomDice);
    }
}
