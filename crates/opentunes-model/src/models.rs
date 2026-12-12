//! Core domain models shared across audio, download, library, UI, and shell layers.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Supported output audio formats (matching CLI & mobile parity).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase")]
pub enum AudioFormat {
    Mp3,
    Flac,
    Opus,
    Wav,
    M4a,
}

impl Default for AudioFormat {
    fn default() -> Self {
        Self::Mp3
    }
}

impl AudioFormat {
    pub fn as_ext(&self) -> &'static str {
        match self {
            Self::Mp3 => "mp3",
            Self::Flac => "flac",
            Self::Opus => "opus",
            Self::Wav => "wav",
            Self::M4a => "m4a",
        }
    }

    pub fn from_str_lossy(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "flac" => Self::Flac,
            "opus" | "ogg" => Self::Opus,
            "wav" => Self::Wav,
            "m4a" | "aac" | "mp4" => Self::M4a,
            _ => Self::Mp3,
        }
    }

    pub fn default_bitrate(&self) -> &'static str {
        match self {
            Self::Mp3 => "320k",
            Self::Opus => "lossless",
            Self::M4a => "native",
            Self::Flac | Self::Wav => "lossless",
        }
    }

    pub fn uses_selectable_bitrate(self) -> bool {
        matches!(self, Self::Mp3)
    }
}

/// Download task lifecycle state.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "camelCase")]
pub enum TrackStatus {
    Queued,
    Matching,
    Downloading,
    Converting,
    Tagging,
    Completed,
    Skipped,
    Paused,
    Cancelled,
    Failed,
}

impl TrackStatus {
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Skipped | Self::Cancelled | Self::Failed
        )
    }

    pub fn is_active(&self) -> bool {
        matches!(
            self,
            Self::Queued | Self::Matching | Self::Downloading | Self::Converting | Self::Tagging
        )
    }
}

/// Queue repeat mode.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "camelCase")]
pub enum RepeatMode {
    Off,
    All,
    One,
}

impl Default for RepeatMode {
    fn default() -> Self {
        Self::Off
    }
}

/// Canonical track metadata across search, streaming, downloads, and offline library.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TrackMetadata {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub artists: Vec<String>,
    #[serde(default = "default_album")]
    pub album: String,
    #[serde(default)]
    pub album_artist: String,
    #[serde(default)]
    pub duration_seconds: f64,
    #[serde(default = "default_one")]
    pub track_number: u32,
    #[serde(default = "default_one")]
    pub total_tracks: u32,
    #[serde(default = "default_one")]
    pub disc_number: u32,
    #[serde(default)]
    pub release_year: Option<String>,
    #[serde(default)]
    pub isrc: Option<String>,
    #[serde(default)]
    pub genre: Option<String>,
    #[serde(default)]
    pub cover_url: Option<String>,
    #[serde(default)]
    pub lyrics: Option<String>,
    #[serde(default)]
    pub source_url: Option<String>,
    #[serde(default)]
    pub source_id: Option<String>,
    #[serde(default = "default_provider")]
    pub source_provider: String,
    #[serde(default)]
    pub stream_id: Option<String>,
    #[serde(default)]
    pub local_path: Option<String>,
    #[serde(default)]
    pub lrc_path: Option<String>,
}

fn default_album() -> String {
    "Unknown Album".to_string()
}

fn default_one() -> u32 {
    1
}

fn default_provider() -> String {
    "catalog".to_string()
}

impl TrackMetadata {
    pub fn artist_str(&self) -> String {
        if self.artists.is_empty() {
            "Unknown Artist".to_string()
        } else {
            self.artists.join(", ")
        }
    }

    pub fn primary_artist(&self) -> &str {
        self.artists
            .first()
            .map(String::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("Unknown Artist")
    }

    pub fn resolved_album_artist(&self) -> &str {
        if self.album_artist.trim().is_empty() {
            self.primary_artist()
        } else {
            self.album_artist.as_str()
        }
    }

    pub fn is_downloaded(&self) -> bool {
        self.local_path
            .as_deref()
            .map(|p| !p.trim().is_empty())
            .unwrap_or(false)
    }

    /// Stable identity key used across stream cache, playlist order, and play stats.
    pub fn canonical_key(&self) -> String {
        if let Some(url) = self.source_url.as_deref().filter(|s| !s.trim().is_empty()) {
            return format!("url:{}", url.trim());
        }
        if let Some(sid) = self.stream_id.as_deref().filter(|s| !s.trim().is_empty()) {
            return format!("stream:{}", sid.trim());
        }
        if let Some(src_id) = self.source_id.as_deref().filter(|s| !s.trim().is_empty()) {
            return format!("id:{}:{}", self.source_provider, src_id.trim());
        }
        if !self.id.trim().is_empty() {
            return self.id.trim().to_string();
        }
        format!("meta:{}", self.signature_key())
    }

    /// Normalized title + primary artist signature for matching local offline tracks to remote metadata.
    pub fn signature_key(&self) -> String {
        let title = normalize_signature_part(&self.title);
        let artist = normalize_signature_part(self.primary_artist());
        format!("{title}::{artist}")
    }
}

fn normalize_signature_part(raw: &str) -> String {
    let mut cleaned = raw.trim().to_ascii_lowercase();
    for suffix in [" - topic", "(official audio)", "(official video)", "(lyrics)"] {
        cleaned = cleaned.replace(suffix, "");
    }
    cleaned
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c.is_whitespace() { c } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Imported or search-resolved playlist/album payload.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PlaylistInfo {
    pub id: String,
    pub title: String,
    #[serde(default = "default_unknown")]
    pub author: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub cover_url: Option<String>,
    #[serde(default)]
    pub tracks: Vec<TrackMetadata>,
    #[serde(default)]
    pub source_url: String,
    #[serde(default = "default_playlist_type")]
    pub source_type: String,
}

fn default_unknown() -> String {
    "Unknown".to_string()
}

fn default_playlist_type() -> String {
    "playlist".to_string()
}

/// User-facing library playlist record combining user playlists and downloaded folders.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PlaylistRecord {
    pub id: String,
    pub title: String,
    pub is_user_created: bool,
    pub cover_urls: Vec<String>,
    pub track_count: usize,
    pub downloaded_count: usize,
    pub tracks: Vec<TrackMetadata>,
    pub updated_at_ms: i64,
}

/// Persistent application & download settings (no appearance toggle bloat).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DownloadOptions {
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

impl Default for DownloadOptions {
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

impl DownloadOptions {
    pub fn clamped_concurrency(&self) -> usize {
        self.concurrent_downloads.clamp(1, 5) as usize
    }

    /// Parses requested MP3 bitrate (`320k`, `192k`, `128k`) cleanly, defaulting to 320 kbps.
    pub fn mp3_bitrate_kbps(&self) -> u32 {
        let digits: String = self
            .bitrate
            .chars()
            .filter(|c| c.is_ascii_digit())
            .collect();
        match digits.parse::<u32>().ok() {
            Some(128) => 128,
            Some(192) => 192,
            Some(256) => 256,
            _ => 320,
        }
    }
}

/// Snapshot of a single download task exposed to UI and progress aggregator.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DownloadTaskSnapshot {
    pub id: String,
    pub track: TrackMetadata,
    pub playlist_id: String,
    pub playlist_title: String,
    pub index: u32,
    pub total_tracks: u32,
    pub status: TrackStatus,
    pub progress_percent: f32,
    pub speed_mb_s: f64,
    pub speed_label: String,
    pub eta_seconds: Option<u64>,
    pub error_message: Option<String>,
    pub output_path: Option<String>,
}

/// Compact download manager summary rendered in the popover and desktop notification.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DownloadBatchSummary {
    pub is_visible: bool,
    pub header_label: String,
    pub active_task_id: Option<String>,
    pub active_track_title: String,
    pub completed_count: usize,
    #[serde(default)]
    pub failed_count: usize,
    pub total_count: usize,
    pub overall_progress: f32,
    pub smoothed_speed_mb_s: f64,
    pub speed_label: String,
    pub is_paused: bool,
    pub is_finished: bool,
    pub tasks: Vec<DownloadTaskSnapshot>,
}

impl Default for DownloadBatchSummary {
    fn default() -> Self {
        Self {
            is_visible: false,
            header_label: "Currently Downloading".to_string(),
            active_task_id: None,
            active_track_title: String::new(),
            completed_count: 0,
            failed_count: 0,
            total_count: 0,
            overall_progress: 0.0,
            smoothed_speed_mb_s: 0.0,
            speed_label: "0.0 MB/s".to_string(),
            is_paused: false,
            is_finished: false,
            tasks: Vec::new(),
        }
    }
}

/// Cached and resolved audio stream entry.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedStream {
    pub cache_key: String,
    pub stream_url: String,
    pub mime_type: String,
    pub codec: String,
    pub bitrate_bps: u64,
    pub expires_at_ms: i64,
    pub content_length: Option<u64>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    pub client_name: String,
}

/// High-precision VSync clock anchor for 60-144Hz+ lyric & scrubber interpolation.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct PlaybackClockAnchor {
    pub position_ms: u64,
    pub duration_ms: u64,
    pub captured_monotonic_ms: u64,
    pub is_playing: bool,
    pub playback_speed: f32,
}

/// Complete playback & queue state emitted to UI.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PlaybackSnapshot {
    pub current_track: Option<TrackMetadata>,
    pub is_playing: bool,
    pub is_buffering: bool,
    pub clock_anchor: PlaybackClockAnchor,
    pub shuffle: bool,
    pub repeat_mode: RepeatMode,
    pub volume: f32,
    pub muted: bool,
    pub queue: Vec<TrackMetadata>,
    pub current_queue_index: Option<usize>,
    pub active_playlist_id: Option<String>,
    pub error_message: Option<String>,
    pub last_start_latency_ms: Option<u64>,
}

impl Default for PlaybackSnapshot {
    fn default() -> Self {
        Self {
            current_track: None,
            is_playing: false,
            is_buffering: false,
            clock_anchor: PlaybackClockAnchor {
                position_ms: 0,
                duration_ms: 0,
                captured_monotonic_ms: 0,
                is_playing: false,
                playback_speed: 1.0,
            },
            shuffle: false,
            repeat_mode: RepeatMode::Off,
            volume: 1.0,
            muted: false,
            queue: Vec::new(),
            current_queue_index: None,
            active_playlist_id: None,
            error_message: None,
            last_start_latency_ms: None,
        }
    }
}

/// Single word timing span inside a synced lyric line.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LyricsWordSpan {
    pub text: String,
    pub start_ms: u64,
    pub end_ms: u64,
}

/// Single parsed lyric line with word-level timing spans.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LyricsLine {
    pub start_ms: u64,
    pub end_ms: u64,
    pub text: String,
    pub words: Vec<LyricsWordSpan>,
    pub is_word_synced: bool,
}

/// Fetched lyrics response from remote or local `.lrc` sidecar.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct FetchedLyrics {
    pub plain_lyrics: Option<String>,
    pub synced_lyrics: Option<String>,
    pub has_word_sync: bool,
    pub source: String,
}

/// Parsed lyrics document delivered to the player Lyrics panel.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LyricsDocument {
    pub track_id: String,
    pub plain_lyrics: Option<String>,
    pub synced_lrc: Option<String>,
    pub lines: Vec<LyricsLine>,
    pub source: String,
    pub has_native_word_sync: bool,
}

/// Tile rendered on the Home screen Speed Dial grid (max 3 pages, 9 tiles/page).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SpeedDialTile {
    pub id: String,
    pub kind: SpeedDialTileKind,
    pub title: String,
    pub subtitle: String,
    pub cover_urls: Vec<String>,
    pub playlist_id: Option<String>,
    pub track: Option<TrackMetadata>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum SpeedDialTileKind {
    Playlist,
    Track,
    RandomDice,
}

/// Page of Speed Dial tiles.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SpeedDialPage {
    pub page_index: usize,
    pub tiles: Vec<SpeedDialTile>,
}

/// Track entry on the `Most Repeated` shelf (`repeat_count >= 2`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct MostRepeatedTrack {
    pub track: TrackMetadata,
    pub repeat_count: u32,
    pub last_played_ms: i64,
}

/// Safe deletion preview & execution plan for a playlist.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PlaylistDeletionPlan {
    pub playlist_id: String,
    pub playlist_title: String,
    pub downloaded_tracks_to_delete: Vec<TrackMetadata>,
    pub shared_tracks_kept: Vec<TrackMetadata>,
    pub stream_only_tracks: Vec<TrackMetadata>,
    pub lrc_paths_to_delete: Vec<String>,
}

/// Parsed external media URL classification.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum ParsedExternalUrl {
    Track { provider_id: String, entity_id: String, original_url: String },
    Playlist { provider_id: String, entity_id: String, original_url: String },
    Album { provider_id: String, entity_id: String, original_url: String },
    Artist { provider_id: String, entity_id: String, original_url: String },
}

/// Library snapshot payload returned to the UI.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct LibrarySnapshot {
    pub downloaded_tracks: Vec<TrackMetadata>,
    pub playlists: Vec<PlaylistRecord>,
    pub speed_dial_pages: Vec<SpeedDialPage>,
    pub most_repeated: Vec<MostRepeatedTrack>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_lrc_defaults_to_true_and_concurrency_clamped() {
        let opts = DownloadOptions::default();
        assert!(opts.save_lrc);
        assert_eq!(opts.clamped_concurrency(), 3);

        let low = DownloadOptions { concurrent_downloads: 0, ..Default::default() };
        let high = DownloadOptions { concurrent_downloads: 99, ..Default::default() };
        assert_eq!(low.clamped_concurrency(), 1);
        assert_eq!(high.clamped_concurrency(), 5);
    }

    #[test]
    fn track_signature_normalizes_noise_tokens() {
        let a = TrackMetadata {
            id: "1".into(),
            title: "Midnight City (Official Audio)".into(),
            artists: vec!["M83 - Topic".into()],
            ..empty_track()
        };
        let b = TrackMetadata {
            id: "2".into(),
            title: "Midnight City".into(),
            artists: vec!["M83".into()],
            ..empty_track()
        };
        assert_eq!(a.signature_key(), b.signature_key());
    }

    fn empty_track() -> TrackMetadata {
        TrackMetadata {
            id: String::new(),
            title: String::new(),
            artists: Vec::new(),
            album: default_album(),
            album_artist: String::new(),
            duration_seconds: 0.0,
            track_number: 1,
            total_tracks: 1,
            disc_number: 1,
            release_year: None,
            isrc: None,
            genre: None,
            cover_url: None,
            lyrics: None,
            source_url: None,
            source_id: None,
            source_provider: default_provider(),
            stream_id: None,
            local_path: None,
            lrc_path: None,
        }
    }
}
