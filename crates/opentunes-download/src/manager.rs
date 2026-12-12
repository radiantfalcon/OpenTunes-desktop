//! Concurrent pure-Rust download manager with chunked HTTP range downloads, pause/resume/cancel,
//! stream refresh retries, cover + `lofty` tagging, lyrics + `.lrc` sidecars, and notifications.

use crate::lrc_parser::{LrcParser, resolve_local_lrc_path, sidecar_lrc_path};
use crate::lyrics_provider::{LrclibLyricsProvider, resolve_lyrics_for_track};
use crate::notifications::{
    DEFAULT_NOTIFICATION_THROTTLE_MS, DownloadNotificationCoordinator, DownloadNotificationPayload,
};
use crate::pipeline::PureRustAudioPipeline;
use crate::progress::DownloadProgressAggregator;
use bytes::Bytes;
use futures_util::StreamExt;
use opentunes_model::formatting::{build_track_filename, sanitize_filename};
use opentunes_model::{
    AppError, AudioFormat, AudioPipeline, DownloadBatchSummary, DownloadOptions,
    DownloadTaskSnapshot, LyricsProvider, PlaylistInfo, ResolvedStream, StreamResolver,
    TrackMetadata, TrackStatus,
};
use parking_lot::Mutex;
use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::fs::OpenOptions;
use tokio::io::{AsyncSeekExt, AsyncWriteExt, SeekFrom};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, broadcast, watch};
use tokio::task::JoinHandle;
use uuid::Uuid;

/// Maximum simultaneous download workers permitted by OpenTunes Desktop.
pub const MAX_CONCURRENCY: usize = 5;

/// Default HTTP range chunk size (512 KiB).
pub const DEFAULT_CHUNK_SIZE_BYTES: usize = 512 * 1024;

/// Default maximum retry attempts per download task.
pub const DEFAULT_MAX_RETRIES: usize = 3;

/// Minimum existing file size (> 50 KB) required to skip re-downloading when `!overwrite`.
pub const SKIP_EXISTING_MIN_BYTES: u64 = 50 * 1024;

/// Callback invoked whenever the throttled notification coordinator emits a payload.
pub type NotificationCallback = Arc<dyn Fn(DownloadNotificationPayload) + Send + Sync>;

/// Hook invoked whenever a track completes or is skipped with optional `.lrc` backfill.
pub type TrackCompletedHook = Arc<dyn Fn(CompletedTrackEvent) + Send + Sync>;

/// Event emitted when a download task completes (or skips existing with optional `.lrc` backfill).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CompletedTrackEvent {
    pub task_id: String,
    pub playlist_id: String,
    pub playlist_title: String,
    pub track: TrackMetadata,
    pub output_path: PathBuf,
    pub lrc_path: Option<PathBuf>,
    pub was_skipped: bool,
    pub lrc_backfilled: bool,
}

/// Configuration knobs for [`DownloadManager`].
#[derive(Debug, Clone)]
pub struct DownloadManagerConfig {
    pub initial_concurrency: u8,
    pub chunk_size_bytes: usize,
    pub max_retries: usize,
    pub retry_base_delay_ms: u64,
    pub notification_throttle_ms: u64,
    pub http_timeout: Duration,
    pub skip_existing_min_bytes: u64,
}

impl Default for DownloadManagerConfig {
    fn default() -> Self {
        Self {
            initial_concurrency: 3,
            chunk_size_bytes: DEFAULT_CHUNK_SIZE_BYTES,
            max_retries: DEFAULT_MAX_RETRIES,
            retry_base_delay_ms: 250,
            notification_throttle_ms: DEFAULT_NOTIFICATION_THROTTLE_MS,
            http_timeout: Duration::from_secs(30),
            skip_existing_min_bytes: SKIP_EXISTING_MIN_BYTES,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ControlSignal {
    Run,
    Pause,
    Cancel,
}

#[derive(Debug)]
struct GateState {
    active: usize,
    limit: usize,
    generation: u64,
}

/// Dynamic `1..=5` concurrency gate backed by a [`Semaphore`] and instant watch wakeups.
struct DynamicConcurrencyGate {
    semaphore: Arc<Semaphore>,
    state: Mutex<GateState>,
    changed_tx: watch::Sender<u64>,
}

impl DynamicConcurrencyGate {
    fn new(initial_limit: u8) -> Arc<Self> {
        let clamped = (initial_limit as usize).clamp(1, MAX_CONCURRENCY);
        let (changed_tx, _) = watch::channel(0u64);
        Arc::new(Self {
            semaphore: Arc::new(Semaphore::new(MAX_CONCURRENCY)),
            state: Mutex::new(GateState {
                active: 0,
                limit: clamped,
                generation: 0,
            }),
            changed_tx,
        })
    }

    fn set_limit(&self, limit: u8) {
        let clamped = (limit as usize).clamp(1, MAX_CONCURRENCY);
        let mut g = self.state.lock();
        if g.limit != clamped {
            g.limit = clamped;
            g.generation = g.generation.wrapping_add(1);
            let _ = self.changed_tx.send(g.generation);
        }
    }

    fn limit(&self) -> usize {
        self.state.lock().limit
    }

    async fn acquire(
        self: &Arc<Self>,
        control_rx: &mut watch::Receiver<ControlSignal>,
    ) -> Result<GatePermit, ControlSignal> {
        let mut changed_rx = self.changed_tx.subscribe();
        loop {
            let sig = *control_rx.borrow();
            if sig != ControlSignal::Run {
                return Err(sig);
            }

            let _ = changed_rx.borrow_and_update();
            {
                let mut g = self.state.lock();
                if g.active < g.limit {
                    if let Ok(sem_permit) = self.semaphore.clone().try_acquire_owned() {
                        g.active += 1;
                        return Ok(GatePermit {
                            gate: Arc::clone(self),
                            sem_permit: Some(sem_permit),
                        });
                    }
                }
            }

            tokio::select! {
                res = changed_rx.changed() => {
                    if res.is_err() {
                        return Err(ControlSignal::Cancel);
                    }
                }
                res = control_rx.changed() => {
                    if res.is_err() {
                        return Err(ControlSignal::Cancel);
                    }
                    let sig = *control_rx.borrow();
                    if sig != ControlSignal::Run {
                        return Err(sig);
                    }
                }
            }
        }
    }
}

struct GatePermit {
    gate: Arc<DynamicConcurrencyGate>,
    sem_permit: Option<OwnedSemaphorePermit>,
}

impl Drop for GatePermit {
    fn drop(&mut self) {
        // Release the semaphore permit before waking waiting tasks so `try_acquire_owned`
        // is guaranteed to succeed as soon as `active < limit`.
        drop(self.sem_permit.take());
        let mut g = self.gate.state.lock();
        g.active = g.active.saturating_sub(1);
        g.generation = g.generation.wrapping_add(1);
        let _ = self.gate.changed_tx.send(g.generation);
    }
}

struct TaskEntry {
    snapshot: DownloadTaskSnapshot,
    options: DownloadOptions,
    dest_path: PathBuf,
    part_path: PathBuf,
    control_tx: watch::Sender<ControlSignal>,
    worker_generation: u64,
    worker_handle: Option<JoinHandle<()>>,
}

struct ManagerState {
    tasks: Vec<TaskEntry>,
    aggregator: DownloadProgressAggregator,
    latest_summary: DownloadBatchSummary,
}

struct DownloadManagerInner {
    stream_resolver: Arc<dyn StreamResolver>,
    audio_pipeline: Arc<dyn AudioPipeline>,
    lyrics_provider: Option<Arc<dyn LyricsProvider>>,
    http_client: Client,
    config: DownloadManagerConfig,
    gate: Arc<DynamicConcurrencyGate>,
    state: Mutex<ManagerState>,
    coordinator: Mutex<DownloadNotificationCoordinator>,
    summary_tx: broadcast::Sender<DownloadBatchSummary>,
    notification_tx: broadcast::Sender<DownloadNotificationPayload>,
    completions_tx: broadcast::Sender<CompletedTrackEvent>,
    notification_callback: Mutex<Option<NotificationCallback>>,
    on_track_completed: Mutex<Option<TrackCompletedHook>>,
}

/// Concurrent pure-Rust download engine managing `1..=5` workers, pause/resume/cancel, and notifications.
#[derive(Clone)]
pub struct DownloadManager {
    inner: Arc<DownloadManagerInner>,
}

impl DownloadManager {
    pub fn new(stream_resolver: Arc<dyn StreamResolver>) -> Self {
        let config = DownloadManagerConfig::default();
        let http_client = Client::builder()
            .use_rustls_tls()
            .http2_adaptive_window(true)
            .timeout(config.http_timeout)
            .user_agent("OpenTunes/1.0")
            .build()
            .unwrap_or_else(|_| Client::new());

        Self::with_components(
            stream_resolver,
            Arc::new(PureRustAudioPipeline::new()),
            Some(Arc::new(LrclibLyricsProvider::with_client(
                "https://lrclib.net",
                http_client.clone(),
            ))),
            http_client,
            config,
        )
    }

    pub fn with_components(
        stream_resolver: Arc<dyn StreamResolver>,
        audio_pipeline: Arc<dyn AudioPipeline>,
        lyrics_provider: Option<Arc<dyn LyricsProvider>>,
        http_client: Client,
        config: DownloadManagerConfig,
    ) -> Self {
        let (summary_tx, _) = broadcast::channel(256);
        let (notification_tx, _) = broadcast::channel(256);
        let (completions_tx, _) = broadcast::channel(256);
        let gate = DynamicConcurrencyGate::new(config.initial_concurrency);
        let coordinator =
            DownloadNotificationCoordinator::with_throttle_ms(config.notification_throttle_ms);

        let inner = Arc::new(DownloadManagerInner {
            stream_resolver,
            audio_pipeline,
            lyrics_provider,
            http_client,
            config,
            gate,
            state: Mutex::new(ManagerState {
                tasks: Vec::new(),
                aggregator: DownloadProgressAggregator::new(),
                latest_summary: DownloadBatchSummary::default(),
            }),
            coordinator: Mutex::new(coordinator),
            summary_tx,
            notification_tx,
            completions_tx,
            notification_callback: Mutex::new(None),
            on_track_completed: Mutex::new(None),
        });

        Self { inner }
    }

    pub fn with_notification_callback(self, cb: NotificationCallback) -> Self {
        *self.inner.notification_callback.lock() = Some(cb);
        self
    }

    pub fn with_on_track_completed(self, hook: TrackCompletedHook) -> Self {
        *self.inner.on_track_completed.lock() = Some(hook);
        self
    }

    pub fn set_notification_callback(&self, cb: Option<NotificationCallback>) {
        *self.inner.notification_callback.lock() = cb;
    }

    pub fn set_on_track_completed(&self, hook: Option<TrackCompletedHook>) {
        *self.inner.on_track_completed.lock() = hook;
    }

    pub fn summary_sender(&self) -> broadcast::Sender<DownloadBatchSummary> {
        self.inner.summary_tx.clone()
    }

    pub fn subscribe(&self) -> broadcast::Receiver<DownloadBatchSummary> {
        self.inner.summary_tx.subscribe()
    }

    pub fn subscribe_notifications(&self) -> broadcast::Receiver<DownloadNotificationPayload> {
        self.inner.notification_tx.subscribe()
    }

    pub fn subscribe_completions(&self) -> broadcast::Receiver<CompletedTrackEvent> {
        self.inner.completions_tx.subscribe()
    }

    pub fn set_concurrency(&self, concurrency: u8) {
        self.inner.gate.set_limit(concurrency);
    }

    pub fn current_concurrency(&self) -> usize {
        self.inner.gate.limit()
    }

    pub async fn enqueue(
        &self,
        track: TrackMetadata,
        playlist_id: impl Into<String>,
        playlist_title: impl Into<String>,
        index: u32,
        total_tracks: u32,
        options: DownloadOptions,
    ) -> String {
        let pid = playlist_id.into();
        let ptitle = playlist_title.into();
        self.inner
            .gate
            .set_limit(options.clamped_concurrency() as u8);

        let task_id = self.enqueue_single_internal(track, pid, ptitle, index, total_tracks, options);
        self.inner.publish_state();
        task_id
    }

    pub async fn enqueue_playlist(
        &self,
        playlist: &PlaylistInfo,
        options: DownloadOptions,
    ) -> Vec<String> {
        self.enqueue_tracks(
            playlist.id.clone(),
            playlist.title.clone(),
            playlist.tracks.clone(),
            options,
        )
        .await
    }

    pub async fn enqueue_tracks(
        &self,
        playlist_id: impl Into<String>,
        playlist_title: impl Into<String>,
        tracks: Vec<TrackMetadata>,
        options: DownloadOptions,
    ) -> Vec<String> {
        let pid = playlist_id.into();
        let ptitle = playlist_title.into();
        self.inner
            .gate
            .set_limit(options.clamped_concurrency() as u8);

        let total = tracks.len() as u32;
        let mut ids = Vec::with_capacity(tracks.len());
        for (idx, track) in tracks.into_iter().enumerate() {
            let id = self.enqueue_single_internal(
                track,
                pid.clone(),
                ptitle.clone(),
                (idx + 1) as u32,
                total.max(1),
                options.clone(),
            );
            ids.push(id);
        }
        if !ids.is_empty() {
            self.inner.publish_state();
        }
        ids
    }

    fn enqueue_single_internal(
        &self,
        track: TrackMetadata,
        playlist_id: String,
        playlist_title: String,
        index: u32,
        total_tracks: u32,
        options: DownloadOptions,
    ) -> String {
        let task_id = Uuid::new_v4().to_string();
        let raw_dest_path = resolve_track_output_path(
            &playlist_id,
            &playlist_title,
            index,
            total_tracks,
            &track,
            &options,
        );
        let (control_tx, _) = watch::channel(ControlSignal::Run);

        let mut st = self.inner.state.lock();
        let dest_path = disambiguate_active_dest_path(&raw_dest_path, &st.tasks);
        let part_path = partial_download_path(&dest_path);

        let snapshot = DownloadTaskSnapshot {
            id: task_id.clone(),
            track,
            playlist_id,
            playlist_title,
            index,
            total_tracks,
            status: TrackStatus::Queued,
            progress_percent: 0.0,
            speed_mb_s: 0.0,
            speed_label: "0.0 MB/s".to_string(),
            eta_seconds: None,
            error_message: None,
            output_path: Some(dest_path.to_string_lossy().to_string()),
        };

        let generation = 1;
        let inner_clone = Arc::clone(&self.inner);
        let id_clone = task_id.clone();
        let handle = tokio::spawn(async move {
            run_task_worker(inner_clone, id_clone, generation).await;
        });

        st.tasks.push(TaskEntry {
            snapshot,
            options,
            dest_path,
            part_path,
            control_tx,
            worker_generation: generation,
            worker_handle: Some(handle),
        });
        prune_excess_terminal_tasks(&mut st.tasks, 250);

        task_id
    }

    pub async fn pause_task(&self, task_id: &str) -> bool {
        let handle = {
            let mut st = self.inner.state.lock();
            let Some(entry) = st.tasks.iter_mut().find(|t| t.snapshot.id == task_id) else {
                return false;
            };
            if entry.snapshot.status.is_terminal() || entry.snapshot.status == TrackStatus::Paused {
                return false;
            }
            entry.control_tx.send_replace(ControlSignal::Pause);
            entry.worker_handle.take()
        };

        if let Some(h) = handle {
            let _ = h.await;
        }

        let changed = {
            let mut st = self.inner.state.lock();
            if let Some(entry) = st.tasks.iter_mut().find(|t| t.snapshot.id == task_id) {
                if !entry.snapshot.status.is_terminal() {
                    entry.snapshot.status = TrackStatus::Paused;
                    entry.snapshot.speed_mb_s = 0.0;
                    entry.snapshot.speed_label = "0.0 MB/s".to_string();
                    entry.snapshot.eta_seconds = None;
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };

        if changed {
            self.inner.publish_state();
        }
        changed
    }

    pub async fn resume_task(&self, task_id: &str) -> bool {
        let resumed = {
            let mut st = self.inner.state.lock();
            let Some(entry) = st.tasks.iter_mut().find(|t| t.snapshot.id == task_id) else {
                return false;
            };
            resume_entry(entry, &self.inner)
        };

        if resumed {
            self.inner.publish_state();
        }
        resumed
    }

    pub async fn pause_all(&self) {
        let mut paused_ids = Vec::new();
        let mut handles = Vec::new();

        {
            let mut st = self.inner.state.lock();
            for entry in &mut st.tasks {
                if !entry.snapshot.status.is_terminal()
                    && entry.snapshot.status != TrackStatus::Paused
                {
                    entry.control_tx.send_replace(ControlSignal::Pause);
                    paused_ids.push(entry.snapshot.id.clone());
                    if let Some(h) = entry.worker_handle.take() {
                        handles.push(h);
                    }
                }
            }
        }

        if paused_ids.is_empty() {
            return;
        }

        for h in handles {
            let _ = h.await;
        }

        {
            let mut st = self.inner.state.lock();
            for entry in &mut st.tasks {
                if paused_ids.iter().any(|id| id == &entry.snapshot.id)
                    && !entry.snapshot.status.is_terminal()
                {
                    entry.snapshot.status = TrackStatus::Paused;
                    entry.snapshot.speed_mb_s = 0.0;
                    entry.snapshot.speed_label = "0.0 MB/s".to_string();
                    entry.snapshot.eta_seconds = None;
                }
            }
        }

        self.inner.publish_state();
    }

    pub async fn resume_all(&self) {
        let mut any_resumed = false;
        {
            let mut st = self.inner.state.lock();
            for entry in &mut st.tasks {
                if resume_entry(entry, &self.inner) {
                    any_resumed = true;
                }
            }
        }

        if any_resumed {
            self.inner.publish_state();
        }
    }

    pub async fn cancel_task(&self, task_id: &str) -> bool {
        let target = {
            let mut st = self.inner.state.lock();
            let Some(entry) = st.tasks.iter_mut().find(|t| t.snapshot.id == task_id) else {
                return false;
            };
            if matches!(
                entry.snapshot.status,
                TrackStatus::Completed | TrackStatus::Skipped | TrackStatus::Cancelled
            ) {
                return false;
            }
            entry.control_tx.send_replace(ControlSignal::Cancel);
            Some((entry.part_path.clone(), entry.worker_handle.take()))
        };

        let Some((part_path, handle)) = target else {
            return false;
        };

        if let Some(h) = handle {
            let _ = h.await;
        }
        remove_file_if_exists(&part_path).await;

        let changed = {
            let mut st = self.inner.state.lock();
            if let Some(entry) = st.tasks.iter_mut().find(|t| t.snapshot.id == task_id) {
                if !matches!(
                    entry.snapshot.status,
                    TrackStatus::Completed | TrackStatus::Skipped
                ) {
                    entry.snapshot.status = TrackStatus::Cancelled;
                    entry.snapshot.speed_mb_s = 0.0;
                    entry.snapshot.speed_label = "0.0 MB/s".to_string();
                    entry.snapshot.eta_seconds = None;
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };

        if changed {
            self.inner.publish_state();
        }
        changed
    }

    pub async fn cancel_all(&self) {
        self.cancel_matching(|_| true).await;
    }

    pub async fn cancel_playlist(&self, playlist_id: &str) -> usize {
        self.cancel_matching(|t| t.snapshot.playlist_id == playlist_id)
            .await
    }

    pub async fn cancel_track(&self, track_id: &str) -> usize {
        self.cancel_matching(|t| t.snapshot.track.id == track_id)
            .await
    }

    async fn cancel_matching<F>(&self, predicate: F) -> usize
    where
        F: Fn(&TaskEntry) -> bool,
    {
        let mut cancelled_targets = Vec::new();
        {
            let mut st = self.inner.state.lock();
            for entry in &mut st.tasks {
                if predicate(entry)
                    && !matches!(
                        entry.snapshot.status,
                        TrackStatus::Completed | TrackStatus::Skipped | TrackStatus::Cancelled
                    )
                {
                    entry.control_tx.send_replace(ControlSignal::Cancel);
                    cancelled_targets.push((
                        entry.snapshot.id.clone(),
                        entry.part_path.clone(),
                        entry.worker_handle.take(),
                    ));
                }
            }
        }

        if cancelled_targets.is_empty() {
            return 0;
        }

        for (_, part_path, handle) in &mut cancelled_targets {
            if let Some(h) = handle.take() {
                let _ = h.await;
            }
            remove_file_if_exists(part_path).await;
        }

        let mut cancelled_count = 0usize;
        {
            let mut st = self.inner.state.lock();
            for entry in &mut st.tasks {
                if cancelled_targets
                    .iter()
                    .any(|(id, _, _)| id == &entry.snapshot.id)
                    && !matches!(
                        entry.snapshot.status,
                        TrackStatus::Completed | TrackStatus::Skipped
                    )
                {
                    entry.snapshot.status = TrackStatus::Cancelled;
                    entry.snapshot.speed_mb_s = 0.0;
                    entry.snapshot.speed_label = "0.0 MB/s".to_string();
                    entry.snapshot.eta_seconds = None;
                    cancelled_count += 1;
                }
            }
        }

        if cancelled_count > 0 {
            self.inner.publish_state();
        }
        cancelled_count
    }

    pub fn clear_completed(&self) -> usize {
        let removed = {
            let mut st = self.inner.state.lock();
            let before = st.tasks.len();
            st.tasks.retain(|t| !t.snapshot.status.is_terminal());
            before - st.tasks.len()
        };
        if removed > 0 {
            self.inner.publish_state();
        }
        removed
    }

    pub fn summary(&self) -> DownloadBatchSummary {
        self.inner.state.lock().latest_summary.clone()
    }
}

fn resume_entry(entry: &mut TaskEntry, inner: &Arc<DownloadManagerInner>) -> bool {
    if entry.snapshot.status != TrackStatus::Paused || entry.worker_handle.is_some() {
        return false;
    }
    entry.worker_generation = entry.worker_generation.wrapping_add(1);
    let generation = entry.worker_generation;
    let (new_tx, _) = watch::channel(ControlSignal::Run);
    entry.control_tx = new_tx;
    entry.snapshot.status = TrackStatus::Queued;
    entry.snapshot.error_message = None;
    entry.snapshot.speed_mb_s = 0.0;
    entry.snapshot.speed_label = "0.0 MB/s".to_string();

    let inner_clone = Arc::clone(inner);
    let id_clone = entry.snapshot.id.clone();
    entry.worker_handle = Some(tokio::spawn(async move {
        run_task_worker(inner_clone, id_clone, generation).await;
    }));
    true
}

impl DownloadManagerInner {
    fn publish_state(&self) {
        let summary = {
            let mut st = self.state.lock();
            let snapshots: Vec<DownloadTaskSnapshot> =
                st.tasks.iter().map(|e| e.snapshot.clone()).collect();
            let aggregated = st.aggregator.aggregate(&snapshots);
            st.latest_summary = aggregated.clone();
            aggregated
        };

        let _ = self.summary_tx.send(summary.clone());

        let payload_opt = { self.coordinator.lock().evaluate(&summary) };
        if let Some(payload) = payload_opt {
            let _ = self.notification_tx.send(payload.clone());
            if let Some(cb) = self.notification_callback.lock().as_ref().cloned() {
                cb(payload);
            }
        }
    }

    fn update_task_if_current<F>(&self, task_id: &str, generation: u64, mutator: F) -> bool
    where
        F: FnOnce(&mut TaskEntry),
    {
        let updated = {
            let mut st = self.state.lock();
            if let Some(entry) = st.tasks.iter_mut().find(|t| t.snapshot.id == task_id) {
                if entry.worker_generation == generation && entry.snapshot.status != TrackStatus::Cancelled {
                    mutator(entry);
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };
        if updated {
            self.publish_state();
        }
        updated
    }

    fn emit_track_completed(&self, event: CompletedTrackEvent) {
        let _ = self.completions_tx.send(event.clone());
        if let Some(hook) = self.on_track_completed.lock().as_ref().cloned() {
            hook(event);
        }
    }
}

#[derive(Debug)]
enum WorkerAbort {
    Paused,
    Cancelled,
}

enum StepOutcome<T> {
    Ok(T),
    Aborted(WorkerAbort),
    Err(AppError),
}

async fn run_task_worker(inner: Arc<DownloadManagerInner>, task_id: String, generation: u64) {
    let setup = {
        let st = inner.state.lock();
        st.tasks
            .iter()
            .find(|t| t.snapshot.id == task_id && t.worker_generation == generation)
            .map(|e| {
                (
                    e.snapshot.track.clone(),
                    e.snapshot.playlist_id.clone(),
                    e.snapshot.playlist_title.clone(),
                    e.options.clone(),
                    e.dest_path.clone(),
                    e.part_path.clone(),
                    e.control_tx.subscribe(),
                )
            })
    };

    let Some((
        mut track,
        playlist_id,
        playlist_title,
        options,
        dest_path,
        part_path,
        mut control_rx,
    )) = setup
    else {
        return;
    };

    let _permit = match inner.gate.acquire(&mut control_rx).await {
        Ok(permit) => permit,
        Err(ControlSignal::Pause) => {
            inner.update_task_if_current(&task_id, generation, |e| {
                if !e.snapshot.status.is_terminal() {
                    e.snapshot.status = TrackStatus::Paused;
                    e.snapshot.speed_mb_s = 0.0;
                    e.snapshot.speed_label = "0.0 MB/s".to_string();
                    e.snapshot.eta_seconds = None;
                }
                e.worker_handle = None;
            });
            return;
        }
        Err(_) => {
            remove_file_if_exists(&part_path).await;
            inner.update_task_if_current(&task_id, generation, |e| {
                if !matches!(
                    e.snapshot.status,
                    TrackStatus::Completed | TrackStatus::Skipped
                ) {
                    e.snapshot.status = TrackStatus::Cancelled;
                    e.snapshot.speed_mb_s = 0.0;
                    e.snapshot.speed_label = "0.0 MB/s".to_string();
                    e.snapshot.eta_seconds = None;
                }
                e.worker_handle = None;
            });
            return;
        }
    };

    if options.rate_limit_delay_ms > 0 {
        if let Err(abort) =
            cancellable_sleep(Duration::from_millis(options.rate_limit_delay_ms), &mut control_rx)
                .await
        {
            finalize_worker_abort(&inner, &task_id, generation, &part_path, None, abort).await;
            return;
        }
    }

    // Check skip-existing (> 50 KB when !overwrite) + .lrc sidecar backfill
    if !options.overwrite
        && is_existing_valid_audio(&dest_path, inner.config.skip_existing_min_bytes).await
    {
        let (lrc_path, lrc_backfilled) =
            backfill_lrc_sidecar_if_needed(&inner, &track, &dest_path, &options).await;

        let dest_str = dest_path.to_string_lossy().to_string();
        let lrc_str = lrc_path
            .as_ref()
            .map(|p| p.to_string_lossy().to_string());
        track.local_path = Some(dest_str.clone());
        track.lrc_path = lrc_str;

        inner.update_task_if_current(&task_id, generation, |e| {
            e.snapshot.track = track.clone();
            e.snapshot.status = TrackStatus::Skipped;
            e.snapshot.progress_percent = 100.0;
            e.snapshot.speed_mb_s = 0.0;
            e.snapshot.speed_label = "0.0 MB/s".to_string();
            e.snapshot.eta_seconds = None;
            e.snapshot.output_path = Some(dest_str.clone());
            e.worker_handle = None;
        });

        inner.emit_track_completed(CompletedTrackEvent {
            task_id,
            playlist_id,
            playlist_title,
            track,
            output_path: dest_path,
            lrc_path,
            was_skipped: true,
            lrc_backfilled,
        });
        return;
    }

    // Stage 1: Resolve stream URL
    inner.update_task_if_current(&task_id, generation, |e| {
        e.snapshot.status = TrackStatus::Matching;
        e.snapshot.error_message = None;
    });

    let mut current_stream = match opentunes_audio::native_providers::with_preferred_stream_format(
        options.format,
        resolve_stream_with_retries(&inner, &track, &mut control_rx),
    )
    .await
    {
        StepOutcome::Ok(stream) => stream,
        StepOutcome::Aborted(abort) => {
            finalize_worker_abort(&inner, &task_id, generation, &part_path, None, abort).await;
            return;
        }
        StepOutcome::Err(err) => {
            mark_task_failed(&inner, &task_id, generation, &err.to_string());
            return;
        }
    };

    // Stage 2: Chunked HTTP range download with resume & 403/410 stream refresh
    inner.update_task_if_current(&task_id, generation, |e| {
        e.snapshot.status = TrackStatus::Downloading;
    });

    match download_chunked_to_part(
        &inner,
        &task_id,
        generation,
        &track,
        &part_path,
        &mut current_stream,
        &mut control_rx,
    )
    .await
    {
        StepOutcome::Ok(()) => {}
        StepOutcome::Aborted(abort) => {
            finalize_worker_abort(&inner, &task_id, generation, &part_path, None, abort).await;
            return;
        }
        StepOutcome::Err(first_err) => {
            if matches!(first_err, AppError::HttpStatus { status: 503, .. })
                || (track.stream_id.is_none() && track.source_id.is_none())
            {
                mark_task_failed(&inner, &task_id, generation, &first_err.to_string());
                return;
            }
            // Alternate-candidate recovery matching Android DownloadManager candidate rotation:
            // if the primary stream/ID failed mid-download, strip direct stream IDs and re-search cleanly.
            remove_file_if_exists(&part_path).await;
            inner.stream_resolver.invalidate_url(&current_stream.stream_url);

            let mut fallback_track = track.clone();
            fallback_track.source_provider = "fallback-search".to_string();
            fallback_track.stream_id = None;
            fallback_track.source_id = None;

            match opentunes_audio::native_providers::with_preferred_stream_format(
                options.format,
                resolve_stream_with_retries(&inner, &fallback_track, &mut control_rx),
            )
            .await
            {
                StepOutcome::Ok(mut alt_stream) => {
                    match download_chunked_to_part(
                        &inner,
                        &task_id,
                        generation,
                        &fallback_track,
                        &part_path,
                        &mut alt_stream,
                        &mut control_rx,
                    )
                    .await
                    {
                        StepOutcome::Ok(()) => {
                            current_stream = alt_stream;
                        }
                        StepOutcome::Aborted(abort) => {
                            finalize_worker_abort(&inner, &task_id, generation, &part_path, None, abort)
                                .await;
                            return;
                        }
                        StepOutcome::Err(err) => {
                            mark_task_failed(&inner, &task_id, generation, &err.to_string());
                            return;
                        }
                    }
                }
                StepOutcome::Aborted(abort) => {
                    finalize_worker_abort(&inner, &task_id, generation, &part_path, None, abort)
                        .await;
                    return;
                }
                StepOutcome::Err(_) => {
                    mark_task_failed(&inner, &task_id, generation, &first_err.to_string());
                    return;
                }
            }
        }
    }

    // Stage 3: Fetch optional cover artwork and lyrics concurrently
    let cover_fut = fetch_cover_if_enabled(&inner.http_client, &track, &options);
    let lyrics_fut = fetch_lyrics_if_enabled(
        inner.lyrics_provider.as_deref(),
        &track,
        &options,
    );

    let (cover_bytes, lyrics_res) = tokio::select! {
        res = async { tokio::join!(cover_fut, lyrics_fut) } => res,
        _ = wait_for_non_run(&mut control_rx) => {
            let abort = match *control_rx.borrow() {
                ControlSignal::Pause => WorkerAbort::Paused,
                _ => WorkerAbort::Cancelled,
            };
            finalize_worker_abort(&inner, &task_id, generation, &part_path, None, abort).await;
            return;
        }
    };

    let (plain_lyrics, synced_lrc) = lyrics_res;

    // Stage 4: Rename `.part` to extension-hinted temp stage file and run PureRustAudioPipeline
    let raw_stage_path = build_raw_stage_path(&dest_path, &task_id, &current_stream, options.format);
    if let Err(err) = tokio::fs::rename(&part_path, &raw_stage_path).await {
        mark_task_failed(
            &inner,
            &task_id,
            generation,
            &format!("failed to stage downloaded audio: {err}"),
        );
        return;
    }

    let needs_transcode = matches!(options.format, AudioFormat::Wav | AudioFormat::Flac);
    inner.update_task_if_current(&task_id, generation, |e| {
        e.snapshot.status = if needs_transcode {
            TrackStatus::Converting
        } else {
            TrackStatus::Tagging
        };
        e.snapshot.progress_percent = if needs_transcode { 92.0 } else { 96.0 };
        e.snapshot.speed_mb_s = 0.0;
        e.snapshot.speed_label = "0.0 MB/s".to_string();
        e.snapshot.eta_seconds = None;
    });

    let sig = *control_rx.borrow();
    if sig != ControlSignal::Run {
        let abort = match sig {
            ControlSignal::Pause => {
                // Restore `.part` before pausing so resume works seamlessly.
                let _ = tokio::fs::rename(&raw_stage_path, &part_path).await;
                WorkerAbort::Paused
            }
            _ => WorkerAbort::Cancelled,
        };
        finalize_worker_abort(
            &inner,
            &task_id,
            generation,
            &part_path,
            Some(&raw_stage_path),
            abort,
        )
        .await;
        return;
    }

    let pipeline_res = inner
        .audio_pipeline
        .process_and_tag(
            &raw_stage_path,
            &dest_path,
            &track,
            &options,
            cover_bytes.as_deref(),
            plain_lyrics.as_deref(),
        )
        .await;

    remove_file_if_exists(&raw_stage_path).await;
    remove_file_if_exists(&part_path).await;

    if *control_rx.borrow() == ControlSignal::Cancel {
        remove_file_if_exists(&dest_path).await;
        finalize_worker_abort(
            &inner,
            &task_id,
            generation,
            &part_path,
            None,
            WorkerAbort::Cancelled,
        )
        .await;
        return;
    }

    let final_path = match pipeline_res {
        Ok(p) => p,
        Err(err) => {
            remove_file_if_exists(&dest_path).await;
            mark_task_failed(&inner, &task_id, generation, &err.to_string());
            return;
        }
    };

    // Stage 5: Save `.lrc` sidecar when `save_lrc == true` and synced lyrics exist
    let saved_lrc_path = if options.save_lrc {
        if let Some(synced) = synced_lrc.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            let lrc_dest = sidecar_lrc_path(&final_path);
            if let Some(parent) = lrc_dest.parent() {
                let _ = tokio::fs::create_dir_all(parent).await;
            }
            match tokio::fs::write(&lrc_dest, synced.as_bytes()).await {
                Ok(()) => Some(lrc_dest),
                Err(err) => {
                    tracing::warn!(
                        path = %lrc_dest.display(),
                        error = %err,
                        "failed to write .lrc sidecar"
                    );
                    None
                }
            }
        } else {
            None
        }
    } else {
        None
    };

    let final_str = final_path.to_string_lossy().to_string();
    let lrc_str = saved_lrc_path
        .as_ref()
        .map(|p| p.to_string_lossy().to_string());
    track.local_path = Some(final_str.clone());
    track.lrc_path = lrc_str;
    if track.lyrics.is_none() {
        track.lyrics = plain_lyrics;
    }

    let committed = inner.update_task_if_current(&task_id, generation, |e| {
        if *control_rx.borrow() == ControlSignal::Cancel {
            return;
        }
        e.snapshot.track = track.clone();
        e.snapshot.status = TrackStatus::Completed;
        e.snapshot.progress_percent = 100.0;
        e.snapshot.speed_mb_s = 0.0;
        e.snapshot.speed_label = "0.0 MB/s".to_string();
        e.snapshot.eta_seconds = None;
        e.snapshot.output_path = Some(final_str.clone());
        e.worker_handle = None;
    });

    if committed && *control_rx.borrow() != ControlSignal::Cancel {
        inner.emit_track_completed(CompletedTrackEvent {
            task_id,
            playlist_id,
            playlist_title,
            track,
            output_path: final_path,
            lrc_path: saved_lrc_path,
            was_skipped: false,
            lrc_backfilled: false,
        });
    } else {
        remove_file_if_exists(&final_path).await;
        if let Some(ref lp) = saved_lrc_path {
            remove_file_if_exists(lp).await;
        }
    }
}

async fn finalize_worker_abort(
    inner: &DownloadManagerInner,
    task_id: &str,
    generation: u64,
    part_path: &Path,
    raw_stage_path: Option<&Path>,
    abort: WorkerAbort,
) {
    if let Some(stage) = raw_stage_path {
        if matches!(abort, WorkerAbort::Cancelled) {
            remove_file_if_exists(stage).await;
        }
    }

    match abort {
        WorkerAbort::Paused => {
            inner.update_task_if_current(task_id, generation, |e| {
                if !e.snapshot.status.is_terminal() {
                    e.snapshot.status = TrackStatus::Paused;
                    e.snapshot.speed_mb_s = 0.0;
                    e.snapshot.speed_label = "0.0 MB/s".to_string();
                    e.snapshot.eta_seconds = None;
                }
                e.worker_handle = None;
            });
        }
        WorkerAbort::Cancelled => {
            remove_file_if_exists(part_path).await;
            inner.update_task_if_current(task_id, generation, |e| {
                if !matches!(
                    e.snapshot.status,
                    TrackStatus::Completed | TrackStatus::Skipped
                ) {
                    e.snapshot.status = TrackStatus::Cancelled;
                    e.snapshot.speed_mb_s = 0.0;
                    e.snapshot.speed_label = "0.0 MB/s".to_string();
                    e.snapshot.eta_seconds = None;
                }
                e.worker_handle = None;
            });
        }
    }
}

fn humanize_download_error(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "Download failed. Please retry.".to_string();
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("stream unavailable") || lower.contains("no streams") || lower.contains("no provider") {
        return "Audio stream temporarily unavailable for this track.".to_string();
    }
    if lower.contains("403") || lower.contains("410") || lower.contains("forbidden") {
        return "Stream link expired or rejected by host.".to_string();
    }
    if lower.contains("timeout") || lower.contains("timed out") || lower.contains("connection") {
        return "Network connection timed out while downloading.".to_string();
    }
    if trimmed.contains('{') || trimmed.contains("<html") || trimmed.len() > 120 {
        let short: String = trimmed
            .split(['{', '\n', '\r'])
            .next()
            .unwrap_or("Download failed")
            .trim()
            .chars()
            .take(100)
            .collect();
        return if short.is_empty() {
            "Download failed. Please retry.".to_string()
        } else {
            short
        };
    }
    trimmed.to_string()
}

fn mark_task_failed(inner: &DownloadManagerInner, task_id: &str, generation: u64, message: &str) {
    let clean = humanize_download_error(message);
    inner.update_task_if_current(task_id, generation, |e| {
        e.snapshot.status = TrackStatus::Failed;
        e.snapshot.error_message = Some(clean.clone());
        e.snapshot.speed_mb_s = 0.0;
        e.snapshot.speed_label = "0.0 MB/s".to_string();
        e.snapshot.eta_seconds = None;
        e.worker_handle = None;
    });
}

async fn wait_for_non_run(control_rx: &mut watch::Receiver<ControlSignal>) {
    loop {
        if *control_rx.borrow() != ControlSignal::Run {
            return;
        }
        if control_rx.changed().await.is_err() {
            return;
        }
    }
}

async fn cancellable_sleep(
    duration: Duration,
    control_rx: &mut watch::Receiver<ControlSignal>,
) -> Result<(), WorkerAbort> {
    if duration.is_zero() {
        return Ok(());
    }
    tokio::select! {
        _ = tokio::time::sleep(duration) => Ok(()),
        _ = wait_for_non_run(control_rx) => {
            match *control_rx.borrow() {
                ControlSignal::Pause => Err(WorkerAbort::Paused),
                _ => Err(WorkerAbort::Cancelled),
            }
        }
    }
}

async fn resolve_stream_with_retries(
    inner: &DownloadManagerInner,
    track: &TrackMetadata,
    control_rx: &mut watch::Receiver<ControlSignal>,
) -> StepOutcome<ResolvedStream> {
    let mut attempt = 0usize;
    loop {
        if *control_rx.borrow() != ControlSignal::Run {
            return StepOutcome::Aborted(match *control_rx.borrow() {
                ControlSignal::Pause => WorkerAbort::Paused,
                _ => WorkerAbort::Cancelled,
            });
        }

        let force_refresh = attempt > 0;
        let res = tokio::select! {
            r = inner.stream_resolver.resolve_stream(track, force_refresh) => r,
            _ = wait_for_non_run(control_rx) => {
                return StepOutcome::Aborted(match *control_rx.borrow() {
                    ControlSignal::Pause => WorkerAbort::Paused,
                    _ => WorkerAbort::Cancelled,
                });
            }
        };

        match res {
            Ok(stream) => return StepOutcome::Ok(stream),
            Err(err) => {
                attempt += 1;
                if attempt > inner.config.max_retries {
                    return StepOutcome::Err(err);
                }
                let backoff = retry_delay(inner.config.retry_base_delay_ms, attempt);
                if let Err(abort) = cancellable_sleep(backoff, control_rx).await {
                    return StepOutcome::Aborted(abort);
                }
            }
        }
    }
}

async fn download_chunked_to_part(
    inner: &DownloadManagerInner,
    task_id: &str,
    generation: u64,
    track: &TrackMetadata,
    part_path: &Path,
    stream: &mut ResolvedStream,
    control_rx: &mut watch::Receiver<ControlSignal>,
) -> StepOutcome<()> {
    if let Some(parent) = part_path.parent() {
        if let Err(e) = tokio::fs::create_dir_all(parent).await {
            return StepOutcome::Err(AppError::Io(e));
        }
    }

    let mut file = match OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .open(part_path)
        .await
    {
        Ok(f) => f,
        Err(e) => return StepOutcome::Err(AppError::Io(e)),
    };

    let mut offset = match file.metadata().await {
        Ok(meta) => meta.len(),
        Err(e) => return StepOutcome::Err(AppError::Io(e)),
    };
    if let Err(e) = file.seek(SeekFrom::Start(offset)).await {
        return StepOutcome::Err(AppError::Io(e));
    }

    let mut total_size = stream.content_length;
    if let Some(total) = total_size {
        if offset > total {
            if let Err(e) = file.set_len(0).await {
                return StepOutcome::Err(AppError::Io(e));
            }
            if let Err(e) = file.seek(SeekFrom::Start(0)).await {
                return StepOutcome::Err(AppError::Io(e));
            }
            offset = 0;
        } else if offset == total && total > 0 {
            let _ = file.flush().await;
            return StepOutcome::Ok(());
        }
    }

    let chunk_size = inner.config.chunk_size_bytes.max(1024) as u64;
    let started_at = Instant::now();
    let mut last_progress_emit = started_at - Duration::from_millis(200);
    let initial_offset = offset;
    let mut retries = 0usize;

    loop {
        if let Some(total) = total_size {
            if offset >= total && total > 0 {
                break;
            }
        }

        if *control_rx.borrow() != ControlSignal::Run {
            let _ = file.flush().await;
            return StepOutcome::Aborted(match *control_rx.borrow() {
                ControlSignal::Pause => WorkerAbort::Paused,
                _ => WorkerAbort::Cancelled,
            });
        }

        let requested_end = match total_size {
            Some(total) => offset.saturating_add(chunk_size - 1).min(total.saturating_sub(1)),
            None => offset.saturating_add(chunk_size - 1),
        };
        let requested_len = requested_end.saturating_sub(offset) + 1;

        let mut req = inner
            .http_client
            .get(&stream.stream_url)
            .header(reqwest::header::RANGE, format!("bytes={offset}-{requested_end}"));
        for (k, v) in &stream.headers {
            req = req.header(k.as_str(), v.as_str());
        }

        let resp_res = tokio::select! {
            r = req.send() => r,
            _ = wait_for_non_run(control_rx) => {
                let _ = file.flush().await;
                return StepOutcome::Aborted(match *control_rx.borrow() {
                    ControlSignal::Pause => WorkerAbort::Paused,
                    _ => WorkerAbort::Cancelled,
                });
            }
        };

        let resp = match resp_res {
            Ok(r) => r,
            Err(err) => {
                retries += 1;
                if retries > inner.config.max_retries {
                    return StepOutcome::Err(AppError::Network(err.to_string()));
                }
                let backoff = retry_delay(inner.config.retry_base_delay_ms, retries);
                if let Err(abort) = cancellable_sleep(backoff, control_rx).await {
                    let _ = file.flush().await;
                    return StepOutcome::Aborted(abort);
                }
                continue;
            }
        };

        let status = resp.status();

        if matches!(status, StatusCode::FORBIDDEN | StatusCode::GONE) {
            retries += 1;
            if retries > inner.config.max_retries {
                return StepOutcome::Err(AppError::HttpStatus {
                    status: status.as_u16(),
                    message: "stream URL rejected after refresh retries".to_string(),
                });
            }

            inner.stream_resolver.invalidate_url(&stream.stream_url);
            let refreshed = tokio::select! {
                r = inner.stream_resolver.resolve_stream(track, true) => r,
                _ = wait_for_non_run(control_rx) => {
                    let _ = file.flush().await;
                    return StepOutcome::Aborted(match *control_rx.borrow() {
                        ControlSignal::Pause => WorkerAbort::Paused,
                        _ => WorkerAbort::Cancelled,
                    });
                }
            };
            match refreshed {
                Ok(new_stream) => {
                    if total_size.is_none() {
                        total_size = new_stream.content_length;
                    }
                    *stream = new_stream;
                    continue;
                }
                Err(err) => {
                    if retries >= inner.config.max_retries {
                        return StepOutcome::Err(err);
                    }
                    let backoff = retry_delay(inner.config.retry_base_delay_ms, retries);
                    if let Err(abort) = cancellable_sleep(backoff, control_rx).await {
                        let _ = file.flush().await;
                        return StepOutcome::Aborted(abort);
                    }
                    continue;
                }
            }
        }

        if status == StatusCode::RANGE_NOT_SATISFIABLE {
            if let Some(cr) = resp
                .headers()
                .get(reqwest::header::CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .and_then(parse_content_range_total)
            {
                total_size = Some(cr);
                if offset >= cr && cr > 0 {
                    break;
                }
            }
            if offset > 0 {
                if let Err(e) = file.set_len(0).await {
                    return StepOutcome::Err(AppError::Io(e));
                }
                if let Err(e) = file.seek(SeekFrom::Start(0)).await {
                    return StepOutcome::Err(AppError::Io(e));
                }
                offset = 0;
                continue;
            }
            return StepOutcome::Err(AppError::HttpStatus {
                status: 416,
                message: "range not satisfiable at byte 0".to_string(),
            });
        }

        if status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
            retries += 1;
            if retries > inner.config.max_retries {
                return StepOutcome::Err(AppError::HttpStatus {
                    status: status.as_u16(),
                    message: "upstream server error during download".to_string(),
                });
            }
            let backoff = retry_delay(inner.config.retry_base_delay_ms, retries);
            if let Err(abort) = cancellable_sleep(backoff, control_rx).await {
                let _ = file.flush().await;
                return StepOutcome::Aborted(abort);
            }
            continue;
        }

        if !status.is_success() {
            return StepOutcome::Err(AppError::HttpStatus {
                status: status.as_u16(),
                message: format!("unexpected HTTP status {status}"),
            });
        }

        let is_partial = status == StatusCode::PARTIAL_CONTENT;
        if is_partial {
            if let Some(cr_total) = resp
                .headers()
                .get(reqwest::header::CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .and_then(parse_content_range_total)
            {
                total_size = Some(cr_total);
            }
        } else {
            // Server ignored `Range` and returned full 200 OK stream from byte 0.
            if offset > 0 {
                if let Err(e) = file.set_len(0).await {
                    return StepOutcome::Err(AppError::Io(e));
                }
                if let Err(e) = file.seek(SeekFrom::Start(0)).await {
                    return StepOutcome::Err(AppError::Io(e));
                }
                offset = 0;
            }
            if let Some(cl) = resp.content_length() {
                total_size = Some(cl);
            }
        }

        let mut body_stream = resp.bytes_stream();
        let mut chunk_bytes_received = 0u64;
        let mut stream_err: Option<reqwest::Error> = None;

        loop {
            let next_item = tokio::select! {
                item = body_stream.next() => item,
                _ = wait_for_non_run(control_rx) => {
                    let _ = file.flush().await;
                    return StepOutcome::Aborted(match *control_rx.borrow() {
                        ControlSignal::Pause => WorkerAbort::Paused,
                        _ => WorkerAbort::Cancelled,
                    });
                }
            };

            match next_item {
                Some(Ok(chunk)) => {
                    let chunk: Bytes = chunk;
                    if chunk.is_empty() {
                        continue;
                    }
                    if let Err(e) = file.write_all(&chunk).await {
                        return StepOutcome::Err(AppError::Io(e));
                    }
                    let len = chunk.len() as u64;
                    offset += len;
                    chunk_bytes_received += len;

                    let elapsed_secs = started_at.elapsed().as_secs_f64().max(0.001);
                    let session_bytes = offset.saturating_sub(initial_offset);
                    let bytes_per_sec = session_bytes as f64 / elapsed_secs;
                    let speed_mb_s = bytes_per_sec / (1024.0 * 1024.0);
                    let eta_seconds = total_size.and_then(|total| {
                        if total > offset && bytes_per_sec > 0.0 {
                            Some(((total - offset) as f64 / bytes_per_sec).ceil() as u64)
                        } else {
                            None
                        }
                    });
                    let progress = total_size.map_or(50.0, |total| {
                        if total == 0 {
                            90.0
                        } else {
                            ((offset as f32 / total as f32) * 90.0).clamp(0.0, 90.0)
                        }
                    });

                    if last_progress_emit.elapsed() >= Duration::from_millis(100) {
                        last_progress_emit = Instant::now();
                        inner.update_task_if_current(task_id, generation, |e| {
                            e.snapshot.progress_percent = progress;
                            e.snapshot.speed_mb_s = speed_mb_s;
                            e.snapshot.speed_label = format!("{speed_mb_s:.1} MB/s");
                            e.snapshot.eta_seconds = eta_seconds;
                        });
                    }
                }
                Some(Err(err)) => {
                    stream_err = Some(err);
                    break;
                }
                None => break,
            }
        }

        if let Err(e) = file.flush().await {
            return StepOutcome::Err(AppError::Io(e));
        }

        if let Some(err) = stream_err {
            retries += 1;
            if retries > inner.config.max_retries {
                return StepOutcome::Err(AppError::Network(err.to_string()));
            }
            let backoff = retry_delay(inner.config.retry_base_delay_ms, retries);
            if let Err(abort) = cancellable_sleep(backoff, control_rx).await {
                return StepOutcome::Aborted(abort);
            }
            continue;
        }

        if !is_partial {
            if let Some(expected) = total_size {
                if offset < expected {
                    retries += 1;
                    if retries > inner.config.max_retries {
                        return StepOutcome::Err(AppError::Network(format!(
                            "truncated 200 OK download: received {offset} of {expected} bytes"
                        )));
                    }
                    let backoff = retry_delay(inner.config.retry_base_delay_ms, retries);
                    if let Err(abort) = cancellable_sleep(backoff, control_rx).await {
                        return StepOutcome::Aborted(abort);
                    }
                    continue;
                }
            }
            break;
        }

        retries = 0;

        if chunk_bytes_received == 0 || (total_size.is_none() && chunk_bytes_received < requested_len)
        {
            break;
        }
    }

    if let Err(e) = file.flush().await {
        return StepOutcome::Err(AppError::Io(e));
    }

    StepOutcome::Ok(())
}

async fn fetch_cover_if_enabled(
    client: &Client,
    track: &TrackMetadata,
    options: &DownloadOptions,
) -> Option<Vec<u8>> {
    if !options.embed_cover {
        return None;
    }
    let url = track
        .cover_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())?;

    match client
        .get(url)
        .timeout(Duration::from_secs(10))
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => match resp.bytes().await {
            Ok(bytes) if !bytes.is_empty() => Some(bytes.to_vec()),
            _ => None,
        },
        Ok(resp) => {
            tracing::warn!(status = %resp.status(), url, "cover download returned non-success status");
            None
        }
        Err(err) => {
            tracing::warn!(error = %err, url, "cover download failed");
            None
        }
    }
}

async fn fetch_lyrics_if_enabled(
    provider: Option<&dyn LyricsProvider>,
    track: &TrackMetadata,
    options: &DownloadOptions,
) -> (Option<String>, Option<String>) {
    let mut plain = track
        .lyrics
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let mut synced = plain
        .as_deref()
        .filter(|text| !LrcParser::parse(text, None).is_empty())
        .map(str::to_string);

    if options.fetch_lyrics {
        if let Some(lp) = provider {
            if let Some(fetched) = lp.fetch_lyrics(track).await {
                if let Some(remote_synced) = fetched
                    .synced_lyrics
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    synced = Some(remote_synced.to_string());
                }
                if let Some(remote_plain) = fetched
                    .plain_lyrics
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    plain = Some(remote_plain.to_string());
                } else if plain.is_none() {
                    plain = synced.clone();
                }
            }
        }
    }

    (plain, synced)
}

async fn backfill_lrc_sidecar_if_needed(
    inner: &DownloadManagerInner,
    track: &TrackMetadata,
    dest_path: &Path,
    options: &DownloadOptions,
) -> (Option<PathBuf>, bool) {
    if let Some(existing_lrc) = resolve_local_lrc_path(dest_path) {
        return (Some(existing_lrc), false);
    }
    if !options.save_lrc {
        return (None, false);
    }

    let provider = if options.fetch_lyrics {
        inner.lyrics_provider.as_deref()
    } else {
        None
    };

    let doc = resolve_lyrics_for_track(track, Some(dest_path), provider, true).await;
    if let Some(written) = resolve_local_lrc_path(dest_path) {
        return (Some(written), true);
    }

    if let Some(doc) = doc {
        if let Some(synced) = doc
            .synced_lrc
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !doc.lines.is_empty())
        {
            let lrc_dest = sidecar_lrc_path(dest_path);
            if let Some(parent) = lrc_dest.parent() {
                let _ = tokio::fs::create_dir_all(parent).await;
            }
            if tokio::fs::write(&lrc_dest, synced.as_bytes()).await.is_ok() {
                return (Some(lrc_dest), true);
            }
        }
    }

    (None, false)
}

async fn is_existing_valid_audio(path: &Path, min_bytes: u64) -> bool {
    match tokio::fs::metadata(path).await {
        Ok(meta) => meta.is_file() && meta.len() > min_bytes,
        Err(_) => false,
    }
}

async fn remove_file_if_exists(path: &Path) {
    if let Err(err) = tokio::fs::remove_file(path).await {
        if err.kind() != std::io::ErrorKind::NotFound {
            tracing::warn!(path = %path.display(), error = %err, "failed to remove temporary file");
        }
    }
}

fn retry_delay(base_ms: u64, attempt: usize) -> Duration {
    let shift = attempt.saturating_sub(1).min(5) as u32;
    let ms = base_ms.saturating_mul(1u64 << shift);
    Duration::from_millis(ms)
}

fn build_raw_stage_path(
    dest_path: &Path,
    task_id: &str,
    stream: &ResolvedStream,
    target_format: AudioFormat,
) -> PathBuf {
    let ext = infer_stream_extension(&stream.mime_type, &stream.codec, target_format);
    let parent = dest_path.parent().unwrap_or_else(|| Path::new("."));
    parent.join(format!(".opentunes-tmp-{task_id}.{ext}"))
}

fn infer_stream_extension<'a>(
    mime_type: &str,
    codec: &str,
    target_format: AudioFormat,
) -> &'a str {
    let mime = mime_type.trim().to_ascii_lowercase();
    let c = codec.trim().to_ascii_lowercase();

    if mime.contains("mpeg") || c == "mp3" {
        "mp3"
    } else if mime.contains("flac") || c == "flac" {
        "flac"
    } else if mime.contains("wav") || c == "wav" || c == "pcm" {
        "wav"
    } else if mime.contains("mp4") || mime.contains("aac") || c == "m4a" || c == "aac" {
        "m4a"
    } else if mime.contains("webm") || c == "webm" {
        "webm"
    } else if mime.contains("ogg") || mime.contains("opus") || c == "opus" || c == "vorbis" {
        "ogg"
    } else {
        target_format.as_ext()
    }
}

fn is_root_playlist(playlist_id: &str, playlist_title: &str) -> bool {
    let pid = playlist_id.trim();
    let ptitle = playlist_title.trim();
    pid.is_empty()
        || pid.eq_ignore_ascii_case("all_downloaded")
        || pid.eq_ignore_ascii_case("root")
        || pid.eq_ignore_ascii_case("single")
        || ptitle.is_empty()
        || ptitle.eq_ignore_ascii_case("All Downloaded Songs")
        || ptitle.eq_ignore_ascii_case("Single")
}

/// Computes the deterministic output file path for a track download.
pub fn resolve_track_output_path(
    playlist_id: &str,
    playlist_title: &str,
    index: u32,
    total_tracks: u32,
    track: &TrackMetadata,
    options: &DownloadOptions,
) -> PathBuf {
    let base_dir = if options.output_dir.trim().is_empty() {
        std::env::temp_dir().join("OpenTunes")
    } else {
        PathBuf::from(options.output_dir.trim())
    };

    let target_dir = if is_root_playlist(playlist_id, playlist_title) {
        base_dir
    } else {
        base_dir.join(sanitize_filename(playlist_title, 96))
    };

    let filename = build_track_filename(
        index.max(1),
        total_tracks.max(1),
        options.sequential_naming,
        &track.title,
        track.primary_artist(),
        options.format.as_ext(),
    );

    target_dir.join(filename)
}

fn disambiguate_active_dest_path(base_dest: &Path, existing_tasks: &[TaskEntry]) -> PathBuf {
    let collides_with_active = |candidate: &Path| -> bool {
        existing_tasks
            .iter()
            .any(|t| !t.snapshot.status.is_terminal() && t.dest_path == candidate)
    };
    if !collides_with_active(base_dest) {
        return base_dest.to_path_buf();
    }

    let parent = base_dest.parent().unwrap_or_else(|| Path::new("."));
    let stem = base_dest
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("track");
    let ext = base_dest.extension().and_then(|e| e.to_str()).unwrap_or("");

    for counter in 1..=9999 {
        let name = if ext.is_empty() {
            format!("{stem} ({counter})")
        } else {
            format!("{stem} ({counter}).{ext}")
        };
        let candidate = parent.join(name);
        if !collides_with_active(&candidate) && !candidate.exists() {
            return candidate;
        }
    }
    base_dest.to_path_buf()
}

fn prune_excess_terminal_tasks(tasks: &mut Vec<TaskEntry>, max_terminal: usize) {
    let terminal_count = tasks
        .iter()
        .filter(|t| t.snapshot.status.is_terminal())
        .count();
    if terminal_count <= max_terminal {
        return;
    }
    let mut to_remove = terminal_count - max_terminal;
    tasks.retain(|t| {
        if to_remove > 0 && t.snapshot.status.is_terminal() {
            to_remove -= 1;
            false
        } else {
            true
        }
    });
}

/// Computes the `.part` staging path associated with a final destination path.
pub fn partial_download_path(dest_path: &Path) -> PathBuf {
    PathBuf::from(format!("{}.part", dest_path.display()))
}

/// Parses the total byte length from an HTTP `Content-Range` header (e.g. `bytes 0-511/2048`).
pub fn parse_content_range_total(header_value: &str) -> Option<u64> {
    let (_, total_part) = header_value.trim().split_once('/')?;
    let trimmed = total_part.trim();
    if trimmed == "*" || trimmed.is_empty() {
        return None;
    }
    trimmed.parse::<u64>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lrc_parser::sidecar_lrc_path;
    use crate::lyrics_provider::LrclibLyricsProvider;
    use crate::pipeline::PureRustAudioPipeline;
    use async_trait::async_trait;
    use image::{DynamicImage, ImageFormat, Rgb, RgbImage};
    use lofty::file::TaggedFileExt;
    use lofty::picture::PictureType;
    use lofty::probe::Probe;
    use lofty::tag::{Accessor, ItemKey};
    use opentunes_model::{AppResult, AudioFormat, ResolvedStream};
    use parking_lot::Mutex;
    use std::collections::{BTreeMap, HashMap};
    use std::io::Cursor;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use uuid::Uuid;

    fn make_minimal_mp3_bytes(frames: usize) -> Vec<u8> {
        let mut data = Vec::with_capacity(417 * frames);
        for _ in 0..frames {
            let mut frame = vec![0u8; 417];
            frame[0] = 0xFF;
            frame[1] = 0xFB;
            frame[2] = 0x90;
            frame[3] = 0x00;
            data.extend_from_slice(&frame);
        }
        data
    }

    fn make_test_png_bytes() -> Vec<u8> {
        let mut img = RgbImage::new(320, 320);
        for (x, y, px) in img.enumerate_pixels_mut() {
            *px = Rgb([(x % 255) as u8, (y % 255) as u8, 210]);
        }
        let mut out = Vec::new();
        DynamicImage::ImageRgb8(img)
            .write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
            .unwrap();
        out
    }

    fn sample_track(id: &str, title: &str, base_url: Option<&str>) -> TrackMetadata {
        TrackMetadata {
            id: id.into(),
            title: title.into(),
            artists: vec!["Nova".into()],
            album: "Midnight".into(),
            album_artist: "Nova".into(),
            duration_seconds: 180.0,
            track_number: 1,
            total_tracks: 1,
            disc_number: 1,
            release_year: Some("2025".into()),
            isrc: Some("USRC10000001".into()),
            genre: Some("Electronic".into()),
            cover_url: base_url.map(|u| format!("{u}/cover.png")),
            lyrics: None,
            source_url: None,
            source_id: Some(id.into()),
            source_provider: "catalog".into(),
            stream_id: Some(id.into()),
            local_path: None,
            lrc_path: None,
        }
    }

    #[derive(Clone)]
    struct MockServerConfig {
        audio_bytes: Vec<u8>,
        cover_bytes: Vec<u8>,
        synced_lrc: String,
        delay_per_chunk: Duration,
        fail_first_v1_403: bool,
        fail_second_chunk_410_once: bool,
        ignore_range_header: bool,
        always_503: bool,
        in_flight: Arc<AtomicUsize>,
        peak_in_flight: Arc<AtomicUsize>,
        audio_requests: Arc<AtomicUsize>,
        range_headers_seen: Arc<Mutex<Vec<String>>>,
        v1_403_fired: Arc<AtomicBool>,
        v1_410_fired: Arc<AtomicBool>,
    }

    impl MockServerConfig {
        fn new(audio_bytes: Vec<u8>) -> Self {
            Self {
                audio_bytes,
                cover_bytes: make_test_png_bytes(),
                synced_lrc: "[00:05.00]Stars align\n[00:10.00]In the night".into(),
                delay_per_chunk: Duration::ZERO,
                fail_first_v1_403: false,
                fail_second_chunk_410_once: false,
                ignore_range_header: false,
                always_503: false,
                in_flight: Arc::new(AtomicUsize::new(0)),
                peak_in_flight: Arc::new(AtomicUsize::new(0)),
                audio_requests: Arc::new(AtomicUsize::new(0)),
                range_headers_seen: Arc::new(Mutex::new(Vec::new())),
                v1_403_fired: Arc::new(AtomicBool::new(false)),
                v1_410_fired: Arc::new(AtomicBool::new(false)),
            }
        }
    }

    async fn spawn_mock_http_server(cfg: MockServerConfig) -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");

        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let cfg = cfg.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 8192];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let mut lines = req.lines();
                    let first = lines.next().unwrap_or("");
                    let path_query = first.split_whitespace().nth(1).unwrap_or("/");
                    let mut headers = HashMap::new();
                    for line in lines {
                        if let Some((k, v)) = line.split_once(':') {
                            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
                        }
                    }

                    if path_query.starts_with("/cover.png") {
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            cfg.cover_bytes.len()
                        );
                        let _ = socket.write_all(resp.as_bytes()).await;
                        let _ = socket.write_all(&cfg.cover_bytes).await;
                        return;
                    }

                    if path_query.starts_with("/api/get") {
                        let body = serde_json::json!({
                            "plainLyrics": "Stars align\nIn the night",
                            "syncedLyrics": cfg.synced_lrc,
                        })
                        .to_string();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = socket.write_all(resp.as_bytes()).await;
                        return;
                    }

                    if path_query.starts_with("/api/search") {
                        let resp = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n[]";
                        let _ = socket.write_all(resp.as_bytes()).await;
                        return;
                    }

                    let cur = cfg.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                    cfg.peak_in_flight.fetch_max(cur, Ordering::SeqCst);
                    cfg.audio_requests.fetch_add(1, Ordering::SeqCst);

                    if !cfg.delay_per_chunk.is_zero() {
                        tokio::time::sleep(cfg.delay_per_chunk).await;
                    }

                    if cfg.always_503 {
                        let _ = socket
                            .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .await;
                        cfg.in_flight.fetch_sub(1, Ordering::SeqCst);
                        return;
                    }

                    if path_query.starts_with("/stream/v1") {
                        if cfg.fail_first_v1_403 && !cfg.v1_403_fired.swap(true, Ordering::SeqCst) {
                            let _ = socket
                                .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                                .await;
                            cfg.in_flight.fetch_sub(1, Ordering::SeqCst);
                            return;
                        }
                        if cfg.fail_second_chunk_410_once {
                            if let Some(r) = headers.get("range") {
                                if !r.starts_with("bytes=0-")
                                    && !cfg.v1_410_fired.swap(true, Ordering::SeqCst)
                                {
                                    let _ = socket
                                        .write_all(b"HTTP/1.1 410 Gone\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                                        .await;
                                    cfg.in_flight.fetch_sub(1, Ordering::SeqCst);
                                    return;
                                }
                            }
                        }
                    }

                    let total = cfg.audio_bytes.len();
                    if !cfg.ignore_range_header {
                        if let Some(range_val) = headers.get("range") {
                            cfg.range_headers_seen.lock().push(range_val.clone());
                            if let Some(spec) = range_val.strip_prefix("bytes=") {
                                let (s_str, e_str) = spec.split_once('-').unwrap_or(("0", ""));
                                let start: usize = s_str.parse().unwrap_or(0);
                                let end: usize = if e_str.is_empty() {
                                    total.saturating_sub(1)
                                } else {
                                    e_str.parse::<usize>().unwrap_or(total - 1).min(total - 1)
                                };
                                if start >= total || start > end {
                                    let resp = format!(
                                        "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{total}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                    );
                                    let _ = socket.write_all(resp.as_bytes()).await;
                                } else {
                                    let slice = &cfg.audio_bytes[start..=end];
                                    let header = format!(
                                        "HTTP/1.1 206 Partial Content\r\nContent-Type: audio/mpeg\r\nContent-Range: bytes {start}-{end}/{total}\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                                        slice.len()
                                    );
                                    let _ = socket.write_all(header.as_bytes()).await;
                                    let _ = socket.write_all(slice).await;
                                }
                                cfg.in_flight.fetch_sub(1, Ordering::SeqCst);
                                return;
                            }
                        }
                    }

                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nContent-Length: {total}\r\nConnection: close\r\n\r\n"
                    );
                    let _ = socket.write_all(header.as_bytes()).await;
                    let _ = socket.write_all(&cfg.audio_bytes).await;
                    cfg.in_flight.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });

        (base_url, handle)
    }

    struct MockStreamResolver {
        base_url: String,
        version_counter: AtomicUsize,
        invalidated_urls: Mutex<Vec<String>>,
        refresh_calls: AtomicUsize,
        total_resolve_calls: AtomicUsize,
        content_length: Option<u64>,
        mime_type: String,
        codec: String,
    }

    impl MockStreamResolver {
        fn new(base_url: impl Into<String>, content_length: Option<u64>) -> Self {
            Self {
                base_url: base_url.into(),
                version_counter: AtomicUsize::new(1),
                invalidated_urls: Mutex::new(Vec::new()),
                refresh_calls: AtomicUsize::new(0),
                total_resolve_calls: AtomicUsize::new(0),
                content_length,
                mime_type: "audio/mpeg".into(),
                codec: "mp3".into(),
            }
        }

        fn with_format(mut self, mime_type: &str, codec: &str) -> Self {
            self.mime_type = mime_type.into();
            self.codec = codec.into();
            self
        }
    }

    #[async_trait]
    impl StreamResolver for MockStreamResolver {
        async fn resolve_stream(
            &self,
            track: &TrackMetadata,
            force_refresh: bool,
        ) -> AppResult<ResolvedStream> {
            self.total_resolve_calls.fetch_add(1, Ordering::SeqCst);
            let ver = if force_refresh {
                self.refresh_calls.fetch_add(1, Ordering::SeqCst);
                self.version_counter.fetch_add(1, Ordering::SeqCst) + 1
            } else {
                self.version_counter.load(Ordering::SeqCst)
            };
            Ok(ResolvedStream {
                cache_key: track.canonical_key(),
                stream_url: format!("{}/stream/v{ver}/{}", self.base_url, track.id),
                mime_type: self.mime_type.clone(),
                codec: self.codec.clone(),
                bitrate_bps: 320_000,
                expires_at_ms: i64::MAX,
                content_length: self.content_length,
                headers: BTreeMap::from([("X-Test-Header".into(), "ok".into())]),
                client_name: "mock".into(),
            })
        }

        async fn pre_resolve_top(&self, _tracks: &[TrackMetadata]) {}
        async fn warm_up(&self) {}

        fn invalidate_url(&self, url: &str) {
            self.invalidated_urls.lock().push(url.to_string());
        }
    }

    fn make_manager(
        resolver: Arc<dyn StreamResolver>,
        lyrics_base_url: Option<&str>,
        config: DownloadManagerConfig,
    ) -> DownloadManager {
        let lyrics: Option<Arc<dyn LyricsProvider>> =
            lyrics_base_url.map(|u| Arc::new(LrclibLyricsProvider::with_base_url(u)) as Arc<dyn LyricsProvider>);
        DownloadManager::with_components(
            resolver,
            Arc::new(PureRustAudioPipeline::new()),
            lyrics,
            Client::new(),
            config,
        )
    }

    async fn wait_for_finished(manager: &DownloadManager, timeout: Duration) -> DownloadBatchSummary {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let s = manager.summary();
            if s.is_visible && s.is_finished {
                return s;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for download finish; current summary: {s:?}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[test]
    fn parses_content_range_totals_cleanly() {
        assert_eq!(parse_content_range_total("bytes 0-511/2048"), Some(2048));
        assert_eq!(parse_content_range_total("bytes 512-1023/2048"), Some(2048));
        assert_eq!(parse_content_range_total("bytes */4096"), Some(4096));
        assert_eq!(parse_content_range_total("bytes 0-511/*"), None);
        assert_eq!(parse_content_range_total("invalid"), None);
    }

    #[tokio::test]
    async fn downloads_chunked_range_with_403_and_410_refresh_tagging_cover_and_lrc() {
        let dir = std::env::temp_dir().join(format!("opentunes_mgr_full_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        let audio = make_minimal_mp3_bytes(12); // ~5004 bytes -> multiple 1024-byte chunks
        let mut cfg = MockServerConfig::new(audio.clone());
        cfg.fail_first_v1_403 = true;
        cfg.fail_second_chunk_410_once = true;
        let (base_url, _server) = spawn_mock_http_server(cfg.clone()).await;

        let resolver = Arc::new(MockStreamResolver::new(&base_url, Some(audio.len() as u64)));
        let mgr_cfg = DownloadManagerConfig {
            chunk_size_bytes: 1024,
            retry_base_delay_ms: 10,
            max_retries: 5,
            notification_throttle_ms: 650,
            ..Default::default()
        };

        let completed_events = Arc::new(Mutex::new(Vec::<CompletedTrackEvent>::new()));
        let completed_clone = completed_events.clone();
        let notif_events = Arc::new(Mutex::new(Vec::<DownloadNotificationPayload>::new()));
        let notif_clone = notif_events.clone();

        let manager = make_manager(resolver.clone(), Some(&base_url), mgr_cfg)
            .with_on_track_completed(Arc::new(move |ev| {
                completed_clone.lock().push(ev);
            }))
            .with_notification_callback(Arc::new(move |payload| {
                notif_clone.lock().push(payload);
            }));

        let mut summary_rx = manager.subscribe();

        let opts = DownloadOptions {
            output_dir: dir.to_string_lossy().into(),
            format: AudioFormat::Mp3,
            save_lrc: true,
            fetch_lyrics: true,
            embed_cover: true,
            sequential_naming: true,
            ..Default::default()
        };

        let track = sample_track("t1", "Starlight", Some(&base_url));
        let task_id = manager
            .enqueue(
                track.clone(),
                "all_downloaded",
                "All Downloaded Songs",
                1,
                1,
                opts.clone(),
            )
            .await;

        let summary = wait_for_finished(&manager, Duration::from_secs(5)).await;
        assert_eq!(summary.completed_count, 1);
        assert_eq!(summary.total_count, 1);
        assert_eq!(summary.tasks[0].id, task_id);
        assert_eq!(summary.tasks[0].status, TrackStatus::Completed);

        let dest = resolve_track_output_path(
            "all_downloaded",
            "All Downloaded Songs",
            1,
            1,
            &track,
            &opts,
        );
        assert!(dest.is_file(), "expected output audio at {}", dest.display());
        assert!(!partial_download_path(&dest).exists());

        assert!(cfg.range_headers_seen.lock().len() >= 4);
        assert!(resolver.refresh_calls.load(Ordering::SeqCst) >= 1);
        assert!(!resolver.invalidated_urls.lock().is_empty());

        let tagged = Probe::open(&dest).unwrap().guess_file_type().unwrap().read().unwrap();
        let tag = tagged.primary_tag().expect("id3v2 tag");
        assert_eq!(tag.title().as_deref(), Some("Starlight"));
        assert_eq!(tag.artist().as_deref(), Some("Nova"));
        assert_eq!(tag.album().as_deref(), Some("Midnight"));
        assert_eq!(tag.pictures().len(), 1);
        assert_eq!(tag.pictures()[0].pic_type(), PictureType::CoverFront);
        assert!(tag.get_string(ItemKey::UnsyncLyrics).is_some());

        let lrc = sidecar_lrc_path(&dest);
        assert!(lrc.is_file());
        assert!(std::fs::read_to_string(&lrc).unwrap().contains("[00:05.00]Stars align"));

        let events = completed_events.lock();
        assert_eq!(events.len(), 1);
        assert!(!events[0].was_skipped);
        assert_eq!(events[0].lrc_path.as_deref(), Some(lrc.as_path()));
        assert!(summary_rx.try_recv().is_ok());
        assert!(!notif_events.lock().is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn enforces_dynamic_concurrency_1_to_5_and_clamps_bounds() {
        let dir = std::env::temp_dir().join(format!("opentunes_mgr_conc_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        let audio = make_minimal_mp3_bytes(4);
        let mut cfg = MockServerConfig::new(audio.clone());
        cfg.delay_per_chunk = Duration::from_millis(60);
        let (base_url, _server) = spawn_mock_http_server(cfg.clone()).await;

        let resolver = Arc::new(MockStreamResolver::new(&base_url, Some(audio.len() as u64)));
        let mgr = make_manager(
            resolver,
            None,
            DownloadManagerConfig {
                initial_concurrency: 1,
                chunk_size_bytes: 16 * 1024,
                ..Default::default()
            },
        );

        let tracks: Vec<TrackMetadata> = (1..=4)
            .map(|i| sample_track(&format!("c1_{i}"), &format!("Track {i}"), None))
            .collect();
        let opts1 = DownloadOptions {
            output_dir: dir.to_string_lossy().into(),
            concurrent_downloads: 0,
            fetch_lyrics: false,
            save_lrc: false,
            embed_cover: false,
            ..Default::default()
        };
        mgr.enqueue_tracks("pl_c1", "Conc1", tracks, opts1).await;
        assert_eq!(mgr.current_concurrency(), 1);
        wait_for_finished(&mgr, Duration::from_secs(5)).await;
        assert_eq!(cfg.peak_in_flight.load(Ordering::SeqCst), 1);

        mgr.clear_completed();
        cfg.peak_in_flight.store(0, Ordering::SeqCst);
        let tracks5: Vec<TrackMetadata> = (1..=7)
            .map(|i| sample_track(&format!("c5_{i}"), &format!("Fast {i}"), None))
            .collect();
        let opts5 = DownloadOptions {
            output_dir: dir.to_string_lossy().into(),
            concurrent_downloads: 99,
            fetch_lyrics: false,
            save_lrc: false,
            embed_cover: false,
            ..Default::default()
        };
        mgr.enqueue_tracks("pl_c5", "Conc5", tracks5, opts5).await;
        assert_eq!(mgr.current_concurrency(), 5);
        wait_for_finished(&mgr, Duration::from_secs(5)).await;
        let peak = cfg.peak_in_flight.load(Ordering::SeqCst);
        assert!(peak <= 5, "peak exceeded 5: {peak}");
        assert!(peak >= 3, "expected high concurrency <=5, got {peak}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn pause_and_resume_preserves_part_file_and_resumes_with_range_offset() {
        let dir = std::env::temp_dir().join(format!("opentunes_mgr_pause_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        let audio = make_minimal_mp3_bytes(24);
        let mut cfg = MockServerConfig::new(audio.clone());
        cfg.delay_per_chunk = Duration::from_millis(35);
        let (base_url, _server) = spawn_mock_http_server(cfg.clone()).await;

        let resolver = Arc::new(MockStreamResolver::new(&base_url, Some(audio.len() as u64)));
        let mgr = make_manager(
            resolver,
            None,
            DownloadManagerConfig {
                initial_concurrency: 1,
                chunk_size_bytes: 1024,
                ..Default::default()
            },
        );

        let opts = DownloadOptions {
            output_dir: dir.to_string_lossy().into(),
            concurrent_downloads: 1,
            fetch_lyrics: false,
            save_lrc: false,
            embed_cover: false,
            ..Default::default()
        };
        let track = sample_track("p1", "Resumable", None);
        let dest =
            resolve_track_output_path("all_downloaded", "All Downloaded Songs", 1, 1, &track, &opts);
        let part = partial_download_path(&dest);

        let task_id = mgr
            .enqueue(track, "all_downloaded", "All Downloaded Songs", 1, 1, opts)
            .await;

        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline {
            if part.is_file() && std::fs::metadata(&part).map_or(0, |m| m.len()) >= 1024 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(part.is_file(), ".part should exist during download");

        assert!(mgr.pause_task(&task_id).await);
        let paused_summary = mgr.summary();
        assert!(paused_summary.is_paused);
        assert_eq!(paused_summary.tasks[0].status, TrackStatus::Paused);
        let paused_part_len = std::fs::metadata(&part).unwrap().len();
        assert!(paused_part_len >= 1024);
        assert!((paused_part_len as usize) < audio.len());

        cfg.range_headers_seen.lock().clear();
        assert!(mgr.resume_task(&task_id).await);
        wait_for_finished(&mgr, Duration::from_secs(5)).await;

        assert!(dest.is_file());
        assert!(!part.exists());
        let first_resumed_range = cfg
            .range_headers_seen
            .lock()
            .first()
            .cloned()
            .expect("range header on resume");
        let expected_prefix = format!("bytes={paused_part_len}-");
        assert!(
            first_resumed_range.starts_with(&expected_prefix),
            "expected resume range starting with {expected_prefix}, got {first_resumed_range}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn pause_all_resume_all_cancel_playlist_and_cancel_all_work_cleanly() {
        let dir = std::env::temp_dir().join(format!("opentunes_mgr_batch_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        let audio = make_minimal_mp3_bytes(20);
        let mut cfg = MockServerConfig::new(audio.clone());
        cfg.delay_per_chunk = Duration::from_millis(40);
        let (base_url, _server) = spawn_mock_http_server(cfg).await;

        let resolver = Arc::new(MockStreamResolver::new(&base_url, Some(audio.len() as u64)));
        let mgr = make_manager(
            resolver,
            None,
            DownloadManagerConfig {
                initial_concurrency: 2,
                chunk_size_bytes: 1024,
                ..Default::default()
            },
        );

        let opts = DownloadOptions {
            output_dir: dir.to_string_lossy().into(),
            concurrent_downloads: 2,
            fetch_lyrics: false,
            save_lrc: false,
            embed_cover: false,
            ..Default::default()
        };

        let playlist = PlaylistInfo {
            id: "pl_alpha".into(),
            title: "Alpha Mix".into(),
            author: "User".into(),
            description: String::new(),
            cover_url: None,
            tracks: vec![
                sample_track("a1", "Alpha One", None),
                sample_track("a2", "Alpha Two", None),
            ],
            source_url: String::new(),
            source_type: "playlist".into(),
        };
        mgr.enqueue_playlist(&playlist, opts.clone()).await;
        mgr.enqueue(sample_track("b1", "Beta One", None), "pl_beta", "Beta Mix", 1, 1, opts.clone())
            .await;

        tokio::time::sleep(Duration::from_millis(60)).await;
        mgr.pause_all().await;
        let p_sum = mgr.summary();
        assert!(p_sum.is_paused);
        assert_eq!(p_sum.total_count, 3);

        // Cancel Alpha playlist while paused -> Alpha .part files cleaned, Beta remains paused
        let cancelled = mgr.cancel_playlist("pl_alpha").await;
        assert_eq!(cancelled, 2);
        let p_beta = partial_download_path(&resolve_track_output_path(
            "pl_alpha",
            "Alpha Mix",
            1,
            2,
            &playlist.tracks[0],
            &opts,
        ));
        assert!(!p_beta.exists());
        assert_eq!(mgr.summary().total_count, 1);

        mgr.resume_all().await;
        wait_for_finished(&mgr, Duration::from_secs(5)).await;
        assert_eq!(mgr.summary().completed_count, 1);

        // Also test cancel_all on fresh downloads
        mgr.clear_completed();
        mgr.enqueue(sample_track("z1", "Cancel All One", None), "pl_z", "Z", 1, 1, opts.clone())
            .await;
        tokio::time::sleep(Duration::from_millis(30)).await;
        mgr.cancel_all().await;
        assert!(!mgr.summary().is_visible);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn cancel_task_playlist_and_all_remove_part_files_cleanly() {
        let dir = std::env::temp_dir().join(format!("opentunes_mgr_cancel_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        let audio = make_minimal_mp3_bytes(30);
        let mut cfg = MockServerConfig::new(audio.clone());
        cfg.delay_per_chunk = Duration::from_millis(45);
        let (base_url, _server) = spawn_mock_http_server(cfg).await;

        let resolver = Arc::new(MockStreamResolver::new(&base_url, Some(audio.len() as u64)));
        let mgr = make_manager(
            resolver,
            None,
            DownloadManagerConfig {
                initial_concurrency: 3,
                chunk_size_bytes: 1024,
                ..Default::default()
            },
        );

        let opts = DownloadOptions {
            output_dir: dir.to_string_lossy().into(),
            concurrent_downloads: 3,
            fetch_lyrics: false,
            save_lrc: false,
            embed_cover: false,
            ..Default::default()
        };

        let t1 = sample_track("k1", "Cancel Me", None);
        let t2 = sample_track("k2", "Keep Playlist B", None);
        let part1 = partial_download_path(&resolve_track_output_path("pl_a", "PlA", 1, 1, &t1, &opts));

        let id1 = mgr.enqueue(t1, "pl_a", "PlA", 1, 1, opts.clone()).await;
        let _id2 = mgr.enqueue(t2, "pl_b", "PlB", 1, 1, opts.clone()).await;

        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline {
            if part1.is_file() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(part1.is_file());

        assert!(mgr.cancel_task(&id1).await);
        assert!(!part1.exists(), ".part file must be deleted on cancel_task");

        wait_for_finished(&mgr, Duration::from_secs(5)).await;
        assert_eq!(mgr.summary().completed_count, 1);
        assert_eq!(mgr.clear_completed(), 2);
        assert!(!mgr.summary().is_visible);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn skips_existing_file_over_50kb_and_backfills_missing_lrc_sidecar() {
        let dir = std::env::temp_dir().join(format!("opentunes_mgr_skip_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        let audio = make_minimal_mp3_bytes(160);
        assert!(audio.len() as u64 > SKIP_EXISTING_MIN_BYTES);

        let cfg = MockServerConfig::new(audio.clone());
        let (base_url, _server) = spawn_mock_http_server(cfg.clone()).await;
        let resolver = Arc::new(MockStreamResolver::new(&base_url, Some(audio.len() as u64)));

        let completed = Arc::new(Mutex::new(Vec::<CompletedTrackEvent>::new()));
        let completed_c = completed.clone();
        let mgr = make_manager(resolver.clone(), Some(&base_url), DownloadManagerConfig::default())
            .with_on_track_completed(Arc::new(move |ev| completed_c.lock().push(ev)));

        let opts = DownloadOptions {
            output_dir: dir.to_string_lossy().into(),
            format: AudioFormat::Mp3,
            overwrite: false,
            save_lrc: true,
            fetch_lyrics: true,
            ..Default::default()
        };

        let track = sample_track("sk1", "Already Here", None);
        let dest =
            resolve_track_output_path("all_downloaded", "All Downloaded Songs", 1, 1, &track, &opts);
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
        std::fs::write(&dest, &audio).unwrap();

        let lrc = sidecar_lrc_path(&dest);
        assert!(!lrc.exists());

        mgr.enqueue(track.clone(), "all_downloaded", "All Downloaded Songs", 1, 1, opts.clone())
            .await;
        let summary = wait_for_finished(&mgr, Duration::from_secs(5)).await;
        assert_eq!(summary.tasks[0].status, TrackStatus::Skipped);
        assert_eq!(cfg.audio_requests.load(Ordering::SeqCst), 0);
        assert_eq!(resolver.total_resolve_calls.load(Ordering::SeqCst), 0);
        assert!(lrc.is_file(), "missing .lrc sidecar should be backfilled");

        {
            let evs = completed.lock();
            assert_eq!(evs.len(), 1);
            assert!(evs[0].was_skipped);
            assert!(evs[0].lrc_backfilled);
        }

        // With `overwrite: true`, it re-downloads even if > 50 KB exists
        mgr.clear_completed();
        let mut overwrite_opts = opts;
        overwrite_opts.overwrite = true;
        overwrite_opts.fetch_lyrics = false;
        overwrite_opts.save_lrc = false;
        mgr.enqueue(track, "all_downloaded", "All Downloaded Songs", 1, 1, overwrite_opts)
            .await;
        let ow_summary = wait_for_finished(&mgr, Duration::from_secs(5)).await;
        assert_eq!(ow_summary.tasks[0].status, TrackStatus::Completed);
        assert!(cfg.audio_requests.load(Ordering::SeqCst) >= 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn handles_non_range_200_ok_server_fallback() {
        let dir = std::env::temp_dir().join(format!("opentunes_mgr_200_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        let audio = make_minimal_mp3_bytes(8);
        let mut cfg = MockServerConfig::new(audio.clone());
        cfg.ignore_range_header = true;
        let (base_url, _server) = spawn_mock_http_server(cfg.clone()).await;

        let resolver = Arc::new(MockStreamResolver::new(&base_url, None));
        let mgr = make_manager(
            resolver,
            None,
            DownloadManagerConfig {
                chunk_size_bytes: 1024,
                ..Default::default()
            },
        );

        let opts = DownloadOptions {
            output_dir: dir.to_string_lossy().into(),
            fetch_lyrics: false,
            save_lrc: false,
            embed_cover: false,
            ..Default::default()
        };
        let track = sample_track("ok200", "Full Body", None);
        mgr.enqueue(track.clone(), "all_downloaded", "All Downloaded Songs", 1, 1, opts.clone())
            .await;
        let summary = wait_for_finished(&mgr, Duration::from_secs(5)).await;
        assert_eq!(summary.tasks[0].status, TrackStatus::Completed);
        assert_eq!(cfg.audio_requests.load(Ordering::SeqCst), 1);

        let dest =
            resolve_track_output_path("all_downloaded", "All Downloaded Songs", 1, 1, &track, &opts);
        assert!(dest.is_file());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn dynamic_concurrency_scale_up_and_pause_slot_release_unblock_queued_tasks() {
        let dir = std::env::temp_dir().join(format!("opentunes_mgr_dyn_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        let audio = make_minimal_mp3_bytes(16); // ~6.6KB -> 7 chunks of 1024 bytes
        let mut cfg = MockServerConfig::new(audio.clone());
        cfg.delay_per_chunk = Duration::from_millis(35);
        let (base_url, _server) = spawn_mock_http_server(cfg.clone()).await;

        let resolver = Arc::new(MockStreamResolver::new(&base_url, Some(audio.len() as u64)));
        let mgr = make_manager(
            resolver,
            None,
            DownloadManagerConfig {
                initial_concurrency: 1,
                chunk_size_bytes: 1024,
                ..Default::default()
            },
        );

        let opts = DownloadOptions {
            output_dir: dir.to_string_lossy().into(),
            concurrent_downloads: 1,
            fetch_lyrics: false,
            save_lrc: false,
            embed_cover: false,
            ..Default::default()
        };

        let id1 = mgr
            .enqueue(sample_track("d1", "First Slow", None), "pl_d", "Dyn", 1, 5, opts.clone())
            .await;
        let _id2 = mgr
            .enqueue(sample_track("d2", "Second Queued", None), "pl_d", "Dyn", 2, 5, opts.clone())
            .await;

        // Wait until track 1 starts writing .part, then pause track 1 -> slot frees up so track 2 completes!
        let t1_part = partial_download_path(&resolve_track_output_path(
            "pl_d",
            "Dyn",
            1,
            5,
            &sample_track("d1", "First Slow", None),
            &opts,
        ));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline && !t1_part.is_file() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(mgr.pause_task(&id1).await);

        let d2_deadline = tokio::time::Instant::now() + Duration::from_secs(4);
        while tokio::time::Instant::now() < d2_deadline {
            if mgr.summary().completed_count == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert_eq!(
            mgr.summary().completed_count,
            1,
            "pausing task 1 must release slot so task 2 completes"
        );

        // Now scale concurrency dynamically up to 4 and enqueue 4 more tracks + resume task 1
        mgr.set_concurrency(4);
        assert_eq!(mgr.current_concurrency(), 4);
        cfg.peak_in_flight.store(0, Ordering::SeqCst);
        for i in 3..=5 {
            mgr.enqueue(
                sample_track(&format!("d{i}"), &format!("Burst {i}"), None),
                "pl_d",
                "Dyn",
                i,
                5,
                DownloadOptions {
                    concurrent_downloads: 4,
                    ..opts.clone()
                },
            )
            .await;
        }
        assert!(mgr.resume_task(&id1).await);
        wait_for_finished(&mgr, Duration::from_secs(5)).await;
        assert_eq!(mgr.summary().completed_count, 5);
        assert!(cfg.peak_in_flight.load(Ordering::SeqCst) >= 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn redownloads_undersized_corrupt_file_and_reports_failed_after_503_retries() {
        let dir = std::env::temp_dir().join(format!("opentunes_mgr_fail_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        // 1. Corrupt tiny file (<= 50 KB) with overwrite=false MUST be re-downloaded
        let audio = make_minimal_mp3_bytes(6);
        let cfg_ok = MockServerConfig::new(audio.clone());
        let (ok_url, _s1) = spawn_mock_http_server(cfg_ok.clone()).await;
        let resolver_ok = Arc::new(MockStreamResolver::new(&ok_url, Some(audio.len() as u64)));
        let mgr_ok = make_manager(resolver_ok, None, DownloadManagerConfig::default());

        let opts = DownloadOptions {
            output_dir: dir.to_string_lossy().into(),
            overwrite: false,
            fetch_lyrics: false,
            save_lrc: false,
            embed_cover: false,
            ..Default::default()
        };
        let track = sample_track("tiny", "Corrupt Stub", None);
        let dest =
            resolve_track_output_path("all_downloaded", "All Downloaded Songs", 1, 1, &track, &opts);
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
        std::fs::write(&dest, b"tiny_corrupt_bytes").unwrap();

        mgr_ok
            .enqueue(track, "all_downloaded", "All Downloaded Songs", 1, 1, opts.clone())
            .await;
        let sum_ok = wait_for_finished(&mgr_ok, Duration::from_secs(5)).await;
        assert_eq!(sum_ok.tasks[0].status, TrackStatus::Completed);
        assert!(cfg_ok.audio_requests.load(Ordering::SeqCst) >= 1);

        // 2. Persistent 503 exhausts retries and transitions cleanly to TrackStatus::Failed
        let mut cfg_err = MockServerConfig::new(audio);
        cfg_err.always_503 = true;
        let (err_url, _s2) = spawn_mock_http_server(cfg_err.clone()).await;
        let resolver_err = Arc::new(MockStreamResolver::new(&err_url, None));
        let mgr_err = make_manager(
            resolver_err,
            None,
            DownloadManagerConfig {
                max_retries: 2,
                retry_base_delay_ms: 5,
                ..Default::default()
            },
        );
        mgr_err
            .enqueue(
                sample_track("f503", "Broken Upstream", None),
                "all_downloaded",
                "All Downloaded Songs",
                1,
                1,
                opts,
            )
            .await;
        let sum_err = wait_for_finished(&mgr_err, Duration::from_secs(5)).await;
        assert_eq!(sum_err.tasks[0].status, TrackStatus::Failed);
        assert!(sum_err.tasks[0].error_message.is_some());
        assert_eq!(cfg_err.audio_requests.load(Ordering::SeqCst), 3); // 1 initial + 2 retries

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn transcodes_wav_stream_to_tagged_flac_with_lrc_via_download_manager() {
        let dir = std::env::temp_dir().join(format!("opentunes_mgr_flac_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        let wav_path = dir.join("source.wav");
        {
            let spec = hound::WavSpec {
                channels: 2,
                sample_rate: 44_100,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            };
            let mut w = hound::WavWriter::create(&wav_path, spec).unwrap();
            for i in 0..2_205 {
                let s = ((i as f32 * 440.0 * std::f32::consts::TAU / 44_100.0).sin() * 10_000.0)
                    as i16;
                w.write_sample(s).unwrap();
                w.write_sample(s).unwrap();
            }
            w.finalize().unwrap();
        }
        let wav_bytes = std::fs::read(&wav_path).unwrap();

        let cfg = MockServerConfig::new(wav_bytes.clone());
        let (base_url, _server) = spawn_mock_http_server(cfg).await;
        let resolver = Arc::new(
            MockStreamResolver::new(&base_url, Some(wav_bytes.len() as u64))
                .with_format("audio/wav", "wav"),
        );
        let mgr = make_manager(
            resolver,
            Some(&base_url),
            DownloadManagerConfig {
                chunk_size_bytes: 2048,
                ..Default::default()
            },
        );

        let opts = DownloadOptions {
            output_dir: dir.to_string_lossy().into(),
            format: AudioFormat::Flac,
            save_lrc: true,
            fetch_lyrics: true,
            embed_cover: true,
            ..Default::default()
        };
        let track = sample_track("fl1", "Lossless Dawn", Some(&base_url));
        mgr.enqueue(track.clone(), "all_downloaded", "All Downloaded Songs", 1, 1, opts.clone())
            .await;

        let summary = wait_for_finished(&mgr, Duration::from_secs(5)).await;
        assert_eq!(summary.tasks[0].status, TrackStatus::Completed);

        let dest =
            resolve_track_output_path("all_downloaded", "All Downloaded Songs", 1, 1, &track, &opts);
        assert!(dest.is_file());
        let tagged = Probe::open(&dest).unwrap().guess_file_type().unwrap().read().unwrap();
        let tag = tagged.primary_tag().expect("vorbis comment tag");
        assert_eq!(tag.title().as_deref(), Some("Lossless Dawn"));
        assert_eq!(tag.pictures().len(), 1);
        assert!(sidecar_lrc_path(&dest).is_file());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
