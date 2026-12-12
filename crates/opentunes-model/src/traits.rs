//! Clean-room generic provider, pipeline, and lyrics trait abstractions.

use crate::error::AppResult;
use crate::models::{
    DownloadOptions, FetchedLyrics, ParsedExternalUrl, PlaylistInfo, ResolvedStream, TrackMetadata,
};
use async_trait::async_trait;
use std::path::{Path, PathBuf};

/// Parses external media URLs into provider-neutral entity descriptors.
pub trait ExternalUrlParser: Send + Sync {
    fn parse_url(&self, input: &str) -> Option<ParsedExternalUrl>;
    fn is_media_url(&self, input: &str) -> bool {
        self.parse_url(input).is_some()
    }
}

/// Resolves remote track/playlist metadata and catalog search queries.
#[async_trait]
pub trait MetadataProvider: Send + Sync {
    fn provider_id(&self) -> &str;
    fn can_handle_url(&self, url: &str) -> bool;
    async fn search_tracks(&self, query: &str, limit: usize) -> AppResult<Vec<TrackMetadata>>;
    /// Searches extended/alternate catalog tiers when primary search hits unavailable uploads.
    async fn search_fallback_tracks(
        &self,
        query: &str,
        limit: usize,
    ) -> AppResult<Vec<TrackMetadata>> {
        self.search_tracks(query, limit).await
    }
    async fn resolve_url(&self, url: &str) -> AppResult<PlaylistInfo>;
}

/// Resolves direct playable audio stream endpoints for a track.
#[async_trait]
pub trait StreamResolver: Send + Sync {
    async fn resolve_stream(
        &self,
        track: &TrackMetadata,
        force_refresh: bool,
    ) -> AppResult<ResolvedStream>;

    async fn pre_resolve_top(&self, tracks: &[TrackMetadata]);
    async fn warm_up(&self);
    fn invalidate_url(&self, url: &str);
}

/// Imports external playlists/albums/tracks via registered metadata providers.
#[async_trait]
pub trait PlaylistImporter: Send + Sync {
    async fn import_playlist(&self, url: &str) -> AppResult<PlaylistInfo>;
}

/// Combined catalog & stream media provider contract.
#[async_trait]
pub trait MediaProvider: MetadataProvider + StreamResolver {}

/// Fetches plain and synced lyrics for a track.
#[async_trait]
pub trait LyricsProvider: Send + Sync {
    async fn fetch_lyrics(&self, track: &TrackMetadata) -> Option<FetchedLyrics>;
}

/// Pure-Rust audio conversion & metadata tagging pipeline for downloaded tracks.
#[async_trait]
pub trait AudioPipeline: Send + Sync {
    async fn process_and_tag(
        &self,
        raw_audio_path: &Path,
        dest_audio_path: &Path,
        track: &TrackMetadata,
        options: &DownloadOptions,
        cover_bytes: Option<&[u8]>,
        plain_lyrics: Option<&str>,
    ) -> AppResult<PathBuf>;
}
