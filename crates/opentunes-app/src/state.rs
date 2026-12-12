//! Slint CPU-rendered desktop UI state, incremental `ModelRc` synchronization,
//! 48-entry bounded `slint::Image` LRU cache, and pre-wrapped word-synced lyrics engine.

use crate::backend::{AppEvent, BackendBridge, UiCommand, Waker};
use crate::updater::AvailableUpdate;
use opentunes_download::lrc_parser::{compute_word_fill_ms, find_active_line_index};
use opentunes_library::store::AppConfig;
use opentunes_model::formatting::format_duration;
use opentunes_model::{
    AudioFormat, DownloadBatchSummary, LibrarySnapshot, LyricsDocument, LyricsLine,
    LyricsWordSpan, MostRepeatedTrack, PlaybackSnapshot, PlaylistInfo, PlaylistRecord, RepeatMode,
    SpeedDialPage, SpeedDialTile, SpeedDialTileKind, TrackMetadata, TrackStatus,
};
use crate::ui::*;
use slint::{
    Color, Image, ModelRc, Rgba8Pixel, SharedPixelBuffer, SharedString, VecModel,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

pub const MAX_UI_COVERS: usize = 48;
const MAX_WRAP_CHARS: usize = 48;

/// Single source of truth for top-level navigation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActiveRoute {
    Home,
    Library,
    Playlist(String),
    Settings,
}

impl ActiveRoute {
    pub fn as_index(&self) -> i32 {
        match self {
            Self::Home => 0,
            Self::Library => 1,
            Self::Playlist(_) => 2,
            Self::Settings => 3,
        }
    }
}

#[derive(Debug, Clone)]
pub struct CoverEntry {
    pub image: Image,
    pub accent_rgb: [u8; 3],
}

#[derive(Debug, Clone)]
pub struct TrackMenuState {
    pub track: TrackMetadata,
    pub from_playlist_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct PlaylistPickerState {
    pub track: TrackMetadata,
    pub and_download: bool,
    pub selected_ids: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct WrappedLyricMeta {
    pub line_idx: usize,
    pub start_ms: u64,
    /// `(word_idx_within_line, text_with_trailing_space, start_ms, end_ms)`
    pub words: Vec<(usize, String, u64, u64)>,
    pub plain_text: String,
}

pub fn format_track_duration(track: &TrackMetadata) -> String {
    if track.duration_seconds > 0.0 {
        format_duration(track.duration_seconds.round())
    } else {
        "--:--".to_string()
    }
}

fn current_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Pre-wraps long lyric lines cleanly at word boundaries once per lyric load while preserving
/// exact trailing spaces on every word token so words never concatenate visually.
pub fn build_wrapped_lyric_rows(doc: Option<&LyricsDocument>) -> Vec<WrappedLyricMeta> {
    let Some(doc) = doc else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (line_idx, line) in doc.lines.iter().enumerate() {
        if line.words.is_empty() {
            let trimmed = line.text.trim();
            if trimmed.is_empty() {
                continue;
            }
            let mut line_cur = String::new();
            for word in trimmed.split_whitespace() {
                if !line_cur.is_empty() && line_cur.chars().count() + 1 + word.chars().count() > MAX_WRAP_CHARS {
                    out.push(WrappedLyricMeta {
                        line_idx,
                        start_ms: line.start_ms,
                        words: Vec::new(),
                        plain_text: std::mem::take(&mut line_cur),
                    });
                }
                if !line_cur.is_empty() {
                    line_cur.push(' ');
                }
                line_cur.push_str(word);
            }
            if !line_cur.is_empty() {
                out.push(WrappedLyricMeta {
                    line_idx,
                    start_ms: line.start_ms,
                    words: Vec::new(),
                    plain_text: line_cur,
                });
            }
            continue;
        }

        let mut bucket: Vec<(usize, String, u64, u64)> = Vec::new();
        let mut char_len = 0usize;
        let tokens: Vec<(&str, u64, u64)> = line
            .words
            .iter()
            .filter_map(|w| {
                let tok = w.text.trim();
                (!tok.is_empty()).then_some((tok, w.start_ms, w.end_ms))
            })
            .collect();
        let last_i = tokens.len().saturating_sub(1);
        for (ti, (tok, ws, we)) in tokens.into_iter().enumerate() {
            let text_with_space = if ti < last_i {
                format!("{tok} ")
            } else {
                tok.to_string()
            };
            let add_len = text_with_space.chars().count();
            if !bucket.is_empty() && char_len + add_len > MAX_WRAP_CHARS {
                out.push(WrappedLyricMeta {
                    line_idx,
                    start_ms: bucket[0].2,
                    words: std::mem::take(&mut bucket),
                    plain_text: String::new(),
                });
                char_len = 0;
            }
            char_len += add_len;
            bucket.push((ti, text_with_space, ws, we));
        }
        if !bucket.is_empty() {
            out.push(WrappedLyricMeta {
                line_idx,
                start_ms: line.start_ms,
                words: bucket,
                plain_text: String::new(),
            });
        }
    }
    out
}

pub struct AppState {
    pub backend: Option<BackendBridge>,
    pub route: ActiveRoute,
    pub speed_dial_page: usize,

    pub search_query: String,
    pub search_seq: u64,
    pub search_pending_debounce: bool,
    pub last_edit_at: Option<Instant>,
    pub search_loading: bool,
    pub search_dropdown_open: bool,
    pub search_results: Vec<TrackMetadata>,
    pub link_preview: Option<PlaylistInfo>,
    pub search_error: Option<String>,

    pub library: LibrarySnapshot,
    pub recommendations: Vec<TrackMetadata>,
    pub config: AppConfig,

    pub playback: PlaybackSnapshot,
    pub clock_received_at: Option<Instant>,
    pub seek_guard_until: Option<Instant>,
    pub scrub_override_ms: Option<u64>,
    pub last_dur_ms: u64,
    pub current_lyrics: Option<LyricsDocument>,
    pub wrapped_lyrics: Vec<WrappedLyricMeta>,
    pub lyrics_model: Rc<VecModel<LyricRowItem>>,
    pub active_lyric_line: Option<usize>,
    pub active_lyric_word: i32,
    pub last_word_frac: f32,
    pub last_pos_sec_label: String,
    pub player_expanded: bool,
    pub expanded_tab: i32, // 0 = Up Next, 1 = Lyrics

    pub downloads: DownloadBatchSummary,
    pub download_popover_open: bool,

    pub playlist_edit_mode: bool,
    pub track_menu: Option<TrackMenuState>,
    pub playlist_picker: Option<PlaylistPickerState>,
    pub delete_playlist_confirm: Option<(String, String)>,

    pub update_checking: bool,
    pub available_update: Option<AvailableUpdate>,
    pub update_message: String,
    pub update_progress: f32,

    pub toast_until: Option<Instant>,
    pub covers: HashMap<String, CoverEntry>,
    pub cover_lru: VecDeque<String>,
    pub requested_cover_keys: HashMap<String, Instant>,
}

impl AppState {
    pub fn new() -> Self {
        Self {
            backend: None,
            route: ActiveRoute::Home,
            speed_dial_page: 0,

            search_query: String::new(),
            search_seq: 0,
            search_pending_debounce: false,
            last_edit_at: None,
            search_loading: false,
            search_dropdown_open: false,
            search_results: Vec::new(),
            link_preview: None,
            search_error: None,

            library: LibrarySnapshot {
                downloaded_tracks: Vec::new(),
                playlists: Vec::new(),
                speed_dial_pages: Vec::new(),
                most_repeated: Vec::new(),
            },
            recommendations: Vec::new(),
            config: AppConfig::default(),

            playback: PlaybackSnapshot::default(),
            clock_received_at: None,
            seek_guard_until: None,
            scrub_override_ms: None,
            last_dur_ms: 0,
            current_lyrics: None,
            wrapped_lyrics: Vec::new(),
            lyrics_model: Rc::new(VecModel::default()),
            active_lyric_line: None,
            active_lyric_word: -1,
            last_word_frac: -1.0,
            last_pos_sec_label: "0:00".into(),
            player_expanded: false,
            expanded_tab: 0,

            downloads: DownloadBatchSummary::default(),
            download_popover_open: false,

            playlist_edit_mode: false,
            track_menu: None,
            playlist_picker: None,
            delete_playlist_confirm: None,

            update_checking: false,
            available_update: None,
            update_message: "Up to date".into(),
            update_progress: -1.0,

            toast_until: None,
            covers: HashMap::new(),
            cover_lru: VecDeque::new(),
            requested_cover_keys: HashMap::new(),
        }
    }

    pub fn attach_backend(&mut self, waker: Waker) {
        if self.backend.is_none() {
            self.backend = Some(BackendBridge::spawn(waker));
        }
    }

    pub fn send(&self, cmd: UiCommand) {
        if let Some(ref b) = self.backend {
            b.send(cmd);
        }
    }

    fn track_cover_keys(tr: &TrackMetadata) -> Vec<String> {
        let mut out = Vec::with_capacity(3);
        if let Some(ref u) = tr.cover_url {
            let clean = u.trim();
            if !clean.is_empty() {
                out.push(clean.to_string());
                let hi = opentunes_audio::endpoints::hires_thumb_url(clean);
                if hi != clean {
                    out.push(hi);
                }
            }
        }
        out.push(format!("track:{}", tr.id));
        out
    }

    fn collect_pinned_cover_keys(&self) -> HashSet<String> {
        let mut pinned = HashSet::new();
        if let Some(ref tr) = self.playback.current_track {
            pinned.extend(Self::track_cover_keys(tr));
        }
        for page in self.library.speed_dial_pages.iter().take(3) {
            for tile in &page.tiles {
                if let Some(ref tr) = tile.track {
                    pinned.extend(Self::track_cover_keys(tr));
                } else {
                    for u in &tile.cover_urls {
                        let c = u.trim();
                        if !c.is_empty() {
                            pinned.insert(c.to_string());
                            pinned.insert(opentunes_audio::endpoints::hires_thumb_url(c));
                        }
                    }
                }
            }
        }
        for mr in self.library.most_repeated.iter().filter(|m| m.repeat_count >= 2).take(12) {
            pinned.extend(Self::track_cover_keys(&mr.track));
        }
        for tr in self.recommendations.iter().take(8) {
            pinned.extend(Self::track_cover_keys(tr));
        }
        if let ActiveRoute::Playlist(ref pid) = self.route {
            if let Some(pl) = self.library.playlists.iter().find(|p| &p.id == pid) {
                for u in &pl.cover_urls {
                    pinned.insert(u.clone());
                }
                for tr in pl.tracks.iter().take(24) {
                    pinned.extend(Self::track_cover_keys(tr));
                }
            }
        } else if self.route == ActiveRoute::Library {
            for tr in self.library.downloaded_tracks.iter().take(24) {
                pinned.extend(Self::track_cover_keys(tr));
            }
        }
        pinned
    }

    pub fn store_cover(&mut self, url: String, width: u32, height: u32, rgba: &[u8], accent_rgb: [u8; 3]) {
        if width == 0 || height == 0 || rgba.len() < (width * height * 4) as usize {
            return;
        }
        let buf = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
            &rgba[..(width * height * 4) as usize],
            width,
            height,
        );
        let img = Image::from_rgba8(buf);
        self.covers.insert(url.clone(), CoverEntry { image: img, accent_rgb });
        self.cover_lru.retain(|k| k != &url);
        self.cover_lru.push_back(url);

        if self.cover_lru.len() > MAX_UI_COVERS {
            let pinned = self.collect_pinned_cover_keys();
            let active_cover = self
                .playback
                .current_track
                .as_ref()
                .and_then(|t| t.cover_url.clone());

            while self.cover_lru.len() > MAX_UI_COVERS {
                // First try evicting the oldest non-pinned entry (e.g., stale search thumbnails)
                // so visible Home Speed Dial / Most Repeated covers stay loaded across searches.
                if let Some(pos) = self.cover_lru.iter().position(|k| !pinned.contains(k)) {
                    if let Some(evict) = self.cover_lru.remove(pos) {
                        self.covers.remove(&evict);
                        continue;
                    }
                }
                let Some(evict) = self.cover_lru.pop_front() else {
                    break;
                };
                if active_cover.as_deref() == Some(evict.as_str()) {
                    self.cover_lru.push_back(evict);
                    if self.cover_lru.len() <= MAX_UI_COVERS + 1 {
                        break;
                    }
                } else {
                    self.covers.remove(&evict);
                }
            }
        }
    }

    pub fn cover_image(&self, url: Option<&str>) -> (Image, bool) {
        let Some(u) = url.map(str::trim).filter(|s| !s.is_empty()) else {
            return (Image::default(), false);
        };
        if let Some(entry) = self.covers.get(u) {
            return (entry.image.clone(), true);
        }
        let hi = opentunes_audio::endpoints::hires_thumb_url(u);
        if let Some(entry) = self.covers.get(&hi) {
            return (entry.image.clone(), true);
        }
        (Image::default(), false)
    }

    pub fn cover_image_for_track(&self, tr: &TrackMetadata) -> (Image, bool) {
        let (img, ok) = self.cover_image(tr.cover_url.as_deref());
        if ok {
            return (img, true);
        }
        let key = format!("track:{}", tr.id);
        if let Some(entry) = self.covers.get(&key) {
            return (entry.image.clone(), true);
        }
        (Image::default(), false)
    }

    pub fn ensure_covers_for_tracks<'a>(&mut self, tracks: impl IntoIterator<Item = &'a TrackMetadata>) {
        let Some(ref b) = self.backend else {
            return;
        };
        let now = Instant::now();
        let mut missing = Vec::new();
        for tr in tracks {
            if self.cover_image_for_track(tr).1 {
                continue;
            }
            let key = tr
                .cover_url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("track:{}", tr.id));
            if self
                .requested_cover_keys
                .get(&key)
                .is_some_and(|t| now.saturating_duration_since(*t) < std::time::Duration::from_secs(4))
            {
                continue;
            }
            self.requested_cover_keys.insert(key, now);
            missing.push(tr.clone());
            if missing.len() >= 32 {
                break;
            }
        }
        if self.requested_cover_keys.len() > 256 {
            self.requested_cover_keys
                .retain(|_, t| now.saturating_duration_since(*t) < std::time::Duration::from_secs(12));
        }
        if !missing.is_empty() {
            b.send(UiCommand::EnsureCovers(missing));
        }
    }

    pub fn active_accent_color(&self) -> Color {
        if let Some(ref tr) = self.playback.current_track {
            let tkey = format!("track:{}", tr.id);
            let mut found = None;
            if let Some(ref u) = tr.cover_url {
                let hi = opentunes_audio::endpoints::hires_thumb_url(u);
                found = self.covers.get(&hi).or_else(|| self.covers.get(u));
            }
            if let Some(entry) = found.or_else(|| self.covers.get(&tkey)) {
                let [r, g, b] = entry.accent_rgb;
                return Color::from_rgb_u8(
                    ((u16::from(r) * 35) / 100).max(16) as u8,
                    ((u16::from(g) * 35) / 100).max(16) as u8,
                    ((u16::from(b) * 35) / 100).max(18) as u8,
                );
            }
        }
        Color::from_rgb_u8(20, 20, 22)
    }

    pub fn effective_duration_ms(&self) -> u64 {
        if self.playback.clock_anchor.duration_ms > 0 {
            return self.playback.clock_anchor.duration_ms;
        }
        if let Some(ref tr) = self.playback.current_track {
            if tr.duration_seconds > 0.0 {
                return (tr.duration_seconds.max(0.0) * 1000.0).round() as u64;
            }
        }
        1
    }

    pub fn interpolated_position_ms(&self) -> u64 {
        if let Some(ovr) = self.scrub_override_ms {
            return ovr;
        }
        let anchor = &self.playback.clock_anchor;
        let dur = self.effective_duration_ms();
        if !anchor.is_playing {
            return anchor.position_ms.min(dur);
        }
        let Some(rec_at) = self.clock_received_at else {
            return anchor.position_ms.min(dur);
        };
        let elapsed = Instant::now().saturating_duration_since(rec_at).as_millis() as u64;
        let scaled = (elapsed as f64 * f64::from(anchor.playback_speed.max(0.1))).round() as u64;
        anchor.position_ms.saturating_add(scaled).min(dur)
    }

    pub fn navigate(&mut self, ui: &MainWindow, route: ActiveRoute) {
        self.playlist_edit_mode = false;
        self.search_dropdown_open = false;
        self.player_expanded = false;
        self.route = route;
        ui.set_playlist_edit_mode(false);
        ui.set_search_dropdown_open(false);
        ui.set_player_expanded(false);
        ui.set_active_route(self.route.as_index());
        match &self.route {
            ActiveRoute::Playlist(pid) => {
                ui.set_active_playlist_id(SharedString::from(pid.as_str()));
                self.sync_playlist_detail(ui);
            }
            ActiveRoute::Home => {
                ui.set_active_playlist_id(SharedString::default());
                self.sync_home_views(ui);
            }
            ActiveRoute::Library => {
                ui.set_active_playlist_id(SharedString::default());
                self.sync_library_views(ui);
            }
            ActiveRoute::Settings => {
                ui.set_active_playlist_id(SharedString::default());
                self.sync_settings_views(ui);
            }
        }
    }

    pub fn on_search_text_changed(&mut self, ui: &MainWindow, q_raw: String) {
        self.search_query = q_raw;
        let q = self.search_query.trim().to_string();
        if q.is_empty() {
            self.search_seq = self.search_seq.wrapping_add(1);
            self.search_pending_debounce = false;
            self.search_loading = false;
            self.search_dropdown_open = false;
            self.search_results.clear();
            self.link_preview = None;
            self.search_error = None;
            self.sync_search_views(ui);
            return;
        }
        self.search_dropdown_open = true;
        self.search_error = None;
        self.last_edit_at = Some(Instant::now());
        if q.starts_with("http://") || q.starts_with("https://") {
            self.trigger_search_now(ui);
        } else {
            self.search_pending_debounce = true;
            ui.set_search_dropdown_open(true);
        }
    }

    pub fn trigger_search_now(&mut self, ui: &MainWindow) {
        let q = self.search_query.trim().to_string();
        self.search_pending_debounce = false;
        if q.is_empty() {
            return;
        }
        self.search_seq = self.search_seq.wrapping_add(1);
        self.search_loading = true;
        self.search_dropdown_open = true;
        self.link_preview = None;
        self.search_error = None;
        self.sync_search_views(ui);
        self.send(UiCommand::SearchOrDetectUrl {
            seq: self.search_seq,
            input: q,
        });
    }

    fn track_to_item(&self, tr: &TrackMetadata, plays_label: String) -> TrackItem {
        let (cover, has_cover) = self.cover_image_for_track(tr);
        TrackItem {
            id: SharedString::from(tr.id.as_str()),
            title: SharedString::from(tr.title.as_str()),
            artist: SharedString::from(tr.artist_str()),
            album: SharedString::from(tr.album.as_str()),
            duration: SharedString::from(format_track_duration(tr)),
            cover,
            has_cover,
            is_downloaded: tr.is_downloaded(),
            plays_label: SharedString::from(plays_label),
        }
    }

    fn collage_fields(&self, urls: &[String]) -> ((Image, bool), (Image, bool), (Image, bool), (Image, bool)) {
        let c0 = self.cover_image(urls.first().map(String::as_str));
        let c1 = if urls.len() >= 2 { self.cover_image(urls.get(1).map(String::as_str)) } else { (Image::default(), false) };
        let c2 = if urls.len() >= 3 { self.cover_image(urls.get(2).map(String::as_str)) } else { (Image::default(), false) };
        let c3 = if urls.len() >= 4 { self.cover_image(urls.get(3).map(String::as_str)) } else { (Image::default(), false) };
        (c0, c1, c2, c3)
    }

    pub fn sync_sidebar(&self, ui: &MainWindow) {
        let items: Vec<SidebarPlaylistItem> = self
            .library
            .playlists
            .iter()
            .filter(|p| p.id != "all_downloaded")
            .map(|p| SidebarPlaylistItem {
                id: SharedString::from(p.id.as_str()),
                title: SharedString::from(p.title.as_str()),
                track_count: p.track_count as i32,
            })
            .collect();
        ui.set_sidebar_playlists(ModelRc::new(VecModel::from(items)));
    }

    pub fn sync_home_views(&mut self, ui: &MainWindow) {
        self.sync_home_views_inner(ui, true);
    }

    fn sync_home_views_inner(&mut self, ui: &MainWindow, fetch_missing: bool) {
        let total_pages = self.library.speed_dial_pages.len().clamp(1, 3);
        let page_idx = self.speed_dial_page.min(total_pages - 1);
        ui.set_speed_dial_total_pages(total_pages as i32);
        ui.set_speed_dial_page(page_idx as i32);

        let mut sd_items: Vec<SpeedDialCardItem> = self
            .library
            .speed_dial_pages
            .get(page_idx)
            .map(|p| p.tiles.as_slice())
            .unwrap_or(&[])
            .iter()
            .map(|tile| {
                let ((c0, h0), (c1, h1), (c2, h2), (c3, h3)) = if let Some(ref tr) = tile.track {
                    let first = self.cover_image_for_track(tr);
                    (first, (Image::default(), false), (Image::default(), false), (Image::default(), false))
                } else {
                    self.collage_fields(&tile.cover_urls)
                };
                SpeedDialCardItem {
                    id: SharedString::from(tile.id.as_str()),
                    kind: match tile.kind {
                        SpeedDialTileKind::RandomDice => 0,
                        SpeedDialTileKind::Playlist => 1,
                        SpeedDialTileKind::Track => 2,
                    },
                    title: SharedString::from(tile.title.as_str()),
                    subtitle: SharedString::from(tile.subtitle.as_str()),
                    playlist_id: SharedString::from(tile.playlist_id.as_deref().unwrap_or("")),
                    c0,
                    has_c0: h0,
                    c1,
                    has_c1: h1,
                    c2,
                    has_c2: h2,
                    c3,
                    has_c3: h3,
                }
            })
            .collect();

        if sd_items.is_empty() {
            sd_items.push(SpeedDialCardItem {
                id: SharedString::from("sd-dice-empty"),
                kind: 0,
                title: SharedString::from("Random Mix"),
                subtitle: SharedString::from("Tap to play something fresh"),
                playlist_id: SharedString::default(),
                c0: Image::default(),
                has_c0: false,
                c1: Image::default(),
                has_c1: false,
                c2: Image::default(),
                has_c2: false,
                c3: Image::default(),
                has_c3: false,
            });
        }
        ui.set_speed_dial_tiles(ModelRc::new(VecModel::from(sd_items)));

        let mr_items: Vec<TrackItem> = self
            .library
            .most_repeated
            .iter()
            .filter(|m| m.repeat_count >= 2)
            .take(12)
            .map(|m| {
                self.track_to_item(
                    &m.track,
                    format!("{} • {} plays", m.track.artist_str(), m.repeat_count),
                )
            })
            .collect();
        ui.set_most_repeated(ModelRc::new(VecModel::from(mr_items)));

        let qp_items: Vec<TrackItem> = if !self.recommendations.is_empty() {
            self.recommendations
                .iter()
                .take(8)
                .map(|tr| self.track_to_item(tr, String::new()))
                .collect()
        } else {
            self.library
                .downloaded_tracks
                .iter()
                .take(8)
                .map(|tr| self.track_to_item(tr, String::new()))
                .collect()
        };
        ui.set_quick_picks(ModelRc::new(VecModel::from(qp_items)));

        if fetch_missing {
            let mut candidates: Vec<TrackMetadata> = Vec::new();
            if let Some(page) = self.library.speed_dial_pages.get(page_idx) {
                for tile in &page.tiles {
                    if let Some(ref tr) = tile.track {
                        candidates.push(tr.clone());
                    }
                }
            }
            for m in self.library.most_repeated.iter().filter(|m| m.repeat_count >= 2).take(12) {
                candidates.push(m.track.clone());
            }
            for tr in self.recommendations.iter().take(8) {
                candidates.push(tr.clone());
            }
            if candidates.len() < 24 {
                for tr in self.library.downloaded_tracks.iter().take(8) {
                    candidates.push(tr.clone());
                }
            }
            self.ensure_covers_for_tracks(candidates.iter());
        }
    }

    pub fn sync_library_views(&mut self, ui: &MainWindow) {
        self.sync_library_views_inner(ui, true);
    }

    fn sync_library_views_inner(&mut self, ui: &MainWindow, fetch_missing: bool) {
        let pls: Vec<PlaylistCardItem> = self
            .library
            .playlists
            .iter()
            .filter(|p| p.id != "all_downloaded")
            .map(|pl| {
                let ((c0, h0), (c1, h1), (c2, h2), (c3, h3)) = self.collage_fields(&pl.cover_urls);
                let sub = if pl.downloaded_count > 0 {
                    format!("{} tracks • {} offline", pl.track_count, pl.downloaded_count)
                } else {
                    format!("{} tracks", pl.track_count)
                };
                PlaylistCardItem {
                    id: SharedString::from(pl.id.as_str()),
                    title: SharedString::from(pl.title.as_str()),
                    subtitle: SharedString::from(sub),
                    c0, has_c0: h0, c1, has_c1: h1, c2, has_c2: h2, c3, has_c3: h3,
                }
            })
            .collect();
        ui.set_library_playlists(ModelRc::new(VecModel::from(pls)));

        let tracks: Vec<TrackItem> = self
            .library
            .downloaded_tracks
            .iter()
            .map(|t| self.track_to_item(t, String::new()))
            .collect();
        ui.set_downloaded_tracks(ModelRc::new(VecModel::from(tracks)));

        if fetch_missing {
            let candidates: Vec<TrackMetadata> = self
                .library
                .downloaded_tracks
                .iter()
                .take(36)
                .cloned()
                .collect();
            self.ensure_covers_for_tracks(candidates.iter());
        }
    }

    pub fn sync_playlist_detail(&mut self, ui: &MainWindow) {
        self.sync_playlist_detail_inner(ui, true);
    }

    fn sync_playlist_detail_inner(&mut self, ui: &MainWindow, fetch_missing: bool) {
        let ActiveRoute::Playlist(ref pid) = self.route else {
            return;
        };
        let Some(pl) = self.library.playlists.iter().find(|p| &p.id == pid) else {
            ui.set_playlist_title(SharedString::from("Playlist not found"));
            ui.set_playlist_counts(SharedString::default());
            ui.set_playlist_missing_count(0);
            ui.set_playlist_tracks(ModelRc::new(VecModel::from(Vec::<TrackItem>::new())));
            return;
        };

        let missing = pl.tracks.iter().filter(|t| !t.is_downloaded()).count();
        let ((c0, h0), (c1, h1), (c2, h2), (c3, h3)) = self.collage_fields(&pl.cover_urls);
        ui.set_playlist_title(SharedString::from(pl.title.as_str()));
        ui.set_playlist_counts(SharedString::from(format!(
            "{} tracks • {} downloaded",
            pl.track_count, pl.downloaded_count
        )));
        ui.set_playlist_missing_count(missing as i32);
        ui.set_playlist_c0(c0); ui.set_playlist_has_c0(h0);
        ui.set_playlist_c1(c1); ui.set_playlist_has_c1(h1);
        ui.set_playlist_c2(c2); ui.set_playlist_has_c2(h2);
        ui.set_playlist_c3(c3); ui.set_playlist_has_c3(h3);

        let items: Vec<TrackItem> = pl
            .tracks
            .iter()
            .map(|t| self.track_to_item(t, String::new()))
            .collect();
        ui.set_playlist_tracks(ModelRc::new(VecModel::from(items)));

        if fetch_missing {
            let candidates: Vec<TrackMetadata> = pl.tracks.iter().take(36).cloned().collect();
            self.ensure_covers_for_tracks(candidates.iter());
        }
    }

    pub fn sync_settings_views(&self, ui: &MainWindow) {
        ui.set_settings_format(SharedString::from(self.config.format.as_ext()));
        ui.set_settings_bitrate(SharedString::from(self.config.bitrate.as_str()));
        ui.set_settings_concurrency(self.config.concurrent_downloads.clamp(1, 5) as i32);
        ui.set_settings_save_lrc(self.config.save_lrc);
        ui.set_settings_download_dir(SharedString::from(self.config.output_dir.as_str()));
        ui.set_app_version(SharedString::from(env!("CARGO_PKG_VERSION")));
        ui.set_update_checking(self.update_checking);
        ui.set_update_available(self.available_update.is_some());
        ui.set_update_new_version(SharedString::from(
            self.available_update.as_ref().map(|u| u.version.as_str()).unwrap_or(""),
        ));
        ui.set_update_message(SharedString::from(self.update_message.as_str()));
        ui.set_update_progress(self.update_progress);
    }

    pub fn sync_search_views(&self, ui: &MainWindow) {
        ui.set_search_dropdown_open(self.search_dropdown_open);
        ui.set_search_loading(self.search_loading);
        ui.set_search_error(SharedString::from(self.search_error.as_deref().unwrap_or("")));

        if let Some(ref pl) = self.link_preview {
            let (cov, has_cov) = self.cover_image(pl.cover_url.as_deref());
            let count_str = if pl.tracks.len() == 1 {
                format!("{} • 1 track", pl.author)
            } else {
                format!("{} • {} tracks", pl.author, pl.tracks.len())
            };
            ui.set_search_has_link(true);
            ui.set_search_link_title(SharedString::from(pl.title.as_str()));
            ui.set_search_link_subtitle(SharedString::from(count_str));
            ui.set_search_link_cover(cov);
            ui.set_search_has_link_cover(has_cov);

            let items: Vec<TrackItem> = pl
                .tracks
                .iter()
                .take(40)
                .map(|t| self.track_to_item(t, String::new()))
                .collect();
            ui.set_search_results(ModelRc::new(VecModel::from(items)));
        } else {
            ui.set_search_has_link(false);
            let items: Vec<TrackItem> = self
                .search_results
                .iter()
                .map(|t| self.track_to_item(t, String::new()))
                .collect();
            ui.set_search_results(ModelRc::new(VecModel::from(items)));
        }
    }

    pub fn sync_downloads_views(&self, ui: &MainWindow) {
        let d = &self.downloads;
        let dl_active = !d.tasks.is_empty() && !d.is_finished;
        let btn_label = if dl_active {
            format!("Downloading {}/{}", d.completed_count, d.total_count)
        } else if d.total_count > 0 {
            format!("Downloads ({})", d.total_count)
        } else {
            "Downloads".to_string()
        };

        ui.set_download_active(dl_active);
        ui.set_download_btn_label(SharedString::from(btn_label));
        ui.set_download_header_label(SharedString::from(d.header_label.as_str()));
        ui.set_download_completed(d.completed_count as i32);
        ui.set_download_total(d.total_count as i32);
        ui.set_download_failed(d.failed_count as i32);
        ui.set_download_finished(d.is_finished);
        ui.set_download_paused(d.is_paused);
        ui.set_download_active_title(SharedString::from(d.active_track_title.as_str()));
        ui.set_download_speed(SharedString::from(d.speed_label.as_str()));
        ui.set_download_progress_frac((d.overall_progress / 100.0).clamp(0.0, 1.0));

        let items: Vec<DownloadTaskItem> = d
            .tasks
            .iter()
            .map(|t| {
                let (st_txt, st_kind) = match t.status {
                    TrackStatus::Completed => ("Done".to_string(), 1),
                    TrackStatus::Skipped => ("Exists".to_string(), 1),
                    TrackStatus::Failed => (
                        t.error_message.clone().unwrap_or_else(|| "Failed".into()),
                        3,
                    ),
                    TrackStatus::Paused => ("Paused".to_string(), 2),
                    TrackStatus::Matching => ("Matching...".to_string(), 0),
                    TrackStatus::Converting => ("Converting...".to_string(), 0),
                    TrackStatus::Tagging => ("Tagging...".to_string(), 0),
                    _ => (format!("{:.0}%", t.progress_percent), 0),
                };
                DownloadTaskItem {
                    id: SharedString::from(t.id.as_str()),
                    title: SharedString::from(t.track.title.as_str()),
                    artist: SharedString::from(t.track.artist_str()),
                    status_text: SharedString::from(st_txt),
                    status_kind: st_kind,
                }
            })
            .collect();
        ui.set_download_tasks(ModelRc::new(VecModel::from(items)));
    }

    pub fn sync_playback_metadata(&mut self, ui: &MainWindow) {
        if let Some(ref tr) = self.playback.current_track {
            let (cov, has_cov) = self.cover_image_for_track(tr);
            ui.set_cur_track_id(SharedString::from(tr.id.as_str()));
            ui.set_cur_track_title(SharedString::from(tr.title.as_str()));
            ui.set_cur_track_artist(SharedString::from(tr.artist_str()));
            ui.set_cur_cover(cov);
            ui.set_cur_has_cover(has_cov);
            ui.set_accent_top(self.active_accent_color());
        } else {
            ui.set_cur_track_id(SharedString::default());
            ui.set_cur_track_title(SharedString::from("Nothing playing"));
            ui.set_cur_track_artist(SharedString::from("Pick a track or press Random Mix"));
            ui.set_cur_cover(Image::default());
            ui.set_cur_has_cover(false);
            ui.set_accent_top(Color::from_rgb_u8(20, 20, 22));
        }

        ui.set_is_playing(self.playback.is_playing);
        ui.set_is_buffering(self.playback.is_buffering);
        ui.set_shuffle(self.playback.shuffle);
        ui.set_repeat_mode(match self.playback.repeat_mode {
            RepeatMode::Off => 0,
            RepeatMode::All => 1,
            RepeatMode::One => 2,
        });
        ui.set_volume(self.playback.volume);
        ui.set_muted(self.playback.muted);

        let q_items: Vec<TrackItem> = self
            .playback
            .queue
            .iter()
            .map(|t| self.track_to_item(t, String::new()))
            .collect();
        ui.set_queue(ModelRc::new(VecModel::from(q_items)));
        ui.set_current_queue_index(
            self.playback
                .current_queue_index
                .map(|i| i as i32)
                .unwrap_or(-1),
        );

        let dur_ms = self.effective_duration_ms();
        self.last_dur_ms = dur_ms;
        ui.set_dur_label(SharedString::from(format_duration((dur_ms / 1000) as f64)));
    }

    pub fn set_current_lyrics(&mut self, ui: &MainWindow, doc: Option<LyricsDocument>) {
        let wrapped = build_wrapped_lyric_rows(doc.as_ref());
        let rows: Vec<LyricRowItem> = wrapped
            .iter()
            .map(|m| {
                let word_items: Vec<LyricWordItem> = m
                    .words
                    .iter()
                    .map(|(word_idx, txt, _, _)| LyricWordItem {
                        word_idx: *word_idx as i32,
                        text: SharedString::from(txt.as_str()),
                    })
                    .collect();
                LyricRowItem {
                    line_idx: m.line_idx as i32,
                    start_ms: m.start_ms as i32,
                    has_words: !word_items.is_empty(),
                    plain_text: SharedString::from(m.plain_text.as_str()),
                    words: ModelRc::new(VecModel::from(word_items)),
                }
            })
            .collect();

        let has_lyrics = doc
            .as_ref()
            .is_some_and(|d| !d.lines.is_empty() || d.plain_lyrics.as_deref().is_some_and(|s| !s.trim().is_empty()));
        let plain = doc
            .as_ref()
            .and_then(|d| d.plain_lyrics.as_deref())
            .unwrap_or("")
            .to_string();

        self.lyrics_model.set_vec(rows);
        self.wrapped_lyrics = wrapped;
        self.active_lyric_line = None;
        self.active_lyric_word = -2;
        self.last_word_frac = -1.0;
        self.current_lyrics = doc;

        ui.set_has_lyrics(has_lyrics);
        ui.set_plain_lyrics(SharedString::from(plain));
        ui.set_lyric_rows(ModelRc::from(self.lyrics_model.clone()));
        ui.set_active_lyric_line(-1);
        ui.set_active_lyric_word(-1);
        ui.set_active_lyric_word_frac(0.0);
        ui.set_lyrics_scroll_y(0.0);
        self.sync_playback_clock_and_lyrics_inner(ui, true);
    }

    pub fn sync_playback_clock_and_lyrics(&mut self, ui: &MainWindow) {
        self.sync_playback_clock_and_lyrics_inner(ui, false);
    }

    pub fn sync_playback_clock_and_lyrics_inner(&mut self, ui: &MainWindow, force_lyrics: bool) {
        let pos_ms = self.interpolated_position_ms();
        let dur_ms = self.effective_duration_ms();
        if dur_ms != self.last_dur_ms {
            self.last_dur_ms = dur_ms;
            ui.set_dur_label(SharedString::from(format_duration((dur_ms / 1000) as f64)));
        }
        if self.scrub_override_ms.is_none() {
            ui.set_progress_frac((pos_ms as f32 / dur_ms as f32).clamp(0.0, 1.0));
        }

        let pos_lbl = format_duration((pos_ms / 1000) as f64);
        if pos_lbl != self.last_pos_sec_label {
            self.last_pos_sec_label = pos_lbl.clone();
            ui.set_pos_label(SharedString::from(pos_lbl));
        }

        // Only update lyric scalars when Lyrics view is active (or right when initialized)
        // so Slint software renderer never does extra work while hidden.
        let lyrics_visible = self.player_expanded && self.expanded_tab == 1;
        if !lyrics_visible && !force_lyrics {
            return;
        }
        let Some(ref doc) = self.current_lyrics else {
            return;
        };
        if doc.lines.is_empty() || self.wrapped_lyrics.is_empty() {
            return;
        }

        let next_active = find_active_line_index(&doc.lines, pos_ms);
        let active_changed = next_active != self.active_lyric_line;
        if active_changed {
            self.active_lyric_line = next_active;
            ui.set_active_lyric_line(next_active.map(|i| i as i32).unwrap_or(-1));
        }

        let mut next_word_idx: i32 = -1;
        let mut next_word_frac: f32 = 0.0;
        let mut first_active_subrow: Option<usize> = None;

        if let Some(active_li) = next_active {
            for (ri, meta) in self.wrapped_lyrics.iter().enumerate() {
                if meta.line_idx == active_li {
                    if first_active_subrow.is_none() {
                        first_active_subrow = Some(ri);
                    }
                    for (wi, _, ws, we) in &meta.words {
                        let f = compute_word_fill_ms(*ws, *we, pos_ms);
                        if pos_ms < *ws {
                            break;
                        }
                        next_word_idx = *wi as i32;
                        next_word_frac = f;
                        if pos_ms < *we {
                            break;
                        }
                    }
                }
            }
        }

        if next_word_idx != self.active_lyric_word {
            self.active_lyric_word = next_word_idx;
            ui.set_active_lyric_word(next_word_idx);
        }
        if (next_word_frac - self.last_word_frac).abs() >= 0.008 || active_changed {
            self.last_word_frac = next_word_frac;
            ui.set_active_lyric_word_frac(next_word_frac);
        }

        if active_changed {
            if let Some(sub_idx) = first_active_subrow {
                let target = (sub_idx as f32 * 52.0 - 110.0).max(0.0);
                ui.set_lyrics_scroll_y(target);
            }
        }
    }

    pub fn open_track_menu(&mut self, ui: &MainWindow, track: TrackMetadata, from_playlist_id: Option<String>) {
        let is_downloaded = track.is_downloaded();
        ui.set_track_menu_title(SharedString::from(track.title.as_str()));
        ui.set_track_menu_artist(SharedString::from(track.artist_str()));
        ui.set_track_menu_downloaded(is_downloaded);
        ui.set_track_menu_in_playlist(from_playlist_id.is_some());
        ui.set_track_menu_open(true);
        self.track_menu = Some(TrackMenuState {
            track,
            from_playlist_id,
        });
    }

    pub fn open_playlist_picker(&mut self, ui: &MainWindow, track: TrackMetadata, and_download: bool) {
        self.playlist_picker = Some(PlaylistPickerState {
            track,
            and_download,
            selected_ids: Vec::new(),
        });
        ui.set_playlist_picker_and_dl(and_download);
        ui.set_playlist_picker_new_title(SharedString::default());
        self.sync_picker_items(ui);
        ui.set_playlist_picker_open(true);
    }

    pub fn sync_picker_items(&self, ui: &MainWindow) {
        let selected = self
            .playlist_picker
            .as_ref()
            .map(|p| p.selected_ids.as_slice())
            .unwrap_or(&[]);
        let items: Vec<PickerPlaylistItem> = self
            .library
            .playlists
            .iter()
            .filter(|p| p.id != "all_downloaded")
            .map(|p| PickerPlaylistItem {
                id: SharedString::from(p.id.as_str()),
                title: SharedString::from(p.title.as_str()),
                selected: selected.iter().any(|s| s == &p.id),
            })
            .collect();
        ui.set_playlist_picker_items(ModelRc::new(VecModel::from(items)));
    }

    pub fn show_toast(&mut self, ui: &MainWindow, message: String, is_error: bool) {
        self.toast_until = Some(Instant::now() + std::time::Duration::from_millis(2800));
        ui.set_toast_message(SharedString::from(message));
        ui.set_toast_error(is_error);
        ui.set_toast_visible(true);
    }

    pub fn drain_backend_events(&mut self, ui: &MainWindow) {
        let mut events = Vec::new();
        if let Some(ref b) = self.backend {
            while let Some(ev) = b.try_recv() {
                events.push(ev);
            }
        }
        if events.is_empty() {
            return;
        }

        let mut refresh_routes = false;
        let mut fetch_missing_on_routes = false;
        let mut refresh_playback = false;
        let mut refresh_downloads = false;

        for ev in events {
            match ev {
                AppEvent::LibraryUpdated { snapshot, config } => {
                    self.library = snapshot;
                    self.config = config;
                    refresh_routes = true;
                    fetch_missing_on_routes = true;
                    self.sync_sidebar(ui);
                    self.sync_settings_views(ui);
                    if self.playlist_picker.is_some() {
                        self.sync_picker_items(ui);
                    }
                }
                AppEvent::RecommendationsUpdated(recs) => {
                    self.recommendations = recs;
                    if self.route == ActiveRoute::Home {
                        self.sync_home_views(ui);
                    }
                }
                AppEvent::SearchResults { seq, tracks } => {
                    if seq == self.search_seq {
                        self.search_loading = false;
                        self.search_error = None;
                        self.link_preview = None;
                        self.search_results = tracks;
                        self.sync_search_views(ui);
                    }
                }
                AppEvent::LinkPreview { seq, playlist } => {
                    if seq == self.search_seq {
                        self.search_loading = false;
                        self.search_error = None;
                        self.search_results.clear();
                        self.link_preview = Some(playlist);
                        self.sync_search_views(ui);
                    }
                }
                AppEvent::SearchFailed { seq, message } => {
                    if seq == self.search_seq {
                        self.search_loading = false;
                        self.search_error = Some(message);
                        self.sync_search_views(ui);
                    }
                }
                AppEvent::PlaybackUpdated(mut snap) => {
                    let prev_id = self.playback.current_track.as_ref().map(|t| t.id.clone());
                    let next_id = snap.current_track.as_ref().map(|t| t.id.clone());
                    let track_changed = prev_id != next_id;
                    if track_changed {
                        self.scrub_override_ms = None;
                        self.seek_guard_until = None;
                        self.last_pos_sec_label.clear();
                        self.last_dur_ms = 0;
                        ui.set_progress_frac(0.0);
                        ui.set_pos_label(SharedString::from("0:00"));
                    } else if let Some(guard) = self.seek_guard_until {
                        if Instant::now() < guard
                            && snap.clock_anchor.position_ms.abs_diff(self.playback.clock_anchor.position_ms) > 1200
                        {
                            snap.clock_anchor.position_ms = self.playback.clock_anchor.position_ms;
                        } else {
                            self.seek_guard_until = None;
                        }
                    }
                    self.playback = snap;
                    self.clock_received_at = if self.playback.clock_anchor.is_playing {
                        Some(Instant::now())
                    } else {
                        None
                    };
                    if track_changed {
                        self.set_current_lyrics(ui, None);
                    }
                    refresh_playback = true;
                }
                AppEvent::LyricsLoaded { track_id, doc } => {
                    if self
                        .playback
                        .current_track
                        .as_ref()
                        .is_some_and(|t| t.id == track_id)
                    {
                        self.set_current_lyrics(ui, doc);
                    }
                }
                AppEvent::DownloadsUpdated(summary) => {
                    self.downloads = summary;
                    refresh_downloads = true;
                }
                AppEvent::ArtworkReady {
                    url,
                    width,
                    height,
                    rgba,
                    accent_rgb,
                } => {
                    self.store_cover(url, width, height, &rgba, accent_rgb);
                    refresh_routes = true;
                    refresh_playback = true;
                }
                AppEvent::UpdateStatus {
                    checking,
                    available,
                    progress,
                    message,
                } => {
                    self.update_checking = checking;
                    self.available_update = available;
                    self.update_progress = progress.unwrap_or(-1.0);
                    self.update_message = message;
                    self.sync_settings_views(ui);
                }
                AppEvent::Toast { message, is_error } => {
                    self.show_toast(ui, message, is_error);
                }
                AppEvent::PlaylistCreatedAndPicked { playlist_id } => {
                    if let Some(ref mut pk) = self.playlist_picker {
                        if !pk.selected_ids.contains(&playlist_id) {
                            pk.selected_ids.push(playlist_id);
                        }
                    }
                    self.sync_picker_items(ui);
                }
            }
        }

        if refresh_routes {
            match &self.route {
                ActiveRoute::Home => self.sync_home_views_inner(ui, fetch_missing_on_routes),
                ActiveRoute::Library => self.sync_library_views_inner(ui, fetch_missing_on_routes),
                ActiveRoute::Playlist(_) => self.sync_playlist_detail_inner(ui, fetch_missing_on_routes),
                ActiveRoute::Settings => self.sync_settings_views(ui),
            }
            if self.search_dropdown_open {
                self.sync_search_views(ui);
            }
        }
        if refresh_playback {
            self.sync_playback_metadata(ui);
            self.sync_playback_clock_and_lyrics(ui);
        }
        if refresh_downloads {
            self.sync_downloads_views(ui);
        }
    }

    pub fn sync_all_initial(&mut self, ui: &MainWindow) {
        self.sync_sidebar(ui);
        self.sync_home_views(ui);
        self.sync_library_views(ui);
        self.sync_playlist_detail(ui);
        self.sync_settings_views(ui);
        self.sync_search_views(ui);
        self.sync_downloads_views(ui);
        self.sync_playback_metadata(ui);
        self.sync_playback_clock_and_lyrics(ui);
    }

    pub fn apply_demo_scene(&mut self, ui: &MainWindow, scene: &str) {
        let mk_cover = |r: u8, g: u8, b: u8| -> Vec<u8> {
            let mut px = Vec::with_capacity(64 * 64 * 4);
            for y in 0..64u8 {
                for x in 0..64u8 {
                    let shade = ((x as u16 + y as u16) / 3) as u8;
                    px.extend_from_slice(&[
                        r.saturating_add(shade / 2),
                        g.saturating_add(shade / 3),
                        b.saturating_add(shade / 2),
                        255,
                    ]);
                }
            }
            px
        };

        let demo_track = |id: &str, title: &str, artist: &str, dl: bool, cov_url: &str| TrackMetadata {
            id: id.into(),
            title: title.into(),
            artists: vec![artist.into()],
            album: "Midnight Waves".into(),
            album_artist: artist.into(),
            duration_seconds: 170.0,
            track_number: 1,
            total_tracks: 1,
            disc_number: 1,
            release_year: Some("2024".into()),
            isrc: None,
            genre: Some("Indie".into()),
            cover_url: Some(cov_url.into()),
            lyrics: None,
            source_url: None,
            source_id: None,
            source_provider: "catalog-a".into(),
            stream_id: Some(id.into()),
            local_path: if dl { Some(format!("/music/{id}.opus")) } else { None },
            lrc_path: None,
        };

        self.store_cover("c1".into(), 64, 64, &mk_cover(180, 72, 68), [180, 72, 68]);
        self.store_cover("c2".into(), 64, 64, &mk_cover(64, 140, 175), [64, 140, 175]);
        self.store_cover("c3".into(), 64, 64, &mk_cover(130, 92, 185), [130, 92, 185]);
        self.store_cover("c4".into(), 64, 64, &mk_cover(76, 165, 110), [76, 165, 110]);

        let t1 = demo_track("t1", "Galway Girl", "Ed Sheeran", true, "c1");
        let t2 = demo_track("t2", "Havana", "Camila Cabello", true, "c2");
        let t3 = demo_track("t3", "Blinding Lights", "The Weeknd", false, "c3");
        let t4 = demo_track("t4", "Heat Waves", "Glass Animals", true, "c4");

        self.library = LibrarySnapshot {
            downloaded_tracks: vec![t1.clone(), t2.clone(), t4.clone()],
            playlists: vec![
                PlaylistRecord {
                    id: "all_downloaded".into(),
                    title: "All Downloaded Songs".into(),
                    is_user_created: false,
                    track_count: 3,
                    downloaded_count: 3,
                    cover_urls: vec!["c1".into(), "c2".into(), "c4".into()],
                    tracks: vec![t1.clone(), t2.clone(), t4.clone()],
                    updated_at_ms: current_epoch_ms() as i64,
                },
                PlaylistRecord {
                    id: "pl-roadtrip".into(),
                    title: "Late Night Drive".into(),
                    is_user_created: true,
                    track_count: 3,
                    downloaded_count: 2,
                    cover_urls: vec!["c1".into(), "c2".into(), "c3".into(), "c4".into()],
                    tracks: vec![t1.clone(), t2.clone(), t3.clone()],
                    updated_at_ms: current_epoch_ms() as i64,
                },
            ],
            speed_dial_pages: vec![SpeedDialPage {
                page_index: 0,
                tiles: vec![
                    SpeedDialTile {
                        id: "sd-pl".into(),
                        kind: SpeedDialTileKind::Playlist,
                        title: "Late Night Drive".into(),
                        subtitle: "3 tracks".into(),
                        cover_urls: vec!["c1".into(), "c2".into(), "c3".into(), "c4".into()],
                        playlist_id: Some("pl-roadtrip".into()),
                        track: None,
                    },
                    SpeedDialTile {
                        id: "sd-t1".into(),
                        kind: SpeedDialTileKind::Track,
                        title: t1.title.clone(),
                        subtitle: t1.artist_str(),
                        cover_urls: vec!["c1".into()],
                        playlist_id: None,
                        track: Some(t1.clone()),
                    },
                    SpeedDialTile {
                        id: "sd-t2".into(),
                        kind: SpeedDialTileKind::Track,
                        title: t2.title.clone(),
                        subtitle: t2.artist_str(),
                        cover_urls: vec!["c2".into()],
                        playlist_id: None,
                        track: Some(t2.clone()),
                    },
                    SpeedDialTile {
                        id: "sd-dice".into(),
                        kind: SpeedDialTileKind::RandomDice,
                        title: "Random Mix".into(),
                        subtitle: "Shuffle pick".into(),
                        cover_urls: Vec::new(),
                        playlist_id: None,
                        track: None,
                    },
                ],
            }],
            most_repeated: vec![MostRepeatedTrack {
                track: t1.clone(),
                repeat_count: 6,
                last_played_ms: current_epoch_ms() as i64,
            }],
        };
        self.recommendations = vec![t2.clone(), t3.clone(), t4.clone()];
        self.playback = PlaybackSnapshot {
            current_track: Some(t1.clone()),
            is_playing: false,
            is_buffering: false,
            clock_anchor: opentunes_model::PlaybackClockAnchor {
                position_ms: 52_200,
                duration_ms: 170_000,
                captured_monotonic_ms: 0,
                is_playing: false,
                playback_speed: 1.0,
            },
            shuffle: true,
            repeat_mode: RepeatMode::All,
            volume: 0.85,
            muted: false,
            queue: vec![t1.clone(), t2.clone(), t3.clone()],
            current_queue_index: Some(0),
            active_playlist_id: Some("pl-roadtrip".into()),
            error_message: None,
            last_start_latency_ms: Some(430),
        };
        self.set_current_lyrics(
            ui,
            Some(LyricsDocument {
                track_id: "t1".into(),
                plain_lyrics: None,
                synced_lrc: None,
                source: "lrclib".into(),
                has_native_word_sync: true,
                lines: vec![
                    LyricsLine {
                        start_ms: 48_000,
                        end_ms: 58_000,
                        text: "She played the fiddle in an Irish band".into(),
                        is_word_synced: true,
                        words: vec![
                            LyricsWordSpan { text: "She ".into(), start_ms: 48_000, end_ms: 49_200 },
                            LyricsWordSpan { text: "played ".into(), start_ms: 49_200, end_ms: 50_600 },
                            LyricsWordSpan { text: "the ".into(), start_ms: 50_600, end_ms: 51_400 },
                            LyricsWordSpan { text: "fiddle ".into(), start_ms: 51_400, end_ms: 53_000 },
                            LyricsWordSpan { text: "in ".into(), start_ms: 53_000, end_ms: 53_800 },
                            LyricsWordSpan { text: "an ".into(), start_ms: 53_800, end_ms: 54_600 },
                            LyricsWordSpan { text: "Irish ".into(), start_ms: 54_600, end_ms: 56_000 },
                            LyricsWordSpan { text: "band".into(), start_ms: 56_000, end_ms: 58_000 },
                        ],
                    },
                    LyricsLine {
                        start_ms: 58_200,
                        end_ms: 66_000,
                        text: "But she fell in love with an English man".into(),
                        is_word_synced: false,
                        words: vec![
                            LyricsWordSpan { text: "But ".into(), start_ms: 58_200, end_ms: 59_000 },
                            LyricsWordSpan { text: "she ".into(), start_ms: 59_000, end_ms: 59_800 },
                            LyricsWordSpan { text: "fell ".into(), start_ms: 59_800, end_ms: 61_000 },
                            LyricsWordSpan { text: "in ".into(), start_ms: 61_000, end_ms: 61_800 },
                            LyricsWordSpan { text: "love ".into(), start_ms: 61_800, end_ms: 63_000 },
                            LyricsWordSpan { text: "with ".into(), start_ms: 63_000, end_ms: 64_000 },
                            LyricsWordSpan { text: "an ".into(), start_ms: 64_000, end_ms: 64_600 },
                            LyricsWordSpan { text: "English ".into(), start_ms: 64_600, end_ms: 65_400 },
                            LyricsWordSpan { text: "man".into(), start_ms: 65_400, end_ms: 66_000 },
                        ],
                    },
                ],
            }),
        );

        if self.config.output_dir.trim().is_empty() {
            self.config.output_dir = "Music/OpenTunes".to_string();
        }
        match scene {
            "search" => {
                self.navigate(ui, ActiveRoute::Home);
                self.search_query = "galway girl".into();
                self.search_results = vec![t1, t2, t3];
                self.search_dropdown_open = true;
                ui.set_search_query(SharedString::from("galway girl"));
            }
            "library" => self.navigate(ui, ActiveRoute::Library),
            "playlist" => self.navigate(ui, ActiveRoute::Playlist("pl-roadtrip".into())),
            "settings_mp3" => {
                self.config.format = AudioFormat::Mp3;
                self.navigate(ui, ActiveRoute::Settings);
            }
            "settings_flac" => {
                self.config.format = AudioFormat::Flac;
                self.navigate(ui, ActiveRoute::Settings);
            }
            "expanded_lyrics" => {
                self.navigate(ui, ActiveRoute::Home);
                self.player_expanded = true;
                self.expanded_tab = 1;
                ui.set_player_expanded(true);
                ui.set_expanded_tab(1);
            }
            "downloads_toast" => {
                self.navigate(ui, ActiveRoute::Home);
                self.downloads = DownloadBatchSummary {
                    is_visible: true,
                    header_label: "Currently Downloading".into(),
                    active_task_id: Some("dl-1".into()),
                    active_track_title: "Galway Girl".into(),
                    completed_count: 14,
                    total_count: 146,
                    failed_count: 0,
                    overall_progress: 9.6,
                    smoothed_speed_mb_s: 3.4,
                    speed_label: "3.4 MB/s".into(),
                    is_paused: false,
                    is_finished: false,
                    tasks: vec![opentunes_model::DownloadTaskSnapshot {
                        id: "dl-1".into(),
                        playlist_id: "pl-1".into(),
                        playlist_title: "Imported Playlist".into(),
                        index: 14,
                        total_tracks: 146,
                        track: t1,
                        status: TrackStatus::Downloading,
                        progress_percent: 48.0,
                        speed_mb_s: 3.4,
                        speed_label: "3.4 MB/s".into(),
                        eta_seconds: Some(12),
                        error_message: None,
                        output_path: None,
                    }],
                };
                self.download_popover_open = true;
                ui.set_download_popover_open(true);
                self.show_toast(ui, "Queued 146 track(s) for download".into(), false);
            }
            _ => self.navigate(ui, ActiveRoute::Home),
        }

        self.sync_all_initial(ui);
    }
}
