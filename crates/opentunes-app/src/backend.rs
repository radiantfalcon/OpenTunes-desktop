//! Asynchronous background worker coordinating SQLite WAL library, live catalog search/import,
//! playback engine, concurrent downloads, lyrics, cover artwork cache, and CLI runner.

use crate::updater::{
    check_for_updates, download_and_verify_update, launch_passive_installer, AvailableUpdate,
};
use opentunes_audio::artwork_cache::{ArtworkCache, ArtworkFetchOutcome};
use opentunes_audio::endpoints;
use opentunes_audio::engine::PlaybackEngine;
use opentunes_audio::http_pool::{build_http_client_with_redirects, DEFAULT_HTTP_TIMEOUT};
use opentunes_audio::matcher::{is_mix_or_compilation_track, AudioMatcher};
use opentunes_audio::providers::CompositeMediaProvider;
use opentunes_download::lyrics_provider::{resolve_lyrics_for_track, LrclibLyricsProvider};
use opentunes_download::manager::{CompletedTrackEvent, DownloadManager, DownloadManagerConfig};
use opentunes_download::pipeline::PureRustAudioPipeline;
use opentunes_library::cli::CliAction;
use opentunes_library::scanner::LibraryScanner;
use opentunes_library::stats::MostRepeatedTracker;
use opentunes_library::store::{AppConfig, LibraryPaths, LibraryStore};
use opentunes_model::{
    AudioPipeline, DownloadBatchSummary, DownloadOptions, LibrarySnapshot, LyricsDocument,
    MetadataProvider, PlaybackSnapshot, PlaylistInfo, PlaylistImporter, StreamResolver,
    TrackMetadata,
};
use reqwest::redirect::Policy;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::Duration;

pub type Waker = Arc<dyn Fn() + Send + Sync>;

#[derive(Debug)]
pub enum UiCommand {
    SearchOrDetectUrl { seq: u64, input: String },
    ResolveUrlAndDownloadAll { url: String, save_to_library: bool },
    StreamTrack { track: TrackMetadata },
    PlayPlaylist { playlist_id: String, start_index: usize, shuffle: bool },
    PlayTracks { tracks: Vec<TrackMetadata>, start_index: usize, shuffle: bool },
    PlayRandomDice,
    TogglePlayPause,
    SkipNext,
    SkipPrevious,
    SeekToMs(u64),
    SeekByMs(i64),
    ToggleShuffle,
    CycleRepeat,
    SetVolume(f32),
    ToggleMute,
    PlayNext(TrackMetadata),
    AddToQueue(TrackMetadata),
    JumpQueueIndex(usize),
    DownloadTrack { track: TrackMetadata, playlist_id: Option<String>, playlist_title: Option<String> },
    DownloadPlaylistTracks { playlist_id: String },
    CreatePlaylist { title: String },
    CreatePlaylistAndPick { title: String },
    DeletePlaylist { playlist_id: String },
    AddToPlaylists { track: TrackMetadata, playlist_ids: Vec<String>, and_download: bool },
    RemoveTrackFromPlaylist { playlist_id: String, track_id: String },
    DeleteDownloadedTrack { track_id: String },
    ReorderPlaylistTracks { playlist_id: String, ordered_track_ids: Vec<String> },
    SaveConfig(AppConfig),
    SetDownloadFolder(PathBuf),
    PauseDownloads,
    ResumeDownloads,
    CancelDownloads,
    ClearFinishedDownloads,
    CheckUpdates,
    InstallUpdate(AvailableUpdate),
    EnsureCovers(Vec<TrackMetadata>),
}

#[derive(Debug)]
pub enum AppEvent {
    LibraryUpdated {
        snapshot: LibrarySnapshot,
        config: AppConfig,
    },
    RecommendationsUpdated(Vec<TrackMetadata>),
    SearchResults {
        seq: u64,
        tracks: Vec<TrackMetadata>,
    },
    LinkPreview {
        seq: u64,
        playlist: PlaylistInfo,
    },
    SearchFailed {
        seq: u64,
        message: String,
    },
    PlaybackUpdated(PlaybackSnapshot),
    LyricsLoaded {
        track_id: String,
        doc: Option<LyricsDocument>,
    },
    DownloadsUpdated(DownloadBatchSummary),
    ArtworkReady {
        url: String,
        width: u32,
        height: u32,
        rgba: Arc<[u8]>,
        accent_rgb: [u8; 3],
    },
    UpdateStatus {
        checking: bool,
        available: Option<AvailableUpdate>,
        #[allow(dead_code)]
        progress: Option<f32>,
        message: String,
    },
    Toast {
        message: String,
        is_error: bool,
    },
    PlaylistCreatedAndPicked {
        playlist_id: String,
    },
}

pub struct BackendBridge {
    cmd_tx: Sender<UiCommand>,
    evt_rx: Receiver<AppEvent>,
}

impl BackendBridge {
    pub fn spawn(waker: Waker) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel::<UiCommand>();
        let (evt_tx, evt_rx) = mpsc::channel::<AppEvent>();

        std::thread::Builder::new()
            .name("opentunes-backend".into())
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(4)
                    .max_blocking_threads(4)
                    .enable_all()
                    .thread_name("opentunes-tokio")
                    .build()
                    .expect("failed creating tokio runtime");
                rt.block_on(run_backend_loop(cmd_rx, evt_tx, waker));
            })
            .expect("failed spawning backend thread");

        Self { cmd_tx, evt_rx }
    }

    pub fn send(&self, cmd: UiCommand) {
        let _ = self.cmd_tx.send(cmd);
    }

    pub fn try_recv(&self) -> Option<AppEvent> {
        self.evt_rx.try_recv().ok()
    }
}

fn emit(tx: &Sender<AppEvent>, waker: &Waker, evt: AppEvent) {
    let _ = tx.send(evt);
    waker();
}

pub fn humanize_error(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "Operation failed. Please try again.".to_string();
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("stream unavailable") || lower.contains("no provider") {
        return "Audio stream temporarily unavailable for this track.".to_string();
    }
    if lower.contains("timeout") || lower.contains("timed out") {
        return "Request timed out. Check your internet connection.".to_string();
    }
    if lower.contains("403") || lower.contains("forbidden") {
        return "Stream authorization refreshed. Try again.".to_string();
    }
    if trimmed.contains('{') || trimmed.contains("<html") || trimmed.len() > 120 {
        let head: String = trimmed
            .split(['{', '\n', '\r'])
            .next()
            .unwrap_or("Unexpected error")
            .trim()
            .chars()
            .take(96)
            .collect();
        return if head.is_empty() {
            "Unexpected error. Please try again.".to_string()
        } else {
            head
        };
    }
    trimmed.to_string()
}

async fn run_backend_loop(
    cmd_rx: Receiver<UiCommand>,
    evt_tx: Sender<AppEvent>,
    waker: Waker,
) {
    let paths = LibraryPaths::default_paths();
    let store = match LibraryStore::open(paths.clone()) {
        Ok(s) => s,
        Err(e) => {
            emit(
                &evt_tx,
                &waker,
                AppEvent::Toast {
                    message: humanize_error(&e.to_string()),
                    is_error: true,
                },
            );
            return;
        }
    };

    let http_client = build_http_client_with_redirects(DEFAULT_HTTP_TIMEOUT, Policy::limited(8))
        .unwrap_or_else(|_| reqwest::Client::new());
    let media_provider = CompositeMediaProvider::with_default_providers(Some(&paths.data_dir));
    let resolver: Arc<dyn opentunes_model::StreamResolver> = media_provider.clone();
    let engine = PlaybackEngine::new(http_client.clone(), Some(resolver.clone()));
    let lyrics_provider = Arc::new(LrclibLyricsProvider::with_client(
        "https://lrclib.net",
        http_client.clone(),
    ));
    let pipeline: Arc<dyn AudioPipeline> = Arc::new(PureRustAudioPipeline::new());
    let downloads = Arc::new(DownloadManager::with_components(
        resolver.clone(),
        pipeline,
        Some(lyrics_provider.clone()),
        http_client.clone(),
        DownloadManagerConfig::default(),
    ));
    let artwork_cache = Arc::new(ArtworkCache::new(Some(paths.artwork_cache_dir())));

    let recommendations: Arc<parking_lot::Mutex<Vec<TrackMetadata>>> =
        Arc::new(parking_lot::Mutex::new(Vec::new()));

    // Startup warm-up, initial library scan, and recommendations seed
    {
        let mp_warm = media_provider.clone();
        tokio::spawn(async move {
            mp_warm.warm_up().await;
        });
    }

    // Download completion hook updates SQLite & refreshes snapshot automatically
    {
        let store_c = store.clone();
        let tx_c = evt_tx.clone();
        let w_c = waker.clone();
        let recs_c = recommendations.clone();
        downloads.set_on_track_completed(Some(Arc::new(move |ev: CompletedTrackEvent| {
            let mut tr = ev.track.clone();
            tr.local_path = Some(ev.output_path.to_string_lossy().into_owned());
            tr.lrc_path = ev.lrc_path.as_ref().map(|p| p.to_string_lossy().into_owned());
            let _ = store_c.upsert_track(&tr);
            let tracker = MostRepeatedTracker::new(store_c.clone());
            let _ = tracker.upgrade_streamed_to_offline(&tr);
            if !ev.playlist_id.trim().is_empty() && ev.playlist_id != "all_downloaded" && ev.playlist_id != "root" {
                let _ = store_c.add_track_to_playlists(&tr, &[ev.playlist_id.clone()]);
            }
            if let Ok(cfg) = store_c.load_config() {
                let recs_snapshot = recs_c.lock().clone();
                if let Ok(snap) = store_c.snapshot_with_recommendations(&recs_snapshot) {
                    emit(&tx_c, &w_c, AppEvent::LibraryUpdated { snapshot: snap, config: cfg });
                }
            }
        })));
    }

    // Broadcast download summaries to UI
    {
        let mut dl_rx = downloads.subscribe();
        let tx_d = evt_tx.clone();
        let w_d = waker.clone();
        tokio::spawn(async move {
            while let Ok(summary) = dl_rx.recv().await {
                emit(&tx_d, &w_d, AppEvent::DownloadsUpdated(summary));
            }
        });
    }

    // Broadcast playback snapshots + async lyrics + repeat tracking
    {
        let mut pb_rx = engine.subscribe_snapshots();
        let tx_p = evt_tx.clone();
        let w_p = waker.clone();
        let store_p = store.clone();
        let lyrics_p = lyrics_provider.clone();
        let art_p = artwork_cache.clone();
        let mp_p = media_provider.clone();
        let recs_p = recommendations.clone();
        tokio::spawn(async move {
            let mut last_track_id: Option<String> = None;
            while pb_rx.changed().await.is_ok() {
                let snap = pb_rx.borrow().clone();
                let new_track = snap.current_track.clone();
                let new_id = new_track.as_ref().map(|t| t.id.clone());

                if new_id != last_track_id && snap.is_playing {
                    last_track_id = new_id.clone();
                    if let Some(ref tr) = new_track {
                        let store_rec = store_p.clone();
                        let tr_rec = tr.clone();
                        let recs_ref = recs_p.clone();
                        let tx_r = tx_p.clone();
                        let w_r = w_p.clone();
                        let lp = lyrics_p.clone();
                        let tid_lrc = tr.id.clone();

                        // Load persistent/disk cover art keyed by canonical track_id + self-healing URL fallback
                        request_track_cover_to_ui(
                            &art_p,
                            &mp_p,
                            &store_p,
                            Some(tr),
                            tr.cover_url.as_deref().unwrap_or(""),
                            &tx_p,
                            &w_p,
                        );

                        // Record repeat count & fetch synced lyrics asynchronously
                        tokio::spawn(async move {
                            let tracker = MostRepeatedTracker::new(store_rec.clone());
                            let _ = tracker.record_play_now(&tr_rec);
                            if let Ok(cfg) = store_rec.load_config() {
                                let r = recs_ref.lock().clone();
                                if let Ok(lib_snap) = store_rec.snapshot_with_recommendations(&r) {
                                    emit(&tx_r, &w_r, AppEvent::LibraryUpdated { snapshot: lib_snap, config: cfg });
                                }
                            }
                            let local = tr_rec.local_path.as_deref().map(std::path::Path::new);
                            let doc = resolve_lyrics_for_track(
                                &tr_rec,
                                local,
                                Some(lp.as_ref()),
                                false,
                            )
                            .await;
                            emit(
                                &tx_r,
                                &w_r,
                                AppEvent::LyricsLoaded {
                                    track_id: tid_lrc,
                                    doc,
                                },
                            );
                        });
                    }
                }
                emit(&tx_p, &w_p, AppEvent::PlaybackUpdated(snap));
            }
        });
    }

    // Emit initial library state & scan disk cleanly in background
    if let (Ok(cfg), Ok(snap)) = (store.load_config(), store.snapshot()) {
        prefetch_snapshot_artwork(&snap, &artwork_cache, &media_provider, &store, &evt_tx, &waker);
        emit(&evt_tx, &waker, AppEvent::LibraryUpdated { snapshot: snap, config: cfg.clone() });
        let out_dir = cfg.output_dir.clone();
        let store_s = store.clone();
        let tx_s = evt_tx.clone();
        let w_s = waker.clone();
        let mp_s = media_provider.clone();
        let art_s = artwork_cache.clone();
        let recs_s = recommendations.clone();
        tokio::spawn(async move {
            let scan_path = if out_dir.trim().is_empty() {
                store_s.paths().output_dir.clone()
            } else {
                PathBuf::from(out_dir.trim())
            };
            let store_scan = store_s.clone();
            let cache_dir = store_s.paths().cache_dir.clone();
            let _ = tokio::task::spawn_blocking(move || {
                LibraryScanner::new(cache_dir).scan(&store_scan, &scan_path)
            })
            .await;
            if let (Ok(c2), Ok(s2)) = (store_s.load_config(), store_s.snapshot()) {
                prefetch_snapshot_artwork(&s2, &art_s, &mp_s, &store_s, &tx_s, &w_s);
                emit(&tx_s, &w_s, AppEvent::LibraryUpdated { snapshot: s2, config: c2 });
            }
            // Fetch clean single-song Quick Picks (filter out multi-hour DJ mixes/compilations)
            if let Ok(raw_tracks) = mp_s.search_tracks("top trending songs official audio", 18).await {
                let tracks: Vec<TrackMetadata> = raw_tracks
                    .into_iter()
                    .filter(|t| !is_mix_or_compilation_track(t))
                    .take(10)
                    .collect();
                if !tracks.is_empty() {
                    for tr in &tracks {
                        if let Some(ref c) = tr.cover_url {
                            request_track_cover_to_ui(&art_s, &mp_s, &store_s, Some(tr), c, &tx_s, &w_s);
                        }
                    }
                    *recs_s.lock() = tracks.clone();
                    emit(&tx_s, &w_s, AppEvent::RecommendationsUpdated(tracks.clone()));
                    if let (Ok(c3), Ok(s3)) = (store_s.load_config(), store_s.snapshot_with_recommendations(&tracks)) {
                        prefetch_snapshot_artwork(&s3, &art_s, &mp_s, &store_s, &tx_s, &w_s);
                        emit(&tx_s, &w_s, AppEvent::LibraryUpdated { snapshot: s3, config: c3 });
                    }
                }
            }
        });
    }

    let (async_cmd_tx, mut async_cmd_rx) = tokio::sync::mpsc::unbounded_channel::<UiCommand>();
    tokio::task::spawn_blocking(move || {
        while let Ok(cmd) = cmd_rx.recv() {
            if async_cmd_tx.send(cmd).is_err() {
                break;
            }
        }
    });

    while let Some(cmd) = async_cmd_rx.recv().await {
        match cmd {
            UiCommand::SearchOrDetectUrl { seq, input } => {
                let q = input.trim().to_string();
                let mp = media_provider.clone();
                let tx = evt_tx.clone();
                let w = waker.clone();
                let art = artwork_cache.clone();
                tokio::spawn(async move {
                    if q.is_empty() {
                        emit(&tx, &w, AppEvent::SearchResults { seq, tracks: Vec::new() });
                        return;
                    }
                    if mp.can_handle_url(&q) {
                        match mp.import_playlist(&q).await {
                            Ok(info) => {
                                if let Some(ref c) = info.cover_url {
                                    request_cover_to_ui(&art, c, &tx, &w);
                                }
                                for tr in info.tracks.iter().take(20) {
                                    if let Some(ref c) = tr.cover_url {
                                        request_cover_to_ui(&art, c, &tx, &w);
                                    }
                                }
                                emit(&tx, &w, AppEvent::LinkPreview { seq, playlist: info });
                            }
                            Err(e) => {
                                emit(&tx, &w, AppEvent::SearchFailed { seq, message: humanize_error(&e.to_string()) });
                            }
                        }
                    } else {
                        match mp.search_tracks(&q, 16).await {
                            Ok(tracks) => {
                                let mp_pre = mp.clone();
                                let top_for_prewarm: Vec<TrackMetadata> =
                                    tracks.iter().take(3).cloned().collect();
                                for tr in &tracks {
                                    if let Some(ref c) = tr.cover_url {
                                        request_cover_to_ui(&art, c, &tx, &w);
                                    }
                                }
                                emit(&tx, &w, AppEvent::SearchResults { seq, tracks });
                                tokio::spawn(async move {
                                    mp_pre.pre_resolve_top(&top_for_prewarm).await;
                                });
                            }
                            Err(e) => {
                                emit(&tx, &w, AppEvent::SearchFailed { seq, message: humanize_error(&e.to_string()) });
                            }
                        }
                    }
                });
            }
            UiCommand::ResolveUrlAndDownloadAll { url, save_to_library } => {
                let mp = media_provider.clone();
                let dl = downloads.clone();
                let store_c = store.clone();
                let tx = evt_tx.clone();
                let w = waker.clone();
                let recs = recommendations.clone();
                tokio::spawn(async move {
                    match mp.import_playlist(&url).await {
                        Ok(info) => {
                            let cfg = store_c.load_config().unwrap_or_default();
                            let opts = effective_download_options(&cfg, &store_c);
                            let pid = if save_to_library && info.tracks.len() > 1 {
                                store_c.import_playlist(&info).map(|p| p.id).unwrap_or_else(|_| info.id.clone())
                            } else {
                                "all_downloaded".to_string()
                            };
                            let ptitle = if info.tracks.len() > 1 {
                                info.title.clone()
                            } else {
                                "All Downloaded Songs".to_string()
                            };
                            dl.enqueue_tracks(pid, ptitle, info.tracks.clone(), opts).await;
                            let r = recs.lock().clone();
                            if let Ok(snap) = store_c.snapshot_with_recommendations(&r) {
                                emit(&tx, &w, AppEvent::LibraryUpdated { snapshot: snap, config: cfg });
                            }
                            emit(&tx, &w, AppEvent::Toast {
                                message: format!("Queued {} track(s) for download", info.tracks.len()),
                                is_error: false,
                            });
                        }
                        Err(e) => {
                            emit(&tx, &w, AppEvent::Toast {
                                message: humanize_error(&e.to_string()),
                                is_error: true,
                            });
                        }
                    }
                });
            }
            UiCommand::StreamTrack { track } => {
                let eng = engine.clone();
                let store_c = store.clone();
                let tx = evt_tx.clone();
                let w = waker.clone();
                let resolved_track = store_c
                    .find_local_match(&track)
                    .ok()
                    .flatten()
                    .unwrap_or(track);
                tokio::spawn(async move {
                    if let Err(e) = eng.play_track(resolved_track).await {
                        emit(&tx, &w, AppEvent::Toast {
                            message: humanize_error(&e.to_string()),
                            is_error: true,
                        });
                    }
                });
            }
            UiCommand::PlayPlaylist { playlist_id, start_index, shuffle } => {
                if let Ok(Some(pl)) = store.get_playlist(&playlist_id) {
                    let eng = engine.clone();
                    let tx = evt_tx.clone();
                    let w = waker.clone();
                    let _ = store.record_playlist_play(&playlist_id, current_epoch_ms());
                    tokio::spawn(async move {
                        if let Err(e) = eng
                            .play_playlist_with_shuffle(pl.tracks, start_index, Some(playlist_id), shuffle)
                            .await
                        {
                            emit(&tx, &w, AppEvent::Toast {
                                message: humanize_error(&e.to_string()),
                                is_error: true,
                            });
                        }
                    });
                }
            }
            UiCommand::PlayTracks { tracks, start_index, shuffle } => {
                let eng = engine.clone();
                let tx = evt_tx.clone();
                let w = waker.clone();
                tokio::spawn(async move {
                    if let Err(e) = eng
                        .play_playlist_with_shuffle(tracks, start_index, None, shuffle)
                        .await
                    {
                        emit(&tx, &w, AppEvent::Toast {
                            message: humanize_error(&e.to_string()),
                            is_error: true,
                        });
                    }
                });
            }
            UiCommand::PlayRandomDice => {
                let eng = engine.clone();
                let store_c = store.clone();
                let recs = recommendations.clone();
                let mp = media_provider.clone();
                let tx = evt_tx.clone();
                let w = waker.clone();
                tokio::spawn(async move {
                    let mut pool = store_c.list_downloaded_tracks().unwrap_or_default();
                    let mut r = recs.lock().clone();
                    if r.is_empty() {
                        if let Ok(fetched) = mp.search_tracks("trending music", 12).await {
                            *recs.lock() = fetched.clone();
                            r = fetched;
                        }
                    }
                    pool.extend(r);
                    // Rotate pool deterministically using subsecond time seed
                    if pool.len() > 1 {
                        let rot = (current_epoch_ms() as usize) % pool.len();
                        pool.rotate_left(rot);
                    }
                    if let Err(e) = eng.play_random_mix(pool).await {
                        emit(&tx, &w, AppEvent::Toast {
                            message: humanize_error(&e.to_string()),
                            is_error: true,
                        });
                    }
                });
            }
            UiCommand::TogglePlayPause => {
                let eng = engine.clone();
                tokio::spawn(async move { let _ = eng.toggle_play_pause().await; });
            }
            UiCommand::SkipNext => {
                let eng = engine.clone();
                tokio::spawn(async move { let _ = eng.skip_next().await; });
            }
            UiCommand::SkipPrevious => {
                let eng = engine.clone();
                tokio::spawn(async move { let _ = eng.skip_previous().await; });
            }
            UiCommand::SeekToMs(ms) => {
                let eng = engine.clone();
                tokio::spawn(async move { let _ = eng.seek_to(ms).await; });
            }
            UiCommand::SeekByMs(delta) => {
                let eng = engine.clone();
                tokio::spawn(async move { let _ = eng.seek_by(delta).await; });
            }
            UiCommand::ToggleShuffle => {
                let eng = engine.clone();
                tokio::spawn(async move { let _ = eng.toggle_shuffle().await; });
            }
            UiCommand::CycleRepeat => {
                let eng = engine.clone();
                tokio::spawn(async move { let _ = eng.cycle_repeat().await; });
            }
            UiCommand::SetVolume(vol) => {
                let eng = engine.clone();
                tokio::spawn(async move { let _ = eng.set_volume(vol).await; });
            }
            UiCommand::ToggleMute => {
                let eng = engine.clone();
                let muted = !eng.snapshot().muted;
                tokio::spawn(async move { let _ = eng.set_muted(muted).await; });
            }
            UiCommand::PlayNext(track) => {
                let eng = engine.clone();
                let tx = evt_tx.clone();
                let w = waker.clone();
                tokio::spawn(async move {
                    if let Err(e) = eng.play_next(track).await {
                        emit(&tx, &w, AppEvent::Toast {
                            message: humanize_error(&e.to_string()),
                            is_error: true,
                        });
                    } else {
                        emit(&tx, &w, AppEvent::Toast {
                            message: "Added to play next".into(),
                            is_error: false,
                        });
                    }
                });
            }
            UiCommand::AddToQueue(track) => {
                let eng = engine.clone();
                let tx = evt_tx.clone();
                let w = waker.clone();
                tokio::spawn(async move {
                    if let Err(e) = eng.add_to_queue(track).await {
                        emit(&tx, &w, AppEvent::Toast {
                            message: humanize_error(&e.to_string()),
                            is_error: true,
                        });
                    } else {
                        emit(&tx, &w, AppEvent::Toast {
                            message: "Added to queue".into(),
                            is_error: false,
                        });
                    }
                });
            }
            UiCommand::JumpQueueIndex(idx) => {
                let eng = engine.clone();
                tokio::spawn(async move { let _ = eng.jump_to_index(idx).await; });
            }
            UiCommand::DownloadTrack { track, playlist_id, playlist_title } => {
                let cfg = store.load_config().unwrap_or_default();
                let opts = effective_download_options(&cfg, &store);
                let dl = downloads.clone();
                let pid = playlist_id.unwrap_or_else(|| "all_downloaded".to_string());
                let ptitle = playlist_title.unwrap_or_else(|| "All Downloaded Songs".to_string());
                tokio::spawn(async move {
                    dl.enqueue(track, pid, ptitle, 1, 1, opts).await;
                });
            }
            UiCommand::DownloadPlaylistTracks { playlist_id } => {
                if let Ok(Some(pl)) = store.get_playlist(&playlist_id) {
                    let missing: Vec<TrackMetadata> = pl
                        .tracks
                        .into_iter()
                        .filter(|t| !t.is_downloaded())
                        .collect();
                    if !missing.is_empty() {
                        let cfg = store.load_config().unwrap_or_default();
                        let opts = effective_download_options(&cfg, &store);
                        let dl = downloads.clone();
                        tokio::spawn(async move {
                            dl.enqueue_tracks(pl.id, pl.title, missing, opts).await;
                        });
                    }
                }
            }
            UiCommand::CreatePlaylist { title } => {
                match store.create_playlist(&title) {
                    Ok(_) => {
                        emit_library_refresh(
                            &store,
                            &recommendations,
                            &artwork_cache,
                            &media_provider,
                            &evt_tx,
                            &waker,
                        );
                        emit(&evt_tx, &waker, AppEvent::Toast {
                            message: format!("Created playlist '{}'", title.trim()),
                            is_error: false,
                        });
                    }
                    Err(e) => emit(&evt_tx, &waker, AppEvent::Toast {
                        message: humanize_error(&e.to_string()),
                        is_error: true,
                    }),
                }
            }
            UiCommand::CreatePlaylistAndPick { title } => {
                match store.create_playlist(&title) {
                    Ok(rec) => {
                        emit_library_refresh(
                            &store,
                            &recommendations,
                            &artwork_cache,
                            &media_provider,
                            &evt_tx,
                            &waker,
                        );
                        emit(&evt_tx, &waker, AppEvent::PlaylistCreatedAndPicked {
                            playlist_id: rec.id,
                        });
                    }
                    Err(e) => emit(&evt_tx, &waker, AppEvent::Toast {
                        message: humanize_error(&e.to_string()),
                        is_error: true,
                    }),
                }
            }
            UiCommand::DeletePlaylist { playlist_id } => {
                let dl = downloads.clone();
                let eng = engine.clone();
                let store_c = store.clone();
                let recs = recommendations.clone();
                let art = artwork_cache.clone();
                let mp = media_provider.clone();
                let tx = evt_tx.clone();
                let w = waker.clone();
                tokio::spawn(async move {
                    let _ = dl.cancel_playlist(&playlist_id).await;
                    let removed_ids = store_c
                        .get_playlist(&playlist_id)
                        .ok()
                        .flatten()
                        .map(|p| p.tracks.iter().map(|t| t.id.clone()).collect::<Vec<_>>())
                        .unwrap_or_default();
                    let _ = eng.remove_tracks_by_id(&removed_ids).await;
                    match store_c.delete_playlist(&playlist_id) {
                        Ok(_) => {
                            emit_library_refresh(&store_c, &recs, &art, &mp, &tx, &w);
                            emit(&tx, &w, AppEvent::Toast {
                                message: "Deleted playlist and unshared local files".into(),
                                is_error: false,
                            });
                        }
                        Err(e) => emit(&tx, &w, AppEvent::Toast {
                            message: humanize_error(&e.to_string()),
                            is_error: true,
                        }),
                    }
                });
            }
            UiCommand::AddToPlaylists { track, playlist_ids, and_download } => {
                let plan = store.resolve_add_and_download_plan(&track, &playlist_ids);
                if and_download {
                    match plan {
                        Ok(plan) => {
                            let cfg = store.load_config().unwrap_or_default();
                            let opts = effective_download_options(&cfg, &store);
                            let dl = downloads.clone();
                            let store_c = store.clone();
                            let recs = recommendations.clone();
                            let art = artwork_cache.clone();
                            let mp = media_provider.clone();
                            let tx = evt_tx.clone();
                            let w = waker.clone();
                            tokio::spawn(async move {
                                let primary_pid = plan
                                    .target_playlist_ids
                                    .first()
                                    .cloned()
                                    .unwrap_or_else(|| "all_downloaded".to_string());
                                let ptitle = store_c
                                    .get_playlist(&primary_pid)
                                    .ok()
                                    .flatten()
                                    .map(|p| p.title)
                                    .unwrap_or_else(|| "All Downloaded Songs".to_string());
                                if plan.already_downloaded {
                                    let _ = store_c.add_track_to_playlists(&plan.track, &plan.target_playlist_ids);
                                } else {
                                    dl.enqueue(plan.track, primary_pid, ptitle, 1, 1, opts).await;
                                }
                                emit_library_refresh(&store_c, &recs, &art, &mp, &tx, &w);
                            });
                        }
                        Err(e) => emit(&evt_tx, &waker, AppEvent::Toast {
                            message: humanize_error(&e.to_string()),
                            is_error: true,
                        }),
                    }
                } else {
                    match store.add_track_to_playlists(&track, &playlist_ids) {
                        Ok(_) => {
                            emit_library_refresh(
                                &store,
                                &recommendations,
                                &artwork_cache,
                                &media_provider,
                                &evt_tx,
                                &waker,
                            );
                            emit(&evt_tx, &waker, AppEvent::Toast {
                                message: format!("Added '{}' to playlist", track.title),
                                is_error: false,
                            });
                        }
                        Err(e) => emit(&evt_tx, &waker, AppEvent::Toast {
                            message: humanize_error(&e.to_string()),
                            is_error: true,
                        }),
                    }
                }
            }
            UiCommand::RemoveTrackFromPlaylist { playlist_id, track_id } => {
                if let Err(e) = store.remove_track_from_playlist(&playlist_id, &track_id) {
                    emit(&evt_tx, &waker, AppEvent::Toast {
                        message: humanize_error(&e.to_string()),
                        is_error: true,
                    });
                } else {
                    emit_library_refresh(
                        &store,
                        &recommendations,
                        &artwork_cache,
                        &media_provider,
                        &evt_tx,
                        &waker,
                    );
                }
            }
            UiCommand::DeleteDownloadedTrack { track_id } => {
                let dl = downloads.clone();
                let eng = engine.clone();
                let store_c = store.clone();
                let recs = recommendations.clone();
                let art = artwork_cache.clone();
                let mp = media_provider.clone();
                let tx = evt_tx.clone();
                let w = waker.clone();
                tokio::spawn(async move {
                    let _ = dl.cancel_track(&track_id).await;
                    let _ = eng.remove_tracks_by_id(std::slice::from_ref(&track_id)).await;
                    if let Err(e) = store_c.delete_track(&track_id) {
                        emit(&tx, &w, AppEvent::Toast {
                            message: humanize_error(&e.to_string()),
                            is_error: true,
                        });
                    } else {
                        emit_library_refresh(&store_c, &recs, &art, &mp, &tx, &w);
                    }
                });
            }
            UiCommand::ReorderPlaylistTracks { playlist_id, ordered_track_ids } => {
                if let Ok(ordered_tracks) = store.reorder_playlist_tracks(&playlist_id, &ordered_track_ids) {
                    let eng = engine.clone();
                    let pid = playlist_id.clone();
                    tokio::spawn(async move {
                        let _ = eng.sync_playlist_order(&pid, ordered_tracks).await;
                    });
                    emit_library_refresh(
                        &store,
                        &recommendations,
                        &artwork_cache,
                        &media_provider,
                        &evt_tx,
                        &waker,
                    );
                }
            }
            UiCommand::SaveConfig(cfg) => {
                downloads.set_concurrency(cfg.concurrent_downloads);
                match store.save_config(&cfg) {
                    Ok(_) => emit_library_refresh(
                        &store,
                        &recommendations,
                        &artwork_cache,
                        &media_provider,
                        &evt_tx,
                        &waker,
                    ),
                    Err(e) => emit(&evt_tx, &waker, AppEvent::Toast {
                        message: humanize_error(&e.to_string()),
                        is_error: true,
                    }),
                }
            }
            UiCommand::SetDownloadFolder(path) => {
                if let Ok(mut cfg) = store.load_config() {
                    cfg.output_dir = path.to_string_lossy().into_owned();
                    store.add_allowed_root(&path);
                    if let Ok(saved) = store.save_config(&cfg) {
                        let out = PathBuf::from(saved.output_dir.trim());
                        let store_scan = store.clone();
                        let cache_dir = store.paths().cache_dir.clone();
                        let _ = tokio::task::spawn_blocking(move || {
                            LibraryScanner::new(cache_dir).scan(&store_scan, &out)
                        })
                        .await;
                        emit_library_refresh(
                            &store,
                            &recommendations,
                            &artwork_cache,
                            &media_provider,
                            &evt_tx,
                            &waker,
                        );
                    }
                }
            }
            UiCommand::PauseDownloads => {
                let dl = downloads.clone();
                tokio::spawn(async move { dl.pause_all().await; });
            }
            UiCommand::ResumeDownloads => {
                let dl = downloads.clone();
                tokio::spawn(async move { dl.resume_all().await; });
            }
            UiCommand::CancelDownloads => {
                let dl = downloads.clone();
                tokio::spawn(async move { dl.cancel_all().await; });
            }
            UiCommand::ClearFinishedDownloads => {
                let _ = downloads.clear_completed();
            }
            UiCommand::CheckUpdates => {
                let client = http_client.clone();
                let tx = evt_tx.clone();
                let w = waker.clone();
                emit(&tx, &w, AppEvent::UpdateStatus {
                    checking: true,
                    available: None,
                    progress: None,
                    message: "Checking for updates...".into(),
                });
                tokio::spawn(async move {
                    match check_for_updates(&client).await {
                        Ok(Some(up)) => emit(&tx, &w, AppEvent::UpdateStatus {
                            checking: false,
                            available: Some(up.clone()),
                            progress: None,
                            message: format!("Update v{} available", up.version),
                        }),
                        Ok(None) => emit(&tx, &w, AppEvent::UpdateStatus {
                            checking: false,
                            available: None,
                            progress: None,
                            message: format!("You're up to date (v{})", env!("CARGO_PKG_VERSION")),
                        }),
                        Err(e) => emit(&tx, &w, AppEvent::UpdateStatus {
                            checking: false,
                            available: None,
                            progress: None,
                            message: humanize_error(&e.to_string()),
                        }),
                    }
                });
            }
            UiCommand::InstallUpdate(up) => {
                let client = http_client.clone();
                let dl_dir = paths.cache_dir.join("updates");
                let tx = evt_tx.clone();
                let w = waker.clone();
                let engine_u = engine.clone();
                let store_u = store.clone();
                emit(&tx, &w, AppEvent::UpdateStatus {
                    checking: false,
                    available: Some(up.clone()),
                    progress: Some(0.0),
                    message: format!("Downloading OpenTunes v{}...", up.version),
                });
                tokio::spawn(async move {
                    let tx_p = tx.clone();
                    let w_p = w.clone();
                    let up_p = up.clone();
                    match download_and_verify_update(&client, &up, &dl_dir, move |pct| {
                        emit(&tx_p, &w_p, AppEvent::UpdateStatus {
                            checking: false,
                            available: Some(up_p.clone()),
                            progress: Some((pct / 100.0).clamp(0.0, 1.0)),
                            message: format!("Downloading OpenTunes v{} ({:.0}%)...", up_p.version, pct),
                        });
                    })
                    .await
                    {
                        Ok(installer) => {
                            emit(&tx, &w, AppEvent::UpdateStatus {
                                checking: false,
                                available: Some(up.clone()),
                                progress: Some(1.0),
                                message: "Verifying & restarting into updater...".into(),
                            });
                            if engine_u.snapshot().is_playing {
                                let _ = engine_u.toggle_play_pause().await;
                            }
                            let _ = store_u.checkpoint_wal();
                            if let Err(e) = launch_passive_installer(&installer) {
                                emit(&tx, &w, AppEvent::UpdateStatus {
                                    checking: false,
                                    available: Some(up),
                                    progress: Some(1.0),
                                    message: format!("Downloaded to {} ({e})", installer.display()),
                                });
                            } else {
                                std::process::exit(0);
                            }
                        }
                        Err(e) => emit(&tx, &w, AppEvent::UpdateStatus {
                            checking: false,
                            available: Some(up),
                            progress: None,
                            message: humanize_error(&e.to_string()),
                        }),
                    }
                });
            }
            UiCommand::EnsureCovers(tracks) => {
                for tr in tracks.into_iter().take(40) {
                    request_track_cover_to_ui(
                        &artwork_cache,
                        &media_provider,
                        &store,
                        Some(&tr),
                        tr.cover_url.as_deref().unwrap_or(""),
                        &evt_tx,
                        &waker,
                    );
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

fn effective_download_options(cfg: &AppConfig, store: &LibraryStore) -> DownloadOptions {
    let mut opts = cfg.to_download_options();
    if opts.output_dir.trim().is_empty() {
        opts.output_dir = store.paths().output_dir.to_string_lossy().into_owned();
    }
    opts
}

fn emit_library_refresh(
    store: &LibraryStore,
    recs: &parking_lot::Mutex<Vec<TrackMetadata>>,
    art: &Arc<ArtworkCache>,
    mp: &Arc<CompositeMediaProvider>,
    tx: &Sender<AppEvent>,
    waker: &Waker,
) {
    if let Ok(cfg) = store.load_config() {
        let r = recs.lock().clone();
        if let Ok(snap) = store.snapshot_with_recommendations(&r) {
            prefetch_snapshot_artwork(&snap, art, mp, store, tx, waker);
            emit(tx, waker, AppEvent::LibraryUpdated { snapshot: snap, config: cfg });
        }
    }
}

fn prefetch_snapshot_artwork(
    snap: &LibrarySnapshot,
    art: &Arc<ArtworkCache>,
    mp: &Arc<CompositeMediaProvider>,
    store: &LibraryStore,
    tx: &Sender<AppEvent>,
    waker: &Waker,
) {
    // Load offscreen/embedded downloaded covers after Home shelves (or prioritize visible shelves last
    // so Home Speed Dial / Most Repeated remain hot inside the 48-entry RAM thumbnail LRU).
    let mut seen = HashSet::new();

    for t in snap.downloaded_tracks.iter().take(36) {
        let key = t
            .cover_url
            .clone()
            .filter(|c| !c.trim().is_empty())
            .unwrap_or_else(|| format!("track:{}", t.id));
        if seen.insert(key) {
            request_track_cover_to_ui(art, mp, store, Some(t), t.cover_url.as_deref().unwrap_or(""), tx, waker);
        }
    }
    for pl in snap.playlists.iter().take(12) {
        for c in pl.cover_urls.iter().take(4) {
            if seen.insert(c.clone()) {
                request_track_cover_to_ui(art, mp, store, None, c, tx, waker);
            }
        }
    }
    for mr in snap.most_repeated.iter().take(16) {
        let key = mr
            .track
            .cover_url
            .clone()
            .filter(|c| !c.trim().is_empty())
            .unwrap_or_else(|| format!("track:{}", mr.track.id));
        if seen.insert(key) {
            request_track_cover_to_ui(
                art,
                mp,
                store,
                Some(&mr.track),
                mr.track.cover_url.as_deref().unwrap_or(""),
                tx,
                waker,
            );
        }
    }
    for page in snap.speed_dial_pages.iter().take(3) {
        for tile in &page.tiles {
            if let Some(ref tr) = tile.track {
                let key = tr
                    .cover_url
                    .clone()
                    .filter(|c| !c.trim().is_empty())
                    .unwrap_or_else(|| format!("track:{}", tr.id));
                if seen.insert(key) {
                    request_track_cover_to_ui(
                        art,
                        mp,
                        store,
                        Some(tr),
                        tr.cover_url.as_deref().unwrap_or(""),
                        tx,
                        waker,
                    );
                }
            } else {
                for c in &tile.cover_urls {
                    if seen.insert(c.clone()) {
                        request_track_cover_to_ui(art, mp, store, None, c, tx, waker);
                    }
                }
            }
        }
    }
}

fn request_cover_to_ui(
    cache: &Arc<ArtworkCache>,
    url: &str,
    tx: &Sender<AppEvent>,
    waker: &Waker,
) {
    if let Some(entry) = cache.get(url) {
        emit(
            tx,
            waker,
            AppEvent::ArtworkReady {
                url: entry.url,
                width: entry.width,
                height: entry.height,
                rgba: entry.rgba,
                accent_rgb: entry.accent_rgb,
            },
        );
        return;
    }

    let tx_c = tx.clone();
    let w_c = waker.clone();
    cache.request_fetch_for_track(
        None,
        url,
        Some(Arc::new(move |out: ArtworkFetchOutcome| {
            if let Some(entry) = out.artwork {
                emit(
                    &tx_c,
                    &w_c,
                    AppEvent::ArtworkReady {
                        url: out.key_url,
                        width: entry.width,
                        height: entry.height,
                        rgba: entry.rgba,
                        accent_rgb: entry.accent_rgb,
                    },
                );
            }
        })),
    );
}

fn embedded_cover_semaphore() -> &'static tokio::sync::Semaphore {
    static SEM: std::sync::OnceLock<tokio::sync::Semaphore> = std::sync::OnceLock::new();
    SEM.get_or_init(|| tokio::sync::Semaphore::new(3))
}

fn stable_hex_key(input: &str) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in input.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}

fn extract_embedded_cover_sync(
    local_path: &str,
    cache_dir: Option<&std::path::Path>,
    track_id: &str,
) -> Option<(u32, u32, Arc<[u8]>, [u8; 3])> {
    use image::imageops::FilterType;
    use lofty::file::TaggedFileExt;
    use lofty::prelude::Accessor;

    let cached_path = cache_dir.map(|d| d.join(format!("emb_{}.jpg", stable_hex_key(track_id))));
    if let Some(ref cp) = cached_path {
        if cp.is_file() {
            if let Ok(bytes) = std::fs::read(cp) {
                if let Ok(img) = image::load_from_memory(&bytes) {
                    return Some(encode_thumb_rgba(img));
                }
            }
        }
    }

    let tagged = lofty::read_from_path(local_path).ok()?;
    let pic_bytes = tagged
        .primary_tag()
        .and_then(|t| t.pictures().first())
        .or_else(|| tagged.tags().iter().find_map(|t| t.pictures().first()))
        .map(|p| p.data().to_vec())?;
    let img = image::load_from_memory(&pic_bytes).ok()?;
    let resized = if img.width().max(img.height()) > 128 {
        img.resize(128, 128, FilterType::Triangle)
    } else {
        img
    };

    if let Some(ref cp) = cached_path {
        if let Some(parent) = cp.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let mut out = std::io::Cursor::new(Vec::new());
        let rgb = resized.to_rgb8();
        if image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 84)
            .encode_image(&rgb)
            .is_ok()
        {
            let _ = std::fs::write(cp, out.into_inner());
        }
    }

    let _ = tagged.primary_tag().map(|t| t.title());
    Some(encode_thumb_rgba(resized))
}

fn encode_thumb_rgba(img: image::DynamicImage) -> (u32, u32, Arc<[u8]>, [u8; 3]) {
    let thumb = if img.width().max(img.height()) > 128 {
        img.resize(128, 128, image::imageops::FilterType::Triangle)
    } else {
        img
    };
    let rgba = thumb.to_rgba8();
    let (w, h) = rgba.dimensions();
    let mut sum_r: u64 = 0;
    let mut sum_g: u64 = 0;
    let mut sum_b: u64 = 0;
    let mut count: u64 = 0;
    for px in rgba.pixels().step_by(4) {
        if px[3] > 24 {
            sum_r += u64::from(px[0]);
            sum_g += u64::from(px[1]);
            sum_b += u64::from(px[2]);
            count += 1;
        }
    }
    let accent = if count > 0 {
        [(sum_r / count) as u8, (sum_g / count) as u8, (sum_b / count) as u8]
    } else {
        [24, 24, 28]
    };
    let arc: Arc<[u8]> = rgba.into_raw().into();
    (w, h, arc, accent)
}

fn request_track_cover_to_ui(
    cache: &Arc<ArtworkCache>,
    mp: &Arc<CompositeMediaProvider>,
    store: &LibraryStore,
    track: Option<&TrackMetadata>,
    url: &str,
    tx: &Sender<AppEvent>,
    waker: &Waker,
) {
    let tid = track.map(|t| t.id.clone());
    let track_owned = track.cloned();
    let emit_key = if !url.trim().is_empty() {
        url.trim().to_string()
    } else if let Some(ref id) = tid {
        format!("track:{id}")
    } else {
        return;
    };

    if !url.trim().is_empty() {
        if let Some(entry) = cache.get(url) {
            emit(
                tx,
                waker,
                AppEvent::ArtworkReady {
                    url: entry.url,
                    width: entry.width,
                    height: entry.height,
                    rgba: entry.rgba,
                    accent_rgb: entry.accent_rgb,
                },
            );
            return;
        }
    }

    // Immediate offline fast-path: extract embedded front cover directly from local file tags
    // (128x128 downsampled + persisted under artwork cache) before falling back to remote URLs.
    if let Some(ref tr) = track_owned {
        if let Some(ref lp) = tr.local_path {
            let lp_trimmed = lp.trim();
            if !lp_trimmed.is_empty() && std::path::Path::new(lp_trimmed).is_file() {
                let cache_dir_opt = cache.disk_dir().map(std::path::Path::to_path_buf);
                let cached_emb = cache_dir_opt
                    .as_ref()
                    .map(|d| d.join(format!("emb_{}.jpg", stable_hex_key(&tr.id))))
                    .filter(|p| p.is_file());
                if cached_emb.is_some() || url.trim().is_empty() {
                    let lp_owned = lp_trimmed.to_string();
                    let tr_id = tr.id.clone();
                    let key_emit = emit_key.clone();
                    let tx_e = tx.clone();
                    let w_e = waker.clone();
                    let cache_f = cache.clone();
                    let mp_f = mp.clone();
                    let store_f = store.clone();
                    let tr_f = tr.clone();
                    let url_f = url.to_string();
                    tokio::spawn(async move {
                        let extracted = {
                            let Ok(_permit) = embedded_cover_semaphore().acquire().await else {
                                return;
                            };
                            tokio::task::spawn_blocking(move || {
                                extract_embedded_cover_sync(&lp_owned, cache_dir_opt.as_deref(), &tr_id)
                            })
                            .await
                            .ok()
                            .flatten()
                        };
                        if let Some((width, height, rgba, accent_rgb)) = extracted {
                            emit(
                                &tx_e,
                                &w_e,
                                AppEvent::ArtworkReady {
                                    url: key_emit,
                                    width,
                                    height,
                                    rgba,
                                    accent_rgb,
                                },
                            );
                            return;
                        }
                        if !url_f.trim().is_empty() {
                            dispatch_remote_cover_fetch(&cache_f, &mp_f, &store_f, Some(tr_f), url_f, tx_e, w_e);
                        }
                    });
                    return;
                }
            }
        }
    }

    dispatch_remote_cover_fetch(cache, mp, store, track_owned, url.to_string(), tx.clone(), waker.clone());
}

fn dispatch_remote_cover_fetch(
    cache: &Arc<ArtworkCache>,
    mp: &Arc<CompositeMediaProvider>,
    store: &LibraryStore,
    track_owned: Option<TrackMetadata>,
    url_owned: String,
    tx_c: Sender<AppEvent>,
    w_c: Waker,
) {
    let tid = track_owned.as_ref().map(|t| t.id.clone());
    let cache_c = cache.clone();
    let mp_c = mp.clone();
    let store_c = store.clone();
    let url_arg = url_owned.clone();

    cache.request_fetch_for_track(
        tid.as_deref(),
        &url_arg,
        Some(Arc::new(move |out: ArtworkFetchOutcome| {
            if let Some(entry) = out.artwork {
                emit(
                    &tx_c,
                    &w_c,
                    AppEvent::ArtworkReady {
                        url: out.key_url,
                        width: entry.width,
                        height: entry.height,
                        rgba: entry.rgba,
                        accent_rgb: entry.accent_rgb,
                    },
                );
                return;
            }

            // Fallback to embedded picture inside local_path if remote URL failed
            if let Some(ref tr) = track_owned {
                if let Some(ref lp) = tr.local_path {
                    if std::path::Path::new(lp.trim()).is_file() {
                        let lp_owned = lp.trim().to_string();
                        let tr_id = tr.id.clone();
                        let cache_dir_opt = cache_c.disk_dir().map(std::path::Path::to_path_buf);
                        let key_emit = if url_owned.trim().is_empty() {
                            format!("track:{tr_id}")
                        } else {
                            url_owned.clone()
                        };
                        let tx_emb = tx_c.clone();
                        let w_emb = w_c.clone();
                        if let Ok(handle) = tokio::runtime::Handle::try_current() {
                            handle.spawn(async move {
                                let extracted = {
                                    let Ok(_permit) = embedded_cover_semaphore().acquire().await else {
                                        return;
                                    };
                                    tokio::task::spawn_blocking(move || {
                                        extract_embedded_cover_sync(&lp_owned, cache_dir_opt.as_deref(), &tr_id)
                                    })
                                    .await
                                    .ok()
                                    .flatten()
                                };
                                if let Some((width, height, rgba, accent_rgb)) = extracted {
                                    emit(
                                        &tx_emb,
                                        &w_emb,
                                        AppEvent::ArtworkReady {
                                            url: key_emit,
                                            width,
                                            height,
                                            rgba,
                                            accent_rgb,
                                        },
                                    );
                                }
                            });
                            return;
                        }
                    }
                }
            }

            // Self-healing expired/403/404 remote cover refresh for Speed Dial, Most Repeated, and History
            if out.http_failed {
                if let Some(ref tr) = track_owned {
                    let q = format!("{} {}", tr.primary_artist(), tr.title);
                    let mp_heal = mp_c.clone();
                    let cache_heal = cache_c.clone();
                    let store_heal = store_c.clone();
                    let tx_heal = tx_c.clone();
                    let w_heal = w_c.clone();
                    let orig_key = url_owned.clone();
                    let tr_id = tr.id.clone();
                    let tr_cid = tr.stream_id.clone();

                    tokio::spawn(async move {
                        let fallback_yt = tr_cid
                            .as_deref()
                            .filter(|v| v.len() == 11)
                            .map(|v| format!("https://i.ytimg.com/vi/{v}/mqdefault.jpg"));

                        let fresh = match mp_heal.search_tracks(&q, 2).await {
                            Ok(list) => list
                                .into_iter()
                                .find_map(|cand| cand.cover_url)
                                .or(fallback_yt),
                            Err(_) => fallback_yt,
                        };

                        if let Some(new_url) = fresh.filter(|u| !u.trim().is_empty()) {
                            let _ = store_heal.update_track_cover_url(&tr_id, &new_url);
                            cache_heal.clear_failed(&orig_key);
                            cache_heal.clear_failed(&new_url);
                            let tx_u = tx_heal.clone();
                            let w_u = w_heal.clone();
                            let key_ret = if orig_key.is_empty() { new_url.clone() } else { orig_key };
                            cache_heal.request_fetch_for_track(
                                Some(&tr_id),
                                &new_url,
                                Some(Arc::new(move |healed: ArtworkFetchOutcome| {
                                    if let Some(entry) = healed.artwork {
                                        emit(
                                            &tx_u,
                                            &w_u,
                                            AppEvent::ArtworkReady {
                                                url: key_ret.clone(),
                                                width: entry.width,
                                                height: entry.height,
                                                rgba: entry.rgba,
                                                accent_rgb: entry.accent_rgb,
                                            },
                                        );
                                    }
                                })),
                            );
                        }
                    });
                }
            }
        })),
    );
}

fn current_epoch_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Runs headless CLI commands (`--search`, URL, `--batch`, `--check`) with full parity.
pub fn run_cli_action_sync(action: CliAction) -> i32 {
    match action {
        CliAction::ShowHelp(txt) => {
            println!("{txt}");
            0
        }
        CliAction::ShowVersion(ver) => {
            println!("{ver}");
            0
        }
        CliAction::LaunchGui => 0,
        CliAction::RunDiagnostics => {
            let paths = LibraryPaths::default_paths();
            println!("OpenTunes v{}", env!("CARGO_PKG_VERSION"));
            println!("  Data directory : {}", paths.data_dir.display());
            println!("  Music output   : {}", paths.output_dir.display());
            println!("  Audio codecs   : symphonia + mousiki + rusty_mp3 + flacenc + hound + ogg");
            println!("  Tagging engine : lofty 0.26");
            println!("  Database       : rusqlite WAL (schema v1)");
            0
        }
        CliAction::SearchAndDownload { query, options } => run_cli_targets(vec![query], true, options),
        CliAction::DownloadTarget { target, options } => run_cli_targets(vec![target], false, options),
        CliAction::DownloadBatch { targets, options, .. } => {
            run_cli_targets(targets, false, options)
        }
    }
}

fn run_cli_targets(
    targets: Vec<String>,
    force_search: bool,
    mut options: DownloadOptions,
) -> i32 {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");

    rt.block_on(async move {
        let paths = LibraryPaths::default_paths();
        let store = match LibraryStore::open(paths.clone()) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("Storage error: {e}");
                return 1;
            }
        };
        if options.output_dir.trim().is_empty() {
            let cfg = store.load_config().unwrap_or_default();
            options.output_dir = if cfg.output_dir.trim().is_empty() {
                paths.output_dir.to_string_lossy().into_owned()
            } else {
                cfg.output_dir
            };
        }

        let http_client = build_http_client_with_redirects(DEFAULT_HTTP_TIMEOUT, Policy::limited(8))
            .unwrap_or_else(|_| reqwest::Client::new());
        let mp = CompositeMediaProvider::with_default_providers(Some(&paths.data_dir));
        mp.warm_up().await;
        let resolver: Arc<dyn opentunes_model::StreamResolver> = mp.clone();
        let lyrics = Arc::new(LrclibLyricsProvider::with_client("https://lrclib.net", http_client.clone()));
        let dl = DownloadManager::with_components(
            resolver,
            Arc::new(PureRustAudioPipeline::new()),
            Some(lyrics),
            http_client,
            DownloadManagerConfig::default(),
        );

        let mut queued = 0usize;
        for target in targets {
            let trimmed = target.trim();
            if trimmed.is_empty() {
                continue;
            }
            if !force_search && mp.can_handle_url(trimmed) {
                match mp.import_playlist(trimmed).await {
                    Ok(info) => {
                        println!("Importing '{}' ({} tracks)...", info.title, info.tracks.len());
                        dl.enqueue_playlist(&info, options.clone()).await;
                        queued += info.tracks.len();
                    }
                    Err(e) => eprintln!("Import failed for {trimmed}: {}", humanize_error(&e.to_string())),
                }
            } else {
                match mp.search_tracks(trimmed, 5).await {
                    Ok(tracks) if !tracks.is_empty() => {
                        let dummy = TrackMetadata {
                            id: "query".into(),
                            title: trimmed.into(),
                            artists: Vec::new(),
                            album: "Single".into(),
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
                            source_provider: endpoints::PROVIDER_A_ID.into(),
                            stream_id: None,
                            local_path: None,
                            lrc_path: None,
                        };
                        let cands = tracks.into_iter().map(opentunes_audio::matcher::MatchCandidate::from_track).collect();
                        let ranked = AudioMatcher::rank_candidates(&dummy, cands, &HashSet::new());
                        if let Some((best, _)) = ranked.into_iter().next() {
                            println!("Matched: {} - {}", best.track.artist_str(), best.track.title);
                            dl.enqueue(best.track, "all_downloaded", "All Downloaded Songs", 1, 1, options.clone()).await;
                            queued += 1;
                        }
                    }
                    Ok(_) => eprintln!("No matches found for '{trimmed}'"),
                    Err(e) => eprintln!("Search failed for '{trimmed}': {}", humanize_error(&e.to_string())),
                }
            }
        }

        if queued == 0 {
            return 1;
        }

        loop {
            let sum = dl.summary();
            if sum.is_finished || sum.total_count == 0 {
                println!(
                    "{}: {}/{} completed ({} failed)",
                    sum.header_label, sum.completed_count, sum.total_count, sum.failed_count
                );
                for t in &sum.tasks {
                    if let Some(ref err) = t.error_message {
                        eprintln!("  [{}] {}", t.track.title, err);
                    }
                }
                return if sum.failed_count > 0 && sum.completed_count == 0 { 1 } else { 0 };
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
}
