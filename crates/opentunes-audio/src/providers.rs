//! Open catalog, declarative HTTP, and composite media providers with coalesced resolution.

use crate::client_policy::{
    classify_provider_error, ClientProfile, ClientProfilePolicy, FailureClassification,
};
use crate::http_pool::{build_http_client_with_redirects, warm_up, DEFAULT_HTTP_TIMEOUT};
use crate::matcher::{build_search_queries, AudioMatcher, MatchCandidate};
use crate::native_providers::{EmbedCatalogProvider, PrimaryCatalogProvider};
use crate::stream_cache::{
    current_unix_ms, parse_expiry_from_url_ms, StreamUrlCache, DEFAULT_FALLBACK_TTL_MS,
};
use crate::url_parser::{DefaultExternalUrlParser, UrlPatternRule};
use async_trait::async_trait;
use opentunes_model::{
    AppError, AppResult, ExternalUrlParser, MediaProvider, MetadataProvider, ParsedExternalUrl,
    PlaylistImporter, PlaylistInfo, ResolvedStream, TrackMetadata,
};
use parking_lot::Mutex;
use reqwest::{redirect::Policy, Client, Method};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::{watch, Mutex as AsyncMutex, RwLock as AsyncRwLock, Semaphore};
use tokio::task::JoinSet;
use url::Url;

pub use opentunes_model::StreamResolver;

/// Default open decentralized music catalog API base URL.
pub const DEFAULT_OPEN_CATALOG_BASE_URL: &str = "https://api.audius.co/v1";

/// Environment variable overriding `{config_dir}/providers.json`.
pub const PROVIDERS_CONFIG_ENV: &str = "OPENTUNES_PROVIDERS_CONFIG";

/// Single recorded stream latency telemetry sample.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct StreamLatencyRecord {
    pub track_id: String,
    pub provider_id: String,
    pub client_name: String,
    pub codec: String,
    pub cache_hit: bool,
    pub resolve_ms: u64,
    pub first_byte_ms: Option<u64>,
    pub decode_ready_ms: Option<u64>,
    pub recorded_at_ms: i64,
}

const MAX_LATENCY_RECORDS: usize = 128;

/// Thread-safe ring buffer tracing per-stage stream startup latency.
#[derive(Debug, Default)]
pub struct StreamLatencyTracer {
    records: Mutex<VecDeque<StreamLatencyRecord>>,
}

impl StreamLatencyTracer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record(&self, entry: StreamLatencyRecord) {
        let mut guard = self.records.lock();
        if guard.len() >= MAX_LATENCY_RECORDS {
            guard.pop_front();
        }
        guard.push_back(entry);
    }

    pub fn recent(&self) -> Vec<StreamLatencyRecord> {
        self.records.lock().iter().cloned().collect()
    }
}

fn value_as_non_empty_string(val: &Value) -> Option<String> {
    match val {
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn value_as_f64(val: &Value) -> Option<f64> {
    match val {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}

fn value_as_u64(val: &Value) -> Option<u64> {
    match val {
        Value::Number(n) => n.as_u64().or_else(|| n.as_f64().map(|f| f.max(0.0) as u64)),
        Value::String(s) => s.trim().parse::<u64>().ok(),
        _ => None,
    }
}

fn infer_mime_and_codec(raw_url: &str, content_type: Option<&str>) -> (String, String) {
    if let Some(ct) = content_type {
        let lower = ct.to_ascii_lowercase();
        if lower.contains("opus") || lower.contains("webm") {
            return (ct.to_string(), "opus".into());
        }
        if lower.contains("mp4") || lower.contains("aac") {
            return (ct.to_string(), "aac".into());
        }
        if lower.contains("flac") {
            return (ct.to_string(), "flac".into());
        }
        if lower.contains("ogg") {
            return (ct.to_string(), "vorbis".into());
        }
        if lower.contains("wav") {
            return (ct.to_string(), "pcm".into());
        }
        if lower.contains("mpeg") || lower.contains("mp3") {
            return (ct.to_string(), "mp3".into());
        }
    }

    let path_lower = Url::parse(raw_url)
        .map(|u| u.path().to_ascii_lowercase())
        .unwrap_or_else(|_| raw_url.to_ascii_lowercase());
    if path_lower.ends_with(".webm") || path_lower.ends_with(".opus") {
        ("audio/webm".into(), "opus".into())
    } else if path_lower.ends_with(".ogg") {
        ("audio/ogg".into(), "vorbis".into())
    } else if path_lower.ends_with(".m4a") || path_lower.ends_with(".mp4") {
        ("audio/mp4".into(), "aac".into())
    } else if path_lower.ends_with(".flac") {
        ("audio/flac".into(), "flac".into())
    } else if path_lower.ends_with(".wav") {
        ("audio/wav".into(), "pcm".into())
    } else {
        ("audio/mpeg".into(), "mp3".into())
    }
}

fn parse_open_catalog_track(item: &Value) -> Option<TrackMetadata> {
    let id = extract_json_path(item, "id").and_then(value_as_non_empty_string)?;
    let title = extract_json_path(item, "title")
        .and_then(value_as_non_empty_string)
        .unwrap_or_else(|| "Untitled Track".into());
    let artist = extract_json_path(item, "user.name|user.handle")
        .and_then(value_as_non_empty_string)
        .unwrap_or_else(|| "Unknown Artist".into());
    let duration_seconds = extract_json_path(item, "duration")
        .and_then(value_as_f64)
        .unwrap_or(0.0);
    let genre = extract_json_path(item, "genre").and_then(value_as_non_empty_string);
    let cover_url = extract_json_path(item, "artwork.1000x1000|artwork.480x480|artwork.150x150")
        .and_then(value_as_non_empty_string);
    let source_url = extract_json_path(item, "permalink")
        .and_then(value_as_non_empty_string)
        .map(|p| {
            if p.starts_with("http://") || p.starts_with("https://") {
                p
            } else {
                format!("https://audius.co/{}", p.trim_start_matches('/'))
            }
        });

    Some(TrackMetadata {
        id: id.clone(),
        title,
        artists: vec![artist],
        album: "Unknown Album".into(),
        album_artist: String::new(),
        duration_seconds,
        track_number: 1,
        total_tracks: 1,
        disc_number: 1,
        release_year: extract_json_path(item, "release_date")
            .and_then(value_as_non_empty_string)
            .and_then(|s| s.get(..4).map(str::to_string)),
        isrc: extract_json_path(item, "isrc").and_then(value_as_non_empty_string),
        genre,
        cover_url,
        lyrics: None,
        source_url,
        source_id: Some(id.clone()),
        source_provider: "open-catalog".into(),
        stream_id: Some(id),
        local_path: None,
        lrc_path: None,
    })
}

/// Clean-room open catalog provider targeting the Audius v1 JSON API.
#[derive(Debug, Clone)]
pub struct OpenCatalogProvider {
    base_url: String,
    client: Client,
    no_redirect_client: Client,
    app_name: String,
}

impl OpenCatalogProvider {
    pub fn new(client: Client) -> Self {
        Self::with_base_url(DEFAULT_OPEN_CATALOG_BASE_URL, client)
    }

    pub fn with_base_url(base_url: impl Into<String>, client: Client) -> Self {
        let no_redirect_client =
            build_http_client_with_redirects(DEFAULT_HTTP_TIMEOUT, Policy::none())
                .unwrap_or_else(|_| client.clone());
        Self {
            base_url: base_url.into().trim_end_matches('/').to_string(),
            client,
            no_redirect_client,
            app_name: "OpenTunes".to_string(),
        }
    }

    pub async fn trending_tracks(&self, limit: usize) -> AppResult<Vec<TrackMetadata>> {
        let capped = limit.max(1);
        let url = format!("{}/tracks/trending", self.base_url);
        let resp = self
            .client
            .get(&url)
            .query(&[
                ("limit", capped.to_string()),
                ("app_name", self.app_name.clone()),
            ])
            .send()
            .await
            .map_err(|e| AppError::Network(e.to_string()))?;

        let status = resp.status();
        if !status.is_success() {
            return Err(AppError::HttpStatus {
                status: status.as_u16(),
                message: format!("trending tracks request failed with {status}"),
            });
        }

        let json: Value = resp
            .json()
            .await
            .map_err(|e| AppError::ExternalProvider(format!("invalid trending JSON: {e}")))?;
        let items = json
            .get("data")
            .and_then(Value::as_array)
            .ok_or_else(|| AppError::ExternalProvider("missing data array".into()))?;
        Ok(items
            .iter()
            .filter_map(parse_open_catalog_track)
            .take(capped)
            .collect())
    }

    async fn fetch_json(&self, url: &str, query: &[(&str, String)]) -> AppResult<Value> {
        let resp = self
            .client
            .get(url)
            .query(query)
            .send()
            .await
            .map_err(|e| AppError::Network(e.to_string()))?;
        let status = resp.status();
        if !status.is_success() {
            return Err(AppError::HttpStatus {
                status: status.as_u16(),
                message: format!("open-catalog request failed ({status})"),
            });
        }
        resp.json::<Value>()
            .await
            .map_err(|e| AppError::ExternalProvider(format!("invalid JSON response: {e}")))
    }
}

impl OpenCatalogProvider {
    fn strip_base_path(&self, candidate: &str) -> Option<String> {
        let base_url = reqwest::Url::parse(&self.base_url).ok()?;
        let parsed = reqwest::Url::parse(candidate).ok()?;
        if parsed.scheme() != base_url.scheme()
            || parsed.host_str() != base_url.host_str()
            || parsed.port_or_known_default() != base_url.port_or_known_default()
        {
            return None;
        }
        let base_path = base_url.path().trim_end_matches('/');
        let cand_path = parsed.path();
        let rel_path = if base_path.is_empty() {
            cand_path
        } else if cand_path == base_path {
            ""
        } else {
            cand_path.strip_prefix(&format!("{base_path}/"))?
        };
        Some(match parsed.query() {
            Some(q) => format!("{rel_path}?{q}"),
            None => rel_path.to_string(),
        })
    }
}

#[async_trait]
impl MetadataProvider for OpenCatalogProvider {
    fn provider_id(&self) -> &str {
        "open-catalog"
    }

    fn can_handle_url(&self, url: &str) -> bool {
        let trimmed = url.trim();
        if self.strip_base_path(trimmed).is_some() {
            return true;
        }
        matches!(
            DefaultExternalUrlParser::default().parse_url(trimmed),
            Some(
                ParsedExternalUrl::Track { ref provider_id, .. }
                    | ParsedExternalUrl::Playlist { ref provider_id, .. }
                    | ParsedExternalUrl::Album { ref provider_id, .. }
                    | ParsedExternalUrl::Artist { ref provider_id, .. }
            ) if provider_id == "open-catalog"
        )
    }

    async fn search_tracks(&self, query: &str, limit: usize) -> AppResult<Vec<TrackMetadata>> {
        let trimmed = query.trim();
        if trimmed.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }

        let url = format!("{}/tracks/search", self.base_url);
        let json = self
            .fetch_json(
                &url,
                &[
                    ("query", trimmed.to_string()),
                    ("limit", limit.to_string()),
                    ("app_name", self.app_name.clone()),
                ],
            )
            .await?;

        let items = json
            .get("data")
            .and_then(Value::as_array)
            .ok_or_else(|| AppError::ExternalProvider("missing search data array".into()))?;
        Ok(items
            .iter()
            .filter_map(parse_open_catalog_track)
            .take(limit)
            .collect())
    }

    async fn resolve_url(&self, url: &str) -> AppResult<PlaylistInfo> {
        let trimmed = url.trim();
        let endpoint = if let Some(rel) = self.strip_base_path(trimmed) {
            let clean_base = self.base_url.trim_end_matches('/');
            if rel.is_empty() {
                clean_base.to_string()
            } else {
                format!("{clean_base}/{}", rel.trim_start_matches('/'))
            }
        } else {
            match DefaultExternalUrlParser::default().parse_url(trimmed) {
                Some(ParsedExternalUrl::Playlist { entity_id, .. })
                | Some(ParsedExternalUrl::Album { entity_id, .. }) => {
                    if entity_id.contains('/') {
                        format!("{}/resolve", self.base_url)
                    } else {
                        format!("{}/playlists/{entity_id}", self.base_url)
                    }
                }
                Some(ParsedExternalUrl::Track { entity_id, .. }) => {
                    if entity_id.contains('/') {
                        format!("{}/resolve", self.base_url)
                    } else {
                        format!("{}/tracks/{entity_id}", self.base_url)
                    }
                }
                Some(ParsedExternalUrl::Artist { entity_id, .. }) => {
                    if !entity_id.is_empty() && entity_id.chars().all(|c| c.is_ascii_digit()) {
                        format!("{}/users/{entity_id}/tracks", self.base_url)
                    } else {
                        format!("{}/resolve", self.base_url)
                    }
                }
                None => {
                    return Err(AppError::Validation(format!(
                        "unsupported open-catalog URL: {trimmed}"
                    )));
                }
            }
        };

        let mut query = vec![("app_name", self.app_name.clone())];
        if endpoint.ends_with("/resolve") {
            query.push(("url", trimmed.to_string()));
        }

        let json = self.fetch_json(&endpoint, &query).await?;
        let data = json.get("data").unwrap_or(&json);
        let entry = match data {
            Value::Array(arr) if !arr.is_empty() && arr[0].get("tracks").is_some() => &arr[0],
            Value::Array(arr) => {
                let tracks: Vec<TrackMetadata> =
                    arr.iter().filter_map(parse_open_catalog_track).collect();
                let author = tracks
                    .first()
                    .map(|t| t.primary_artist().to_string())
                    .unwrap_or_else(|| "Unknown".into());
                return Ok(PlaylistInfo {
                    id: trimmed.to_string(),
                    title: format!("{author} Tracks"),
                    author,
                    description: String::new(),
                    cover_url: tracks.first().and_then(|t| t.cover_url.clone()),
                    tracks,
                    source_url: trimmed.to_string(),
                    source_type: "artist".into(),
                });
            }
            other => other,
        };

        if let Some(raw_tracks) = entry.get("tracks").and_then(Value::as_array) {
            let id = extract_json_path(entry, "id")
                .and_then(value_as_non_empty_string)
                .unwrap_or_else(|| trimmed.to_string());
            let title = extract_json_path(entry, "playlist_name|title|name")
                .and_then(value_as_non_empty_string)
                .unwrap_or_else(|| "Imported Playlist".into());
            let author = extract_json_path(entry, "user.name|user.handle|author")
                .and_then(value_as_non_empty_string)
                .unwrap_or_else(|| "Unknown".into());
            let description = extract_json_path(entry, "description")
                .and_then(value_as_non_empty_string)
                .unwrap_or_default();
            let cover_url = extract_json_path(
                entry,
                "artwork.1000x1000|artwork.480x480|artwork.150x150",
            )
            .and_then(value_as_non_empty_string);
            let tracks: Vec<TrackMetadata> = raw_tracks
                .iter()
                .filter_map(parse_open_catalog_track)
                .collect();
            return Ok(PlaylistInfo {
                id,
                title,
                author,
                description,
                cover_url: cover_url.or_else(|| tracks.first().and_then(|t| t.cover_url.clone())),
                tracks,
                source_url: trimmed.to_string(),
                source_type: if extract_json_path(entry, "is_album")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                {
                    "album".into()
                } else {
                    "playlist".into()
                },
            });
        }

        if let Some(track) = parse_open_catalog_track(entry) {
            return Ok(PlaylistInfo {
                id: track.id.clone(),
                title: track.title.clone(),
                author: track.primary_artist().to_string(),
                description: String::new(),
                cover_url: track.cover_url.clone(),
                tracks: vec![track],
                source_url: trimmed.to_string(),
                source_type: "track".into(),
            });
        }

        Err(AppError::NotFound(format!(
            "no playlist or track payload found at {trimmed}"
        )))
    }
}

#[async_trait]
impl StreamResolver for OpenCatalogProvider {
    async fn resolve_stream(
        &self,
        track: &TrackMetadata,
        _force_refresh: bool,
    ) -> AppResult<ResolvedStream> {
        let track_id = track
            .stream_id
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| track.source_id.as_deref().filter(|s| !s.trim().is_empty()))
            .unwrap_or(&track.id);
        if track_id.trim().is_empty() {
            return Err(AppError::StreamUnavailable(
                "track has no stream identifier".into(),
            ));
        }

        let url = format!("{}/tracks/{track_id}/stream", self.base_url);
        let resp = self
            .no_redirect_client
            .get(&url)
            .send()
            .await
            .map_err(|e| AppError::Network(e.to_string()))?;

        let status = resp.status();
        let now_ms = current_unix_ms();

        if status.is_redirection() {
            let location = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|h| h.to_str().ok())
                .ok_or_else(|| {
                    AppError::StreamUnavailable("redirect response missing Location header".into())
                })?;

            let resolved_url = Url::parse(location)
                .or_else(|_| Url::parse(&self.base_url).and_then(|base| base.join(location)))
                .map(|u| u.to_string())
                .unwrap_or_else(|_| location.to_string());

            let expires_at_ms = parse_expiry_from_url_ms(&resolved_url)
                .unwrap_or_else(|| now_ms.saturating_add(DEFAULT_FALLBACK_TTL_MS));
            let (mime_type, codec) = infer_mime_and_codec(&resolved_url, None);

            return Ok(ResolvedStream {
                cache_key: track.canonical_key(),
                stream_url: resolved_url,
                mime_type,
                codec,
                bitrate_bps: 320_000,
                expires_at_ms,
                content_length: None,
                headers: BTreeMap::new(),
                client_name: self.provider_id().to_string(),
            });
        }

        if status.is_success() {
            let content_type = resp
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|h| h.to_str().ok())
                .map(str::to_string);
            let content_length = resp.content_length();
            let final_url = resp.url().to_string();
            let expires_at_ms = parse_expiry_from_url_ms(&final_url)
                .unwrap_or_else(|| now_ms.saturating_add(DEFAULT_FALLBACK_TTL_MS));
            let (mime_type, codec) = infer_mime_and_codec(&final_url, content_type.as_deref());

            return Ok(ResolvedStream {
                cache_key: track.canonical_key(),
                stream_url: final_url,
                mime_type,
                codec,
                bitrate_bps: 320_000,
                expires_at_ms,
                content_length,
                headers: BTreeMap::new(),
                client_name: self.provider_id().to_string(),
            });
        }

        Err(AppError::HttpStatus {
            status: status.as_u16(),
            message: format!("open-catalog stream error for {track_id}"),
        })
    }

    async fn pre_resolve_top(&self, _tracks: &[TrackMetadata]) {}

    async fn warm_up(&self) {
        let urls = vec![format!(
            "{}/tracks/trending?limit=1&app_name={}",
            self.base_url, self.app_name
        )];
        let _ = warm_up(&self.client, &urls).await;
    }

    fn invalidate_url(&self, _url: &str) {}
}

#[async_trait]
impl MediaProvider for OpenCatalogProvider {}

/// Root JSON configuration file loaded from `{config_dir}/providers.json` or `OPENTUNES_PROVIDERS_CONFIG`.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ProvidersConfigFile {
    #[serde(default)]
    pub providers: Vec<ConfigurableProviderConfig>,
}

/// Declarative track JSON field dot-paths.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrackFieldMap {
    #[serde(default = "default_id_path")]
    pub id_path: String,
    #[serde(default = "default_title_path")]
    pub title_path: String,
    #[serde(default = "default_artist_path")]
    pub artist_path: String,
    #[serde(default)]
    pub album_path: Option<String>,
    #[serde(default = "default_duration_path")]
    pub duration_path: String,
    #[serde(default)]
    pub cover_path: Option<String>,
    #[serde(default)]
    pub url_path: Option<String>,
    #[serde(default)]
    pub stream_id_path: Option<String>,
}

impl Default for TrackFieldMap {
    fn default() -> Self {
        Self {
            id_path: default_id_path(),
            title_path: default_title_path(),
            artist_path: default_artist_path(),
            album_path: None,
            duration_path: default_duration_path(),
            cover_path: None,
            url_path: None,
            stream_id_path: None,
        }
    }
}

fn default_id_path() -> String {
    "id".into()
}
fn default_title_path() -> String {
    "title".into()
}
fn default_artist_path() -> String {
    "artist|author".into()
}
fn default_duration_path() -> String {
    "duration|durationSeconds".into()
}

/// Declarative HTTP request template for search or paginated playlist import.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EndpointTemplate {
    #[serde(default = "default_get")]
    pub method: String,
    pub url_template: String,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub body_template: Option<Value>,
    #[serde(default)]
    pub items_path: Option<String>,
    #[serde(default)]
    pub continuation_token_path: Option<String>,
    #[serde(default)]
    pub max_pages: Option<usize>,
    #[serde(default)]
    pub playlist_title_path: Option<String>,
    #[serde(default)]
    pub playlist_author_path: Option<String>,
    #[serde(default)]
    pub playlist_cover_path: Option<String>,
    #[serde(default)]
    pub field_map: TrackFieldMap,
}

fn default_get() -> String {
    "GET".into()
}

/// Declarative HTTP endpoint for stream resolution.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamEndpointConfig {
    #[serde(default = "default_get")]
    pub method: String,
    pub url_template: String,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub body_template: Option<Value>,
    pub streams_path: String,
    #[serde(default = "default_url_path")]
    pub url_path: String,
    #[serde(default = "default_mime_path")]
    pub mime_path: String,
    #[serde(default)]
    pub codec_path: Option<String>,
    #[serde(default = "default_bitrate_path")]
    pub bitrate_path: String,
    #[serde(default)]
    pub content_length_path: Option<String>,
    #[serde(default)]
    pub expires_in_sec_path: Option<String>,
    #[serde(default)]
    pub error_reason_path: Option<String>,
    #[serde(default)]
    pub error_status_path: Option<String>,
}

fn default_url_path() -> String {
    "url".into()
}
fn default_mime_path() -> String {
    "mimeType|mime_type".into()
}
fn default_bitrate_path() -> String {
    "bitrate|bitrateBps|bitrate_bps".into()
}

/// Declarative provider definition loaded from external JSON config.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigurableProviderConfig {
    pub provider_id: String,
    #[serde(default)]
    pub display_name: String,
    #[serde(default)]
    pub url_rules: Vec<UrlPatternRule>,
    #[serde(default)]
    pub warmup_url: Option<String>,
    #[serde(default)]
    pub visitor_token_json_path: Option<String>,
    #[serde(default)]
    pub search_endpoint: Option<EndpointTemplate>,
    #[serde(default)]
    pub playlist_endpoint: Option<EndpointTemplate>,
    #[serde(default)]
    pub stream_endpoint: Option<StreamEndpointConfig>,
    #[serde(default)]
    pub client_profiles: Vec<ClientProfile>,
}

/// Candidate audio stream extracted from a declarative provider response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamCandidate {
    pub url: String,
    pub mime_type: String,
    pub codec: String,
    pub bitrate_bps: u64,
    pub content_length: Option<u64>,
}

fn score_stream_candidate(cand: &StreamCandidate) -> (u8, u8, u64) {
    let bps = cand.bitrate_bps;
    let bitrate_tier = if (96_000..=192_000).contains(&bps) {
        3
    } else if (64_000..=320_000).contains(&bps) {
        2
    } else if bps > 320_000 {
        1
    } else {
        0
    };

    let codec_l = cand.codec.to_ascii_lowercase();
    let mime_l = cand.mime_type.to_ascii_lowercase();
    let codec_rank = if codec_l.contains("opus") || mime_l.contains("opus") || mime_l.contains("webm") {
        40
    } else if codec_l.contains("mp4")
        || codec_l.contains("aac")
        || mime_l.contains("mp4")
        || mime_l.contains("aac")
    {
        30
    } else if codec_l.contains("mp3") || mime_l.contains("mpeg") {
        20
    } else if codec_l.contains("vorbis") || mime_l.contains("ogg") {
        15
    } else {
        5
    };

    (bitrate_tier, codec_rank, bps)
}

/// Selects the optimal audio stream preferring `96..=192 kbps` `mp4`/`opus`.
pub fn select_preferred_stream(candidates: &[StreamCandidate]) -> Option<&StreamCandidate> {
    candidates
        .iter()
        .filter(|c| !c.url.trim().is_empty())
        .max_by_key(|c| score_stream_candidate(c))
}

fn traverse_json_path<'a>(root: &'a Value, dot_path: &str) -> Option<&'a Value> {
    let mut cur = root;
    for seg in dot_path.split('.').map(str::trim).filter(|s| !s.is_empty()) {
        cur = match cur {
            Value::Object(map) => map.get(seg)?,
            Value::Array(arr) => {
                let idx = seg.parse::<usize>().ok()?;
                arr.get(idx)?
            }
            _ => return None,
        };
    }
    if cur.is_null() {
        None
    } else {
        Some(cur)
    }
}

/// Extracts a JSON value via dot-separated paths with `|` alternatives (e.g. `"a.b.0.c|d"`).
pub fn extract_json_path<'a>(root: &'a Value, path_spec: &str) -> Option<&'a Value> {
    for alt in path_spec.split('|') {
        let trimmed = alt.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(found) = traverse_json_path(root, trimmed) {
            return Some(found);
        }
    }
    None
}

/// Loads declarative provider configuration from `OPENTUNES_PROVIDERS_CONFIG` or `{config_dir}/providers.json`.
pub fn load_providers_config(config_dir: Option<&Path>) -> AppResult<ProvidersConfigFile> {
    let env_path = std::env::var(PROVIDERS_CONFIG_ENV)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(std::path::PathBuf::from);

    let target_path = env_path.or_else(|| config_dir.map(|d| d.join("providers.json")));
    let Some(path) = target_path else {
        return Ok(ProvidersConfigFile::default());
    };

    if !path.exists() {
        return Ok(ProvidersConfigFile::default());
    }

    let raw = std::fs::read_to_string(&path)?;
    serde_json::from_str(&raw).map_err(|e| {
        AppError::ExternalProvider(format!(
            "failed to parse providers config {}: {e}",
            path.display()
        ))
    })
}

fn substitute_template(template: &str, vars: &HashMap<&str, String>, url_encode_values: bool) -> String {
    let mut out = template.to_string();
    for (k, v) in vars {
        let placeholder = format!("{{{k}}}");
        if out.contains(&placeholder) {
            let replacement = if url_encode_values {
                url::form_urlencoded::byte_serialize(v.as_bytes()).collect::<String>()
            } else {
                v.clone()
            };
            out = out.replace(&placeholder, &replacement);
        }
    }
    out
}

fn substitute_json_value(value: &Value, vars: &HashMap<&str, String>) -> Value {
    match value {
        Value::String(s) => Value::String(substitute_template(s, vars, false)),
        Value::Array(arr) => Value::Array(arr.iter().map(|v| substitute_json_value(v, vars)).collect()),
        Value::Object(map) => {
            let mut out = serde_json::Map::with_capacity(map.len());
            for (k, v) in map {
                out.insert(k.clone(), substitute_json_value(v, vars));
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

fn map_configured_track(
    item: &Value,
    field_map: &TrackFieldMap,
    provider_id: &str,
) -> Option<TrackMetadata> {
    let id = extract_json_path(item, &field_map.id_path).and_then(value_as_non_empty_string)?;
    let title = extract_json_path(item, &field_map.title_path)
        .and_then(value_as_non_empty_string)
        .unwrap_or_else(|| "Untitled Track".into());
    let artist = extract_json_path(item, &field_map.artist_path)
        .and_then(value_as_non_empty_string)
        .unwrap_or_else(|| "Unknown Artist".into());
    let album = field_map
        .album_path
        .as_deref()
        .and_then(|p| extract_json_path(item, p))
        .and_then(value_as_non_empty_string)
        .unwrap_or_else(|| "Unknown Album".into());
    let duration_seconds = extract_json_path(item, &field_map.duration_path)
        .and_then(value_as_f64)
        .unwrap_or(0.0);
    let cover_url = field_map
        .cover_path
        .as_deref()
        .and_then(|p| extract_json_path(item, p))
        .and_then(value_as_non_empty_string);
    let source_url = field_map
        .url_path
        .as_deref()
        .and_then(|p| extract_json_path(item, p))
        .and_then(value_as_non_empty_string);
    let stream_id = field_map
        .stream_id_path
        .as_deref()
        .and_then(|p| extract_json_path(item, p))
        .and_then(value_as_non_empty_string)
        .or_else(|| Some(id.clone()));

    Some(TrackMetadata {
        id: id.clone(),
        title,
        artists: vec![artist],
        album,
        album_artist: String::new(),
        duration_seconds,
        track_number: 1,
        total_tracks: 1,
        disc_number: 1,
        release_year: None,
        isrc: None,
        genre: None,
        cover_url,
        lyrics: None,
        source_url,
        source_id: Some(id),
        source_provider: provider_id.to_string(),
        stream_id,
        local_path: None,
        lrc_path: None,
    })
}

/// Declarative HTTP provider executing user-configured JSON provider templates.
pub struct ConfigurableHttpProvider {
    config: ConfigurableProviderConfig,
    client: Client,
    policy: ClientProfilePolicy,
    url_parser: DefaultExternalUrlParser,
    visitor_token: AsyncRwLock<Option<String>>,
    warmup_lock: AsyncMutex<()>,
    recent_url_clients: Mutex<HashMap<String, String>>,
}

impl ConfigurableHttpProvider {
    pub fn from_config(config: ConfigurableProviderConfig, client: Client) -> Self {
        let profiles = if config.client_profiles.is_empty() {
            vec![ClientProfile {
                name: "default".into(),
                user_agent: "OpenTunes/1.0".into(),
                client_version: None,
                client_id: None,
                extra_headers: BTreeMap::new(),
                context_payload: Value::Null,
            }]
        } else {
            config.client_profiles.clone()
        };
        let url_parser = DefaultExternalUrlParser::new(config.url_rules.clone());
        Self {
            config,
            client,
            policy: ClientProfilePolicy::new(profiles),
            url_parser,
            visitor_token: AsyncRwLock::new(None),
            warmup_lock: AsyncMutex::new(()),
            recent_url_clients: Mutex::new(HashMap::new()),
        }
    }

    pub fn policy(&self) -> &ClientProfilePolicy {
        &self.policy
    }

    pub async fn ensure_visitor_token(&self) -> Option<String> {
        if let Some(existing) = self.visitor_token.read().await.clone() {
            return Some(existing);
        }

        let _guard = self.warmup_lock.lock().await;
        if let Some(existing) = self.visitor_token.read().await.clone() {
            return Some(existing);
        }

        let warmup_url = self.config.warmup_url.as_deref()?;
        let token_path = self.config.visitor_token_json_path.as_deref()?;
        let resp = self.client.get(warmup_url).send().await.ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let json: Value = resp.json().await.ok()?;
        let token = extract_json_path(&json, token_path).and_then(value_as_non_empty_string)?;
        *self.visitor_token.write().await = Some(token.clone());
        Some(token)
    }

    async fn base_vars(&self) -> HashMap<&'static str, String> {
        let mut vars = HashMap::new();
        let vt = self.ensure_visitor_token().await.unwrap_or_default();
        vars.insert("visitor_token", vt);
        vars
    }

    async fn execute_json_with_failover(
        &self,
        method_str: &str,
        url_template: &str,
        endpoint_headers: &BTreeMap<String, String>,
        body_template: Option<&Value>,
        vars: &HashMap<&str, String>,
        error_status_path: Option<&str>,
        error_reason_path: Option<&str>,
    ) -> AppResult<(Value, String)> {
        let method = Method::from_bytes(method_str.trim().to_ascii_uppercase().as_bytes())
            .unwrap_or(Method::GET);
        let url = substitute_template(url_template, vars, true);
        let now_ms = current_unix_ms();
        let profiles = self.policy.select_ordered_profiles(now_ms);
        let mut last_err: Option<AppError> = None;

        for profile in profiles {
            let mut req_vars = vars.clone();
            req_vars.insert("client_name", profile.name.clone());
            req_vars.insert(
                "client_version",
                profile.client_version.clone().unwrap_or_default(),
            );
            req_vars.insert("client_id", profile.client_id.clone().unwrap_or_default());

            let mut req = self
                .client
                .request(method.clone(), &url)
                .header(reqwest::header::USER_AGENT, &profile.user_agent);

            for (hk, hv) in &profile.extra_headers {
                req = req.header(hk, substitute_template(hv, &req_vars, false));
            }
            for (hk, hv) in endpoint_headers {
                req = req.header(hk, substitute_template(hv, &req_vars, false));
            }

            if let Some(tpl) = body_template {
                let mut body = substitute_json_value(tpl, &req_vars);
                if let (Some(obj), Some(ctx)) = (body.as_object_mut(), profile.context_payload.as_object()) {
                    obj.entry("context".to_string())
                        .or_insert_with(|| Value::Object(ctx.clone()));
                }
                req = req.json(&body);
            }

            let resp = match req.send().await {
                Ok(r) => r,
                Err(e) => {
                    let msg = e.to_string();
                    self.policy
                        .record_failure(&profile.name, None, &msg, current_unix_ms());
                    last_err = Some(AppError::Network(msg));
                    continue;
                }
            };

            let status = resp.status().as_u16();
            let text = resp.text().await.unwrap_or_default();

            if !(200..300).contains(&status) {
                let msg = if text.trim().is_empty() {
                    format!("HTTP {status}")
                } else {
                    text
                };
                self.policy
                    .record_failure(&profile.name, Some(status), &msg, current_unix_ms());
                if classify_provider_error(Some(status), &msg)
                    == FailureClassification::ItemOrContentGate
                {
                    return Err(AppError::StreamUnavailable(msg));
                }
                last_err = Some(AppError::HttpStatus {
                    status,
                    message: msg,
                });
                continue;
            }

            let json: Value = match serde_json::from_str(&text) {
                Ok(v) => v,
                Err(e) => {
                    last_err = Some(AppError::ExternalProvider(format!(
                        "invalid JSON from provider {}: {e}",
                        self.config.provider_id
                    )));
                    continue;
                }
            };

            let body_err_reason = error_reason_path
                .and_then(|p| extract_json_path(&json, p))
                .and_then(value_as_non_empty_string);
            let body_err_status = error_status_path
                .and_then(|p| extract_json_path(&json, p))
                .and_then(value_as_non_empty_string);

            if let Some(reason) = body_err_reason.or(body_err_status.clone()) {
                let status_lower = body_err_status.unwrap_or_default().to_ascii_lowercase();
                let combined = format!("{status_lower} {reason}");
                let classification = classify_provider_error(None, &combined);
                self.policy
                    .record_failure(&profile.name, None, &combined, current_unix_ms());
                if classification == FailureClassification::ItemOrContentGate {
                    return Err(AppError::StreamUnavailable(reason));
                }
                last_err = Some(AppError::ExternalProvider(reason));
                continue;
            }

            self.policy.record_success(&profile.name);
            return Ok((json, profile.name));
        }

        Err(last_err.unwrap_or_else(|| {
            AppError::ExternalProvider(format!(
                "all client profiles failed for provider {}",
                self.config.provider_id
            ))
        }))
    }
}

#[async_trait]
impl MetadataProvider for ConfigurableHttpProvider {
    fn provider_id(&self) -> &str {
        &self.config.provider_id
    }

    fn can_handle_url(&self, url: &str) -> bool {
        self.url_parser.is_media_url(url)
    }

    async fn search_tracks(&self, query: &str, limit: usize) -> AppResult<Vec<TrackMetadata>> {
        let Some(ep) = &self.config.search_endpoint else {
            return Err(AppError::ExternalProvider(format!(
                "provider {} has no search endpoint",
                self.config.provider_id
            )));
        };
        if query.trim().is_empty() || limit == 0 {
            return Ok(Vec::new());
        }

        let mut vars = self.base_vars().await;
        vars.insert("query", query.trim().to_string());
        vars.insert("limit", limit.to_string());

        let (json, _) = self
            .execute_json_with_failover(
                &ep.method,
                &ep.url_template,
                &ep.headers,
                ep.body_template.as_ref(),
                &vars,
                None,
                None,
            )
            .await?;

        let items = ep
            .items_path
            .as_deref()
            .and_then(|p| extract_json_path(&json, p))
            .and_then(Value::as_array)
            .or_else(|| json.as_array())
            .ok_or_else(|| AppError::ExternalProvider("missing search items array".into()))?;

        Ok(items
            .iter()
            .filter_map(|item| map_configured_track(item, &ep.field_map, &self.config.provider_id))
            .take(limit)
            .collect())
    }

    async fn resolve_url(&self, url: &str) -> AppResult<PlaylistInfo> {
        let Some(ep) = &self.config.playlist_endpoint else {
            return Err(AppError::ExternalProvider(format!(
                "provider {} has no playlist endpoint",
                self.config.provider_id
            )));
        };

        let trimmed = url.trim();
        let entity_id = match self.url_parser.parse_url(trimmed) {
            Some(
                ParsedExternalUrl::Track { entity_id, .. }
                | ParsedExternalUrl::Playlist { entity_id, .. }
                | ParsedExternalUrl::Album { entity_id, .. }
                | ParsedExternalUrl::Artist { entity_id, .. },
            ) => entity_id,
            None => trimmed.to_string(),
        };

        let max_pages = ep.max_pages.unwrap_or(10).max(1);
        let mut continuation = String::new();
        let mut seen_cursors = HashSet::new();
        let mut tracks = Vec::new();
        let mut title = String::new();
        let mut author = String::new();
        let mut cover_url = None;

        for page in 0..max_pages {
            let mut vars = self.base_vars().await;
            vars.insert("id", entity_id.clone());
            vars.insert("url", trimmed.to_string());
            vars.insert("continuation", continuation.clone());

            let (json, _) = self
                .execute_json_with_failover(
                    &ep.method,
                    &ep.url_template,
                    &ep.headers,
                    ep.body_template.as_ref(),
                    &vars,
                    None,
                    None,
                )
                .await?;

            if page == 0 {
                title = ep
                    .playlist_title_path
                    .as_deref()
                    .and_then(|p| extract_json_path(&json, p))
                    .and_then(value_as_non_empty_string)
                    .unwrap_or_else(|| "Imported Playlist".into());
                author = ep
                    .playlist_author_path
                    .as_deref()
                    .and_then(|p| extract_json_path(&json, p))
                    .and_then(value_as_non_empty_string)
                    .unwrap_or_else(|| "Unknown".into());
                cover_url = ep
                    .playlist_cover_path
                    .as_deref()
                    .and_then(|p| extract_json_path(&json, p))
                    .and_then(value_as_non_empty_string);
            }

            if let Some(items) = ep
                .items_path
                .as_deref()
                .and_then(|p| extract_json_path(&json, p))
                .and_then(Value::as_array)
                .or_else(|| json.as_array())
            {
                for item in items {
                    if let Some(track) =
                        map_configured_track(item, &ep.field_map, &self.config.provider_id)
                    {
                        tracks.push(track);
                    }
                }
            }

            let next_cursor = ep
                .continuation_token_path
                .as_deref()
                .and_then(|p| extract_json_path(&json, p))
                .and_then(value_as_non_empty_string);

            let Some(cursor) = next_cursor else {
                break;
            };
            if !seen_cursors.insert(cursor.clone()) {
                break;
            }
            continuation = cursor;
        }

        Ok(PlaylistInfo {
            id: entity_id,
            title,
            author,
            description: String::new(),
            cover_url: cover_url.or_else(|| tracks.first().and_then(|t| t.cover_url.clone())),
            tracks,
            source_url: trimmed.to_string(),
            source_type: "playlist".into(),
        })
    }
}

#[async_trait]
impl StreamResolver for ConfigurableHttpProvider {
    async fn resolve_stream(
        &self,
        track: &TrackMetadata,
        _force_refresh: bool,
    ) -> AppResult<ResolvedStream> {
        let Some(ep) = &self.config.stream_endpoint else {
            return Err(AppError::StreamUnavailable(format!(
                "provider {} has no stream endpoint",
                self.config.provider_id
            )));
        };

        let track_id = track
            .stream_id
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| track.source_id.as_deref().filter(|s| !s.trim().is_empty()))
            .unwrap_or(&track.id);

        let mut vars = self.base_vars().await;
        vars.insert("id", track_id.to_string());
        vars.insert(
            "url",
            track.source_url.clone().unwrap_or_default(),
        );

        let (json, client_name) = self
            .execute_json_with_failover(
                &ep.method,
                &ep.url_template,
                &ep.headers,
                ep.body_template.as_ref(),
                &vars,
                ep.error_status_path.as_deref(),
                ep.error_reason_path.as_deref(),
            )
            .await?;

        let raw_streams = extract_json_path(&json, &ep.streams_path)
            .and_then(Value::as_array)
            .ok_or_else(|| AppError::StreamUnavailable("missing streams array".into()))?;

        let mut candidates = Vec::with_capacity(raw_streams.len());
        for entry in raw_streams {
            let Some(stream_url) =
                extract_json_path(entry, &ep.url_path).and_then(value_as_non_empty_string)
            else {
                continue;
            };
            let mime_type = extract_json_path(entry, &ep.mime_path)
                .and_then(value_as_non_empty_string)
                .unwrap_or_else(|| "audio/mp4".into());
            let codec = ep
                .codec_path
                .as_deref()
                .and_then(|p| extract_json_path(entry, p))
                .and_then(value_as_non_empty_string)
                .unwrap_or_else(|| infer_mime_and_codec(&stream_url, Some(&mime_type)).1);
            let bitrate_bps = extract_json_path(entry, &ep.bitrate_path)
                .and_then(value_as_u64)
                .unwrap_or(128_000);
            let content_length = ep
                .content_length_path
                .as_deref()
                .and_then(|p| extract_json_path(entry, p))
                .and_then(value_as_u64);

            candidates.push(StreamCandidate {
                url: stream_url,
                mime_type,
                codec,
                bitrate_bps,
                content_length,
            });
        }

        let best = select_preferred_stream(&candidates)
            .ok_or_else(|| AppError::StreamUnavailable("no playable stream candidates".into()))?
            .clone();

        let now_ms = current_unix_ms();
        let expires_at_ms = ep
            .expires_in_sec_path
            .as_deref()
            .and_then(|p| extract_json_path(&json, p))
            .and_then(value_as_u64)
            .map(|secs| now_ms.saturating_add((secs as i64).saturating_mul(1000)))
            .or_else(|| parse_expiry_from_url_ms(&best.url))
            .unwrap_or_else(|| now_ms.saturating_add(DEFAULT_FALLBACK_TTL_MS));

        {
            let mut map = self.recent_url_clients.lock();
            if map.len() >= 256 {
                map.clear();
            }
            map.insert(best.url.clone(), client_name.clone());
        }

        Ok(ResolvedStream {
            cache_key: track.canonical_key(),
            stream_url: best.url,
            mime_type: best.mime_type,
            codec: best.codec,
            bitrate_bps: best.bitrate_bps,
            expires_at_ms,
            content_length: best.content_length,
            headers: BTreeMap::new(),
            client_name,
        })
    }

    async fn pre_resolve_top(&self, _tracks: &[TrackMetadata]) {}

    async fn warm_up(&self) {
        let _ = self.ensure_visitor_token().await;
    }

    fn invalidate_url(&self, url: &str) {
        if let Some(client_name) = self.recent_url_clients.lock().remove(url) {
            self.policy.record_failure(
                &client_name,
                Some(403),
                "stream endpoint rejected",
                current_unix_ms(),
            );
        }
    }
}

#[async_trait]
impl MediaProvider for ConfigurableHttpProvider {}

type SharedResolveRx = watch::Receiver<Option<Result<ResolvedStream, String>>>;

struct InFlightCleanupGuard {
    map: Arc<Mutex<HashMap<(String, u64), SharedResolveRx>>>,
    key: (String, u64),
    tx: Option<watch::Sender<Option<Result<ResolvedStream, String>>>>,
}

impl InFlightCleanupGuard {
    fn finish(mut self, result: Result<ResolvedStream, String>) {
        self.map.lock().remove(&self.key);
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(Some(result));
        }
    }
}

impl Drop for InFlightCleanupGuard {
    fn drop(&mut self) {
        self.map.lock().remove(&self.key);
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(Some(Err("in-flight stream resolution cancelled".into())));
        }
    }
}

/// Unified composite provider coordinating URL parsing, LRU caching, coalesced resolution, and pre-warming.
pub struct CompositeMediaProvider {
    providers: Vec<Arc<dyn MediaProvider>>,
    url_parser: Arc<dyn ExternalUrlParser>,
    cache: Arc<StreamUrlCache>,
    in_flight: Arc<Mutex<HashMap<(String, u64), SharedResolveRx>>>,
    pre_resolve_semaphore: Arc<Semaphore>,
    latency_tracer: Arc<StreamLatencyTracer>,
}

impl CompositeMediaProvider {
    pub fn new(
        providers: Vec<Arc<dyn MediaProvider>>,
        url_parser: Arc<dyn ExternalUrlParser>,
        cache: Arc<StreamUrlCache>,
    ) -> Self {
        Self {
            providers,
            url_parser,
            cache,
            in_flight: Arc::new(Mutex::new(HashMap::new())),
            pre_resolve_semaphore: Arc::new(Semaphore::new(3)),
            latency_tracer: Arc::new(StreamLatencyTracer::new()),
        }
    }

    pub fn cache(&self) -> &Arc<StreamUrlCache> {
        &self.cache
    }

    pub fn latency_tracer(&self) -> &Arc<StreamLatencyTracer> {
        &self.latency_tracer
    }

    pub fn url_parser(&self) -> &Arc<dyn ExternalUrlParser> {
        &self.url_parser
    }

    fn ordered_providers_for_track(&self, track: &TrackMetadata) -> Vec<Arc<dyn MediaProvider>> {
        let mut ordered = Vec::with_capacity(self.providers.len());
        for p in &self.providers {
            if p.provider_id() == track.source_provider {
                ordered.push(p.clone());
            }
        }
        for p in &self.providers {
            if p.provider_id() != track.source_provider {
                ordered.push(p.clone());
            }
        }
        ordered
    }

    async fn resolve_uncached(
        &self,
        track: &TrackMetadata,
        force_refresh: bool,
    ) -> AppResult<(ResolvedStream, String)> {
        let providers = self.ordered_providers_for_track(track);
        let mut last_err: Option<AppError> = None;
        let mut failed_ids = HashSet::new();

        for provider in &providers {
            let pid = provider.provider_id();
            let same_provider = track.source_provider == pid;
            let neutral_with_direct = !same_provider
                && track.source_provider != crate::endpoints::PROVIDER_B_ID
                && (track.stream_id.as_deref().is_some_and(|s| !s.trim().is_empty())
                    || track.source_id.as_deref().is_some_and(|s| !s.trim().is_empty()));

            if (same_provider && pid != crate::endpoints::PROVIDER_B_ID) || neutral_with_direct {
                match provider.resolve_stream(track, force_refresh).await {
                    Ok(stream) => return Ok((stream, pid.to_string())),
                    Err(e) => {
                        last_err = Some(e);
                        failed_ids.insert(track.id.clone());
                        if let Some(ref sid) = track.stream_id {
                            failed_ids.insert(sid.clone());
                        }
                        if let Some(ref soid) = track.source_id {
                            failed_ids.insert(soid.clone());
                        }
                    }
                }
            }
        }

        // 1:1 Android `AudioMatcher` multi-query & multi-candidate fallback loop.
        let queries = build_search_queries(track);
        for provider in &providers {
            if provider.provider_id() == crate::endpoints::PROVIDER_B_ID {
                continue;
            }
            let mut candidate_map: HashMap<String, MatchCandidate> = HashMap::new();
            let mut best_so_far = 0.0_f64;

            for (q_idx, q) in queries.iter().enumerate() {
                if let Ok(results) = provider.search_fallback_tracks(q, 8).await {
                    for res_track in results {
                        if failed_ids.contains(&res_track.id)
                            || res_track
                                .stream_id
                                .as_ref()
                                .is_some_and(|sid| failed_ids.contains(sid))
                        {
                            continue;
                        }
                        let cand = MatchCandidate::from_track(res_track);
                        let sc = AudioMatcher::score_candidate(track, &cand);
                        if sc > best_so_far {
                            best_so_far = sc;
                        }
                        candidate_map
                            .entry(cand.track.id.clone())
                            .or_insert(cand);
                    }
                }
                if q_idx >= 1 && candidate_map.len() >= 4 && best_so_far >= 78.0 {
                    break;
                }
            }

            if candidate_map.is_empty() {
                continue;
            }

            let all_candidates: Vec<MatchCandidate> = candidate_map.into_values().collect();
            let ranked = AudioMatcher::rank_candidates(track, all_candidates, &failed_ids);

            // Primary ranked pass: try top 6 candidates with score >= 30.0
            let mut tried = 0usize;
            for (cand, score) in &ranked {
                if *score < 30.0 || tried >= 6 {
                    break;
                }
                tried += 1;
                match provider.resolve_stream(&cand.track, force_refresh).await {
                    Ok(stream) => return Ok((stream, provider.provider_id().to_string())),
                    Err(e) => {
                        last_err = Some(e);
                        failed_ids.insert(cand.track.id.clone());
                    }
                }
            }

            // Broad fallback pass: try up to 4 remaining plausible candidates
            let mut broad_tried = 0usize;
            for (cand, score) in &ranked {
                if failed_ids.contains(&cand.track.id) {
                    continue;
                }
                if *score < 15.0 || broad_tried >= 4 {
                    break;
                }
                broad_tried += 1;
                match provider.resolve_stream(&cand.track, force_refresh).await {
                    Ok(stream) => return Ok((stream, provider.provider_id().to_string())),
                    Err(e) => last_err = Some(e),
                }
            }
        }

        Err(last_err.unwrap_or_else(|| {
            AppError::StreamUnavailable(format!("no provider could resolve stream for {}", track.title))
        }))
    }

    /// Builds the default production `CompositeMediaProvider` backed by real native catalog search,
    /// rotating InnerTube stream resolution, embed metadata/GraphQL import, and optional user rules.
    pub fn with_default_providers(config_dir: Option<&Path>) -> Arc<Self> {
        let mut providers: Vec<Arc<dyn MediaProvider>> = vec![
            Arc::new(PrimaryCatalogProvider::new()),
            Arc::new(EmbedCatalogProvider::new()),
        ];
        let mut parser = DefaultExternalUrlParser::default();

        if let Ok(cfg) = load_providers_config(config_dir) {
            let shared_client =
                build_http_client_with_redirects(DEFAULT_HTTP_TIMEOUT, Policy::limited(8))
                    .unwrap_or_else(|_| Client::new());
            for p_cfg in cfg.providers {
                let p_id = p_cfg.provider_id.clone();
                for rule in p_cfg.url_rules.clone() {
                    parser.add_rules(vec![UrlPatternRule {
                        provider_id: p_id.clone(),
                        entity_kind: rule.entity_kind,
                        host_suffixes: rule.host_suffixes,
                        path_regex: rule.path_regex,
                    }]);
                }
                providers.push(Arc::new(ConfigurableHttpProvider::from_config(
                    p_cfg,
                    shared_client.clone(),
                )));
            }
        }

        Arc::new(Self::new(
            providers,
            Arc::new(parser),
            Arc::new(StreamUrlCache::default()),
        ))
    }
}

#[async_trait]
impl MetadataProvider for CompositeMediaProvider {
    fn provider_id(&self) -> &str {
        "composite"
    }

    fn can_handle_url(&self, url: &str) -> bool {
        self.url_parser.is_media_url(url)
            || self.providers.iter().any(|p| p.can_handle_url(url))
    }

    async fn search_tracks(&self, query: &str, limit: usize) -> AppResult<Vec<TrackMetadata>> {
        if query.trim().is_empty() || limit == 0 {
            return Ok(Vec::new());
        }

        let mut merged = Vec::new();
        let mut seen_keys = HashSet::new();
        let mut last_err = None;
        let mut any_ok = false;

        for provider in &self.providers {
            match provider.search_tracks(query, limit).await {
                Ok(tracks) => {
                    any_ok = true;
                    for t in tracks {
                        if seen_keys.insert(t.canonical_key()) {
                            merged.push(t);
                            if merged.len() >= limit {
                                return Ok(merged);
                            }
                        }
                    }
                }
                Err(e) => {
                    last_err = Some(e);
                }
            }
        }

        if any_ok {
            Ok(merged)
        } else {
            Err(last_err.unwrap_or_else(|| {
                AppError::ExternalProvider("no media providers configured".into())
            }))
        }
    }

    async fn resolve_url(&self, url: &str) -> AppResult<PlaylistInfo> {
        let parsed_provider = self.url_parser.parse_url(url).map(|p| match p {
            ParsedExternalUrl::Track { provider_id, .. }
            | ParsedExternalUrl::Playlist { provider_id, .. }
            | ParsedExternalUrl::Album { provider_id, .. }
            | ParsedExternalUrl::Artist { provider_id, .. } => provider_id,
        });

        let mut last_err = None;
        for provider in &self.providers {
            let matches_parsed = parsed_provider
                .as_deref()
                .is_some_and(|id| id == provider.provider_id());
            if matches_parsed || provider.can_handle_url(url) {
                match provider.resolve_url(url).await {
                    Ok(info) => return Ok(info),
                    Err(e) => last_err = Some(e),
                }
            }
        }

        Err(last_err.unwrap_or_else(|| {
            AppError::Validation(format!("no registered provider supports URL: {url}"))
        }))
    }
}

#[async_trait]
impl PlaylistImporter for CompositeMediaProvider {
    async fn import_playlist(&self, url: &str) -> AppResult<PlaylistInfo> {
        self.resolve_url(url).await
    }
}

#[async_trait]
impl StreamResolver for CompositeMediaProvider {
    async fn resolve_stream(
        &self,
        track: &TrackMetadata,
        force_refresh: bool,
    ) -> AppResult<ResolvedStream> {
        let key = track.canonical_key();
        let cache_key = format!("{key}{}", crate::native_providers::preferred_stream_cache_suffix());
        if force_refresh {
            self.cache.invalidate_key(&cache_key);
        } else if let Some(cached) = self.cache.get(&cache_key) {
            self.latency_tracer.record(StreamLatencyRecord {
                track_id: track.id.clone(),
                provider_id: "cache".into(),
                client_name: cached.client_name.clone(),
                codec: cached.codec.clone(),
                cache_hit: true,
                resolve_ms: 0,
                first_byte_ms: None,
                decode_ready_ms: None,
                recorded_at_ms: current_unix_ms(),
            });
            return Ok(cached);
        }

        let cache_gen = self.cache.generation_for(&cache_key);
        let in_flight_key = (cache_key.clone(), cache_gen);

        let role = {
            let mut guard = self.in_flight.lock();
            if let Some(existing_rx) = guard.get(&in_flight_key) {
                Err(existing_rx.clone())
            } else {
                let (tx, rx) = watch::channel(None);
                guard.insert(in_flight_key.clone(), rx);
                Ok(tx)
            }
        };

        match role {
            Ok(tx) => {
                let started = Instant::now();
                let cleanup = InFlightCleanupGuard {
                    map: self.in_flight.clone(),
                    key: in_flight_key,
                    tx: Some(tx),
                };

                let res = self.resolve_uncached(track, force_refresh).await;
                let elapsed_ms = started.elapsed().as_millis() as u64;

                match res {
                    Ok((mut stream, provider_id)) => {
                        stream.cache_key = key.clone();
                        let _ = self.cache.put_at_with_generation(
                            &cache_key,
                            stream.clone(),
                            current_unix_ms(),
                            cache_gen,
                        );
                        self.latency_tracer.record(StreamLatencyRecord {
                            track_id: track.id.clone(),
                            provider_id,
                            client_name: stream.client_name.clone(),
                            codec: stream.codec.clone(),
                            cache_hit: false,
                            resolve_ms: elapsed_ms,
                            first_byte_ms: None,
                            decode_ready_ms: None,
                            recorded_at_ms: current_unix_ms(),
                        });
                        cleanup.finish(Ok(stream.clone()));
                        Ok(stream)
                    }
                    Err(err) => {
                        cleanup.finish(Err(err.to_string()));
                        Err(err)
                    }
                }
            }
            Err(mut rx) => loop {
                if let Some(res) = rx.borrow().clone() {
                    return res.map_err(AppError::StreamUnavailable);
                }
                if rx.changed().await.is_err() {
                    return Err(AppError::StreamUnavailable(
                        "coalesced resolution channel closed".into(),
                    ));
                }
            },
        }
    }

    async fn pre_resolve_top(&self, tracks: &[TrackMetadata]) {
        let mut join_set = JoinSet::new();
        let suffix = crate::native_providers::preferred_stream_cache_suffix();
        for track in tracks.iter().take(3) {
            let cache_key = format!("{}{suffix}", track.canonical_key());
            if track.is_downloaded() || self.cache.get(&cache_key).is_some() {
                continue;
            }
            let sem = self.pre_resolve_semaphore.clone();
            let provider = self.clone_handle();
            let track_owned = track.clone();
            join_set.spawn(async move {
                if let Ok(_permit) = sem.acquire_owned().await {
                    let _ = provider.resolve_stream(&track_owned, false).await;
                }
            });
        }
        while join_set.join_next().await.is_some() {}
    }

    async fn warm_up(&self) {
        for p in &self.providers {
            p.warm_up().await;
        }
    }

    fn invalidate_url(&self, url: &str) {
        self.cache.invalidate_by_url(url);
        for p in &self.providers {
            p.invalidate_url(url);
        }
    }
}

impl CompositeMediaProvider {
    fn clone_handle(&self) -> Self {
        Self {
            providers: self.providers.clone(),
            url_parser: self.url_parser.clone(),
            cache: self.cache.clone(),
            in_flight: self.in_flight.clone(),
            pre_resolve_semaphore: self.pre_resolve_semaphore.clone(),
            latency_tracer: self.latency_tracer.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http_pool::build_http_client;
    use crate::url_parser::UrlEntityKind;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn spawn_mock_http<F>(handler: F) -> String
    where
        F: Fn(&str, &str) -> (u16, Vec<(String, String)>, String) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
        let addr = listener.local_addr().expect("addr");
        let handler = Arc::new(handler);

        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let handler = handler.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let first_line = req.lines().next().unwrap_or("");
                    let path = first_line.split_whitespace().nth(1).unwrap_or("/");
                    let (status, extra_headers, body) = handler(path, &req);
                    let reason = match status {
                        200 => "OK",
                        302 => "Found",
                        403 => "Forbidden",
                        404 => "Not Found",
                        410 => "Gone",
                        _ => "Error",
                    };
                    let mut raw = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n",
                        body.len()
                    );
                    for (k, v) in extra_headers {
                        raw.push_str(&format!("{k}: {v}\r\n"));
                    }
                    raw.push_str("\r\n");
                    raw.push_str(&body);
                    let _ = socket.write_all(raw.as_bytes()).await;
                });
            }
        });

        format!("http://{addr}")
    }

    #[test]
    fn prefers_96_to_192_kbps_mp4_or_opus_streams() {
        let candidates = vec![
            StreamCandidate {
                url: "https://cdn/low.opus".into(),
                mime_type: "audio/webm; codecs=\"opus\"".into(),
                codec: "opus".into(),
                bitrate_bps: 48_000,
                content_length: None,
            },
            StreamCandidate {
                url: "https://cdn/sweet-mp4.m4a".into(),
                mime_type: "audio/mp4; codecs=\"mp4a.40.2\"".into(),
                codec: "mp4a.40.2".into(),
                bitrate_bps: 128_000,
                content_length: None,
            },
            StreamCandidate {
                url: "https://cdn/sweet-opus.webm".into(),
                mime_type: "audio/webm; codecs=\"opus\"".into(),
                codec: "opus".into(),
                bitrate_bps: 160_000,
                content_length: None,
            },
            StreamCandidate {
                url: "https://cdn/huge-flac.flac".into(),
                mime_type: "audio/flac".into(),
                codec: "flac".into(),
                bitrate_bps: 900_000,
                content_length: None,
            },
        ];

        let best = select_preferred_stream(&candidates).expect("best candidate");
        assert_eq!(best.url, "https://cdn/sweet-opus.webm");
    }

    #[tokio::test]
    async fn open_catalog_provider_searches_imports_playlists_and_resolves_redirects() {
        let base = spawn_mock_http(|path, _| {
            if path.starts_with("/v1/tracks/search") {
                (
                    200,
                    vec![("Content-Type".into(), "application/json".into())],
                    serde_json::json!({
                        "data": [{
                            "id": "tr-1",
                            "title": "Ocean Pulse",
                            "duration": 195.0,
                            "genre": "Electronic",
                            "permalink": "/wave/ocean-pulse",
                            "user": { "name": "Wave Artist", "handle": "wave" },
                            "artwork": { "480x480": "https://img.example/480.jpg" }
                        }]
                    })
                    .to_string(),
                )
            } else if path.starts_with("/v1/playlists/pl-1") {
                (
                    200,
                    vec![("Content-Type".into(), "application/json".into())],
                    serde_json::json!({
                        "data": {
                            "id": "pl-1",
                            "playlist_name": "Late Night Mix",
                            "user": { "name": "Curator" },
                            "tracks": [{
                                "id": "tr-1",
                                "title": "Ocean Pulse",
                                "duration": 195.0,
                                "user": { "name": "Wave Artist" }
                            }]
                        }
                    })
                    .to_string(),
                )
            } else if path.starts_with("/v1/tracks/tr-1/stream") {
                (
                    302,
                    vec![(
                        "Location".into(),
                        "https://cdn.example/audio/tr-1.mp3?expire=1900000000".into(),
                    )],
                    String::new(),
                )
            } else {
                (404, vec![], String::new())
            }
        })
        .await;

        let client = build_http_client(Duration::from_secs(5)).expect("client");
        let provider = OpenCatalogProvider::with_base_url(format!("{base}/v1"), client);

        let tracks = provider.search_tracks("ocean", 5).await.expect("search");
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].title, "Ocean Pulse");
        assert_eq!(tracks[0].primary_artist(), "Wave Artist");

        let playlist = provider
            .resolve_url(&format!("{base}/v1/playlists/pl-1"))
            .await
            .expect("playlist");
        assert_eq!(playlist.title, "Late Night Mix");
        assert_eq!(playlist.tracks.len(), 1);

        let stream = provider.resolve_stream(&tracks[0], false).await.expect("stream");
        assert_eq!(
            stream.stream_url,
            "https://cdn.example/audio/tr-1.mp3?expire=1900000000"
        );
        assert_eq!(stream.expires_at_ms, 1_900_000_000_000);
    }

    #[tokio::test]
    async fn configurable_provider_rotates_clients_warms_visitor_token_and_paginates() {
        let base = spawn_mock_http(|path, req| {
            let lower_req = req.to_ascii_lowercase();
            if path == "/warmup" {
                (
                    200,
                    vec![("Content-Type".into(), "application/json".into())],
                    r#"{"meta":{"visitorToken":"vt-xyz"}}"#.into(),
                )
            } else if path.starts_with("/playlist") && !path.contains("cursor=page2") {
                (
                    200,
                    vec![("Content-Type".into(), "application/json".into())],
                    serde_json::json!({
                        "title": "Paginated Set",
                        "author": "DJ Test",
                        "nextCursor": "page2",
                        "items": [{ "id": "p1", "title": "Track One", "artist": "Artist A", "duration": 180.0 }]
                    })
                    .to_string(),
                )
            } else if path.contains("cursor=page2") {
                (
                    200,
                    vec![("Content-Type".into(), "application/json".into())],
                    serde_json::json!({
                        "items": [{ "id": "p2", "title": "Track Two", "artist": "Artist B", "duration": 210.0 }]
                    })
                    .to_string(),
                )
            } else if path.starts_with("/stream") {
                if lower_req.contains("user-agent: brokenagent") {
                    (403, vec![], "Forbidden".into())
                } else {
                    (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        serde_json::json!({
                            "streams": [
                                { "url": "https://cdn/high.mp4", "mimeType": "audio/mp4", "codec": "aac", "bitrate": 320000 },
                                { "url": "https://cdn/target.opus", "mimeType": "audio/webm", "codec": "opus", "bitrate": 160000 }
                            ]
                        })
                        .to_string(),
                    )
                }
            } else {
                (404, vec![], String::new())
            }
        })
        .await;

        let config = ConfigurableProviderConfig {
            provider_id: "custom-http".into(),
            display_name: "Custom HTTP".into(),
            url_rules: vec![UrlPatternRule {
                provider_id: "custom-http".into(),
                entity_kind: UrlEntityKind::Playlist,
                host_suffixes: vec!["127.0.0.1".into()],
                path_regex: r"^/lists/([A-Za-z0-9_-]+)".into(),
            }],
            warmup_url: Some(format!("{base}/warmup")),
            visitor_token_json_path: Some("meta.visitorToken".into()),
            search_endpoint: None,
            playlist_endpoint: Some(EndpointTemplate {
                method: "GET".into(),
                url_template: format!("{base}/playlist?id={{id}}&cursor={{continuation}}&vt={{visitor_token}}"),
                headers: BTreeMap::new(),
                body_template: None,
                items_path: Some("items".into()),
                continuation_token_path: Some("nextCursor".into()),
                max_pages: Some(5),
                playlist_title_path: Some("title".into()),
                playlist_author_path: Some("author".into()),
                playlist_cover_path: None,
                field_map: TrackFieldMap::default(),
            }),
            stream_endpoint: Some(StreamEndpointConfig {
                method: "GET".into(),
                url_template: format!("{base}/stream?id={{id}}&vt={{visitor_token}}"),
                headers: BTreeMap::new(),
                body_template: None,
                streams_path: "streams".into(),
                url_path: "url".into(),
                mime_path: "mimeType".into(),
                codec_path: Some("codec".into()),
                bitrate_path: "bitrate".into(),
                content_length_path: None,
                expires_in_sec_path: None,
                error_reason_path: None,
                error_status_path: None,
            }),
            client_profiles: vec![
                ClientProfile {
                    name: "broken".into(),
                    user_agent: "BrokenAgent/1.0".into(),
                    client_version: None,
                    client_id: None,
                    extra_headers: BTreeMap::new(),
                    context_payload: Value::Null,
                },
                ClientProfile {
                    name: "healthy".into(),
                    user_agent: "HealthyAgent/1.0".into(),
                    client_version: None,
                    client_id: None,
                    extra_headers: BTreeMap::new(),
                    context_payload: Value::Null,
                },
            ],
        };

        let client = build_http_client(Duration::from_secs(5)).expect("client");
        let provider = ConfigurableHttpProvider::from_config(config, client);
        provider.warm_up().await;
        assert_eq!(provider.ensure_visitor_token().await.as_deref(), Some("vt-xyz"));

        let playlist = provider
            .resolve_url("http://127.0.0.1/lists/set-42")
            .await
            .expect("paginated import");
        assert_eq!(playlist.title, "Paginated Set");
        assert_eq!(playlist.tracks.len(), 2);

        let stream = provider
            .resolve_stream(&playlist.tracks[0], false)
            .await
            .expect("failover stream");
        assert_eq!(stream.stream_url, "https://cdn/target.opus");
        assert_eq!(stream.client_name, "healthy");
        assert!(provider.policy().is_in_cooldown("broken", current_unix_ms()));
    }

    #[tokio::test]
    async fn composite_coalesces_concurrent_resolutions_and_pre_resolves_top_tracks() {
        let resolve_calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = resolve_calls.clone();

        let base = spawn_mock_http(move |path, _| {
            if path.starts_with("/v1/tracks/") && path.ends_with("/stream") {
                calls_ref.fetch_add(1, Ordering::SeqCst);
                let id = path
                    .trim_start_matches("/v1/tracks/")
                    .trim_end_matches("/stream")
                    .split('?')
                    .next()
                    .unwrap_or("x");
                (
                    302,
                    vec![(
                        "Location".into(),
                        format!("https://cdn.example/{id}.mp3?expire=1950000000"),
                    )],
                    String::new(),
                )
            } else {
                (404, vec![], String::new())
            }
        })
        .await;

        let client = build_http_client(Duration::from_secs(5)).expect("client");
        let open = Arc::new(OpenCatalogProvider::with_base_url(format!("{base}/v1"), client));
        let composite = Arc::new(CompositeMediaProvider::new(
            vec![open],
            Arc::new(DefaultExternalUrlParser::default()),
            Arc::new(StreamUrlCache::default()),
        ));

        let make_track = |id: &str| TrackMetadata {
            id: id.into(),
            title: format!("Song {id}"),
            artists: vec!["Artist".into()],
            album: "Album".into(),
            album_artist: String::new(),
            duration_seconds: 180.0,
            track_number: 1,
            total_tracks: 1,
            disc_number: 1,
            release_year: None,
            isrc: None,
            genre: None,
            cover_url: None,
            lyrics: None,
            source_url: None,
            source_id: Some(id.into()),
            source_provider: "open-catalog".into(),
            stream_id: Some(id.into()),
            local_path: None,
            lrc_path: None,
        };

        let track_a = make_track("same-1");
        let mut futures = Vec::new();
        for _ in 0..8 {
            let c = composite.clone();
            let t = track_a.clone();
            futures.push(tokio::spawn(async move { c.resolve_stream(&t, false).await }));
        }
        for f in futures {
            let res = f.await.expect("join").expect("stream");
            assert!(res.stream_url.contains("same-1.mp3"));
        }
        assert_eq!(resolve_calls.load(Ordering::SeqCst), 1);

        let batch = vec![make_track("p1"), make_track("p2"), make_track("p3")];
        composite.pre_resolve_top(&batch).await;
        assert!(composite.cache().get(&batch[0].canonical_key()).is_some());
        assert!(composite.cache().get(&batch[2].canonical_key()).is_some());
        assert!(!composite.latency_tracer().recent().is_empty());
    }

    #[tokio::test]
    async fn open_catalog_routes_handle_urls_to_resolve_and_validates_base_origin_strictly() {
        let seen_paths = Arc::new(parking_lot::Mutex::new(Vec::<String>::new()));
        let seen_ref = seen_paths.clone();
        let base = spawn_mock_http(move |path, _| {
            seen_ref.lock().push(path.to_string());
            if path.starts_with("/v1/resolve") {
                (
                    200,
                    vec![("Content-Type".into(), "application/json".into())],
                    serde_json::json!({
                        "data": [{
                            "id": "u-99",
                            "title": "Handle Track",
                            "duration": 180.0,
                            "user": { "name": "Wave", "handle": "wave" }
                        }]
                    })
                    .to_string(),
                )
            } else {
                (404, vec![], String::new())
            }
        })
        .await;

        let client = build_http_client(Duration::from_secs(5)).expect("client");
        let provider = OpenCatalogProvider::with_base_url(format!("{base}/v1"), client);

        // Path prefix boundary & port mismatch must not match base_url via raw starts_with.
        assert!(provider.can_handle_url(&format!("{base}/v1/tracks/123")));
        assert!(!provider.can_handle_url(&format!("{base}/v10/tracks/123")));
        assert!(!provider.can_handle_url("http://127.0.0.1:65530/v1/tracks/123"));

        // Non-numeric artist handle URL must route via /v1/resolve, not /v1/users/{handle}/tracks.
        let info = provider
            .resolve_url("https://audius.co/wavehandle")
            .await
            .expect("resolve handle via /resolve");
        assert_eq!(info.tracks.len(), 1);
        let paths = seen_paths.lock();
        assert!(
            paths.iter().any(|p| p.starts_with("/v1/resolve")),
            "expected /v1/resolve call, saw {:?}",
            *paths
        );
        assert!(
            !paths.iter().any(|p| p.contains("/users/wavehandle")),
            "must not route handle to /users/{{handle}}/tracks: {:?}",
            *paths
        );
    }

    #[tokio::test]
    async fn matcher_multi_query_and_channel_karaoke_filter_work_cleanly() {
        let mk = |id: &str, title: &str, artists: Vec<&str>, dur: f64| TrackMetadata {
            id: id.into(),
            title: title.into(),
            artists: artists.into_iter().map(str::to_string).collect(),
            album: "Single".into(),
            album_artist: String::new(),
            duration_seconds: dur,
            track_number: 1,
            total_tracks: 1,
            disc_number: 1,
            release_year: None,
            isrc: None,
            genre: None,
            cover_url: None,
            lyrics: None,
            source_url: None,
            source_id: Some(id.into()),
            source_provider: "catalog_a".into(),
            stream_id: Some(id.into()),
            local_path: None,
            lrc_path: None,
        };

        let queries = build_search_queries(&mk(
            "scotts",
            "THE SCOTTS",
            vec!["THE SCOTTS", "Travis Scott"],
            166.0,
        ));
        assert!(!queries.is_empty());
        assert!(
            !queries[0].to_ascii_lowercase().contains("the scotts the scotts"),
            "must deduplicate repeated artist/title token: {:?}",
            queries
        );

        let target = mk("hw", "Heat Waves", vec!["Glass Animals"], 238.0);
        let official = MatchCandidate {
            track: mk("off", "Heat Waves", vec!["Glass Animals"], 239.0),
            channel_name: "Glass Animals - Topic".into(),
        };
        let karaoke_ch = MatchCandidate {
            track: mk(
                "kar",
                "Heat Waves (By Glass Animals)",
                vec!["ZZang KARAOKE"],
                242.0,
            ),
            channel_name: "ZZang KARAOKE".into(),
        };
        let s_off = AudioMatcher::score_candidate(&target, &official);
        let s_kar = AudioMatcher::score_candidate(&target, &karaoke_ch);
        assert!(s_off > s_kar + 30.0, "expected official ({s_off}) >> karaoke ({s_kar})");
    }

    #[tokio::test]
    #[ignore = "hits live remote endpoints"]
    async fn live_age_gate_fallback_recovery_smoke() {
        let composite = CompositeMediaProvider::with_default_providers(None);
        composite.warm_up().await;
        let p = PrimaryCatalogProvider::new();
        p.warm_up().await;
        let search_hits = p.search_tracks("Two Feet Go Fuck Yourself", 5).await.unwrap();
        let top = search_hits.into_iter().next().expect("top search hit");
        eprintln!("Top track: id={} sid={:?} title={:?} dur={}", top.id, top.stream_id, top.title, top.duration_seconds);

        let fb = p.search_fallback_tracks("Two Feet Go Fuck Yourself audio", 8).await.unwrap();
        eprintln!("Fallback web+songs hits ({}):", fb.len());
        for (i, t) in fb.iter().take(10).enumerate() {
            let sc = AudioMatcher::score_candidate(&top, &MatchCandidate::from_track(t.clone()));
            eprintln!("  #{i} id={:?} artist={:?} title={:?} dur={} score={:.1}", t.stream_id, t.artist_str(), t.title, t.duration_seconds, sc);
        }

        let res = composite.resolve_stream(&top, false).await;
        eprintln!("Composite resolve result: {:?}", res.as_ref().map(|s| (&s.client_name, &s.codec)));
        assert!(res.is_ok(), "age-gated fallback failed: {:?}", res.err());
    }
}
