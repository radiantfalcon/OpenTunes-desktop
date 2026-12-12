//! Pure-Rust native implementations of Provider A (live catalog search, playlist browse,
//! rotating player stream resolution) and Provider B (embed metadata + GraphQL pagination),
//! maintaining clean-room identifiers with 1:1 protocol parity to the mobile engine.

use crate::client_policy::{ClientProfile, ClientProfilePolicy};
use crate::endpoints;
use crate::http_pool::{build_http_client_with_redirects, DEFAULT_HTTP_TIMEOUT};
use crate::stream_cache::{current_unix_ms, parse_expiry_from_url_ms, DEFAULT_FALLBACK_TTL_MS};
use crate::url_parser::{DefaultExternalUrlParser, UrlEntityKind};
use async_trait::async_trait;
use once_cell::sync::Lazy;
use opentunes_model::{
    AppError, AppResult, AudioFormat, MediaProvider, MetadataProvider, PlaylistInfo,
    ResolvedStream, StreamResolver, TrackMetadata,
};

tokio::task_local! {
    static PREFERRED_STREAM_FORMAT: AudioFormat;
}

/// Runs `fut` with a preferred output [`AudioFormat`] hint for InnerTube stream selection
/// (e.g., selecting `opus`/`webm` streams first when downloading `AudioFormat::Opus`).
pub async fn with_preferred_stream_format<F>(format: AudioFormat, fut: F) -> F::Output
where
    F: std::future::Future,
{
    PREFERRED_STREAM_FORMAT.scope(format, fut).await
}

/// Returns the stream-URL cache key suffix for the active format preference so `M4a` downloads
/// never receive a cached `WebM/Opus` live playback URL for the same track.
pub fn preferred_stream_cache_suffix() -> &'static str {
    match PREFERRED_STREAM_FORMAT.try_with(|f| *f) {
        Ok(AudioFormat::M4a) => "::m4a",
        _ => "",
    }
}
use parking_lot::RwLock;
use regex::Regex;
use reqwest::{redirect::Policy, Client};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use url::Url;

static TITLE_CLEAN_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)\s*[\(\[](Official\s*(Audio|Video|Music\s*Video|Lyric\s*Video|HD|4K)?|Lyrics?|Audio|Visualizer)[\)\]]")
        .expect("valid title regex")
});

static NEXT_DATA_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r#"(?s)<script[^>]*id="__NEXT_DATA__"[^>]*>(.*?)</script>"#)
        .expect("valid script regex")
});

/// Clean-room native catalog & InnerTube stream resolver (Provider A).
pub struct PrimaryCatalogProvider {
    client: Client,
    policy: ClientProfilePolicy,
    profiles: Vec<ClientProfile>,
    visitor_data: RwLock<Option<String>>,
    visitor_init_lock: tokio::sync::Mutex<()>,
}

impl Default for PrimaryCatalogProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl PrimaryCatalogProvider {
    pub fn new() -> Self {
        let client = build_http_client_with_redirects(DEFAULT_HTTP_TIMEOUT, Policy::limited(8))
            .unwrap_or_else(|_| Client::new());
        Self::with_client(client)
    }

    pub fn with_client(client: Client) -> Self {
        let profiles = endpoints::default_player_client_profiles();
        Self {
            client,
            policy: ClientProfilePolicy::new(profiles.clone()),
            profiles,
            visitor_data: RwLock::new(None),
            visitor_init_lock: tokio::sync::Mutex::new(()),
        }
    }

    fn update_visitor_data(&self, val: Option<&str>) {
        if let Some(clean) = val.map(str::trim).filter(|s| !s.is_empty()) {
            *self.visitor_data.write() = Some(clean.to_string());
        }
    }

    fn get_visitor_data(&self) -> Option<String> {
        self.visitor_data.read().clone()
    }

    async fn ensure_visitor_data(&self) {
        if self.get_visitor_data().is_some() {
            return;
        }
        let _guard = self.visitor_init_lock.lock().await;
        if self.get_visitor_data().is_some() {
            return;
        }
        let body = json!({
            "context": {
                "client": {
                    "clientName": "WEB",
                    "clientVersion": "2.20260101.00.00",
                    "hl": "en",
                    "gl": "US"
                }
            }
        });
        let origin = endpoints::origin_a_www();
        let referer = format!("{origin}/");
        let _ = self
            .post_api_json(
                &endpoints::visitor_id_url(),
                "1",
                "2.20260101.00.00",
                &origin,
                &referer,
                endpoints::DESKTOP_WEB_UA,
                &body,
            )
            .await;
    }

    async fn post_api_json(
        &self,
        url: &str,
        client_id: &str,
        client_version: &str,
        origin: &str,
        referer: &str,
        ua: &str,
        body: &Value,
    ) -> AppResult<(u16, Value)> {
        let mut req = self
            .client
            .post(url)
            .header("User-Agent", ua)
            .header("Content-Type", "application/json")
            .header(endpoints::header_client_name(), client_id)
            .header(endpoints::header_client_version(), client_version);
        if !origin.is_empty() {
            req = req.header("Origin", origin);
        }
        if !referer.is_empty() {
            req = req.header("Referer", referer);
        }
        if let Some(v) = self.get_visitor_data() {
            req = req.header(endpoints::header_visitor_id(), v);
        }

        let resp = req
            .json(body)
            .send()
            .await
            .map_err(|e| AppError::Network(format!("catalog request failed: {e}")))?;
        let status = resp.status().as_u16();
        let json: Value = resp
            .json()
            .await
            .map_err(|e| AppError::ExternalProvider(format!("invalid catalog response: {e}")))?;

        if let Some(vis) = json
            .pointer("/responseContext/visitorData")
            .and_then(|v| v.as_str())
        {
            self.update_visitor_data(Some(vis));
        }

        Ok((status, json))
    }

    async fn search_music_tier(&self, query: &str, use_songs_filter: bool, limit: usize) -> AppResult<Vec<TrackMetadata>> {
        let origin = endpoints::origin_a_music();
        let referer = format!("{origin}/");
        let visitor = self.get_visitor_data();

        let mut client_obj = json!({
            "clientName": "WEB_REMIX",
            "clientVersion": "1.20250101.01.00",
            "hl": "en",
            "gl": "US"
        });
        if let Some(vis) = visitor {
            client_obj["visitorData"] = json!(vis);
        }

        let mut body = json!({
            "context": { "client": client_obj },
            "query": query
        });
        if use_songs_filter {
            body["params"] = json!("EgWKAQIIAWoSEAMQBBAFEAkQChAVEBAQERAV");
        }

        let (status, root) = self
            .post_api_json(
                &endpoints::search_url_music(),
                "67",
                "1.20250101.01.00",
                &origin,
                &referer,
                endpoints::DESKTOP_WEB_UA,
                &body,
            )
            .await?;

        if status >= 400 {
            return Err(AppError::ExternalProvider(format!(
                "catalog search returned HTTP {status}"
            )));
        }

        let mut tracks = Vec::new();
        let mut seen = HashSet::new();
        collect_music_list_items(&root, "Single", None, &mut tracks, &mut seen, limit);
        Ok(tracks)
    }

    async fn search_web_fallback(&self, query: &str, limit: usize) -> AppResult<Vec<TrackMetadata>> {
        let origin = endpoints::origin_a_www();
        let referer = format!("{origin}/");
        let visitor = self.get_visitor_data();

        let mut client_obj = json!({
            "clientName": "WEB",
            "clientVersion": "2.20260101.00.00",
            "hl": "en",
            "gl": "US"
        });
        if let Some(vis) = visitor {
            client_obj["visitorData"] = json!(vis);
        }

        let body = json!({
            "context": { "client": client_obj },
            "query": query,
            "params": "EgIQAQ=="
        });

        let (status, root) = self
            .post_api_json(
                &endpoints::search_url_www(),
                "1",
                "2.20260101.00.00",
                &origin,
                &referer,
                endpoints::DESKTOP_WEB_UA,
                &body,
            )
            .await?;

        if status >= 400 {
            return Err(AppError::ExternalProvider(format!(
                "catalog web search returned HTTP {status}"
            )));
        }

        let mut tracks = Vec::new();
        let mut seen = HashSet::new();
        collect_web_video_renderers(&root, "Single", &mut tracks, &mut seen, limit);
        Ok(tracks)
    }

    async fn resolve_playlist_or_album(&self, raw_id: &str, original_url: &str) -> AppResult<PlaylistInfo> {
        let browse_id = if raw_id.starts_with("VL")
            || raw_id.starts_with("MPREb_")
            || raw_id.starts_with("FE")
            || raw_id.starts_with("UC")
        {
            raw_id.to_string()
        } else {
            format!("VL{raw_id}")
        };

        // Tier A: music browse + continuation loop
        if let Ok(info) = self.browse_music_list(&browse_id, original_url).await {
            if !info.tracks.is_empty() {
                return Ok(info);
            }
        }

        // Tier B: www browse playlistVideoRenderer + continuation loop
        if let Ok(info) = self.browse_web_list(&browse_id, original_url).await {
            if !info.tracks.is_empty() {
                return Ok(info);
            }
        }

        // Tier C: www next mix/radio playlistPanelVideoRenderer
        let clean_list_id = raw_id.strip_prefix("VL").unwrap_or(raw_id);
        if let Ok(info) = self.fetch_next_playlist(clean_list_id, original_url).await {
            if !info.tracks.is_empty() {
                return Ok(info);
            }
        }

        Err(AppError::NotFound(
            "Playlist is private, empty, or unavailable".into(),
        ))
    }

    async fn browse_music_list(&self, browse_id: &str, original_url: &str) -> AppResult<PlaylistInfo> {
        let origin = endpoints::origin_a_music();
        let referer = format!("{origin}/");
        let client_ver = "1.20250101.01.00";
        let mut body = json!({
            "context": {
                "client": {
                    "clientName": "WEB_REMIX",
                    "clientVersion": client_ver,
                    "hl": "en",
                    "gl": "US"
                }
            },
            "browseId": browse_id
        });
        if let Some(vis) = self.get_visitor_data() {
            body["context"]["client"]["visitorData"] = json!(vis);
        }

        let (status, first_json) = self
            .post_api_json(
                &endpoints::browse_url_music(),
                "67",
                client_ver,
                &origin,
                &referer,
                endpoints::DESKTOP_WEB_UA,
                &body,
            )
            .await?;

        if status >= 400 {
            return Err(AppError::ExternalProvider(format!("browse HTTP {status}")));
        }

        let (title, author, cover_url) = extract_music_header(&first_json);
        let playlist_title = if title.is_empty() {
            "Imported Playlist".to_string()
        } else {
            title
        };
        let playlist_author = if author.is_empty() {
            "Unknown".to_string()
        } else {
            author
        };

        let mut tracks = Vec::new();
        let mut seen = HashSet::new();
        collect_music_list_items(
            &first_json,
            &playlist_title,
            cover_url.as_deref(),
            &mut tracks,
            &mut seen,
            1500,
        );

        let mut next_token = find_continuation_token(&first_json);
        let mut pages = 0usize;
        while let Some(token) = next_token.take() {
            if pages >= 15 || tracks.len() >= 1500 {
                break;
            }
            pages += 1;
            let cont_body = json!({
                "context": {
                    "client": {
                        "clientName": "WEB_REMIX",
                        "clientVersion": client_ver,
                        "hl": "en",
                        "gl": "US"
                    }
                },
                "continuation": token
            });
            let Ok((s, cont_json)) = self
                .post_api_json(
                    &endpoints::browse_url_music(),
                    "67",
                    client_ver,
                    &origin,
                    &referer,
                    endpoints::DESKTOP_WEB_UA,
                    &cont_body,
                )
                .await
            else {
                break;
            };
            if s >= 400 {
                break;
            }
            let before = tracks.len();
            collect_music_list_items(
                &cont_json,
                &playlist_title,
                cover_url.as_deref(),
                &mut tracks,
                &mut seen,
                1500,
            );
            if tracks.len() == before {
                break;
            }
            next_token = find_continuation_token(&cont_json);
        }

        finalize_playlist_tracks(&mut tracks, &playlist_title, &playlist_author);

        Ok(PlaylistInfo {
            id: browse_id.to_string(),
            title: playlist_title,
            author: playlist_author,
            description: String::new(),
            cover_url,
            tracks,
            source_url: original_url.to_string(),
            source_type: "catalog_a_playlist".to_string(),
        })
    }

    async fn browse_web_list(&self, browse_id: &str, original_url: &str) -> AppResult<PlaylistInfo> {
        let origin = endpoints::origin_a_www();
        let referer = format!("{origin}/");
        let client_ver = "2.20260101.00.00";
        let body = json!({
            "context": {
                "client": {
                    "clientName": "WEB",
                    "clientVersion": client_ver,
                    "hl": "en",
                    "gl": "US"
                }
            },
            "browseId": browse_id
        });

        let (status, first_json) = self
            .post_api_json(
                &endpoints::browse_url_www(),
                "1",
                client_ver,
                &origin,
                &referer,
                endpoints::DESKTOP_WEB_UA,
                &body,
            )
            .await?;
        if status >= 400 {
            return Err(AppError::ExternalProvider(format!("browse web HTTP {status}")));
        }

        let (title, author, cover_url) = extract_web_playlist_header(&first_json);
        let playlist_title = if title.is_empty() {
            "Imported Playlist".to_string()
        } else {
            title
        };
        let playlist_author = if author.is_empty() {
            "Unknown".to_string()
        } else {
            author
        };

        let mut tracks = Vec::new();
        let mut seen = HashSet::new();
        collect_web_playlist_items(&first_json, &playlist_title, &mut tracks, &mut seen, 1500);

        let mut next_token = find_continuation_token(&first_json);
        let mut pages = 0usize;
        while let Some(token) = next_token.take() {
            if pages >= 15 || tracks.len() >= 1500 {
                break;
            }
            pages += 1;
            let cont_body = json!({
                "context": {
                    "client": {
                        "clientName": "WEB",
                        "clientVersion": client_ver,
                        "hl": "en",
                        "gl": "US"
                    }
                },
                "continuation": token
            });
            let Ok((s, cont_json)) = self
                .post_api_json(
                    &endpoints::browse_url_www(),
                    "1",
                    client_ver,
                    &origin,
                    &referer,
                    endpoints::DESKTOP_WEB_UA,
                    &cont_body,
                )
                .await
            else {
                break;
            };
            if s >= 400 {
                break;
            }
            let before = tracks.len();
            collect_web_playlist_items(&cont_json, &playlist_title, &mut tracks, &mut seen, 1500);
            if tracks.len() == before {
                break;
            }
            next_token = find_continuation_token(&cont_json);
        }

        finalize_playlist_tracks(&mut tracks, &playlist_title, &playlist_author);

        Ok(PlaylistInfo {
            id: browse_id.to_string(),
            title: playlist_title,
            author: playlist_author,
            description: String::new(),
            cover_url: cover_url.or_else(|| tracks.first().and_then(|t| t.cover_url.clone())),
            tracks,
            source_url: original_url.to_string(),
            source_type: "catalog_a_playlist".to_string(),
        })
    }

    async fn fetch_next_playlist(&self, playlist_id: &str, original_url: &str) -> AppResult<PlaylistInfo> {
        let origin = endpoints::origin_a_www();
        let referer = format!("{origin}/");
        let client_ver = "2.20260101.00.00";
        let body = json!({
            "context": {
                "client": {
                    "clientName": "WEB",
                    "clientVersion": client_ver,
                    "hl": "en",
                    "gl": "US"
                }
            },
            "playlistId": playlist_id
        });
        let (status, root) = self
            .post_api_json(
                &endpoints::next_url_www(),
                "1",
                client_ver,
                &origin,
                &referer,
                endpoints::DESKTOP_WEB_UA,
                &body,
            )
            .await?;
        if status >= 400 {
            return Err(AppError::ExternalProvider(format!("next HTTP {status}")));
        }

        let panel_title = root
            .pointer("/contents/twoColumnWatchNextResults/playlist/playlist/title")
            .and_then(|v| v.as_str())
            .unwrap_or("Mix Playlist")
            .trim()
            .to_string();

        let mut tracks = Vec::new();
        let mut seen = HashSet::new();
        collect_web_playlist_items(&root, &panel_title, &mut tracks, &mut seen, 500);
        finalize_playlist_tracks(&mut tracks, &panel_title, "Mix");

        Ok(PlaylistInfo {
            id: playlist_id.to_string(),
            title: panel_title.clone(),
            author: "Mix".to_string(),
            description: String::new(),
            cover_url: tracks.first().and_then(|t| t.cover_url.clone()),
            tracks,
            source_url: original_url.to_string(),
            source_type: "catalog_a_playlist".to_string(),
        })
    }

    async fn resolve_single_track_info(&self, video_id: &str, original_url: &str) -> AppResult<PlaylistInfo> {
        let profile = &self.profiles[0];
        let (status, root) = self.query_player_json(video_id, profile).await?;
        if status >= 400 {
            return Err(AppError::ExternalProvider(format!("track lookup failed (HTTP {status})")));
        }

        let details = root
            .get("videoDetails")
            .ok_or_else(|| AppError::NotFound("Track metadata unavailable".into()))?;
        let raw_title = details
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or("Unknown Track");
        let raw_author = details
            .get("author")
            .and_then(|v| v.as_str())
            .unwrap_or("Unknown Artist");
        let (artist, title) = split_and_clean_title(raw_title, raw_author);
        let duration_seconds = details
            .get("lengthSeconds")
            .and_then(|v| v.as_str())
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or(0.0);
        let cover_url = extract_best_compact_thumbnail(details.pointer("/thumbnail/thumbnails"))
            .or_else(|| {
                Some(format!(
                    "https://i.ytimg.com/vi/{video_id}/mqdefault.jpg"
                ))
            });
        let watch_url = endpoints::watch_url_a(video_id);

        let track = TrackMetadata {
            id: format!("cat-a-{video_id}"),
            title: title.clone(),
            artists: vec![artist.clone()],
            album: "Single".to_string(),
            album_artist: artist.clone(),
            duration_seconds,
            track_number: 1,
            total_tracks: 1,
            disc_number: 1,
            release_year: None,
            isrc: None,
            genre: None,
            cover_url: cover_url.clone(),
            lyrics: None,
            source_url: Some(watch_url),
            source_id: Some(video_id.to_string()),
            source_provider: endpoints::PROVIDER_A_ID.to_string(),
            stream_id: Some(video_id.to_string()),
            local_path: None,
            lrc_path: None,
        };

        Ok(PlaylistInfo {
            id: video_id.to_string(),
            title,
            author: artist,
            description: String::new(),
            cover_url,
            tracks: vec![track],
            source_url: original_url.to_string(),
            source_type: "catalog_a_track".to_string(),
        })
    }

    async fn query_player_json(
        &self,
        video_id: &str,
        profile: &ClientProfile,
    ) -> AppResult<(u16, Value)> {
        let mut client_ctx = profile.context_payload.clone();
        let endpoint = client_ctx
            .as_object_mut()
            .and_then(|obj| obj.remove("endpointOverride"))
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_else(endpoints::player_url_www);

        if let Some(obj) = client_ctx.as_object_mut() {
            obj.insert(
                "clientVersion".into(),
                json!(profile.client_version.as_deref().unwrap_or("1.0")),
            );
            obj.insert("hl".into(), json!("en"));
            obj.insert("gl".into(), json!("US"));
            if let Some(vis) = self.get_visitor_data() {
                obj.insert("visitorData".into(), json!(vis));
            }
        }

        let body = json!({
            "context": { "client": client_ctx },
            "videoId": video_id,
            "contentCheckOk": true,
            "racyCheckOk": true
        });

        let mut req = self
            .client
            .post(&endpoint)
            .header("User-Agent", &profile.user_agent)
            .header("Content-Type", "application/json");
        for (k, v) in &profile.extra_headers {
            req = req.header(k, v);
        }
        if let Some(vis) = self.get_visitor_data() {
            req = req.header(endpoints::header_visitor_id(), vis);
        }

        let resp = req
            .json(&body)
            .send()
            .await
            .map_err(|e| AppError::Network(format!("stream lookup failed: {e}")))?;
        let status = resp.status().as_u16();
        let root: Value = resp
            .json()
            .await
            .map_err(|e| AppError::ExternalProvider(format!("invalid player response: {e}")))?;

        if let Some(vis) = root
            .pointer("/responseContext/visitorData")
            .and_then(|v| v.as_str())
        {
            self.update_visitor_data(Some(vis));
        }
        Ok((status, root))
    }

    async fn probe_stream(&self, url: &str, headers: &BTreeMap<String, String>) -> u16 {
        let mut req = self.client.get(url).header("Range", "bytes=0-0");
        for (k, v) in headers {
            req = req.header(k, v);
        }
        let Ok(resp) = req.send().await else {
            return 0;
        };
        resp.status().as_u16()
    }

    fn extract_video_id_strict(&self, track: &TrackMetadata) -> Option<String> {
        if track.source_provider == endpoints::PROVIDER_A_ID {
            if let Some(id) = track
                .stream_id
                .as_deref()
                .or(track.source_id.as_deref())
                .map(str::trim)
                .filter(|s| s.len() == 11)
            {
                return Some(id.to_string());
            }
        }
        track
            .source_url
            .as_deref()
            .and_then(DefaultExternalUrlParser::parse_catalog_a_track_id)
    }
}

#[async_trait]
impl MetadataProvider for PrimaryCatalogProvider {
    fn provider_id(&self) -> &str {
        endpoints::PROVIDER_A_ID
    }

    fn can_handle_url(&self, url: &str) -> bool {
        DefaultExternalUrlParser::parse_catalog_a_list_id(url).is_some()
            || DefaultExternalUrlParser::parse_catalog_a_track_id(url).is_some()
    }

    async fn search_tracks(&self, query: &str, limit: usize) -> AppResult<Vec<TrackMetadata>> {
        let q = query.trim();
        if q.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }

        let mut merged = Vec::new();
        let mut seen = HashSet::new();

        if let Ok(songs) = self.search_music_tier(q, true, limit).await {
            for t in songs {
                if seen.insert(t.canonical_key()) {
                    merged.push(t);
                    if merged.len() >= limit {
                        return Ok(merged);
                    }
                }
            }
        }

        if merged.len() < limit.min(3) {
            if let Ok(broad) = self.search_music_tier(q, false, limit).await {
                for t in broad {
                    if seen.insert(t.canonical_key()) {
                        merged.push(t);
                        if merged.len() >= limit {
                            return Ok(merged);
                        }
                    }
                }
            }
        }

        if merged.is_empty() {
            return self.search_web_fallback(q, limit).await;
        }
        if merged.len() < limit.min(3) {
            if let Ok(web) = self.search_web_fallback(q, limit).await {
                for t in web {
                    if seen.insert(t.canonical_key()) {
                        merged.push(t);
                        if merged.len() >= limit {
                            break;
                        }
                    }
                }
            }
        }
        Ok(merged)
    }

    async fn search_fallback_tracks(
        &self,
        query: &str,
        limit: usize,
    ) -> AppResult<Vec<TrackMetadata>> {
        let q = query.trim();
        if q.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }

        let (songs_res, web_res) = tokio::join!(
            self.search_music_tier(q, true, limit),
            self.search_web_fallback(q, limit),
        );

        let mut merged = Vec::new();
        let mut seen = HashSet::new();
        let mut seen_ids = HashSet::new();
        let cap = limit.saturating_mul(2);

        for list in [songs_res.ok(), web_res.ok()].into_iter().flatten() {
            for t in list {
                let id_ok = t
                    .stream_id
                    .as_deref()
                    .map(|id| seen_ids.insert(id.to_string()))
                    .unwrap_or(true);
                if id_ok && seen.insert(t.canonical_key()) {
                    merged.push(t);
                    if merged.len() >= cap {
                        return Ok(merged);
                    }
                }
            }
        }

        if merged.is_empty() {
            return self.search_music_tier(q, false, limit).await;
        }
        Ok(merged)
    }

    async fn resolve_url(&self, url: &str) -> AppResult<PlaylistInfo> {
        if let Some((_, list_id)) = DefaultExternalUrlParser::parse_catalog_a_list_id(url) {
            return self.resolve_playlist_or_album(&list_id, url).await;
        }
        if let Some(vid) = DefaultExternalUrlParser::parse_catalog_a_track_id(url) {
            return self.resolve_single_track_info(&vid, url).await;
        }
        Err(AppError::Validation(format!(
            "Unsupported catalog URL: {url}"
        )))
    }
}

#[async_trait]
impl StreamResolver for PrimaryCatalogProvider {
    async fn resolve_stream(
        &self,
        track: &TrackMetadata,
        force_refresh: bool,
    ) -> AppResult<ResolvedStream> {
        let Some(video_id) = self.extract_video_id_strict(track) else {
            return Err(AppError::StreamUnavailable(format!(
                "No direct catalog ID on track '{}'",
                track.title
            )));
        };

        if self.get_visitor_data().is_none() {
            self.ensure_visitor_data().await;
        }

        let now_ms = current_unix_ms();
        let ordered = self.policy.select_ordered_profiles(now_ms);
        let profiles_to_try = if ordered.is_empty() {
            self.profiles.clone()
        } else {
            ordered
        };
        let pinned_name = self.policy.preferred_client();

        let mut last_reason = String::new();
        for profile in profiles_to_try {
            let had_visitor = self.get_visitor_data().is_some();
            let Ok((mut http_code, mut root)) = self.query_player_json(&video_id, &profile).await else {
                continue;
            };

            let mut status_str = root
                .pointer("/playabilityStatus/status")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let mut reason_str = root
                .pointer("/playabilityStatus/reason")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();

            if !had_visitor
                && self.get_visitor_data().is_some()
                && status_str.eq_ignore_ascii_case("LOGIN_REQUIRED")
            {
                if let Ok((code2, root2)) = self.query_player_json(&video_id, &profile).await {
                    http_code = code2;
                    root = root2;
                    status_str = root
                        .pointer("/playabilityStatus/status")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    reason_str = root
                        .pointer("/playabilityStatus/reason")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                }
            }

            if http_code >= 400
                || (!status_str.is_empty() && !status_str.eq_ignore_ascii_case("OK"))
            {
                let combined = format!("{status_str} {reason_str}");
                self.policy.record_failure(
                    &profile.name,
                    Some(http_code),
                    &combined,
                    current_unix_ms(),
                );
                if !reason_str.is_empty() {
                    last_reason = reason_str;
                }
                continue;
            }

            let candidates = parse_adaptive_audio_streams(&root, &profile.name);
            let Some(best) = select_preferred_audio_candidate(&candidates) else {
                continue;
            };

            let mut media_headers = BTreeMap::new();
            media_headers.insert("User-Agent".to_string(), profile.user_agent.clone());
            if let Some(org) = profile.extra_headers.get("Origin") {
                media_headers.insert("Origin".to_string(), org.clone());
            }
            if let Some(ref_val) = profile.extra_headers.get("Referer") {
                media_headers.insert("Referer".to_string(), ref_val.clone());
            }

            // Skip redundant CDN RTT probe on fast interactive path when using the primary
            // healthy or pinned client (`range_reader` recovers cleanly with `force_refresh`).
            let skip_probe = !force_refresh
                && (pinned_name.as_deref() == Some(profile.name.as_str())
                    || profile.name == "VISIONOS");
            let probe_code = if skip_probe {
                206
            } else {
                self.probe_stream(&best.url, &media_headers).await
            };
            if probe_code == 200 || probe_code == 206 {
                self.policy.record_success(&profile.name);
                let now_ms = current_unix_ms();
                let expires_at_ms = parse_expiry_from_url_ms(&best.url)
                    .unwrap_or_else(|| now_ms + DEFAULT_FALLBACK_TTL_MS);

                return Ok(ResolvedStream {
                    cache_key: track.canonical_key(),
                    stream_url: best.url,
                    mime_type: best.mime_type,
                    codec: best.codec,
                    bitrate_bps: best.bitrate_bps,
                    expires_at_ms,
                    content_length: best.content_length,
                    headers: media_headers,
                    client_name: profile.name,
                });
            }

            if probe_code == 403 || probe_code == 410 {
                self.policy.record_probe_failure(
                    &profile.name,
                    probe_code,
                    current_unix_ms(),
                );
            }
        }

        let detail = if last_reason.is_empty() {
            format!("Track unavailable for playback: {}", track.title)
        } else {
            last_reason
        };
        Err(AppError::StreamUnavailable(detail))
    }

    async fn pre_resolve_top(&self, tracks: &[TrackMetadata]) {
        let mut iter = tracks.iter().filter(|t| !t.is_downloaded());
        match (iter.next(), iter.next(), iter.next()) {
            (Some(a), Some(b), Some(c)) => {
                let _ = tokio::join!(
                    self.resolve_stream(a, false),
                    self.resolve_stream(b, false),
                    self.resolve_stream(c, false),
                );
            }
            (Some(a), Some(b), None) => {
                let _ = tokio::join!(self.resolve_stream(a, false), self.resolve_stream(b, false));
            }
            (Some(a), None, None) => {
                let _ = self.resolve_stream(a, false).await;
            }
            _ => {}
        }
    }

    async fn warm_up(&self) {
        let ping_fut = self
            .client
            .get(&endpoints::generate_204_url())
            .header("User-Agent", endpoints::DESKTOP_WEB_UA)
            .send();
        let vis_fut = self.ensure_visitor_data();
        let _ = tokio::join!(ping_fut, vis_fut);
    }

    fn invalidate_url(&self, url: &str) {
        if let Ok(parsed) = Url::parse(url) {
            let mut client_c = String::new();
            for (k, v) in parsed.query_pairs() {
                if k == "c" {
                    client_c = v.into_owned();
                    break;
                }
            }
            if !client_c.is_empty() {
                for p in &self.profiles {
                    if p.name.eq_ignore_ascii_case(&client_c)
                        || p.name
                            .to_ascii_lowercase()
                            .starts_with(&client_c.to_ascii_lowercase())
                    {
                        self.policy.record_failure(
                            &p.name,
                            Some(403),
                            "stream failed mid-play",
                            current_unix_ms(),
                        );
                    }
                }
            }
        }
    }
}

impl MediaProvider for PrimaryCatalogProvider {}

/// Embed HTML + GraphQL paginated playlist/album/track importer (Provider B).
pub struct EmbedCatalogProvider {
    client: Client,
}

impl Default for EmbedCatalogProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl EmbedCatalogProvider {
    pub fn new() -> Self {
        let client = build_http_client_with_redirects(DEFAULT_HTTP_TIMEOUT, Policy::limited(8))
            .unwrap_or_else(|_| Client::new());
        Self::with_client(client)
    }

    pub fn with_client(client: Client) -> Self {
        Self { client }
    }

    async fn fetch_via_embed(
        &self,
        entity_kind: UrlEntityKind,
        entity_id: &str,
        original_url: &str,
    ) -> AppResult<PlaylistInfo> {
        let kind_seg = match entity_kind {
            UrlEntityKind::Track => "track",
            UrlEntityKind::Playlist => "playlist",
            UrlEntityKind::Album => "album",
            UrlEntityKind::Artist => "artist",
        };
        let url = endpoints::embed_url_b(kind_seg, entity_id);
        let resp = self
            .client
            .get(&url)
            .header("User-Agent", endpoints::DESKTOP_WEB_UA)
            .header("Accept-Language", "en-US,en;q=0.9")
            .send()
            .await
            .map_err(|e| AppError::Network(format!("embed request failed: {e}")))?;

        let status = resp.status();
        if !status.is_success() {
            return Err(AppError::ExternalProvider(format!(
                "Embed page returned HTTP {}",
                status.as_u16()
            )));
        }

        let html = resp
            .text()
            .await
            .map_err(|e| AppError::Network(format!("failed reading embed body: {e}")))?;
        let caps = NEXT_DATA_RE.captures(&html).ok_or_else(|| {
            AppError::ExternalProvider("Failed to extract embed metadata payload".into())
        })?;
        let json_str = caps
            .get(1)
            .map(|m| m.as_str())
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| AppError::ExternalProvider("Empty embed payload".into()))?;

        let root: Value = serde_json::from_str(json_str)
            .map_err(|e| AppError::ExternalProvider(format!("Malformed embed JSON: {e}")))?;

        let page_props = root.pointer("/props/pageProps").unwrap_or(&Value::Null);
        let entity = page_props
            .pointer("/state/data/entity")
            .unwrap_or(&Value::Null);
        let token = page_props
            .pointer("/state/settings/session/accessToken")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();

        match entity_kind {
            UrlEntityKind::Album => Ok(parse_embed_album(entity, entity_id, original_url)),
            UrlEntityKind::Playlist => {
                let mut playlist = parse_embed_playlist(entity, entity_id, original_url);
                if playlist.tracks.len() >= 100 && !token.is_empty() {
                    let mut extra = self
                        .fetch_playlist_pathfinder(
                            entity_id,
                            &token,
                            playlist.tracks.len(),
                            &playlist.title,
                            playlist.cover_url.as_deref(),
                        )
                        .await;
                    if !extra.is_empty() {
                        playlist.tracks.append(&mut extra);
                        let total = playlist.tracks.len() as u32;
                        for (idx, tr) in playlist.tracks.iter_mut().enumerate() {
                            tr.track_number = (idx + 1) as u32;
                            tr.total_tracks = total;
                        }
                    }
                }
                Ok(playlist)
            }
            UrlEntityKind::Artist => Ok(parse_embed_playlist(entity, entity_id, original_url)),
            UrlEntityKind::Track => Ok(parse_embed_track(entity, entity_id, original_url)),
        }
    }

    async fn fetch_playlist_pathfinder(
        &self,
        entity_id: &str,
        token: &str,
        start_offset: usize,
        playlist_title: &str,
        fallback_cover: Option<&str>,
    ) -> Vec<TrackMetadata> {
        let mut collected = Vec::new();
        let mut offset = start_offset;
        let base_url = endpoints::pathfinder_url_b();

        loop {
            let variables = json!({
                "uri": endpoints::catalog_b_playlist_uri(entity_id),
                "offset": offset,
                "limit": 100,
                "enableWatchFeedEntrypoint": false
            });
            let extensions = json!({
                "persistedQuery": {
                    "version": 1,
                    "sha256Hash": endpoints::PATHFINDER_HASH
                }
            });

            let Ok(mut req_url) = Url::parse(&base_url) else {
                break;
            };
            req_url
                .query_pairs_mut()
                .append_pair("operationName", "fetchPlaylist")
                .append_pair("variables", &variables.to_string())
                .append_pair("extensions", &extensions.to_string());

            let Ok(resp) = self
                .client
                .get(req_url)
                .header("Authorization", format!("Bearer {token}"))
                .header("app-platform", "WebPlayer")
                .header("User-Agent", endpoints::DESKTOP_WEB_UA)
                .send()
                .await
            else {
                break;
            };
            if !resp.status().is_success() {
                break;
            }
            let Ok(root) = resp.json::<Value>().await else {
                break;
            };
            let Some(content) = root.pointer("/data/playlistV2/content") else {
                break;
            };
            let Some(items) = content.get("items").and_then(|v| v.as_array()) else {
                break;
            };
            let total_count = content
                .get("totalCount")
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as usize;
            if items.is_empty() {
                break;
            }

            for item in items {
                let Some(data) = item.pointer("/itemV2/data") else {
                    continue;
                };
                if data.get("__typename").and_then(|v| v.as_str()) != Some("Track") {
                    continue;
                }
                let title = data
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim();
                if title.is_empty() {
                    continue;
                }

                let mut artists = Vec::new();
                if let Some(arr) = data.pointer("/artists/items").and_then(|v| v.as_array()) {
                    for art in arr {
                        if let Some(name) = art.pointer("/profile/name").and_then(|v| v.as_str()) {
                            let clean = name.trim();
                            if !clean.is_empty() {
                                artists.push(clean.to_string());
                            }
                        }
                    }
                }
                if artists.is_empty() {
                    artists.push("Unknown Artist".to_string());
                }

                let dur_ms = data
                    .pointer("/trackDuration/totalMilliseconds")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(0.0);
                let tid = data
                    .get("uri")
                    .and_then(|v| v.as_str())
                    .and_then(|u| u.split(':').last())
                    .unwrap_or("")
                    .to_string();
                let album = data
                    .pointer("/albumOfTrack/name")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(playlist_title)
                    .to_string();
                let cover = data
                    .pointer("/albumOfTrack/coverArt/sources/0/url")
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
                    .or_else(|| fallback_cover.map(str::to_string));

                let album_artist = artists[0].clone();
                let track_url = if tid.is_empty() {
                    None
                } else {
                    Some(endpoints::track_url_b(&tid))
                };
                let id_str = if tid.is_empty() {
                    format!("cat-b-{}", offset + collected.len())
                } else {
                    format!("cat-b-{tid}")
                };

                collected.push(TrackMetadata {
                    id: id_str,
                    title: title.to_string(),
                    artists,
                    album,
                    album_artist,
                    duration_seconds: dur_ms / 1000.0,
                    track_number: 1,
                    total_tracks: 1,
                    disc_number: 1,
                    release_year: None,
                    isrc: None,
                    genre: None,
                    cover_url: cover,
                    lyrics: None,
                    source_url: track_url,
                    source_id: if tid.is_empty() { None } else { Some(tid) },
                    source_provider: endpoints::PROVIDER_B_ID.to_string(),
                    stream_id: None,
                    local_path: None,
                    lrc_path: None,
                });
            }

            offset += items.len();
            if total_count > 0 && offset >= total_count {
                break;
            }
        }

        collected
    }
}

#[async_trait]
impl MetadataProvider for EmbedCatalogProvider {
    fn provider_id(&self) -> &str {
        endpoints::PROVIDER_B_ID
    }

    fn can_handle_url(&self, url: &str) -> bool {
        DefaultExternalUrlParser::parse_catalog_b_entity(url).is_some()
    }

    async fn search_tracks(&self, _query: &str, _limit: usize) -> AppResult<Vec<TrackMetadata>> {
        Ok(Vec::new())
    }

    async fn resolve_url(&self, url: &str) -> AppResult<PlaylistInfo> {
        let Some((kind, entity_id)) = DefaultExternalUrlParser::parse_catalog_b_entity(url) else {
            return Err(AppError::Validation(format!(
                "Unsupported catalog URL: {url}"
            )));
        };
        self.fetch_via_embed(kind, &entity_id, url).await
    }
}

#[async_trait]
impl StreamResolver for EmbedCatalogProvider {
    async fn resolve_stream(
        &self,
        track: &TrackMetadata,
        _force_refresh: bool,
    ) -> AppResult<ResolvedStream> {
        Err(AppError::StreamUnavailable(format!(
            "Embed metadata item '{}' requires catalog match resolution",
            track.title
        )))
    }

    async fn pre_resolve_top(&self, _tracks: &[TrackMetadata]) {}
    async fn warm_up(&self) {}
    fn invalidate_url(&self, _url: &str) {}
}

impl MediaProvider for EmbedCatalogProvider {}

// ── Stream candidate & JSON parsing helpers ───────────────────────────────────────────────────

#[derive(Debug, Clone)]
struct InnerTubeAudioCandidate {
    url: String,
    mime_type: String,
    codec: String,
    bitrate_bps: u64,
    content_length: Option<u64>,
}

fn parse_adaptive_audio_streams(root: &Value, _client_name: &str) -> Vec<InnerTubeAudioCandidate> {
    let mut out = Vec::new();
    let Some(adaptive) = root
        .pointer("/streamingData/adaptiveFormats")
        .and_then(|v| v.as_array())
    else {
        return out;
    };

    for fmt in adaptive {
        let full_mime = fmt.get("mimeType").and_then(|v| v.as_str()).unwrap_or("");
        if !full_mime.to_ascii_lowercase().starts_with("audio/") {
            continue;
        }
        let direct_url = fmt
            .get("url")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        if direct_url.is_empty() {
            continue;
        }
        let bitrate_bps = fmt
            .get("bitrate")
            .or_else(|| fmt.get("averageBitrate"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let content_length = fmt.get("contentLength").and_then(|v| match v {
            Value::String(s) => s.trim().parse::<u64>().ok(),
            Value::Number(n) => n.as_u64(),
            _ => None,
        });
        let mime_type = full_mime.split(';').next().unwrap_or(full_mime).trim().to_string();
        let codec = infer_codec_from_mime(full_mime);
        out.push(InnerTubeAudioCandidate {
            url: direct_url.to_string(),
            mime_type,
            codec,
            bitrate_bps,
            content_length,
        });
    }
    out
}

fn infer_codec_from_mime(mime: &str) -> String {
    let lower = mime.to_ascii_lowercase();
    if lower.contains("opus") {
        "opus".to_string()
    } else if lower.contains("mp4") || lower.contains("mp4a") || lower.contains("aac") {
        "m4a".to_string()
    } else if lower.contains("webm") {
        "webm".to_string()
    } else {
        "audio".to_string()
    }
}

fn select_preferred_audio_candidate(
    candidates: &[InnerTubeAudioCandidate],
) -> Option<InnerTubeAudioCandidate> {
    if candidates.is_empty() {
        return None;
    }
    let fmt_pref = PREFERRED_STREAM_FORMAT.try_with(|f| *f).ok();
    let want_opus = matches!(fmt_pref, Some(AudioFormat::Opus));
    let want_mp4 = matches!(fmt_pref, Some(AudioFormat::M4a));

    let preferred: Vec<&InnerTubeAudioCandidate> = candidates
        .iter()
        .filter(|c| {
            let m = c.mime_type.to_ascii_lowercase();
            m.contains("opus") || m.contains("mp4") || m.contains("webm")
        })
        .collect();
    let pool: Vec<&InnerTubeAudioCandidate> = if preferred.is_empty() {
        candidates.iter().collect()
    } else {
        preferred
    };

    let is_opus_mime = |c: &InnerTubeAudioCandidate| {
        let m = c.mime_type.to_ascii_lowercase();
        m.contains("opus") || m.contains("webm")
    };
    let is_mp4_mime = |c: &InnerTubeAudioCandidate| c.mime_type.to_ascii_lowercase().contains("mp4");

    if want_opus {
        if let Some(best_opus) = pool
            .iter()
            .copied()
            .filter(|c| is_opus_mime(c))
            .max_by_key(|c| c.bitrate_bps)
        {
            return Some(best_opus.clone());
        }
    }

    if want_mp4 {
        if let Some(best_mp4) = pool
            .iter()
            .copied()
            .filter(|c| is_mp4_mime(c))
            .max_by_key(|c| ((96_000..=192_000).contains(&c.bitrate_bps), c.bitrate_bps))
        {
            return Some(best_mp4.clone());
        }
    }

    // Live streaming (no download format override) & non-M4A transcode formats prefer
    // Opus/WebM first: instant cluster initialization without MP4 moof-chain full-file scanning.
    let sweet_spot: Vec<&InnerTubeAudioCandidate> = pool
        .iter()
        .copied()
        .filter(|c| (96_000..=192_000).contains(&c.bitrate_bps))
        .collect();
    if let Some(best) = sweet_spot
        .into_iter()
        .max_by_key(|c| (is_opus_mime(c), c.bitrate_bps))
    {
        return Some(best.clone());
    }
    pool.into_iter()
        .max_by_key(|c| (is_opus_mime(c), c.bitrate_bps))
        .cloned()
}

fn clean_artist_name(raw: &str) -> String {
    let stripped = raw
        .trim()
        .strip_suffix(" - Topic")
        .or_else(|| raw.trim().strip_suffix(" - topic"))
        .unwrap_or(raw.trim());
    stripped.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn clean_track_title(raw: &str) -> String {
    TITLE_CLEAN_RE
        .replace_all(raw.trim(), "")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn split_and_clean_title(raw_title: &str, raw_uploader: &str) -> (String, String) {
    let mut artist = clean_artist_name(raw_uploader);
    let mut title = raw_title.trim().to_string();
    if let Some((left, right)) = title.split_once(" - ") {
        let l = left.trim();
        let r = right.trim();
        if !l.is_empty() && !r.is_empty() {
            artist = clean_artist_name(l);
            title = r.to_string();
        }
    }
    let cleaned = clean_track_title(&title);
    (
        if artist.is_empty() {
            "Unknown Artist".to_string()
        } else {
            artist
        },
        if cleaned.is_empty() {
            raw_title.trim().to_string()
        } else {
            cleaned
        },
    )
}

fn parse_duration_text(raw: &str) -> f64 {
    let parts: Vec<&str> = raw.trim().split(':').collect();
    match parts.len() {
        2 => {
            let m = parts[0].parse::<f64>().unwrap_or(0.0);
            let s = parts[1].parse::<f64>().unwrap_or(0.0);
            m * 60.0 + s
        }
        3 => {
            let h = parts[0].parse::<f64>().unwrap_or(0.0);
            let m = parts[1].parse::<f64>().unwrap_or(0.0);
            let s = parts[2].parse::<f64>().unwrap_or(0.0);
            h * 3600.0 + m * 60.0 + s
        }
        _ => 0.0,
    }
}

fn joined_runs(val: Option<&Value>) -> String {
    let Some(v) = val else {
        return String::new();
    };
    if let Some(simple) = v.get("simpleText").and_then(|s| s.as_str()) {
        return simple.trim().to_string();
    }
    if let Some(arr) = v.get("runs").and_then(|r| r.as_array()) {
        return arr
            .iter()
            .filter_map(|r| r.get("text").and_then(|t| t.as_str()))
            .collect::<Vec<_>>()
            .join("")
            .trim()
            .to_string();
    }
    String::new()
}

fn extract_best_compact_thumbnail(thumbs_val: Option<&Value>) -> Option<String> {
    let arr = thumbs_val?.as_array()?;
    let mut best_url = None;
    let mut best_dist = i64::MAX;
    for t in arr {
        let Some(url) = t.get("url").and_then(|v| v.as_str()) else {
            continue;
        };
        let w = t.get("width").and_then(|v| v.as_i64()).unwrap_or(180);
        let dist = (w - 226).abs();
        if dist < best_dist {
            best_dist = dist;
            best_url = Some(endpoints::compact_thumb_url(url));
        }
    }
    best_url
}

fn collect_music_list_items(
    node: &Value,
    default_album: &str,
    fallback_cover: Option<&str>,
    out: &mut Vec<TrackMetadata>,
    seen: &mut HashSet<String>,
    limit: usize,
) {
    if out.len() >= limit {
        return;
    }
    match node {
        Value::Object(map) => {
            if let Some(renderer) = map.get("musicResponsiveListItemRenderer") {
                if let Some(track) =
                    parse_music_responsive_item(renderer, default_album, fallback_cover)
                {
                    if let Some(ref vid) = track.source_id {
                        if seen.insert(vid.clone()) {
                            out.push(track);
                            if out.len() >= limit {
                                return;
                            }
                        }
                    }
                }
            }
            for v in map.values() {
                collect_music_list_items(v, default_album, fallback_cover, out, seen, limit);
                if out.len() >= limit {
                    return;
                }
            }
        }
        Value::Array(arr) => {
            for v in arr {
                collect_music_list_items(v, default_album, fallback_cover, out, seen, limit);
                if out.len() >= limit {
                    return;
                }
            }
        }
        _ => {}
    }
}

fn parse_music_responsive_item(
    renderer: &Value,
    default_album: &str,
    fallback_cover: Option<&str>,
) -> Option<TrackMetadata> {
    let vid = renderer
        .pointer("/playlistItemData/videoId")
        .and_then(|v| v.as_str())
        .or_else(|| {
            renderer
                .pointer("/overlay/musicItemThumbnailOverlayRenderer/content/musicPlayButtonRenderer/playNavigationEndpoint/watchEndpoint/videoId")
                .and_then(|v| v.as_str())
        })
        .or_else(|| find_nested_string_field(renderer, "videoId"))?
        .trim()
        .to_string();
    if vid.len() != 11 {
        return None;
    }

    let flex_cols = renderer.get("flexColumns").and_then(|v| v.as_array())?;
    let raw_title = flex_cols
        .first()
        .and_then(|c| c.pointer("/musicResponsiveListItemFlexColumnRenderer/text"))
        .map(|t| joined_runs(Some(t)))
        .unwrap_or_default();
    let title = clean_track_title(&raw_title);
    if title.is_empty() {
        return None;
    }

    let mut artists = Vec::new();
    let mut album = default_album.to_string();
    let mut duration_seconds = 0.0;

    for col in flex_cols.iter().skip(1) {
        let Some(runs) = col
            .pointer("/musicResponsiveListItemFlexColumnRenderer/text/runs")
            .and_then(|v| v.as_array())
        else {
            continue;
        };
        let mut fallback_parts = Vec::new();
        for run in runs {
            let txt = run.get("text").and_then(|v| v.as_str()).unwrap_or("").trim();
            if txt.is_empty() || txt == "•" || txt == "," || txt == "&" || txt == "·" {
                continue;
            }
            if matches!(
                txt.to_ascii_lowercase().as_str(),
                "song" | "video" | "single" | "ep" | "album" | "artist"
            ) {
                continue;
            }
            if txt.contains(':') && txt.chars().all(|c| c.is_ascii_digit() || c == ':') {
                let d = parse_duration_text(txt);
                if d > 0.0 {
                    duration_seconds = d;
                    continue;
                }
            }

            let page_type = run
                .pointer("/navigationEndpoint/browseEndpoint/browseEndpointContextSupportedConfigs/browseEndpointContextMusicConfig/pageType")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if page_type.contains("ARTIST") {
                artists.push(clean_artist_name(txt));
            } else if page_type.contains("ALBUM") {
                album = txt.to_string();
            } else if !txt.ends_with("views") && !txt.ends_with("plays") {
                fallback_parts.push(txt.to_string());
            }
        }
        if artists.is_empty() && !fallback_parts.is_empty() {
            artists.push(clean_artist_name(&fallback_parts[0]));
            if fallback_parts.len() > 1 && album == default_album {
                album = fallback_parts[1].clone();
            }
        }
    }

    // Fallback fixed columns (duration sometimes appears in fixedColumns)
    if duration_seconds == 0.0 {
        if let Some(fixed) = renderer.get("fixedColumns").and_then(|v| v.as_array()) {
            for col in fixed {
                let text = joined_runs(
                    col.pointer("/musicResponsiveListItemFixedColumnRenderer/text"),
                );
                let d = parse_duration_text(&text);
                if d > 0.0 {
                    duration_seconds = d;
                    break;
                }
            }
        }
    }

    if artists.is_empty() {
        artists.push("Unknown Artist".to_string());
    }

    let cover_url = extract_best_compact_thumbnail(
        renderer.pointer("/thumbnail/musicThumbnailRenderer/thumbnail/thumbnails"),
    )
    .or_else(|| fallback_cover.map(str::to_string))
    .or_else(|| Some(format!("https://i.ytimg.com/vi/{vid}/mqdefault.jpg")));

    let album_artist = artists[0].clone();
    let watch_url = endpoints::watch_url_a(&vid);

    Some(TrackMetadata {
        id: format!("cat-a-{vid}"),
        title,
        artists,
        album,
        album_artist,
        duration_seconds,
        track_number: 1,
        total_tracks: 1,
        disc_number: 1,
        release_year: None,
        isrc: None,
        genre: None,
        cover_url,
        lyrics: None,
        source_url: Some(watch_url),
        source_id: Some(vid.clone()),
        source_provider: endpoints::PROVIDER_A_ID.to_string(),
        stream_id: Some(vid),
        local_path: None,
        lrc_path: None,
    })
}

fn collect_web_video_renderers(
    node: &Value,
    default_album: &str,
    out: &mut Vec<TrackMetadata>,
    seen: &mut HashSet<String>,
    limit: usize,
) {
    if out.len() >= limit {
        return;
    }
    match node {
        Value::Object(map) => {
            if let Some(r) = map
                .get("videoRenderer")
                .or_else(|| map.get("compactVideoRenderer"))
            {
                if let Some(vid) = r.get("videoId").and_then(|v| v.as_str()) {
                    if vid.len() == 11 && seen.insert(vid.to_string()) {
                        let raw_title = joined_runs(r.get("title"));
                        let raw_uploader = joined_runs(
                            r.get("ownerText")
                                .or_else(|| r.get("longBylineText"))
                                .or_else(|| r.get("shortBylineText")),
                        );
                        let (artist, title) = split_and_clean_title(&raw_title, &raw_uploader);
                        let duration_seconds =
                            parse_duration_text(&joined_runs(r.get("lengthText")));
                        let cover_url = extract_best_compact_thumbnail(
                            r.pointer("/thumbnail/thumbnails"),
                        )
                        .or_else(|| Some(format!("https://i.ytimg.com/vi/{vid}/mqdefault.jpg")));
                        if !title.is_empty() {
                            out.push(TrackMetadata {
                                id: format!("cat-a-{vid}"),
                                title,
                                artists: vec![artist.clone()],
                                album: default_album.to_string(),
                                album_artist: artist,
                                duration_seconds,
                                track_number: 1,
                                total_tracks: 1,
                                disc_number: 1,
                                release_year: None,
                                isrc: None,
                                genre: None,
                                cover_url,
                                lyrics: None,
                                source_url: Some(endpoints::watch_url_a(vid)),
                                source_id: Some(vid.to_string()),
                                source_provider: endpoints::PROVIDER_A_ID.to_string(),
                                stream_id: Some(vid.to_string()),
                                local_path: None,
                                lrc_path: None,
                            });
                            if out.len() >= limit {
                                return;
                            }
                        }
                    }
                }
            }
            for v in map.values() {
                collect_web_video_renderers(v, default_album, out, seen, limit);
                if out.len() >= limit {
                    return;
                }
            }
        }
        Value::Array(arr) => {
            for v in arr {
                collect_web_video_renderers(v, default_album, out, seen, limit);
                if out.len() >= limit {
                    return;
                }
            }
        }
        _ => {}
    }
}

fn collect_web_playlist_items(
    node: &Value,
    default_album: &str,
    out: &mut Vec<TrackMetadata>,
    seen: &mut HashSet<String>,
    limit: usize,
) {
    if out.len() >= limit {
        return;
    }
    match node {
        Value::Object(map) => {
            if let Some(r) = map
                .get("playlistVideoRenderer")
                .or_else(|| map.get("playlistPanelVideoRenderer"))
            {
                if let Some(vid) = r.get("videoId").and_then(|v| v.as_str()) {
                    if vid.len() == 11 && seen.insert(vid.to_string()) {
                        let raw_title = joined_runs(r.get("title"));
                        let raw_uploader = joined_runs(
                            r.get("shortBylineText").or_else(|| r.get("longBylineText")),
                        );
                        let (artist, title) = split_and_clean_title(&raw_title, &raw_uploader);
                        let duration_seconds = r
                            .get("lengthSeconds")
                            .and_then(|v| v.as_str())
                            .and_then(|s| s.parse::<f64>().ok())
                            .unwrap_or_else(|| {
                                parse_duration_text(&joined_runs(r.get("lengthText")))
                            });
                        let cover_url = extract_best_compact_thumbnail(
                            r.pointer("/thumbnail/thumbnails"),
                        )
                        .or_else(|| Some(format!("https://i.ytimg.com/vi/{vid}/mqdefault.jpg")));
                        if !title.is_empty() {
                            out.push(TrackMetadata {
                                id: format!("cat-a-{vid}"),
                                title,
                                artists: vec![artist.clone()],
                                album: default_album.to_string(),
                                album_artist: artist,
                                duration_seconds,
                                track_number: 1,
                                total_tracks: 1,
                                disc_number: 1,
                                release_year: None,
                                isrc: None,
                                genre: None,
                                cover_url,
                                lyrics: None,
                                source_url: Some(endpoints::watch_url_a(vid)),
                                source_id: Some(vid.to_string()),
                                source_provider: endpoints::PROVIDER_A_ID.to_string(),
                                stream_id: Some(vid.to_string()),
                                local_path: None,
                                lrc_path: None,
                            });
                            if out.len() >= limit {
                                return;
                            }
                        }
                    }
                }
            }
            for v in map.values() {
                collect_web_playlist_items(v, default_album, out, seen, limit);
                if out.len() >= limit {
                    return;
                }
            }
        }
        Value::Array(arr) => {
            for v in arr {
                collect_web_playlist_items(v, default_album, out, seen, limit);
                if out.len() >= limit {
                    return;
                }
            }
        }
        _ => {}
    }
}

fn find_nested_string_field<'a>(node: &'a Value, key: &str) -> Option<&'a str> {
    match node {
        Value::Object(map) => {
            if let Some(s) = map.get(key).and_then(|v| v.as_str()) {
                return Some(s);
            }
            for v in map.values() {
                if let Some(found) = find_nested_string_field(v, key) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(arr) => {
            for v in arr {
                if let Some(found) = find_nested_string_field(v, key) {
                    return Some(found);
                }
            }
            None
        }
        _ => None,
    }
}

fn find_continuation_token(node: &Value) -> Option<String> {
    match node {
        Value::Object(map) => {
            if let Some(tok) = node
                .pointer("/continuationEndpoint/continuationCommand/token")
                .or_else(|| node.pointer("/nextContinuationData/continuation"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Some(tok.to_string());
            }
            for v in map.values() {
                if let Some(tok) = find_continuation_token(v) {
                    return Some(tok);
                }
            }
            None
        }
        Value::Array(arr) => {
            for v in arr {
                if let Some(tok) = find_continuation_token(v) {
                    return Some(tok);
                }
            }
            None
        }
        _ => None,
    }
}

fn extract_music_header(root: &Value) -> (String, String, Option<String>) {
    fn visit(node: &Value) -> Option<(String, String, Option<String>)> {
        match node {
            Value::Object(map) => {
                if let Some(h) = map
                    .get("musicResponsiveHeaderRenderer")
                    .or_else(|| map.get("musicDetailHeaderRenderer"))
                {
                    let title = joined_runs(h.get("title"));
                    let author = joined_runs(h.get("subtitle").or_else(|| h.get("secondSubtitle")));
                    let cover = extract_best_compact_thumbnail(
                        h.pointer("/thumbnail/musicThumbnailRenderer/thumbnail/thumbnails")
                            .or_else(|| {
                                h.pointer("/thumbnail/croppedSquareThumbnailRenderer/thumbnail/thumbnails")
                            }),
                    );
                    if !title.is_empty() {
                        return Some((title, author, cover));
                    }
                }
                for v in map.values() {
                    if let Some(found) = visit(v) {
                        return Some(found);
                    }
                }
                None
            }
            Value::Array(arr) => arr.iter().find_map(visit),
            _ => None,
        }
    }
    visit(root).unwrap_or_default()
}

fn extract_web_playlist_header(root: &Value) -> (String, String, Option<String>) {
    let title = root
        .pointer("/metadata/playlistMetadataRenderer/title")
        .or_else(|| root.pointer("/header/playlistHeaderRenderer/title/simpleText"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let author = root
        .pointer("/header/playlistHeaderRenderer/ownerText")
        .map(|v| joined_runs(Some(v)))
        .unwrap_or_default();
    let cover = extract_best_compact_thumbnail(
        root.pointer("/header/playlistHeaderRenderer/playlistHeaderBanner/heroPlaylistThumbnailRenderer/thumbnail/thumbnails"),
    );
    (title, author, cover)
}

fn finalize_playlist_tracks(tracks: &mut [TrackMetadata], title: &str, author: &str) {
    let total = tracks.len() as u32;
    for (idx, tr) in tracks.iter_mut().enumerate() {
        tr.track_number = (idx + 1) as u32;
        tr.total_tracks = total;
        if tr.album == "Single" && !title.is_empty() {
            tr.album = title.to_string();
        }
        if tr.album_artist == "Unknown Artist" && !author.is_empty() {
            tr.album_artist = clean_artist_name(author);
        }
    }
}

// ── Embed catalog parsing helpers (1:1 Android parity) ───────────────────────────────────────

fn extract_embed_cover(entity: &Value) -> Option<String> {
    if let Some(u) = entity
        .pointer("/visualIdentity/image/0/url")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
    {
        return Some(u.to_string());
    }
    if let Some(sources) = entity.pointer("/coverArt/sources").and_then(|v| v.as_array()) {
        let mut best_url = "";
        let mut max_h = 0i64;
        for src in sources {
            let h = src.get("height").and_then(|v| v.as_i64()).unwrap_or(0);
            if h >= max_h {
                if let Some(u) = src.get("url").and_then(|v| v.as_str()) {
                    max_h = h;
                    best_url = u;
                }
            }
        }
        if !best_url.is_empty() {
            return Some(best_url.to_string());
        }
    }
    entity
        .pointer("/images/0/url")
        .or_else(|| entity.pointer("/album/images/0/url"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
}

fn parse_embed_track(entity: &Value, entity_id: &str, original_url: &str) -> PlaylistInfo {
    let title = entity
        .get("name")
        .or_else(|| entity.get("title"))
        .and_then(|v| v.as_str())
        .unwrap_or("Unknown Track")
        .trim()
        .to_string();

    let mut artists = Vec::new();
    if let Some(arr) = entity.get("artists").and_then(|v| v.as_array()) {
        for a in arr {
            if let Some(n) = a.get("name").and_then(|v| v.as_str()) {
                if !n.trim().is_empty() {
                    artists.push(n.trim().to_string());
                }
            }
        }
    }
    if artists.is_empty() {
        if let Some(sub) = entity.get("subtitle").and_then(|v| v.as_str()) {
            for part in sub.split(',') {
                if !part.trim().is_empty() {
                    artists.push(part.trim().to_string());
                }
            }
        }
    }
    if artists.is_empty() {
        artists.push("Unknown Artist".to_string());
    }

    let album = entity
        .pointer("/album/name")
        .and_then(|v| v.as_str())
        .unwrap_or("Single")
        .to_string();
    let dur_ms = entity.get("duration").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let cover = extract_embed_cover(entity);
    let year = entity
        .pointer("/releaseDate/year")
        .and_then(|v| match v {
            Value::String(s) => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        });

    let tid = entity
        .get("id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(entity_id);
    let primary = artists[0].clone();
    let track = TrackMetadata {
        id: format!("cat-b-{tid}"),
        title: title.clone(),
        artists: artists.clone(),
        album,
        album_artist: primary.clone(),
        duration_seconds: dur_ms / 1000.0,
        track_number: 1,
        total_tracks: 1,
        disc_number: 1,
        release_year: year,
        isrc: None,
        genre: None,
        cover_url: cover.clone(),
        lyrics: None,
        source_url: Some(original_url.to_string()),
        source_id: Some(tid.to_string()),
        source_provider: endpoints::PROVIDER_B_ID.to_string(),
        stream_id: None,
        local_path: None,
        lrc_path: None,
    };

    PlaylistInfo {
        id: entity_id.to_string(),
        title,
        author: primary,
        description: format!("Track by {}", artists.join(", ")),
        cover_url: cover,
        tracks: vec![track],
        source_url: original_url.to_string(),
        source_type: "catalog_b_track".to_string(),
    }
}

fn parse_embed_album(entity: &Value, entity_id: &str, original_url: &str) -> PlaylistInfo {
    let album_title = entity
        .get("name")
        .or_else(|| entity.get("title"))
        .and_then(|v| v.as_str())
        .unwrap_or("Imported Album")
        .to_string();
    let author = entity
        .get("subtitle")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("Unknown Artist")
        .to_string();
    let cover = extract_embed_cover(entity);

    let items = entity
        .get("trackList")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let total = items.len() as u32;
    let mut tracks = Vec::with_capacity(items.len());
    for (idx, item) in items.iter().enumerate() {
        let title = item
            .get("title")
            .or_else(|| item.get("name"))
            .and_then(|v| v.as_str())
            .unwrap_or("Track")
            .to_string();
        let sub = item.get("subtitle").and_then(|v| v.as_str()).unwrap_or(&author);
        let mut artists: Vec<String> = sub
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        if artists.is_empty() {
            artists.push(author.clone());
        }
        let dur_ms = item.get("duration").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let tid = item
            .get("uid")
            .or_else(|| item.get("id"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let track_url = if tid.is_empty() {
            original_url.to_string()
        } else {
            endpoints::track_url_b(&tid)
        };
        tracks.push(TrackMetadata {
            id: if tid.is_empty() {
                format!("cat-b-{entity_id}-{idx}")
            } else {
                format!("cat-b-{tid}")
            },
            title,
            artists,
            album: album_title.clone(),
            album_artist: author.clone(),
            duration_seconds: dur_ms / 1000.0,
            track_number: (idx + 1) as u32,
            total_tracks: total.max(1),
            disc_number: 1,
            release_year: None,
            isrc: None,
            genre: None,
            cover_url: extract_embed_cover(item).or_else(|| cover.clone()),
            lyrics: None,
            source_url: Some(track_url),
            source_id: if tid.is_empty() { None } else { Some(tid) },
            source_provider: endpoints::PROVIDER_B_ID.to_string(),
            stream_id: None,
            local_path: None,
            lrc_path: None,
        });
    }

    PlaylistInfo {
        id: entity_id.to_string(),
        title: album_title,
        author: author.clone(),
        description: format!("Album by {author}"),
        cover_url: cover,
        tracks,
        source_url: original_url.to_string(),
        source_type: "catalog_b_album".to_string(),
    }
}

fn parse_embed_playlist(entity: &Value, entity_id: &str, original_url: &str) -> PlaylistInfo {
    let playlist_title = entity
        .get("name")
        .or_else(|| entity.get("title"))
        .and_then(|v| v.as_str())
        .unwrap_or("Imported Playlist")
        .to_string();
    let author = entity
        .get("subtitle")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("Curated")
        .to_string();
    let description = entity
        .get("description")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let cover = extract_embed_cover(entity);

    let items = entity
        .get("trackList")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let total = items.len() as u32;
    let mut tracks = Vec::with_capacity(items.len());
    for (idx, item) in items.iter().enumerate() {
        let title = item
            .get("title")
            .or_else(|| item.get("name"))
            .and_then(|v| v.as_str())
            .unwrap_or("Track")
            .to_string();
        let sub = item.get("subtitle").and_then(|v| v.as_str()).unwrap_or("");
        let mut artists: Vec<String> = sub
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        if artists.is_empty() {
            artists.push("Unknown Artist".to_string());
        }
        let dur_ms = item.get("duration").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let tid = item
            .get("uid")
            .or_else(|| item.get("id"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let track_url = if tid.is_empty() {
            original_url.to_string()
        } else {
            endpoints::track_url_b(&tid)
        };
        let album_artist = artists[0].clone();
        tracks.push(TrackMetadata {
            id: if tid.is_empty() {
                format!("cat-b-{entity_id}-{idx}")
            } else {
                format!("cat-b-{tid}")
            },
            title,
            artists,
            album: item
                .get("album")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(&playlist_title)
                .to_string(),
            album_artist,
            duration_seconds: dur_ms / 1000.0,
            track_number: (idx + 1) as u32,
            total_tracks: total.max(1),
            disc_number: 1,
            release_year: None,
            isrc: None,
            genre: None,
            cover_url: extract_embed_cover(item).or_else(|| cover.clone()),
            lyrics: None,
            source_url: Some(track_url),
            source_id: if tid.is_empty() { None } else { Some(tid) },
            source_provider: endpoints::PROVIDER_B_ID.to_string(),
            stream_id: None,
            local_path: None,
            lrc_path: None,
        });
    }

    PlaylistInfo {
        id: entity_id.to_string(),
        title: playlist_title,
        author,
        description,
        cover_url: cover,
        tracks,
        source_url: original_url.to_string(),
        source_type: "catalog_b_playlist".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "hits live remote endpoints"]
    async fn live_catalog_search_and_stream_smoke() {
        let provider = PrimaryCatalogProvider::new();
        provider.warm_up().await;
        let results = provider.search_tracks("Ed Sheeran Galway Girl", 5).await.unwrap();
        assert!(!results.is_empty(), "search returned zero results");
        let top = &results[0];
        assert!(
            top.title.to_ascii_lowercase().contains("galway"),
            "unexpected top hit: {} - {}",
            top.artist_str(),
            top.title
        );
        let stream = provider.resolve_stream(top, false).await.unwrap();
        assert!(!stream.stream_url.is_empty());

        let pl_url = format!(
            "https://{}/playlist?list=PL4fGSI1pDJn5kI81J1fYWK5eZRl1zJ5kM",
            endpoints::host_a_music()
        );
        let pl = provider.resolve_url(&pl_url).await.unwrap();
        assert!(!pl.tracks.is_empty(), "playlist browse returned 0 tracks");
    }
}

