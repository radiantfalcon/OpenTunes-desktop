//! Remote LRCLIB lyrics provider and 4-tier local/embedded/remote/plain lyrics resolver.

use crate::lrc_parser::{LrcParser, resolve_local_lrc_path, sidecar_lrc_path};
use async_trait::async_trait;
use lofty::file::TaggedFileExt;
use lofty::probe::Probe;
use lofty::tag::ItemKey;
use once_cell::sync::Lazy;
use opentunes_model::{FetchedLyrics, LyricsDocument, LyricsProvider, TrackMetadata};
use regex::Regex;
use reqwest::Client;
use serde::Deserialize;
use std::path::{Component, Path, PathBuf};

static SHARED_LYRICS_CLIENT: Lazy<Client> = Lazy::new(|| {
    Client::builder()
        .use_rustls_tls()
        .http2_adaptive_window(true)
        .pool_max_idle_per_host(8)
        .user_agent("OpenTunes/1.0 (https://github.com/opentunes/opentunes)")
        .timeout(std::time::Duration::from_secs(8))
        .build()
        .unwrap_or_else(|_| Client::new())
});

static ARTIST_NOISE_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)\s*-\s*topic\b|\s*\bvevo\b$").expect("valid regex"));

static TITLE_NOISE_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)\s*[\(\[](?:official\s+(?:music\s+)?(?:audio|video|lyric\s+video|visualizer)|lyrics?|lyric\s+video|audio|hd|hq)[\)\]]",
    )
    .expect("valid regex")
});

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LrclibEntry {
    #[serde(default)]
    duration: Option<f64>,
    #[serde(default)]
    instrumental: Option<bool>,
    #[serde(default)]
    plain_lyrics: Option<String>,
    #[serde(default)]
    synced_lyrics: Option<String>,
}

/// LRCLIB API client supporting `/api/get` and duration-ranked `/api/search` fallback.
#[derive(Debug, Clone)]
pub struct LrclibLyricsProvider {
    client: Client,
    base_url: String,
}

impl Default for LrclibLyricsProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl LrclibLyricsProvider {
    /// Creates a provider targeting `https://lrclib.net`.
    pub fn new() -> Self {
        Self::with_base_url("https://lrclib.net")
    }

    /// Creates a provider targeting a configurable base URL using the shared pooled HTTP client.
    pub fn with_base_url(base_url: impl Into<String>) -> Self {
        Self::with_client(base_url, SHARED_LYRICS_CLIENT.clone())
    }

    /// Creates a provider targeting a configurable base URL with an explicit pooled HTTP client.
    pub fn with_client(base_url: impl Into<String>, client: Client) -> Self {
        let base_url = base_url.into().trim_end_matches('/').to_string();
        Self { client, base_url }
    }

    /// Normalizes artist names by stripping `- Topic` and common upload noise suffixes.
    pub fn clean_artist_name(raw: &str) -> String {
        let stripped = ARTIST_NOISE_RE.replace_all(raw.trim(), "");
        stripped.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    /// Normalizes track titles by stripping noise tags like `(Official Audio)`.
    pub fn clean_track_title(raw: &str) -> String {
        let stripped = TITLE_NOISE_RE.replace_all(raw.trim(), "");
        stripped.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn http_client(&self) -> &Client {
        &self.client
    }

    async fn query_get(&self, title: &str, artist: &str, track: &TrackMetadata) -> Option<FetchedLyrics> {
        let mut params = vec![
            ("track_name", title.to_string()),
            ("artist_name", artist.to_string()),
        ];

        let album = track.album.trim();
        if !album.is_empty() && album != "Unknown Album" && album != "Single" {
            params.push(("album_name", album.to_string()));
        }
        if track.duration_seconds > 0.0 {
            params.push((
                "duration",
                (track.duration_seconds.round() as u64).to_string(),
            ));
        }

        let url = format!("{}/api/get", self.base_url);
        let resp = self.client.get(url).query(&params).send().await.ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let entry: LrclibEntry = resp.json().await.ok()?;
        entry_to_fetched(entry)
    }

    async fn query_search(
        &self,
        title: &str,
        artist: &str,
        target_duration: f64,
    ) -> Option<FetchedLyrics> {
        let url = format!("{}/api/search", self.base_url);
        let resp = self
            .client
            .get(&url)
            .query(&[("track_name", title), ("artist_name", artist)])
            .send()
            .await
            .ok()?;

        let mut entries: Vec<LrclibEntry> = if resp.status().is_success() {
            resp.json().await.unwrap_or_default()
        } else {
            Vec::new()
        };

        if entries.is_empty() {
            let combined = format!("{artist} {title}");
            if let Ok(q_resp) = self
                .client
                .get(&url)
                .query(&[("q", combined.trim())])
                .send()
                .await
            {
                if q_resp.status().is_success() {
                    entries = q_resp.json().await.unwrap_or_default();
                }
            }
        }

        let candidates: Vec<(bool, f64, FetchedLyrics)> = entries
            .into_iter()
            .filter(|e| !e.instrumental.unwrap_or(false))
            .filter_map(|e| {
                let dur = e.duration;
                let fetched = entry_to_fetched(e)?;
                let has_synced = fetched.synced_lyrics.is_some();
                let diff = if target_duration > 0.0 {
                    dur.map_or(f64::MAX / 2.0, |d| (d - target_duration).abs())
                } else {
                    0.0
                };
                Some((has_synced, diff, fetched))
            })
            .collect();

        candidates
            .into_iter()
            .min_by(|a, b| {
                // Prefer synced lyrics over plain-only, then smallest duration difference.
                b.0.cmp(&a.0)
                    .then_with(|| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))
            })
            .map(|(_, _, fetched)| fetched)
    }
}

fn non_empty_trimmed(opt: Option<String>) -> Option<String> {
    opt.and_then(|s| {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    })
}

fn entry_to_fetched(entry: LrclibEntry) -> Option<FetchedLyrics> {
    if entry.instrumental.unwrap_or(false) {
        return None;
    }
    let plain_lyrics = non_empty_trimmed(entry.plain_lyrics);
    let synced_lyrics = non_empty_trimmed(entry.synced_lyrics);
    if plain_lyrics.is_none() && synced_lyrics.is_none() {
        return None;
    }
    let has_word_sync = synced_lyrics
        .as_deref()
        .is_some_and(LrcParser::has_native_word_sync);

    Some(FetchedLyrics {
        plain_lyrics,
        synced_lyrics,
        has_word_sync,
        source: "lrclib".to_string(),
    })
}

#[async_trait]
impl LyricsProvider for LrclibLyricsProvider {
    async fn fetch_lyrics(&self, track: &TrackMetadata) -> Option<FetchedLyrics> {
        let title = Self::clean_track_title(&track.title);
        let artist = Self::clean_artist_name(track.primary_artist());
        if title.is_empty() {
            return None;
        }

        let direct = self.query_get(&title, &artist, track).await;
        if let Some(ref found) = direct {
            if found.synced_lyrics.is_some() {
                return direct;
            }
        }

        if let Some(searched) = self
            .query_search(&title, &artist, track.duration_seconds)
            .await
        {
            if searched.synced_lyrics.is_some() || direct.is_none() {
                return Some(searched);
            }
        }

        direct
    }
}

/// Resolves lyrics via cascade:
/// 1. Local `.lrc` sidecar
/// 2. Embedded audio file lyrics (if synced; plain retained as fallback)
/// 3. Remote `LyricsProvider` synced lyrics (writing `.lrc` when `save_lrc == true`)
/// 4. Plain text fallback (embedded, remote plain, or `track.lyrics`)
///
/// Rejects `..` path traversal and non-`.lrc` sidecar paths.
pub async fn resolve_lyrics_for_track(
    track: &TrackMetadata,
    audio_path: Option<&Path>,
    provider: Option<&dyn LyricsProvider>,
    save_lrc: bool,
) -> Option<LyricsDocument> {
    resolve_lyrics_for_track_with_roots(track, audio_path, provider, save_lrc, None).await
}

/// Resolves lyrics via cascade while optionally confining local reads and sidecar writes to `allowed_roots`.
pub async fn resolve_lyrics_for_track_with_roots(
    track: &TrackMetadata,
    audio_path: Option<&Path>,
    provider: Option<&dyn LyricsProvider>,
    save_lrc: bool,
    allowed_roots: Option<&[PathBuf]>,
) -> Option<LyricsDocument> {
    let canon_roots = allowed_roots.map(canonicalize_allowed_roots);
    let raw_audio = audio_path.or_else(|| track.local_path.as_deref().map(Path::new));
    let effective_audio = raw_audio.and_then(|p| guard_audio_path(p, canon_roots.as_deref()));

    let duration_ms = if track.duration_seconds > 0.0 {
        Some((track.duration_seconds * 1000.0).round() as u64)
    } else {
        None
    };

    // 1. Local `.lrc` sidecar (explicit `track.lrc_path` or adjacent sidecar).
    let explicit_lrc = track
        .lrc_path
        .as_deref()
        .map(Path::new)
        .and_then(|p| guard_read_lrc_path(p, canon_roots.as_deref()));

    let adjacent_lrc = effective_audio
        .as_deref()
        .and_then(resolve_local_lrc_path)
        .and_then(|p| guard_read_lrc_path(&p, canon_roots.as_deref()));

    let local_lrc = explicit_lrc.or(adjacent_lrc);

    if let Some(lrc_file) = local_lrc {
        if let Ok(content) = tokio::fs::read_to_string(&lrc_file).await {
            let trimmed = content.trim();
            if !trimmed.is_empty() {
                let doc = LrcParser::parse_document(&track.id, trimmed, "local_lrc", duration_ms);
                if !doc.lines.is_empty() {
                    return Some(doc);
                }
                return Some(LyricsDocument {
                    track_id: track.id.clone(),
                    plain_lyrics: Some(trimmed.to_string()),
                    synced_lrc: None,
                    lines: Vec::new(),
                    source: "local_lrc".to_string(),
                    has_native_word_sync: false,
                });
            }
        }
    }

    // 2. Embedded audio tags (or synced text on `track.lyrics`).
    let mut embedded_plain: Option<String> = None;
    if let Some(audio) = effective_audio.as_deref().filter(|p| p.is_file()) {
        let path_owned = audio.to_path_buf();
        let embedded = tokio::task::spawn_blocking(move || read_embedded_lyrics(&path_owned))
            .await
            .ok()
            .flatten();

        if let Some(raw_embedded) = embedded {
            let doc = LrcParser::parse_document(&track.id, &raw_embedded, "embedded", duration_ms);
            if !doc.lines.is_empty() {
                return Some(doc);
            }
            embedded_plain = Some(raw_embedded);
        }
    }

    if let Some(meta_lyrics) = track
        .lyrics
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let doc = LrcParser::parse_document(&track.id, meta_lyrics, "metadata", duration_ms);
        if !doc.lines.is_empty() {
            return Some(doc);
        }
        if embedded_plain.is_none() {
            embedded_plain = Some(meta_lyrics.to_string());
        }
    }

    // 3. Remote provider (prefer synced + write `.lrc` sidecar if `save_lrc`).
    let mut remote_plain: Option<(String, String)> = None;
    if let Some(lyrics_provider) = provider {
        if let Some(fetched) = lyrics_provider.fetch_lyrics(track).await {
            if let Some(synced) = non_empty_trimmed(fetched.synced_lyrics) {
                if save_lrc {
                    if let Some(audio) = effective_audio.as_deref() {
                        let candidate = sidecar_lrc_path(audio);
                        if let Some(lrc_dest) =
                            guard_write_lrc_path(&candidate, canon_roots.as_deref())
                        {
                            write_confined_lrc(&lrc_dest, &synced, canon_roots.as_deref()).await;
                        }
                    }
                }
                let mut doc =
                    LrcParser::parse_document(&track.id, &synced, &fetched.source, duration_ms);
                if doc.plain_lyrics.is_none() {
                    doc.plain_lyrics = fetched.plain_lyrics;
                }
                return Some(doc);
            }
            if let Some(plain) = non_empty_trimmed(fetched.plain_lyrics) {
                remote_plain = Some((plain, fetched.source));
            }
        }
    }

    // 4. Plain text fallback (embedded takes precedence over remote plain).
    if let Some(plain) = embedded_plain {
        return Some(LyricsDocument {
            track_id: track.id.clone(),
            plain_lyrics: Some(plain),
            synced_lrc: None,
            lines: Vec::new(),
            source: "embedded".to_string(),
            has_native_word_sync: false,
        });
    }

    remote_plain.map(|(plain, source)| LyricsDocument {
        track_id: track.id.clone(),
        plain_lyrics: Some(plain),
        synced_lrc: None,
        lines: Vec::new(),
        source,
        has_native_word_sync: false,
    })
}

fn has_parent_traversal(path: &Path) -> bool {
    path.components()
        .any(|c| matches!(c, Component::ParentDir))
}

fn has_lrc_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("lrc"))
}

fn canonicalize_allowed_roots(roots: &[PathBuf]) -> Vec<PathBuf> {
    roots
        .iter()
        .filter_map(|r| std::fs::canonicalize(r).ok())
        .collect()
}

fn is_within_allowed_roots(path: &Path, canon_roots: &[PathBuf]) -> bool {
    if path.as_os_str().is_empty() || has_parent_traversal(path) || canon_roots.is_empty() {
        return false;
    }

    if path.exists() {
        return std::fs::canonicalize(path)
            .ok()
            .is_some_and(|canon| canon_roots.iter().any(|r| canon.starts_with(r)));
    }

    let mut ancestor = path.parent();
    while let Some(dir) = ancestor {
        if dir.exists() {
            let Ok(canon_dir) = std::fs::canonicalize(dir) else {
                return false;
            };
            if !canon_roots.iter().any(|r| canon_dir.starts_with(r)) {
                return false;
            }
            if let Ok(rel) = path.strip_prefix(dir) {
                return rel
                    .components()
                    .all(|c| matches!(c, Component::Normal(_)));
            }
            return false;
        }
        ancestor = dir.parent();
    }
    false
}

fn guard_audio_path(raw: &Path, canon_roots: Option<&[PathBuf]>) -> Option<PathBuf> {
    if raw.as_os_str().is_empty() || has_parent_traversal(raw) {
        return None;
    }
    if let Some(roots) = canon_roots {
        if !is_within_allowed_roots(raw, roots) {
            return None;
        }
    }
    Some(raw.to_path_buf())
}

fn guard_read_lrc_path(raw: &Path, canon_roots: Option<&[PathBuf]>) -> Option<PathBuf> {
    if raw.as_os_str().is_empty() || has_parent_traversal(raw) || !has_lrc_extension(raw) {
        return None;
    }
    if !raw.is_file() {
        return None;
    }
    if let Some(roots) = canon_roots {
        if !is_within_allowed_roots(raw, roots) {
            return None;
        }
    }
    Some(raw.to_path_buf())
}

fn guard_write_lrc_path(raw: &Path, canon_roots: Option<&[PathBuf]>) -> Option<PathBuf> {
    if raw.as_os_str().is_empty() || has_parent_traversal(raw) || !has_lrc_extension(raw) {
        return None;
    }
    if let Some(roots) = canon_roots {
        if !is_within_allowed_roots(raw, roots) {
            return None;
        }
    }
    Some(raw.to_path_buf())
}

async fn write_confined_lrc(lrc_dest: &Path, synced: &str, canon_roots: Option<&[PathBuf]>) {
    if let Some(parent) = lrc_dest.parent() {
        let _ = tokio::fs::create_dir_all(parent).await;
        if let Some(roots) = canon_roots {
            let parent_safe = std::fs::canonicalize(parent)
                .ok()
                .is_some_and(|canon| roots.iter().any(|r| canon.starts_with(r)));
            if !parent_safe {
                tracing::warn!(
                    path = %lrc_dest.display(),
                    "refused to write .lrc sidecar outside allowed roots"
                );
                return;
            }
        }
    }
    if let Err(err) = tokio::fs::write(lrc_dest, synced.as_bytes()).await {
        tracing::warn!(
            path = %lrc_dest.display(),
            error = %err,
            "failed to write .lrc sidecar"
        );
    }
}

fn read_embedded_lyrics(path: &Path) -> Option<String> {
    let tagged_file = Probe::open(path).ok()?.guess_file_type().ok()?.read().ok()?;
    let mut plain_candidate: Option<String> = None;

    for tag in tagged_file.tags() {
        for key in [ItemKey::Lyrics, ItemKey::UnsyncLyrics] {
            if let Some(val) = tag.get_string(key).map(str::trim).filter(|s| !s.is_empty()) {
                if !LrcParser::parse(val, None).is_empty() {
                    return Some(val.to_string());
                }
                if plain_candidate.is_none() {
                    plain_candidate = Some(val.to_string());
                }
            }
        }
    }

    plain_candidate
}

#[cfg(test)]
mod tests {
    use super::*;
    use lofty::config::WriteOptions;
    use lofty::tag::{ItemKey, Tag, TagExt, TagType};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use uuid::Uuid;

    fn sample_track(title: &str, artist: &str, duration: f64) -> TrackMetadata {
        TrackMetadata {
            id: "t1".into(),
            title: title.into(),
            artists: vec![artist.into()],
            album: "After Hours".into(),
            album_artist: artist.into(),
            duration_seconds: duration,
            track_number: 1,
            total_tracks: 1,
            disc_number: 1,
            release_year: Some("2020".into()),
            isrc: None,
            genre: None,
            cover_url: None,
            lyrics: None,
            source_url: None,
            source_id: None,
            source_provider: "catalog".into(),
            stream_id: None,
            local_path: None,
            lrc_path: None,
        }
    }

    async fn spawn_mock_lrclib(
        routes: Vec<(String, u16, String)>,
    ) -> (String, tokio::task::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");

        let handle = tokio::spawn(async move {
            let mut seen = Vec::new();
            for _ in 0..routes.len() {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("").to_string();
                let path_query = first_line
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("/")
                    .to_string();
                seen.push(path_query.clone());

                let matched = routes
                    .iter()
                    .find(|(prefix, _, _)| path_query.starts_with(prefix))
                    .cloned()
                    .unwrap_or_else(|| (String::new(), 404, "{}".into()));

                let resp = format!(
                    "HTTP/1.1 {} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    matched.1,
                    matched.2.len(),
                    matched.2
                );
                let _ = socket.write_all(resp.as_bytes()).await;
            }
            seen
        });

        (base_url, handle)
    }

    fn write_test_wav_with_lyrics(path: &Path, embedded_lyrics: Option<&str>) {
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: 8_000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut writer = hound::WavWriter::create(path, spec).unwrap();
        for _ in 0..800 {
            writer.write_sample(0i16).unwrap();
        }
        writer.finalize().unwrap();

        if let Some(lyr) = embedded_lyrics {
            let mut tag = Tag::new(TagType::Id3v2);
            tag.insert_text(ItemKey::UnsyncLyrics, lyr.to_string());
            tag.save_to_path(path, WriteOptions::new()).unwrap();
        }
    }

    #[test]
    fn cleans_artist_topic_and_title_noise() {
        assert_eq!(
            LrclibLyricsProvider::clean_artist_name("The Weeknd - Topic"),
            "The Weeknd"
        );
        assert_eq!(
            LrclibLyricsProvider::clean_artist_name("Daft Punk - topic"),
            "Daft Punk"
        );
        assert_eq!(
            LrclibLyricsProvider::clean_track_title("Blinding Lights (Official Audio)"),
            "Blinding Lights"
        );
    }

    #[tokio::test]
    async fn fetches_direct_get_and_falls_back_to_duration_ranked_search() {
        let (base_url, handle) = spawn_mock_lrclib(vec![
            (
                "/api/get".into(),
                404,
                r#"{"message":"Not found"}"#.into(),
            ),
            (
                "/api/search".into(),
                200,
                r#"[
                    {"id":1,"duration":245.0,"plainLyrics":"Far plain","syncedLyrics":"[00:01.00]Far"},
                    {"id":2,"duration":201.0,"plainLyrics":"Close plain","syncedLyrics":"[00:02.00]<00:02.00>Close <00:02.50>line"}
                ]"#.into(),
            ),
        ])
        .await;

        let provider = LrclibLyricsProvider::with_base_url(base_url);
        let track = sample_track("Blinding Lights (Official Audio)", "The Weeknd - Topic", 200.0);
        let fetched = provider.fetch_lyrics(&track).await.expect("lyrics found");
        let requests = handle.await.unwrap();

        assert!(requests[0].contains("artist_name=The+Weeknd"));
        assert!(requests[0].contains("track_name=Blinding+Lights"));
        assert_eq!(
            fetched.synced_lyrics.as_deref(),
            Some("[00:02.00]<00:02.00>Close <00:02.50>line")
        );
        assert!(fetched.has_word_sync);
    }

    #[tokio::test]
    async fn resolve_cascade_prefers_local_then_embedded_then_remote_and_writes_lrc() {
        let dir = std::env::temp_dir().join(format!("opentunes_lyr_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let audio = dir.join("song.wav");

        // 1. Plain embedded + remote synced -> chooses remote synced and writes .lrc when save_lrc=true
        write_test_wav_with_lyrics(&audio, Some("Just plain embedded lines"));
        let (base_url, _handle) = spawn_mock_lrclib(vec![(
            "/api/get".into(),
            200,
            r#"{"plainLyrics":"Remote plain","syncedLyrics":"[00:05.00]Remote synced"}"#.into(),
        )])
        .await;
        let provider = LrclibLyricsProvider::with_base_url(base_url);
        let track = sample_track("Song", "Artist", 180.0);

        let doc = resolve_lyrics_for_track(&track, Some(&audio), Some(&provider), true)
            .await
            .unwrap();
        assert_eq!(doc.lines.len(), 1);
        assert_eq!(doc.lines[0].text, "Remote synced");
        let saved_lrc = sidecar_lrc_path(&audio);
        assert!(saved_lrc.exists());
        assert_eq!(
            std::fs::read_to_string(&saved_lrc).unwrap(),
            "[00:05.00]Remote synced"
        );

        // 2. Local .lrc takes highest priority even offline
        std::fs::write(&saved_lrc, "[00:01.00]Local override\n").unwrap();
        let local_doc = resolve_lyrics_for_track(&track, Some(&audio), None, true)
            .await
            .unwrap();
        assert_eq!(local_doc.source, "local_lrc");
        assert_eq!(local_doc.lines[0].text, "Local override");

        // 3. Plain fallback when no local/remote synced exists
        let _ = std::fs::remove_file(&saved_lrc);
        let plain_doc = resolve_lyrics_for_track(&track, Some(&audio), None, false)
            .await
            .unwrap();
        assert_eq!(plain_doc.source, "embedded");
        assert!(plain_doc.lines.is_empty());
        assert_eq!(
            plain_doc.plain_lyrics.as_deref(),
            Some("Just plain embedded lines")
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rejects_path_traversal_non_lrc_and_root_escape_in_sidecar_resolution() {
        let base = std::env::temp_dir().join(format!("opentunes_lyr_guard_{}", Uuid::new_v4()));
        let allowed = base.join("allowed");
        let outside = base.join("outside");
        std::fs::create_dir_all(&allowed).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let outside_lrc = outside.join("secret.lrc");
        std::fs::write(&outside_lrc, "[00:01.00]Outside secret\n").unwrap();
        let non_lrc_inside = allowed.join("not_lyrics.txt");
        std::fs::write(&non_lrc_inside, "[00:01.00]Wrong extension\n").unwrap();

        // 1. Traversal via `..` and non-`.lrc` extension are rejected even with allowed_roots = None
        let mut t_traversal = sample_track("Song", "Artist", 180.0);
        t_traversal.lrc_path = Some(
            allowed
                .join("..")
                .join("outside")
                .join("secret.lrc")
                .to_string_lossy()
                .into(),
        );
        assert!(resolve_lyrics_for_track(&t_traversal, None, None, false).await.is_none());

        let mut t_non_lrc = sample_track("Song", "Artist", 180.0);
        t_non_lrc.lrc_path = Some(non_lrc_inside.to_string_lossy().into());
        assert!(resolve_lyrics_for_track(&t_non_lrc, None, None, false).await.is_none());

        // 2. Root confinement rejects `track.lrc_path` outside `allowed`
        let mut t_escape = sample_track("Song", "Artist", 180.0);
        t_escape.lrc_path = Some(outside_lrc.to_string_lossy().into());
        let roots = vec![allowed.clone()];
        assert!(
            resolve_lyrics_for_track_with_roots(&t_escape, None, None, false, Some(&roots))
                .await
                .is_none()
        );

        // 3. Root confinement blocks sidecar `.lrc` writes derived from `track.local_path` outside `allowed`
        let outside_audio = outside.join("escape.wav");
        write_test_wav_with_lyrics(&outside_audio, None);
        let (base_url, _handle) = spawn_mock_lrclib(vec![(
            "/api/get".into(),
            200,
            r#"{"plainLyrics":"P","syncedLyrics":"[00:03.00]Synced"}"#.into(),
        )])
        .await;
        let provider = LrclibLyricsProvider::with_base_url(base_url);
        let mut t_write_escape = sample_track("Song", "Artist", 180.0);
        t_write_escape.local_path = Some(outside_audio.to_string_lossy().into());

        let doc = resolve_lyrics_for_track_with_roots(
            &t_write_escape,
            None,
            Some(&provider),
            true,
            Some(&roots),
        )
        .await
        .expect("remote lyrics still returned");
        assert_eq!(doc.lines[0].text, "Synced");
        assert!(
            !sidecar_lrc_path(&outside_audio).exists(),
            "must never write .lrc outside allowed_roots"
        );

        // 4. Valid audio inside `allowed` writes `.lrc` sidecar cleanly
        let allowed_audio = allowed.join("valid.wav");
        write_test_wav_with_lyrics(&allowed_audio, None);
        let (base_url2, _handle2) = spawn_mock_lrclib(vec![(
            "/api/get".into(),
            200,
            r#"{"plainLyrics":"P","syncedLyrics":"[00:04.00]Inside"}"#.into(),
        )])
        .await;
        let provider2 = LrclibLyricsProvider::with_base_url(base_url2);
        let doc2 = resolve_lyrics_for_track_with_roots(
            &sample_track("Song", "Artist", 180.0),
            Some(&allowed_audio),
            Some(&provider2),
            true,
            Some(&roots),
        )
        .await
        .expect("valid lyrics");
        assert_eq!(doc2.lines[0].text, "Inside");
        assert!(sidecar_lrc_path(&allowed_audio).is_file());

        let _ = std::fs::remove_dir_all(&base);
    }
}
