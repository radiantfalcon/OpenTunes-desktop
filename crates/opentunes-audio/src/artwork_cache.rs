//! Asynchronous cover artwork fetcher, bounded memory + disk cache, RGBA decoder,
//! persistent track-keyed local thumbnail storage, and dark-surface dominant color extractor.

use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{ExtendedColorType, GenericImageView};
use parking_lot::Mutex;
use reqwest::Client;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::Semaphore;

const MAX_MEMORY_ENTRIES: usize = 48;
const MAX_UI_THUMB_PX: u32 = 128;
const MAX_DISK_THUMB_PX: u32 = 256;
const MAX_CONCURRENT_FETCHES: usize = 4;
const MAX_DISK_CACHE_BYTES: u64 = 100 * 1024 * 1024;

/// Decoded RGBA artwork entry ready for zero-copy UI thumbnail rendering.
#[derive(Debug, Clone)]
pub struct CachedArtwork {
    pub url: String,
    pub width: u32,
    pub height: u32,
    pub rgba: Arc<[u8]>,
    pub accent_rgb: [u8; 3],
}

/// Result passed back when a track-aware artwork request completes (hit/cached or remote HTTP failure).
#[derive(Debug, Clone)]
pub struct ArtworkFetchOutcome {
    pub track_id: Option<String>,
    pub key_url: String,
    pub artwork: Option<CachedArtwork>,
    pub http_failed: bool,
}

/// Callback invoked after a background artwork fetch populates the cache or observes an HTTP failure.
pub type ArtworkReadyCallback = Arc<dyn Fn(&str) + Send + Sync>;
pub type TrackArtworkCallback = Arc<dyn Fn(ArtworkFetchOutcome) + Send + Sync>;

/// Concurrent bounded memory LRU + persistent 100 MB disk LRU cover artwork cache.
pub struct ArtworkCache {
    client: Client,
    disk_dir: Option<PathBuf>,
    state: Arc<Mutex<CacheInner>>,
    semaphore: Arc<Semaphore>,
}

struct CacheInner {
    entries: HashMap<String, CachedArtwork>,
    lru: VecDeque<String>,
    in_flight: HashSet<String>,
    failed_urls: HashSet<String>,
}

impl Default for ArtworkCache {
    fn default() -> Self {
        Self::new(None)
    }
}

impl ArtworkCache {
    pub fn new(disk_dir: Option<PathBuf>) -> Self {
        let client = Client::builder()
            .use_rustls_tls()
            .http2_adaptive_window(true)
            .pool_max_idle_per_host(6)
            .timeout(std::time::Duration::from_secs(8))
            .user_agent(crate::endpoints::DESKTOP_WEB_UA)
            .build()
            .unwrap_or_else(|_| Client::new());

        if let Some(ref dir) = disk_dir {
            let _ = std::fs::create_dir_all(dir);
            let dir_prune = dir.clone();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    let _ = tokio::task::spawn_blocking(move || {
                        enforce_disk_lru_limit(&dir_prune, MAX_DISK_CACHE_BYTES);
                    })
                    .await;
                });
            }
        }

        Self {
            client,
            disk_dir,
            state: Arc::new(Mutex::new(CacheInner {
                entries: HashMap::new(),
                lru: VecDeque::new(),
                in_flight: HashSet::new(),
                failed_urls: HashSet::new(),
            })),
            semaphore: Arc::new(Semaphore::new(MAX_CONCURRENT_FETCHES)),
        }
    }

    pub fn disk_dir(&self) -> Option<&Path> {
        self.disk_dir.as_deref()
    }

    pub fn get(&self, url: &str) -> Option<CachedArtwork> {
        let clean = url.trim();
        if clean.is_empty() {
            return None;
        }
        let mut guard = self.state.lock();
        let entry = guard.entries.get(clean).cloned()?;
        guard.touch_lru(clean);
        Some(entry)
    }

    /// Invalidates a failed cover entry so self-healing replacement URLs can be fetched.
    pub fn clear_failed(&self, url: &str) {
        let clean = url.trim();
        if !clean.is_empty() {
            self.state.lock().failed_urls.remove(clean);
        }
    }

    /// Schedules background fetch + decode if `url` is not cached or failed; returns immediately.
    pub fn request_fetch(
        self: &Arc<Self>,
        url: &str,
        on_ready: Option<ArtworkReadyCallback>,
    ) {
        self.request_fetch_for_track(None, url, on_ready.map(|cb| {
            let wrap: TrackArtworkCallback = Arc::new(move |out| {
                if out.artwork.is_some() {
                    cb(&out.key_url);
                }
            });
            wrap
        }));
    }

    /// Schedules track-aware cover resolution prioritizing local persistent disk cache by
    /// canonical `track_id`, then URL hash disk cache, then remote HTTP fetch.
    pub fn request_fetch_for_track(
        self: &Arc<Self>,
        track_id: Option<&str>,
        url: &str,
        on_outcome: Option<TrackArtworkCallback>,
    ) {
        let clean = url.trim().to_string();
        let clean_tid = track_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if clean.is_empty() && clean_tid.is_none() {
            return;
        }
        let mem_key = if !clean.is_empty() {
            clean.clone()
        } else {
            format!("track:{}", clean_tid.as_deref().unwrap_or_default())
        };

        {
            let mut guard = self.state.lock();
            if let Some(art) = guard.entries.get(&mem_key).cloned() {
                guard.touch_lru(&mem_key);
                drop(guard);
                if let Some(cb) = on_outcome {
                    cb(ArtworkFetchOutcome {
                        track_id: clean_tid,
                        key_url: mem_key,
                        artwork: Some(art),
                        http_failed: false,
                    });
                }
                return;
            }
            if guard.in_flight.contains(&mem_key) || guard.failed_urls.contains(&mem_key) {
                return;
            }
            guard.in_flight.insert(mem_key.clone());
        }

        let cache = self.clone();
        tokio::spawn(async move {
            let (fetched, http_failed) = cache
                .fetch_and_decode_track(clean_tid.as_deref(), &clean, &mem_key)
                .await;
            {
                let mut guard = cache.state.lock();
                guard.in_flight.remove(&mem_key);
                match fetched {
                    Some(art) => {
                        guard.insert_lru(mem_key.clone(), art.clone());
                        guard.failed_urls.remove(&mem_key);
                        drop(guard);
                        if let Some(cb) = on_outcome {
                            cb(ArtworkFetchOutcome {
                                track_id: clean_tid,
                                key_url: mem_key,
                                artwork: Some(art),
                                http_failed: false,
                            });
                        }
                    }
                    None => {
                        guard.failed_urls.insert(mem_key.clone());
                        drop(guard);
                        if let Some(cb) = on_outcome {
                            cb(ArtworkFetchOutcome {
                                track_id: clean_tid,
                                key_url: mem_key,
                                artwork: None,
                                http_failed,
                            });
                        }
                    }
                }
            }
        });
    }

    async fn fetch_and_decode_track(
        &self,
        track_id: Option<&str>,
        url: &str,
        key_url: &str,
    ) -> (Option<CachedArtwork>, bool) {
        // 1. Direct local file path fast-path
        if !url.is_empty() && !url.starts_with("http://") && !url.starts_with("https://") {
            let path = Path::new(url);
            if let Ok(bytes) = tokio::fs::read(path).await {
                if let Some(art) = decode_artwork_bytes(key_url, &bytes) {
                    return (Some(art), false);
                }
            }
            return (None, false);
        }

        // 2. Persistent canonical track_id disk cache (`artwork/<hash>.jpg` / legacy `.img`)
        if let (Some(dir), Some(tid)) = (&self.disk_dir, track_id) {
            for name in [track_disk_filename(tid), format!("t_{}.img", stable_url_hash(tid))] {
                let p = dir.join(name);
                if let Ok(bytes) = tokio::fs::read(&p).await {
                    if let Some(art) = decode_artwork_bytes(key_url, &bytes) {
                        return (Some(art), false);
                    }
                }
            }
        }

        // 3. URL hash disk cache (supports both new `.jpg` and prior `.img`)
        if let Some(ref dir) = self.disk_dir {
            if !url.is_empty() {
                let h = stable_url_hash(url);
                for ext in ["jpg", "img"] {
                    let disk_path = dir.join(format!("u_{h}.{ext}"));
                    let legacy_path = dir.join(format!("{h}.img"));
                    for cand_path in [disk_path, legacy_path] {
                        if let Ok(bytes) = tokio::fs::read(&cand_path).await {
                            if let Some(art) = decode_artwork_bytes(key_url, &bytes) {
                                if let Some(tid) = track_id {
                                    let tp = dir.join(track_disk_filename(tid));
                                    if !tp.exists() {
                                        let _ = tokio::fs::write(&tp, &bytes).await;
                                    }
                                }
                                return (Some(art), false);
                            }
                        }
                    }
                }
            }
        }

        if url.is_empty() {
            return (None, false);
        }

        // 4. Remote HTTP fetch with bounded size & compressed 256x256 JPEG disk persistence
        let Ok(_permit) = self.semaphore.acquire().await else {
            return (None, false);
        };
        let Ok(resp) = self.client.get(url).send().await else {
            return (None, true);
        };
        let status = resp.status();
        if !status.is_success() {
            return (None, matches!(status.as_u16(), 403 | 404 | 410));
        }
        let Ok(bytes) = resp.bytes().await else {
            return (None, true);
        };
        if bytes.is_empty() {
            return (None, true);
        }

        let Some((art, compact_jpeg)) = decode_and_compact_jpeg(key_url, &bytes) else {
            return (None, false);
        };

        if let Some(ref dir) = self.disk_dir {
            let persist_bytes = compact_jpeg.as_deref().unwrap_or(&bytes);
            let h = stable_url_hash(url);
            let u_path = dir.join(format!("u_{h}.jpg"));
            let _ = tokio::fs::write(&u_path, persist_bytes).await;
            if let Some(tid) = track_id {
                let t_path = dir.join(track_disk_filename(tid));
                let _ = tokio::fs::write(&t_path, persist_bytes).await;
            }
        }

        (Some(art), false)
    }
}

impl CacheInner {
    fn touch_lru(&mut self, key: &str) {
        if let Some(pos) = self.lru.iter().position(|k| k == key) {
            self.lru.remove(pos);
            self.lru.push_back(key.to_string());
        }
    }

    fn insert_lru(&mut self, key: String, art: CachedArtwork) {
        if self.entries.contains_key(&key) {
            self.lru.retain(|k| k != &key);
        } else if self.entries.len() >= MAX_MEMORY_ENTRIES {
            if let Some(oldest) = self.lru.pop_front() {
                self.entries.remove(&oldest);
            }
        }
        self.lru.push_back(key.clone());
        self.entries.insert(key, art);
    }
}

fn track_disk_filename(track_id: &str) -> String {
    format!("t_{}.jpg", stable_url_hash(track_id))
}

fn encode_compact_jpeg(img: &image::DynamicImage) -> Option<Vec<u8>> {
    let (w, h) = img.dimensions();
    let resized = if w > MAX_DISK_THUMB_PX || h > MAX_DISK_THUMB_PX {
        img.resize(MAX_DISK_THUMB_PX, MAX_DISK_THUMB_PX, FilterType::Triangle)
    } else {
        img.clone()
    };
    let rgb = resized.to_rgb8();
    let (rw, rh) = rgb.dimensions();
    let mut out = Vec::with_capacity(16 * 1024);
    let mut enc = JpegEncoder::new_with_quality(&mut out, 82);
    enc.encode(rgb.as_raw(), rw, rh, ExtendedColorType::Rgb8).ok()?;
    Some(out)
}

fn decode_and_compact_jpeg(
    url: &str,
    bytes: &[u8],
) -> Option<(CachedArtwork, Option<Vec<u8>>)> {
    let img = image::load_from_memory(bytes).ok()?;
    let compact_jpeg = encode_compact_jpeg(&img);
    let (w, h) = img.dimensions();
    let resized = if w > MAX_UI_THUMB_PX || h > MAX_UI_THUMB_PX {
        img.resize(MAX_UI_THUMB_PX, MAX_UI_THUMB_PX, FilterType::Triangle)
    } else {
        img
    };
    let rgba_img = resized.to_rgba8();
    let (out_w, out_h) = rgba_img.dimensions();
    let raw: Vec<u8> = rgba_img.into_raw();
    let accent_rgb = extract_ambient_rgb(&raw);
    let art = CachedArtwork {
        url: url.to_string(),
        width: out_w,
        height: out_h,
        rgba: Arc::from(raw.into_boxed_slice()),
        accent_rgb,
    };
    Some((art, compact_jpeg))
}

/// Decodes raw image bytes into resized `<= 200px` shared RGBA pixels + muted dark ambient RGB glow.
pub fn decode_artwork_bytes(url: &str, bytes: &[u8]) -> Option<CachedArtwork> {
    let img = image::load_from_memory(bytes).ok()?;
    let (w, h) = img.dimensions();
    let resized = if w > MAX_UI_THUMB_PX || h > MAX_UI_THUMB_PX {
        img.resize(MAX_UI_THUMB_PX, MAX_UI_THUMB_PX, FilterType::Triangle)
    } else {
        img
    };
    let rgba_img = resized.to_rgba8();
    let (out_w, out_h) = rgba_img.dimensions();
    let raw: Vec<u8> = rgba_img.into_raw();
    let accent_rgb = extract_ambient_rgb(&raw);
    Some(CachedArtwork {
        url: url.to_string(),
        width: out_w,
        height: out_h,
        rgba: Arc::from(raw.into_boxed_slice()),
        accent_rgb,
    })
}

fn enforce_disk_lru_limit(dir: &Path, max_bytes: u64) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(PathBuf, u64, std::time::SystemTime)> = Vec::new();
    let mut total = 0u64;
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let len = meta.len();
        total = total.saturating_add(len);
        let modified = meta
            .modified()
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        files.push((path, len, modified));
    }
    if total <= max_bytes {
        return;
    }
    files.sort_by_key(|(_, _, t)| *t);
    for (path, len, _) in files {
        if total <= max_bytes {
            break;
        }
        if std::fs::remove_file(&path).is_ok() {
            total = total.saturating_sub(len);
        }
    }
}

/// Extracts an understated atmospheric RGB color for Expanded Player radial backdrop glow.
pub fn extract_ambient_rgb(rgba: &[u8]) -> [u8; 3] {
    if rgba.len() < 4 {
        return [36, 36, 44];
    }
    let mut sum_r: u64 = 0;
    let mut sum_g: u64 = 0;
    let mut sum_b: u64 = 0;
    let mut weight_total: u64 = 0;

    for chunk in rgba.chunks_exact(4).step_by(4) {
        let a = chunk[3] as u64;
        if a < 128 {
            continue;
        }
        let r = chunk[0] as u64;
        let g = chunk[1] as u64;
        let b = chunk[2] as u64;
        let max = r.max(g).max(b);
        let min = r.min(g).min(b);
        let sat = max.saturating_sub(min);
        let lum = (r * 3 + g * 6 + b) / 10;
        let weight = if (25..=220).contains(&lum) {
            1 + (sat / 16)
        } else {
            1
        };
        sum_r += r * weight;
        sum_g += g * weight;
        sum_b += b * weight;
        weight_total += weight;
    }

    if weight_total == 0 {
        return [36, 36, 44];
    }
    [
        (sum_r / weight_total).min(255) as u8,
        (sum_g / weight_total).min(255) as u8,
        (sum_b / weight_total).min(255) as u8,
    ]
}

fn stable_url_hash(input: &str) -> String {
    let mut h1: u64 = 0xcbf29ce484222325;
    let mut h2: u64 = 0x9e3779b97f4a7c15;
    for b in input.as_bytes() {
        h1 ^= *b as u64;
        h1 = h1.wrapping_mul(0x100000001b3);
        h2 ^= (*b as u64).wrapping_add(0x517cc1b727220a95);
        h2 = h2.wrapping_mul(0x94d049bb133111eb);
    }
    format!("{h1:016x}{h2:016x}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{DynamicImage, Rgb, RgbImage};
    use std::io::Cursor;

    fn sample_png(w: u32, h: u32) -> Vec<u8> {
        let mut img = RgbImage::new(w, h);
        for (x, y, px) in img.enumerate_pixels_mut() {
            *px = Rgb([(x % 250) as u8, (y % 250) as u8, 120]);
        }
        let mut out = Vec::new();
        DynamicImage::ImageRgb8(img)
            .write_to(&mut Cursor::new(&mut out), image::ImageFormat::Png)
            .expect("encode png");
        out
    }

    #[tokio::test]
    async fn bounds_memory_lru_at_48_and_persists_by_track_id_offline() {
        let dir = std::env::temp_dir().join(format!("opentunes_art_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cache = Arc::new(ArtworkCache::new(Some(dir.clone())));

        let png = sample_png(400, 400);
        let src_file = dir.join("source.png");
        std::fs::write(&src_file, &png).unwrap();
        let art = decode_and_compact_jpeg("track:1", &png).expect("compact");
        assert!(art.0.width <= MAX_UI_THUMB_PX);
        let jpeg_bytes = art.1.expect("jpeg");
        std::fs::write(dir.join(track_disk_filename("track-persist-1")), &jpeg_bytes).unwrap();

        // Even with an unreachable expired URL, track_id disk cache must resolve cleanly.
        let (tx, rx) = tokio::sync::oneshot::channel();
        let tx = Arc::new(Mutex::new(Some(tx)));
        cache.request_fetch_for_track(
            Some("track-persist-1"),
            "http://127.0.0.1:9/expired.jpg",
            Some(Arc::new(move |out| {
                if let Some(ch) = tx.lock().take() {
                    let _ = ch.send(out);
                }
            })),
        );
        let outcome = rx.await.expect("callback");
        assert!(outcome.artwork.is_some());
        assert!(!outcome.http_failed);

        // Verify LRU capacity stays bounded at 48.
        {
            let mut guard = cache.state.lock();
            for i in 0..80 {
                guard.insert_lru(
                    format!("k-{i}"),
                    CachedArtwork {
                        url: format!("k-{i}"),
                        width: 1,
                        height: 1,
                        rgba: Arc::from([0u8; 4]),
                        accent_rgb: [0, 0, 0],
                    },
                );
            }
            assert!(guard.entries.len() <= MAX_MEMORY_ENTRIES);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
