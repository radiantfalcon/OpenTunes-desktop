//! Expiry-aware 128-entry LRU stream URL cache with safety margin and generation guard.

use opentunes_model::ResolvedStream;
use parking_lot::Mutex;
use std::collections::{HashMap, VecDeque};
use url::Url;

/// Maximum cached resolved streams retained in memory.
pub const DEFAULT_CACHE_CAPACITY: usize = 128;

/// Safety margin subtracted from remote URL expiry timestamps (300 seconds / 5 minutes).
pub const EXPIRY_SAFETY_MARGIN_MS: i64 = 300_000;

/// Default fallback TTL if a resolved stream URL carries no explicit expiration timestamp.
pub const DEFAULT_FALLBACK_TTL_MS: i64 = 3_600_000;

#[derive(Debug, Clone)]
struct CacheEntry {
    stream: ResolvedStream,
}

#[derive(Debug)]
struct CacheInner {
    capacity: usize,
    safety_margin_ms: i64,
    global_generation: u64,
    key_generations: HashMap<String, u64>,
    entries: HashMap<String, CacheEntry>,
    lru_order: VecDeque<String>,
}

impl CacheInner {
    fn generation_token(&self, key: &str) -> u64 {
        let key_gen = self.key_generations.get(key).copied().unwrap_or(0);
        ((self.global_generation & 0xFFFF_FFFF) << 32) | (key_gen & 0xFFFF_FFFF)
    }

    fn bump_key_generation(&mut self, key: &str) {
        let entry = self.key_generations.entry(key.to_string()).or_insert(0);
        *entry = entry.wrapping_add(1);
    }

    fn touch_lru(&mut self, key: &str) {
        if let Some(pos) = self.lru_order.iter().position(|k| k == key) {
            self.lru_order.remove(pos);
        }
        self.lru_order.push_back(key.to_string());
    }

    fn remove_entry(&mut self, key: &str) -> bool {
        if let Some(pos) = self.lru_order.iter().position(|k| k == key) {
            self.lru_order.remove(pos);
        }
        self.entries.remove(key).is_some()
    }
}

/// Thread-safe LRU cache of resolved stream URLs guarded against expiry and stale writes.
#[derive(Debug)]
pub struct StreamUrlCache {
    inner: Mutex<CacheInner>,
}

impl Default for StreamUrlCache {
    fn default() -> Self {
        Self::new(DEFAULT_CACHE_CAPACITY, EXPIRY_SAFETY_MARGIN_MS)
    }
}

impl StreamUrlCache {
    pub fn new(capacity: usize, safety_margin_ms: i64) -> Self {
        Self {
            inner: Mutex::new(CacheInner {
                capacity: capacity.max(1),
                safety_margin_ms: safety_margin_ms.max(0),
                global_generation: 0,
                key_generations: HashMap::new(),
                entries: HashMap::new(),
                lru_order: VecDeque::new(),
            }),
        }
    }

    pub fn generation_for(&self, key: &str) -> u64 {
        self.inner.lock().generation_token(key)
    }

    pub fn get(&self, key: &str) -> Option<ResolvedStream> {
        self.get_at(key, current_unix_ms())
    }

    pub fn get_at(&self, key: &str, now_ms: i64) -> Option<ResolvedStream> {
        let mut inner = self.inner.lock();
        let entry = inner.entries.get(key)?.clone();

        if now_ms.saturating_add(inner.safety_margin_ms) >= entry.stream.expires_at_ms {
            inner.remove_entry(key);
            return None;
        }

        inner.touch_lru(key);
        Some(entry.stream)
    }

    pub fn put(&self, key: impl Into<String>, stream: ResolvedStream) {
        let key = key.into();
        let gen = self.generation_for(&key);
        let _ = self.put_at_with_generation(key, stream, current_unix_ms(), gen);
    }

    pub fn put_at_with_generation(
        &self,
        key: impl Into<String>,
        mut stream: ResolvedStream,
        now_ms: i64,
        expected_generation: u64,
    ) -> bool {
        let key = key.into();
        let mut inner = self.inner.lock();

        if inner.generation_token(&key) != expected_generation {
            return false;
        }

        if stream.expires_at_ms <= 0 {
            stream.expires_at_ms = parse_expiry_from_url_ms(&stream.stream_url)
                .unwrap_or_else(|| now_ms.saturating_add(DEFAULT_FALLBACK_TTL_MS));
        }

        if now_ms.saturating_add(inner.safety_margin_ms) >= stream.expires_at_ms {
            inner.remove_entry(&key);
            return false;
        }

        if !inner.entries.contains_key(&key) && inner.entries.len() >= inner.capacity {
            while inner.entries.len() >= inner.capacity {
                if let Some(evict_key) = inner.lru_order.pop_front() {
                    inner.entries.remove(&evict_key);
                } else {
                    break;
                }
            }
        }

        inner.entries.insert(key.clone(), CacheEntry { stream });
        inner.touch_lru(&key);
        true
    }

    pub fn invalidate_key(&self, key: &str) -> bool {
        let mut inner = self.inner.lock();
        inner.bump_key_generation(key);
        inner.remove_entry(key)
    }

    pub fn invalidate_by_url(&self, url: &str) -> usize {
        let mut inner = self.inner.lock();
        let keys_to_remove: Vec<String> = inner
            .entries
            .iter()
            .filter(|(_, entry)| entry.stream.stream_url == url)
            .map(|(k, _)| k.clone())
            .collect();

        for key in &keys_to_remove {
            inner.bump_key_generation(key);
            inner.remove_entry(key);
        }
        keys_to_remove.len()
    }

    pub fn clear(&self) {
        let mut inner = self.inner.lock();
        inner.entries.clear();
        inner.lru_order.clear();
        inner.global_generation = inner.global_generation.wrapping_add(1);
    }

    pub fn len(&self) -> usize {
        self.inner.lock().entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

fn normalize_timestamp_ms(raw: i64) -> Option<i64> {
    if raw <= 0 {
        return None;
    }
    if raw >= 100_000_000_000 {
        Some(raw)
    } else {
        raw.checked_mul(1000)
    }
}

/// Extracts an expiration timestamp in Unix milliseconds from common query or path parameters.
pub fn parse_expiry_from_url_ms(raw_url: &str) -> Option<i64> {
    let parsed = Url::parse(raw_url).ok()?;

    for (k, v) in parsed.query_pairs() {
        let key = k.to_ascii_lowercase();
        if matches!(
            key.as_str(),
            "expire" | "expires" | "exp" | "validto" | "expiry"
        ) {
            if let Ok(ts) = v.trim().parse::<i64>() {
                if let Some(ms) = normalize_timestamp_ms(ts) {
                    return Some(ms);
                }
            }
        }
    }

    if let Some(segments) = parsed.path_segments() {
        let segs: Vec<&str> = segments.collect();
        for pair in segs.windows(2) {
            let marker = pair[0].to_ascii_lowercase();
            if matches!(marker.as_str(), "expire" | "expires" | "exp") {
                if let Ok(ts) = pair[1].parse::<i64>() {
                    if let Some(ms) = normalize_timestamp_ms(ts) {
                        return Some(ms);
                    }
                }
            }
        }
    }

    None
}

/// Current wall-clock time in Unix milliseconds.
pub fn current_unix_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn sample_stream(url: &str, expires_at_ms: i64) -> ResolvedStream {
        ResolvedStream {
            cache_key: "k".into(),
            stream_url: url.into(),
            mime_type: "audio/webm".into(),
            codec: "opus".into(),
            bitrate_bps: 160_000,
            expires_at_ms,
            content_length: Some(1_000_000),
            headers: BTreeMap::new(),
            client_name: "default".into(),
        }
    }

    #[test]
    fn parses_expiry_seconds_and_millis_from_urls() {
        assert_eq!(
            parse_expiry_from_url_ms("https://cdn.example.com/audio?expire=1700000000&sig=abc"),
            Some(1_700_000_000_000)
        );
        assert_eq!(
            parse_expiry_from_url_ms("https://cdn.example.com/audio?exp=1700000000123"),
            Some(1_700_000_000_123)
        );
        assert_eq!(
            parse_expiry_from_url_ms("https://cdn.example.com/expire/1700000500/stream.opus"),
            Some(1_700_000_500_000)
        );
        assert_eq!(parse_expiry_from_url_ms("https://cdn.example.com/static.opus"), None);
    }

    #[test]
    fn enforces_300s_safety_margin_before_expiry() {
        let cache = StreamUrlCache::default();
        let now = 1_000_000_i64;
        let gen = cache.generation_for("t1");
        assert!(cache.put_at_with_generation(
            "t1",
            sample_stream("https://cdn.example.com/1", now + 400_000),
            now,
            gen
        ));
        assert!(cache.get_at("t1", now).is_some());
        assert!(cache.get_at("t1", now + 100_000).is_none());
        assert_eq!(cache.len(), 0);
    }

    #[test]
    fn evicts_least_recently_used_at_capacity_128() {
        let cache = StreamUrlCache::new(128, EXPIRY_SAFETY_MARGIN_MS);
        let now = 10_000_i64;
        for i in 0..128 {
            let key = format!("k{i}");
            let gen = cache.generation_for(&key);
            assert!(cache.put_at_with_generation(
                key,
                sample_stream(&format!("https://cdn.example.com/{i}"), now + 1_000_000),
                now,
                gen
            ));
        }
        assert!(cache.get_at("k0", now).is_some());

        let gen_new = cache.generation_for("k128");
        assert!(cache.put_at_with_generation(
            "k128",
            sample_stream("https://cdn.example.com/128", now + 1_000_000),
            now,
            gen_new
        ));
        assert_eq!(cache.len(), 128);
        assert!(cache.get_at("k0", now).is_some());
        assert!(cache.get_at("k1", now).is_none());
    }

    #[test]
    fn generation_guard_rejects_stale_in_flight_writes_and_invalidates_by_url() {
        let cache = StreamUrlCache::default();
        let now = 10_000_i64;
        let stale_gen = cache.generation_for("track-a");

        cache.invalidate_key("track-a");
        assert!(!cache.put_at_with_generation(
            "track-a",
            sample_stream("https://cdn.example.com/old", now + 900_000),
            now,
            stale_gen
        ));
        assert!(cache.get_at("track-a", now).is_none());

        let fresh_gen = cache.generation_for("track-a");
        assert!(cache.put_at_with_generation(
            "track-a",
            sample_stream("https://cdn.example.com/shared-bad", now + 900_000),
            now,
            fresh_gen
        ));
        assert_eq!(cache.invalidate_by_url("https://cdn.example.com/shared-bad"), 1);
        assert!(cache.get_at("track-a", now).is_none());
    }
}
