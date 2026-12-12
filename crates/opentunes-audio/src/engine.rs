//! Low-latency pure-Rust `PlaybackEngine` coordinating decoding, output, queue/shuffle, SMTC, and clock anchors.

use crate::decoder::{DecoderTelemetry, SymphoniaOpusSource};
use crate::range_reader::ProgressiveRangeReader;
use crate::shuffle::PlaybackQueueReducer;
use crate::smtc::{MediaControlAction, MediaControlsBridge, MediaControlsConfig};
use once_cell::sync::Lazy;
use opentunes_model::{
    AppError, AppResult, PlaybackClockAnchor, PlaybackSnapshot, StreamResolver, TrackMetadata,
};
use parking_lot::Mutex;
use reqwest::Client;
use rodio::{OutputStream, Sink};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc as std_mpsc, Arc};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc as tokio_mpsc, watch};

/// Default settle delay (280ms) before pre-warming the next track's stream.
pub const DEFAULT_PREWARM_SETTLE_MS: u64 = 280;

static ENGINE_EPOCH: Lazy<Instant> = Lazy::new(Instant::now);

/// Monotonic millisecond timestamp relative to process/engine epoch.
pub fn monotonic_now_ms() -> u64 {
    ENGINE_EPOCH.elapsed().as_millis() as u64
}

/// Smoothly interpolates `PlaybackClockAnchor` for 60–144Hz+ scrubber and lyric sync.
pub fn interpolate_clock_anchor(anchor: &PlaybackClockAnchor, now_monotonic_ms: u64) -> u64 {
    if !anchor.is_playing {
        return anchor.position_ms;
    }
    let elapsed_ms = now_monotonic_ms.saturating_sub(anchor.captured_monotonic_ms);
    let scaled = ((elapsed_ms as f64) * f64::from(anchor.playback_speed.max(0.0))).round() as u64;
    let raw = anchor.position_ms.saturating_add(scaled);
    if anchor.duration_ms > 0 {
        raw.min(anchor.duration_ms)
    } else {
        raw
    }
}

/// Configuration for `PlaybackEngine`.
#[derive(Debug, Clone)]
pub struct PlaybackEngineConfig {
    pub prewarm_settle_ms: u64,
    pub prefer_headless_audio: bool,
    pub smtc: MediaControlsConfig,
    pub shuffle_seed: Option<u64>,
}

impl Default for PlaybackEngineConfig {
    fn default() -> Self {
        Self {
            prewarm_settle_ms: DEFAULT_PREWARM_SETTLE_MS,
            prefer_headless_audio: false,
            smtc: MediaControlsConfig::default(),
            shuffle_seed: None,
        }
    }
}

enum AudioCmd {
    LoadAndPlay {
        source: Box<SymphoniaOpusSource>,
        volume: f32,
        reply: std_mpsc::Sender<AppResult<()>>,
    },
    Play,
    Pause,
    Stop {
        reply: Option<std_mpsc::Sender<()>>,
    },
    SetVolume(f32),
    Seek {
        position: Duration,
        reply: std_mpsc::Sender<AppResult<()>>,
    },
    IsSinkEmpty {
        reply: std_mpsc::Sender<bool>,
    },
    Shutdown,
}

struct AudioThreadClient {
    tx: std_mpsc::Sender<AudioCmd>,
    is_headless: bool,
    join: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl AudioThreadClient {
    fn spawn(prefer_headless: bool) -> Self {
        let (tx, rx) = std_mpsc::channel::<AudioCmd>();
        let (ready_tx, ready_rx) = std_mpsc::channel::<bool>();

        let handle = std::thread::Builder::new()
            .name("opentunes-audio-output".into())
            .spawn(move || {
                let mut hw = if prefer_headless {
                    None
                } else {
                    match OutputStream::try_default() {
                        Ok((stream, stream_handle)) => match Sink::try_new(&stream_handle) {
                            Ok(sink) => Some((stream, stream_handle, sink)),
                            Err(err) => {
                                tracing::warn!("failed to create audio sink, falling back to headless: {err}");
                                None
                            }
                        },
                        Err(err) => {
                            tracing::warn!("no audio output device available, using headless playback: {err}");
                            None
                        }
                    }
                };

                let is_headless = hw.is_none();
                let _ = ready_tx.send(is_headless);

                let mut headless_source: Option<Box<SymphoniaOpusSource>> = None;

                while let Ok(cmd) = rx.recv() {
                    match cmd {
                        AudioCmd::LoadAndPlay {
                            source,
                            volume,
                            reply,
                        } => {
                            if let Some((_, ref stream_handle, ref mut active_sink)) = hw {
                                active_sink.stop();
                                match Sink::try_new(stream_handle) {
                                    Ok(new_sink) => {
                                        new_sink.set_volume(volume);
                                        new_sink.append(*source);
                                        new_sink.play();
                                        *active_sink = new_sink;
                                        let _ = reply.send(Ok(()));
                                    }
                                    Err(err) => {
                                        let _ = reply.send(Err(AppError::AudioDevice(format!(
                                            "failed to initialize sink: {err}"
                                        ))));
                                    }
                                }
                            } else {
                                headless_source = Some(source);
                                let _ = reply.send(Ok(()));
                            }
                        }
                        AudioCmd::Play => {
                            if let Some((_, _, ref sink)) = hw {
                                sink.play();
                            }
                        }
                        AudioCmd::Pause => {
                            if let Some((_, _, ref sink)) = hw {
                                sink.pause();
                            }
                        }
                        AudioCmd::Stop { reply } => {
                            if let Some((_, _, ref sink)) = hw {
                                sink.stop();
                            }
                            headless_source = None;
                            if let Some(tx) = reply {
                                let _ = tx.send(());
                            }
                        }
                        AudioCmd::SetVolume(vol) => {
                            if let Some((_, _, ref sink)) = hw {
                                sink.set_volume(vol);
                            }
                        }
                        AudioCmd::Seek { position, reply } => {
                            if let Some((_, _, ref sink)) = hw {
                                let res = sink
                                    .try_seek(position)
                                    .map_err(|e| AppError::AudioDecode(format!("seek failed: {e}")));
                                let _ = reply.send(res);
                            } else if let Some(ref mut src) = headless_source {
                                use rodio::Source;
                                let res = src
                                    .try_seek(position)
                                    .map_err(|e| AppError::AudioDecode(format!("seek failed: {e}")));
                                let _ = reply.send(res);
                            } else {
                                let _ = reply.send(Ok(()));
                            }
                        }
                        AudioCmd::IsSinkEmpty { reply } => {
                            let empty = hw
                                .as_ref()
                                .map(|(_, _, s)| s.empty())
                                .unwrap_or(false);
                            let _ = reply.send(empty);
                        }
                        AudioCmd::Shutdown => {
                            if let Some((_, _, ref sink)) = hw {
                                sink.stop();
                            }
                            break;
                        }
                    }
                }
            })
            .ok();

        let is_headless = ready_rx.recv().unwrap_or(true);
        Self {
            tx,
            is_headless,
            join: Mutex::new(handle),
        }
    }

    fn send(&self, cmd: AudioCmd) {
        let _ = self.tx.send(cmd);
    }

    fn is_sink_empty(&self) -> bool {
        if self.is_headless {
            return false;
        }
        let (tx, rx) = std_mpsc::channel();
        if self.tx.send(AudioCmd::IsSinkEmpty { reply: tx }).is_err() {
            return false;
        }
        rx.recv().unwrap_or(false)
    }
}

struct EngineState {
    reducer: PlaybackQueueReducer,
    is_playing: bool,
    is_buffering: bool,
    volume: f32,
    muted: bool,
    clock_anchor: PlaybackClockAnchor,
    error_message: Option<String>,
    last_start_latency_ms: Option<u64>,
    active_telemetry: Option<Arc<DecoderTelemetry>>,
    prewarm_task: Option<tokio::task::JoinHandle<()>>,
}

impl EngineState {
    fn to_snapshot(&self) -> PlaybackSnapshot {
        let mut anchor = self.clock_anchor;
        if let Some(ref telemetry) = self.active_telemetry {
            if !self.is_buffering {
                if anchor.duration_ms == 0 {
                    anchor.duration_ms = telemetry.duration_ms();
                }
                let sample_pos = telemetry.position_ms();
                if sample_pos > 0 && self.is_playing {
                    // Only prefer live sample counter if hardware decoder has pulled samples past current anchor.
                    let interp = interpolate_clock_anchor(&anchor, monotonic_now_ms());
                    if sample_pos.abs_diff(interp) < 500 && sample_pos >= anchor.position_ms {
                        anchor.position_ms = sample_pos;
                        anchor.captured_monotonic_ms = monotonic_now_ms();
                    }
                }
            }
        }
        anchor.is_playing = self.is_playing && !self.is_buffering;

        PlaybackSnapshot {
            current_track: self.reducer.current_track().cloned(),
            is_playing: self.is_playing,
            is_buffering: self.is_buffering,
            clock_anchor: anchor,
            shuffle: self.reducer.shuffle,
            repeat_mode: self.reducer.repeat_mode,
            volume: self.volume,
            muted: self.muted,
            queue: self.reducer.queue.clone(),
            current_queue_index: self.reducer.current_index,
            active_playlist_id: self.reducer.active_playlist_id.clone(),
            error_message: self.error_message.clone(),
            last_start_latency_ms: self.last_start_latency_ms,
        }
    }
}

struct EngineInner {
    client: Client,
    resolver: Option<Arc<dyn StreamResolver>>,
    config: PlaybackEngineConfig,
    audio: AudioThreadClient,
    smtc: MediaControlsBridge,
    media_tx: tokio_mpsc::UnboundedSender<MediaControlAction>,
    state: Mutex<EngineState>,
    snapshot_tx: watch::Sender<PlaybackSnapshot>,
    play_generation: AtomicU64,
    prewarm_generation: AtomicU64,
    shutdown: AtomicBool,
}

impl Drop for EngineInner {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        if let Some(handle) = self.state.lock().prewarm_task.take() {
            handle.abort();
        }
        self.audio.send(AudioCmd::Shutdown);
        if let Some(join) = self.join_audio_handle() {
            let _ = join.join();
        }
    }
}

impl EngineInner {
    fn join_audio_handle(&self) -> Option<std::thread::JoinHandle<()>> {
        self.audio.join.lock().take()
    }

    fn effective_volume(volume: f32, muted: bool) -> f32 {
        if muted {
            0.0
        } else {
            volume.clamp(0.0, 1.0)
        }
    }

    fn emit_snapshot(&self) -> PlaybackSnapshot {
        let snap = self.state.lock().to_snapshot();
        let _ = self.snapshot_tx.send(snap.clone());
        snap
    }

    fn sync_smtc(&self, snap: &PlaybackSnapshot) {
        self.smtc.update_metadata(snap.current_track.as_ref());
        self.smtc.update_playback(
            snap.is_playing,
            snap.clock_anchor.position_ms,
            snap.current_track.is_some(),
        );
    }

    fn current_position_ms(&self) -> u64 {
        let guard = self.state.lock();
        let now = monotonic_now_ms();
        let interp = interpolate_clock_anchor(&guard.clock_anchor, now);
        if !self.audio.is_headless {
            if let Some(ref telemetry) = guard.active_telemetry {
                let decoded = telemetry.position_ms();
                if decoded > 0 && guard.is_playing {
                    return decoded.max(guard.clock_anchor.position_ms);
                }
            }
        }
        interp
    }

    fn schedule_prewarm(self: &Arc<Self>) {
        let Some(ref resolver) = self.resolver else {
            return;
        };

        let gen = self.prewarm_generation.fetch_add(1, Ordering::AcqRel) + 1;
        let settle = Duration::from_millis(self.config.prewarm_settle_ms);
        let resolver = resolver.clone();
        let weak = Arc::downgrade(self);

        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };

        let handle = rt.spawn(async move {
            tokio::time::sleep(settle).await;
            let Some(engine) = weak.upgrade() else {
                return;
            };
            if engine.shutdown.load(Ordering::Acquire)
                || engine.prewarm_generation.load(Ordering::Acquire) != gen
            {
                return;
            }

            let next_track = {
                let guard = engine.state.lock();
                if !guard.is_playing {
                    return;
                }
                let next_idx = guard.reducer.peek_next_index();
                match (next_idx, guard.reducer.current_index) {
                    (Some(idx), Some(cur)) if idx == cur => None,
                    (Some(idx), _) => guard.reducer.queue.get(idx).cloned(),
                    _ => None,
                }
            };

            let Some(track) = next_track else {
                return;
            };
            if track
                .local_path
                .as_deref()
                .is_some_and(|p| !p.trim().is_empty() && Path::new(p).is_file())
            {
                return;
            }
            let _ = resolver.resolve_stream(&track, false).await;
        });

        let mut guard = self.state.lock();
        if let Some(prev) = guard.prewarm_task.replace(handle) {
            prev.abort();
        }
    }

    fn cancel_prewarm(&self) {
        self.prewarm_generation.fetch_add(1, Ordering::AcqRel);
        if let Some(prev) = self.state.lock().prewarm_task.take() {
            prev.abort();
        }
    }

    async fn open_source_once(
        &self,
        track: &TrackMetadata,
        force_refresh: bool,
        gen: u64,
    ) -> Result<(Box<SymphoniaOpusSource>, Option<String>), AppError> {
        if let Some(local_str) = track.local_path.as_deref().filter(|p| !p.trim().is_empty()) {
            let path = Path::new(local_str).to_path_buf();
            if path.is_file() {
                let ext = path
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(str::to_string);
                let src = tokio::task::spawn_blocking(move || {
                    let reader = ProgressiveRangeReader::open_file(&path)?;
                    SymphoniaOpusSource::open_media_source(Box::new(reader), ext.as_deref())
                })
                .await
                .map_err(|e| AppError::AudioDecode(format!("decoder task panicked: {e}")))??;
                return Ok((Box::new(src), None));
            }
        }

        let Some(ref resolver) = self.resolver else {
            return Err(AppError::StreamUnavailable(
                "no stream resolver configured for remote track".into(),
            ));
        };

        let resolved = resolver.resolve_stream(track, force_refresh).await?;
        if self.play_generation.load(Ordering::Acquire) != gen {
            return Err(AppError::Cancelled);
        }

        let resolved_url = resolved.stream_url.clone();
        let hint = if !resolved.mime_type.trim().is_empty() {
            Some(resolved.mime_type.clone())
        } else if !resolved.codec.trim().is_empty() {
            Some(resolved.codec.clone())
        } else {
            None
        };

        let reader = match ProgressiveRangeReader::open_http(
            self.client.clone(),
            resolved,
            Some(track.clone()),
            Some(resolver.clone()),
        )
        .await
        {
            Ok(r) => r,
            Err(e) => {
                resolver.invalidate_url(&resolved_url);
                return Err(AppError::StreamUnavailable(format!("{e} (url={resolved_url})")));
            }
        };

        if self.play_generation.load(Ordering::Acquire) != gen {
            return Err(AppError::Cancelled);
        }

        let hint_for_block = hint.clone();
        let src = match tokio::task::spawn_blocking(move || {
            let is_mp4 = hint_for_block.as_deref().is_some_and(|h| {
                let low = h.to_ascii_lowercase();
                low.contains("mp4") || low.contains("m4a") || low.contains("aac")
            });
            let _probe_guard = if is_mp4 {
                reader.probe_unseekable_guard()
            } else {
                None
            };
            SymphoniaOpusSource::open_media_source(Box::new(reader), hint_for_block.as_deref())
        })
        .await
        .map_err(|e| AppError::AudioDecode(format!("decoder task panicked: {e}")))?
        {
            Ok(s) => s,
            Err(e) => {
                resolver.invalidate_url(&resolved_url);
                return Err(AppError::AudioDecode(format!("{e}")));
            }
        };

        Ok((Box::new(src), Some(resolved_url)))
    }

    async fn load_and_play_current(self: &Arc<Self>, gen: u64) -> AppResult<PlaybackSnapshot> {
        let track = {
            let mut guard = self.state.lock();
            let Some(t) = guard.reducer.current_track().cloned() else {
                guard.is_playing = false;
                guard.is_buffering = false;
                guard.active_telemetry = None;
                guard.clock_anchor = PlaybackClockAnchor::default();
                let snap = guard.to_snapshot();
                drop(guard);
                self.audio.send(AudioCmd::Stop { reply: None });
                let _ = self.snapshot_tx.send(snap.clone());
                self.sync_smtc(&snap);
                return Ok(snap);
            };
            guard.is_buffering = true;
            guard.is_playing = false;
            guard.error_message = None;
            guard.active_telemetry = None;
            guard.clock_anchor = PlaybackClockAnchor {
                position_ms: 0,
                duration_ms: (t.duration_seconds.max(0.0) * 1000.0).round() as u64,
                captured_monotonic_ms: monotonic_now_ms(),
                is_playing: false,
                playback_speed: 1.0,
            };
            let snap = guard.to_snapshot();
            let _ = self.snapshot_tx.send(snap);
            t
        };

        self.cancel_prewarm();
        let started = Instant::now();

        let is_local = track
            .local_path
            .as_deref()
            .is_some_and(|p| !p.trim().is_empty() && Path::new(p).is_file());

        let mut source_res = self.open_source_once(&track, false, gen).await;

        // 1x auto-retry on stream error for remote streams.
        if let Err(ref err) = source_res {
            if !is_local
                && !matches!(err, AppError::Cancelled)
                && self.play_generation.load(Ordering::Acquire) == gen
            {
                source_res = self.open_source_once(&track, true, gen).await;
            }
        }

        let (source, _) = match source_res {
            Ok(pair) => pair,
            Err(AppError::Cancelled) => return Ok(self.emit_snapshot()),
            Err(err) => {
                if self.play_generation.load(Ordering::Acquire) == gen {
                    let mut guard = self.state.lock();
                    guard.is_buffering = false;
                    guard.is_playing = false;
                    guard.clock_anchor.is_playing = false;
                    guard.error_message = Some(err.to_string());
                    let snap = guard.to_snapshot();
                    drop(guard);
                    let _ = self.snapshot_tx.send(snap.clone());
                    self.sync_smtc(&snap);
                }
                return Err(err);
            }
        };

        if self.play_generation.load(Ordering::Acquire) != gen {
            return Ok(self.emit_snapshot());
        }

        let telemetry = source.telemetry();
        let decoded_duration_ms = telemetry.duration_ms();
        let fallback_duration_ms = (track.duration_seconds.max(0.0) * 1000.0).round() as u64;
        let duration_ms = if decoded_duration_ms > 0 {
            decoded_duration_ms
        } else {
            fallback_duration_ms
        };

        let vol = {
            let guard = self.state.lock();
            Self::effective_volume(guard.volume, guard.muted)
        };

        let (reply_tx, reply_rx) = std_mpsc::channel();
        self.audio.send(AudioCmd::LoadAndPlay {
            source,
            volume: vol,
            reply: reply_tx,
        });
        let load_res = tokio::task::spawn_blocking(move || reply_rx.recv())
            .await
            .map_err(|e| AppError::AudioDevice(format!("audio thread recv failed: {e}")))?
            .map_err(|_| AppError::AudioDevice("audio output thread exited".into()))?;
        load_res?;

        if self.play_generation.load(Ordering::Acquire) != gen {
            return Ok(self.emit_snapshot());
        }

        let latency_ms = started.elapsed().as_millis() as u64;
        let snap = {
            let mut guard = self.state.lock();
            guard.active_telemetry = Some(telemetry);
            guard.is_buffering = false;
            guard.is_playing = true;
            guard.error_message = None;
            guard.last_start_latency_ms = Some(latency_ms);
            guard.clock_anchor = PlaybackClockAnchor {
                position_ms: 0,
                duration_ms,
                captured_monotonic_ms: monotonic_now_ms(),
                is_playing: true,
                playback_speed: 1.0,
            };
            guard.to_snapshot()
        };

        let _ = self.snapshot_tx.send(snap.clone());
        self.sync_smtc(&snap);
        self.schedule_prewarm();
        Ok(snap)
    }

    async fn stop_playback(&self) -> PlaybackSnapshot {
        self.play_generation.fetch_add(1, Ordering::AcqRel);
        self.cancel_prewarm();
        let (ack_tx, ack_rx) = std_mpsc::channel();
        self.audio.send(AudioCmd::Stop {
            reply: Some(ack_tx),
        });
        let _ = tokio::task::spawn_blocking(move || ack_rx.recv_timeout(Duration::from_millis(500)))
            .await;
        let snap = {
            let mut guard = self.state.lock();
            guard.is_playing = false;
            guard.is_buffering = false;
            guard.active_telemetry = None;
            guard.clock_anchor.is_playing = false;
            guard.clock_anchor.position_ms = 0;
            guard.clock_anchor.captured_monotonic_ms = monotonic_now_ms();
            guard.to_snapshot()
        };
        let _ = self.snapshot_tx.send(snap.clone());
        self.sync_smtc(&snap);
        snap
    }
}

/// Pure-Rust playback engine managing decoding, `rodio` output, queue/shuffle, pre-warming, and clock anchors.
#[derive(Clone)]
pub struct PlaybackEngine {
    inner: Arc<EngineInner>,
}

impl PlaybackEngine {
    /// Creates a new `PlaybackEngine` using default audio output (falling back gracefully when headless).
    pub fn new(client: Client, resolver: Option<Arc<dyn StreamResolver>>) -> Self {
        Self::with_config(client, resolver, PlaybackEngineConfig::default())
    }

    /// Creates a new `PlaybackEngine` with explicit configuration.
    pub fn with_config(
        client: Client,
        resolver: Option<Arc<dyn StreamResolver>>,
        config: PlaybackEngineConfig,
    ) -> Self {
        let reducer = match config.shuffle_seed {
            Some(seed) => PlaybackQueueReducer::with_shuffle_seed(seed),
            None => PlaybackQueueReducer::new(),
        };
        let initial_state = EngineState {
            reducer,
            is_playing: false,
            is_buffering: false,
            volume: 1.0,
            muted: false,
            clock_anchor: PlaybackClockAnchor::default(),
            error_message: None,
            last_start_latency_ms: None,
            active_telemetry: None,
            prewarm_task: None,
        };
        let (snapshot_tx, _) = watch::channel(initial_state.to_snapshot());
        let audio = AudioThreadClient::spawn(config.prefer_headless_audio);
        let (media_tx, mut media_rx) = tokio_mpsc::unbounded_channel::<MediaControlAction>();
        let media_tx_for_cb = media_tx.clone();
        let smtc = MediaControlsBridge::new(config.smtc.clone(), move |action| {
            let _ = media_tx_for_cb.send(action);
        });

        let inner = Arc::new(EngineInner {
            client,
            resolver,
            config,
            audio,
            smtc,
            media_tx,
            state: Mutex::new(initial_state),
            snapshot_tx,
            play_generation: AtomicU64::new(0),
            prewarm_generation: AtomicU64::new(0),
            shutdown: AtomicBool::new(false),
        });

        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            // Monitor playback progress & track completion without 10 Hz full-queue cloning storms.
            let weak_mon = Arc::downgrade(&inner);
            rt.spawn(async move {
                let mut ticker = tokio::time::interval(Duration::from_millis(100));
                let mut drift_check_ticks: u32 = 0;
                loop {
                    ticker.tick().await;
                    let Some(engine_inner) = weak_mon.upgrade() else {
                        break;
                    };
                    if engine_inner.shutdown.load(Ordering::Acquire) {
                        break;
                    }

                    let (play_gen, playing, buffering, telemetry, duration_ms, anchor_pos) = {
                        let g = engine_inner.state.lock();
                        (
                            engine_inner.play_generation.load(Ordering::Acquire),
                            g.is_playing,
                            g.is_buffering,
                            g.active_telemetry.clone(),
                            g.clock_anchor.duration_ms,
                            interpolate_clock_anchor(&g.clock_anchor, monotonic_now_ms()),
                        )
                    };

                    if !playing || buffering {
                        drift_check_ticks = 0;
                        continue;
                    }

                    let finished = if engine_inner.audio.is_headless {
                        duration_ms > 0 && anchor_pos >= duration_ms
                    } else {
                        telemetry.as_ref().is_some_and(|t| t.is_finished())
                            || engine_inner.audio.is_sink_empty()
                    };

                    if finished {
                        drift_check_ticks = 0;
                        let engine = PlaybackEngine {
                            inner: engine_inner,
                        };
                        let _ = engine.advance_on_track_end_for_generation(play_gen).await;
                    } else {
                        drift_check_ticks = drift_check_ticks.saturating_add(1);
                        if drift_check_ticks >= 30 {
                            drift_check_ticks = 0;
                            if let Some(ref t) = telemetry {
                                let hw_pos = t.position_ms();
                                if hw_pos > 0 && hw_pos.abs_diff(anchor_pos) > 350 {
                                    let _ = engine_inner.emit_snapshot();
                                }
                            }
                        }
                    }
                }
            });

            // Handle OS media key / SMTC / MPRIS events.
            let weak_media = Arc::downgrade(&inner);
            rt.spawn(async move {
                while let Some(action) = media_rx.recv().await {
                    let Some(engine_inner) = weak_media.upgrade() else {
                        break;
                    };
                    if engine_inner.shutdown.load(Ordering::Acquire) {
                        break;
                    }
                    let engine = PlaybackEngine {
                        inner: engine_inner,
                    };
                    match action {
                        MediaControlAction::Play => {
                            if !engine.snapshot().is_playing {
                                let _ = engine.toggle_play_pause().await;
                            }
                        }
                        MediaControlAction::Pause => {
                            if engine.snapshot().is_playing {
                                let _ = engine.toggle_play_pause().await;
                            }
                        }
                        MediaControlAction::Toggle => {
                            let _ = engine.toggle_play_pause().await;
                        }
                        MediaControlAction::Next => {
                            let _ = engine.skip_next().await;
                        }
                        MediaControlAction::Previous => {
                            let _ = engine.skip_previous().await;
                        }
                        MediaControlAction::Stop => {
                            let _ = engine.inner.stop_playback().await;
                        }
                        MediaControlAction::SeekForward => {
                            let _ = engine.seek_by(10_000).await;
                        }
                        MediaControlAction::SeekBackward => {
                            let _ = engine.seek_by(-10_000).await;
                        }
                        MediaControlAction::SeekBy(delta) => {
                            let _ = engine.seek_by(delta).await;
                        }
                        MediaControlAction::SetPosition(pos) => {
                            let _ = engine.seek_to(pos).await;
                        }
                        MediaControlAction::SetVolume(vol) => {
                            let _ = engine.set_volume(vol).await;
                        }
                    }
                }
            });
        }

        Self { inner }
    }

    /// Creates a headless-forced `PlaybackEngine` suitable for CI and automated unit tests.
    pub fn new_headless(client: Client, resolver: Option<Arc<dyn StreamResolver>>) -> Self {
        Self::with_config(
            client,
            resolver,
            PlaybackEngineConfig {
                prefer_headless_audio: true,
                smtc: MediaControlsConfig {
                    headless_fallback: true,
                    ..Default::default()
                },
                ..Default::default()
            },
        )
    }

    pub fn is_headless_audio(&self) -> bool {
        self.inner.audio.is_headless
    }

    pub fn snapshot(&self) -> PlaybackSnapshot {
        self.inner.state.lock().to_snapshot()
    }

    pub fn subscribe_snapshots(&self) -> watch::Receiver<PlaybackSnapshot> {
        self.inner.snapshot_tx.subscribe()
    }

    pub async fn play_track(&self, track: TrackMetadata) -> AppResult<PlaybackSnapshot> {
        self.play_playlist(vec![track], 0, None).await
    }

    pub async fn play_playlist(
        &self,
        tracks: Vec<TrackMetadata>,
        start_index: usize,
        playlist_id: Option<String>,
    ) -> AppResult<PlaybackSnapshot> {
        let gen = self.inner.play_generation.fetch_add(1, Ordering::AcqRel) + 1;
        {
            let mut guard = self.inner.state.lock();
            let start = if tracks.is_empty() {
                None
            } else {
                Some(start_index.min(tracks.len() - 1))
            };
            guard.reducer.set_queue(tracks, start, playlist_id);
        }
        self.inner.load_and_play_current(gen).await
    }

    /// Attempts playback from a randomized candidate list (`Random Dice`), automatically advancing
    /// past unplayable/geo-locked entries up to `max_attempts` instead of failing on one bad track.
    pub async fn play_random_mix(
        &self,
        tracks: Vec<TrackMetadata>,
    ) -> AppResult<PlaybackSnapshot> {
        if tracks.is_empty() {
            return Err(AppError::StreamUnavailable(
                "No tracks available for Random Dice".into(),
            ));
        }
        let max_attempts = tracks.len().min(6);
        let mut last_err = None;
        for start in 0..max_attempts {
            match self.play_playlist(tracks.clone(), start, None).await {
                Ok(snap) => return Ok(snap),
                Err(AppError::Cancelled) => return Ok(self.snapshot()),
                Err(err) => {
                    last_err = Some(err);
                }
            }
        }
        Err(last_err.unwrap_or_else(|| {
            AppError::StreamUnavailable("Could not play any random track right now".into())
        }))
    }

    /// Starts playlist playback with explicit shuffle state set atomically before load/pre-warm.
    pub async fn play_playlist_with_shuffle(
        &self,
        tracks: Vec<TrackMetadata>,
        start_index: usize,
        playlist_id: Option<String>,
        shuffle: bool,
    ) -> AppResult<PlaybackSnapshot> {
        let gen = self.inner.play_generation.fetch_add(1, Ordering::AcqRel) + 1;
        {
            let mut guard = self.inner.state.lock();
            let start = if tracks.is_empty() {
                None
            } else {
                Some(start_index.min(tracks.len() - 1))
            };
            guard.reducer.set_queue(tracks, start, playlist_id);
            guard.reducer.set_shuffle(shuffle);
        }
        self.inner.load_and_play_current(gen).await
    }

    /// Synchronizes an active playlist queue after persistent drag-and-drop reordering.
    pub async fn sync_playlist_order(
        &self,
        playlist_id: &str,
        ordered_tracks: Vec<TrackMetadata>,
    ) -> AppResult<PlaybackSnapshot> {
        let (synced, should_prewarm) = {
            let mut guard = self.inner.state.lock();
            let synced = guard.reducer.sync_playlist_order(playlist_id, ordered_tracks);
            (synced, guard.is_playing)
        };
        let snap = if synced {
            self.inner.emit_snapshot()
        } else {
            self.snapshot()
        };
        if synced && should_prewarm {
            self.inner.schedule_prewarm();
        }
        Ok(snap)
    }

    /// Removes any queued tracks whose `id` appears in `track_ids`.
    pub async fn remove_tracks_by_id(&self, track_ids: &[String]) -> AppResult<PlaybackSnapshot> {
        if track_ids.is_empty() {
            return Ok(self.snapshot());
        }
        let indices: Vec<usize> = {
            let guard = self.inner.state.lock();
            guard
                .reducer
                .queue
                .iter()
                .enumerate()
                .filter_map(|(i, t)| track_ids.iter().any(|id| id == &t.id).then_some(i))
                .collect()
        };
        if indices.is_empty() {
            Ok(self.snapshot())
        } else {
            self.remove_queue_indices(&indices).await
        }
    }

    pub async fn play_next(&self, track: TrackMetadata) -> AppResult<PlaybackSnapshot> {
        let should_prewarm = {
            let mut guard = self.inner.state.lock();
            guard.reducer.insert_play_next(track);
            guard.is_playing
        };
        let snap = self.inner.emit_snapshot();
        if should_prewarm {
            self.inner.schedule_prewarm();
        }
        Ok(snap)
    }

    pub async fn add_to_queue(&self, track: TrackMetadata) -> AppResult<PlaybackSnapshot> {
        let should_prewarm = {
            let mut guard = self.inner.state.lock();
            guard.reducer.add_to_queue(track);
            guard.is_playing
        };
        let snap = self.inner.emit_snapshot();
        if should_prewarm {
            self.inner.schedule_prewarm();
        }
        Ok(snap)
    }

    pub async fn move_queue_item(&self, from: usize, to: usize) -> AppResult<PlaybackSnapshot> {
        let should_prewarm = {
            let mut guard = self.inner.state.lock();
            guard.reducer.move_item(from, to)?;
            guard.is_playing
        };
        let snap = self.inner.emit_snapshot();
        if should_prewarm {
            self.inner.schedule_prewarm();
        }
        Ok(snap)
    }

    pub async fn remove_queue_indices(&self, indices: &[usize]) -> AppResult<PlaybackSnapshot> {
        let outcome = {
            let mut guard = self.inner.state.lock();
            guard.reducer.remove_indices(indices)
        };

        if outcome.current_track_removed {
            if outcome.new_current_index.is_some() {
                let gen = self.inner.play_generation.fetch_add(1, Ordering::AcqRel) + 1;
                return self.inner.load_and_play_current(gen).await;
            }
            return Ok(self.inner.stop_playback().await);
        }

        let snap = self.inner.emit_snapshot();
        if snap.is_playing {
            self.inner.schedule_prewarm();
        }
        Ok(snap)
    }

    pub async fn jump_to_index(&self, index: usize) -> AppResult<PlaybackSnapshot> {
        let gen = self.inner.play_generation.fetch_add(1, Ordering::AcqRel) + 1;
        {
            let mut guard = self.inner.state.lock();
            guard.reducer.jump_to_index(index)?;
        }
        self.inner.load_and_play_current(gen).await
    }

    pub async fn toggle_play_pause(&self) -> AppResult<PlaybackSnapshot> {
        enum ToggleAction {
            Pause,
            Resume,
            LoadCurrent,
            NoTrack,
        }

        let action = {
            let mut guard = self.inner.state.lock();
            if guard.reducer.current_track().is_none() {
                if !guard.reducer.queue.is_empty() {
                    let q = guard.reducer.queue.clone();
                    let pid = guard.reducer.active_playlist_id.clone();
                    guard.reducer.set_queue(q, Some(0), pid);
                    ToggleAction::LoadCurrent
                } else {
                    ToggleAction::NoTrack
                }
            } else if guard.is_playing {
                let pos = interpolate_clock_anchor(&guard.clock_anchor, monotonic_now_ms());
                guard.is_playing = false;
                guard.clock_anchor.position_ms = pos;
                guard.clock_anchor.captured_monotonic_ms = monotonic_now_ms();
                guard.clock_anchor.is_playing = false;
                ToggleAction::Pause
            } else if guard.active_telemetry.is_some() {
                guard.is_playing = true;
                guard.clock_anchor.captured_monotonic_ms = monotonic_now_ms();
                guard.clock_anchor.is_playing = true;
                ToggleAction::Resume
            } else {
                ToggleAction::LoadCurrent
            }
        };

        match action {
            ToggleAction::Pause => {
                self.inner.audio.send(AudioCmd::Pause);
                let snap = self.inner.emit_snapshot();
                self.inner.sync_smtc(&snap);
                Ok(snap)
            }
            ToggleAction::Resume => {
                self.inner.audio.send(AudioCmd::Play);
                let snap = self.inner.emit_snapshot();
                self.inner.sync_smtc(&snap);
                self.inner.schedule_prewarm();
                Ok(snap)
            }
            ToggleAction::LoadCurrent => {
                let gen = self.inner.play_generation.fetch_add(1, Ordering::AcqRel) + 1;
                self.inner.load_and_play_current(gen).await
            }
            ToggleAction::NoTrack => Ok(self.inner.emit_snapshot()),
        }
    }

    pub async fn seek_to(&self, position_ms: u64) -> AppResult<PlaybackSnapshot> {
        let clamped_ms = {
            let guard = self.inner.state.lock();
            if guard.clock_anchor.duration_ms > 0 {
                position_ms.min(guard.clock_anchor.duration_ms)
            } else {
                position_ms
            }
        };

        let (reply_tx, reply_rx) = std_mpsc::channel();
        self.inner.audio.send(AudioCmd::Seek {
            position: Duration::from_millis(clamped_ms),
            reply: reply_tx,
        });
        let seek_res = tokio::task::spawn_blocking(move || reply_rx.recv())
            .await
            .map_err(|e| AppError::AudioDevice(format!("seek reply failed: {e}")))?
            .map_err(|_| AppError::AudioDevice("audio thread exited".into()))?;
        seek_res?;

        let snap = {
            let mut guard = self.inner.state.lock();
            guard.clock_anchor.position_ms = clamped_ms;
            guard.clock_anchor.captured_monotonic_ms = monotonic_now_ms();
            guard.to_snapshot()
        };
        let _ = self.inner.snapshot_tx.send(snap.clone());
        self.inner.sync_smtc(&snap);
        Ok(snap)
    }

    pub async fn seek_by(&self, delta_ms: i64) -> AppResult<PlaybackSnapshot> {
        let cur = self.inner.current_position_ms();
        let target = if delta_ms >= 0 {
            cur.saturating_add(delta_ms as u64)
        } else {
            cur.saturating_sub(delta_ms.unsigned_abs())
        };
        self.seek_to(target).await
    }

    pub async fn skip_next(&self) -> AppResult<PlaybackSnapshot> {
        let next = {
            let mut guard = self.inner.state.lock();
            guard.reducer.advance_next(true)
        };
        match next {
            Some(_) => {
                let gen = self.inner.play_generation.fetch_add(1, Ordering::AcqRel) + 1;
                self.inner.load_and_play_current(gen).await
            }
            None => Ok(self.inner.stop_playback().await),
        }
    }

    pub async fn skip_previous(&self) -> AppResult<PlaybackSnapshot> {
        let cur_pos = self.inner.current_position_ms();
        if cur_pos > 3_000 {
            return self.seek_to(0).await;
        }

        let prev = {
            let mut guard = self.inner.state.lock();
            guard.reducer.step_previous()
        };
        match prev {
            Some(_) => {
                let gen = self.inner.play_generation.fetch_add(1, Ordering::AcqRel) + 1;
                self.inner.load_and_play_current(gen).await
            }
            None => self.seek_to(0).await,
        }
    }

    /// Returns the monotonic generation counter incremented each time a track starts/stops loading.
    pub fn play_generation(&self) -> u64 {
        self.inner.play_generation.load(Ordering::Acquire)
    }

    /// Attaches a native window handle (`HWND` on Windows) to enable OS SMTC controls post-startup.
    pub fn attach_window_hwnd(&self, hwnd: isize) -> bool {
        let tx = self.inner.media_tx.clone();
        let ok = self.inner.smtc.attach_hwnd(&self.inner.config.smtc, hwnd, move |action| {
            let _ = tx.send(action);
        });
        if ok {
            let snap = self.snapshot();
            self.inner.sync_smtc(&snap);
        }
        ok
    }

    async fn advance_on_track_end_for_generation(
        &self,
        expected_gen: u64,
    ) -> AppResult<PlaybackSnapshot> {
        let next = {
            let mut guard = self.inner.state.lock();
            if self.inner.play_generation.load(Ordering::Acquire) != expected_gen
                || !guard.is_playing
                || guard.is_buffering
            {
                return Ok(guard.to_snapshot());
            }
            guard.reducer.advance_next(false)
        };
        match next {
            Some(_) => {
                let gen = self.inner.play_generation.fetch_add(1, Ordering::AcqRel) + 1;
                self.inner.load_and_play_current(gen).await
            }
            None => Ok(self.inner.stop_playback().await),
        }
    }

    pub async fn toggle_shuffle(&self) -> AppResult<PlaybackSnapshot> {
        let should_prewarm = {
            let mut guard = self.inner.state.lock();
            guard.reducer.toggle_shuffle();
            guard.is_playing
        };
        let snap = self.inner.emit_snapshot();
        if should_prewarm {
            self.inner.schedule_prewarm();
        }
        Ok(snap)
    }

    pub async fn cycle_repeat(&self) -> AppResult<PlaybackSnapshot> {
        let should_prewarm = {
            let mut guard = self.inner.state.lock();
            guard.reducer.cycle_repeat();
            guard.is_playing
        };
        let snap = self.inner.emit_snapshot();
        if should_prewarm {
            self.inner.schedule_prewarm();
        }
        Ok(snap)
    }

    pub async fn set_volume(&self, volume: f32) -> AppResult<PlaybackSnapshot> {
        let clamped = volume.clamp(0.0, 1.0);
        let eff = {
            let mut guard = self.inner.state.lock();
            guard.volume = clamped;
            EngineInner::effective_volume(guard.volume, guard.muted)
        };
        self.inner.audio.send(AudioCmd::SetVolume(eff));
        self.inner.smtc.update_volume(eff);
        Ok(self.inner.emit_snapshot())
    }

    pub async fn set_muted(&self, muted: bool) -> AppResult<PlaybackSnapshot> {
        let eff = {
            let mut guard = self.inner.state.lock();
            guard.muted = muted;
            EngineInner::effective_volume(guard.volume, guard.muted)
        };
        self.inner.audio.send(AudioCmd::SetVolume(eff));
        self.inner.smtc.update_volume(eff);
        Ok(self.inner.emit_snapshot())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use opentunes_model::RepeatMode;
    use parking_lot::Mutex;
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn build_wav_bytes(sample_rate: u32, channels: u16, frames: usize) -> Vec<u8> {
        let bits = 16u16;
        let block_align = channels * (bits / 8);
        let byte_rate = sample_rate * u32::from(block_align);
        let data_len = (frames * usize::from(block_align)) as u32;
        let mut out = Vec::with_capacity(44 + data_len as usize);
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36 + data_len).to_le_bytes());
        out.extend_from_slice(b"WAVE");
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&channels.to_le_bytes());
        out.extend_from_slice(&sample_rate.to_le_bytes());
        out.extend_from_slice(&byte_rate.to_le_bytes());
        out.extend_from_slice(&block_align.to_le_bytes());
        out.extend_from_slice(&bits.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data_len.to_le_bytes());
        for frame in 0..frames {
            let t = frame as f32 / sample_rate as f32;
            let sample = ((t * 440.0 * std::f32::consts::TAU).sin() * 8_000.0) as i16;
            for _ in 0..channels {
                out.extend_from_slice(&sample.to_le_bytes());
            }
        }
        out
    }

    fn write_temp_wav(name: &str, secs: usize) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("opentunes_engine_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join(name);
        let wav = build_wav_bytes(44_100, 2, 44_100 * secs);
        std::fs::write(&path, wav).expect("write wav");
        path
    }

    fn make_remote_track(id: &str) -> TrackMetadata {
        TrackMetadata {
            id: id.into(),
            title: format!("Remote {id}"),
            artists: vec!["Artist".into()],
            album: "Album".into(),
            album_artist: String::new(),
            duration_seconds: 5.0,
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
            source_provider: "mock".into(),
            stream_id: Some(id.into()),
            local_path: None,
            lrc_path: None,
        }
    }

    struct CountingStreamResolver {
        calls: Mutex<Vec<(String, bool)>>,
        invalidated: Mutex<Vec<String>>,
        handler: Box<dyn Fn(&TrackMetadata, bool, usize) -> AppResult<op_resolved::ResolvedStream> + Send + Sync>,
    }

    mod op_resolved {
        pub use opentunes_model::ResolvedStream;
    }

    impl CountingStreamResolver {
        fn new<F>(f: F) -> Self
        where
            F: Fn(&TrackMetadata, bool, usize) -> AppResult<opentunes_model::ResolvedStream>
                + Send
                + Sync
                + 'static,
        {
            Self {
                calls: Mutex::new(Vec::new()),
                invalidated: Mutex::new(Vec::new()),
                handler: Box::new(f),
            }
        }

        fn call_count(&self) -> usize {
            self.calls.lock().len()
        }

        fn calls_for(&self, id: &str) -> Vec<bool> {
            self.calls
                .lock()
                .iter()
                .filter(|(tid, _)| tid == id)
                .map(|(_, fr)| *fr)
                .collect()
        }
    }

    #[async_trait]
    impl StreamResolver for CountingStreamResolver {
        async fn resolve_stream(
            &self,
            track: &TrackMetadata,
            force_refresh: bool,
        ) -> AppResult<opentunes_model::ResolvedStream> {
            let idx = {
                let mut g = self.calls.lock();
                g.push((track.id.clone(), force_refresh));
                g.len()
            };
            (self.handler)(track, force_refresh, idx)
        }

        async fn pre_resolve_top(&self, _tracks: &[TrackMetadata]) {}
        async fn warm_up(&self) {}

        fn invalidate_url(&self, url: &str) {
            self.invalidated.lock().push(url.to_string());
        }
    }

    async fn spawn_wav_http_server(wav_bytes: Vec<u8>, fail_first_url: bool) -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let wav = Arc::new(wav_bytes);
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_ref = hits.clone();

        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let wav = wav.clone();
                let hits_ref = hits_ref.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    hits_ref.fetch_add(1, Ordering::SeqCst);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    if fail_first_url && path.starts_with("/bad") {
                        let _ = socket
                            .write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .await;
                        return;
                    }

                    let range_hdr = req
                        .lines()
                        .find(|l| l.to_ascii_lowercase().starts_with("range:"))
                        .and_then(|l| l.split_once(':').map(|(_, v)| v.trim().to_string()));
                    let total = wav.len() as u64;
                    let (start, end) = if let Some(rh) = range_hdr {
                        let spec = rh.strip_prefix("bytes=").unwrap_or("0-");
                        let (s, e) = spec.split_once('-').unwrap_or(("0", ""));
                        let s = s.parse::<u64>().unwrap_or(0);
                        let e = e
                            .parse::<u64>()
                            .unwrap_or(total.saturating_sub(1))
                            .min(total.saturating_sub(1));
                        (s, e)
                    } else {
                        (0, total.saturating_sub(1))
                    };
                    let slice = &wav[start as usize..=end as usize];
                    let hdr = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{total}\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                        slice.len()
                    );
                    let _ = socket.write_all(hdr.as_bytes()).await;
                    let _ = socket.write_all(slice).await;
                });
            }
        });

        (format!("http://{addr}"), hits)
    }

    #[tokio::test]
    async fn offline_first_plays_local_wav_without_invoking_stream_resolver() {
        let wav_path = write_temp_wav("offline_first.wav", 2);
        let resolver = Arc::new(CountingStreamResolver::new(|_, _, _| {
            Err(AppError::StreamUnavailable("must not be called".into()))
        }));
        let engine = PlaybackEngine::new_headless(Client::new(), Some(resolver.clone()));

        let mut track = make_remote_track("local-1");
        track.local_path = Some(wav_path.to_string_lossy().to_string());

        let snap = engine.play_track(track).await.expect("play local");
        assert!(snap.is_playing);
        assert!(!snap.is_buffering);
        assert_eq!(snap.clock_anchor.duration_ms, 2000);
        assert_eq!(resolver.call_count(), 0);

        let _ = std::fs::remove_file(&wav_path);
    }

    #[tokio::test]
    async fn remote_stream_plays_via_range_reader_and_auto_retries_once_on_stream_error() {
        let wav = build_wav_bytes(44_100, 2, 44_100);
        let (base, _) = spawn_wav_http_server(wav.clone(), true).await;
        let bad_url = format!("{base}/bad.wav");

        let base_clone = base.clone();
        let resolver = Arc::new(CountingStreamResolver::new(move |track, force_refresh, _| {
            let path = if force_refresh { "/good.wav" } else { "/bad.wav" };
            Ok(opentunes_model::ResolvedStream {
                cache_key: track.canonical_key(),
                stream_url: format!("{base_clone}{path}"),
                mime_type: "audio/wav".into(),
                codec: "pcm".into(),
                bitrate_bps: 1_411_200,
                expires_at_ms: i64::MAX / 2,
                content_length: Some(wav.len() as u64),
                headers: BTreeMap::new(),
                client_name: "mock".into(),
            })
        }));

        let engine = PlaybackEngine::new_headless(Client::new(), Some(resolver.clone()));
        let snap = engine
            .play_track(make_remote_track("r1"))
            .await
            .expect("1x auto-retry should recover from initial stream error");

        assert!(snap.is_playing);
        assert_eq!(snap.error_message, None);
        assert_eq!(snap.clock_anchor.duration_ms, 1000);
        assert_eq!(resolver.calls_for("r1"), vec![false, true]);
        assert_eq!(resolver.invalidated.lock().as_slice(), &[bad_url]);
    }

    #[tokio::test]
    async fn proactive_shuffle_aware_prewarm_waits_280ms_settle_and_debounces() {
        let wav0 = write_temp_wav("pw0.wav", 2);
        let wav1 = write_temp_wav("pw1.wav", 2);
        let wav2 = write_temp_wav("pw2.wav", 2);

        let resolver = Arc::new(CountingStreamResolver::new(|track, _, _| {
            Ok(opentunes_model::ResolvedStream {
                cache_key: track.canonical_key(),
                stream_url: format!("https://cdn.example/{}.mp3", track.id),
                mime_type: "audio/mpeg".into(),
                codec: "mp3".into(),
                bitrate_bps: 192_000,
                expires_at_ms: i64::MAX / 2,
                content_length: None,
                headers: BTreeMap::new(),
                client_name: "mock".into(),
            })
        }));

        let engine = PlaybackEngine::with_config(
            Client::new(),
            Some(resolver.clone()),
            PlaybackEngineConfig {
                prewarm_settle_ms: 450,
                prefer_headless_audio: true,
                smtc: MediaControlsConfig {
                    headless_fallback: true,
                    ..Default::default()
                },
                shuffle_seed: Some(77),
            },
        );

        let mut t0 = make_remote_track("local-0");
        t0.local_path = Some(wav0.to_string_lossy().to_string());
        let mut t1 = make_remote_track("local-1");
        t1.local_path = Some(wav1.to_string_lossy().to_string());
        let mut t2 = make_remote_track("local-2");
        t2.local_path = Some(wav2.to_string_lossy().to_string());

        let r1 = make_remote_track("remote-next-a");
        let r2 = make_remote_track("remote-next-b");

        engine
            .play_playlist(vec![t0, r1, t1, r2, t2], 0, Some("pl-pw".into()))
            .await
            .expect("play playlist");

        // Rapidly jump before settle -> intermediate pre-warm must be cancelled/debounced.
        tokio::time::sleep(Duration::from_millis(60)).await;
        engine.jump_to_index(2).await.expect("jump 2");
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(
            resolver.call_count(),
            0,
            "pre-warm must not fire before settle delay"
        );

        // Poll generously beyond settle delay so loaded CI scheduler jitter never flakes.
        let deadline = tokio::time::Instant::now() + Duration::from_millis(1600);
        while tokio::time::Instant::now() < deadline
            && resolver.calls_for("remote-next-b").is_empty()
        {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(resolver.calls_for("remote-next-a"), Vec::<bool>::new());
        assert_eq!(resolver.calls_for("remote-next-b"), vec![false]);

        let _ = std::fs::remove_file(&wav0);
        let _ = std::fs::remove_file(&wav1);
        let _ = std::fs::remove_file(&wav2);
    }

    #[tokio::test]
    async fn queue_operations_transport_controls_clock_anchor_and_subscriptions() {
        let wav_a = write_temp_wav("ctrl_a.wav", 4);
        let wav_b = write_temp_wav("ctrl_b.wav", 4);
        let wav_c = write_temp_wav("ctrl_c.wav", 4);

        let engine = PlaybackEngine::new_headless(Client::new(), None);
        let mut rx = engine.subscribe_snapshots();

        let make_local = |id: &str, path: &PathBuf| {
            let mut t = make_remote_track(id);
            t.local_path = Some(path.to_string_lossy().to_string());
            t
        };

        let a = make_local("a", &wav_a);
        let b = make_local("b", &wav_b);
        let c = make_local("c", &wav_c);

        let snap = engine
            .play_playlist(vec![a.clone(), b.clone()], 0, Some("mix".into()))
            .await
            .expect("play playlist");
        assert_eq!(snap.current_track.as_ref().map(|t| t.id.as_str()), Some("a"));
        assert!(snap.is_playing);
        assert!(rx.changed().await.is_ok());

        // Play Next inserts c at index 1.
        let snap = engine.play_next(c.clone()).await.expect("play_next");
        assert_eq!(
            snap.queue.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            vec!["a", "c", "b"]
        );

        // Add to queue appends a at index 3.
        let snap = engine.add_to_queue(a.clone()).await.expect("add_to_queue");
        assert_eq!(snap.queue.len(), 4);

        // Move index 3 to index 1.
        let snap = engine.move_queue_item(3, 1).await.expect("move");
        assert_eq!(
            snap.queue.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            vec!["a", "a", "c", "b"]
        );

        // Pause, seek_to, seek_by, resume.
        let snap = engine.toggle_play_pause().await.expect("pause");
        assert!(!snap.is_playing);
        let snap = engine.seek_to(1500).await.expect("seek_to");
        assert_eq!(snap.clock_anchor.position_ms, 1500);
        let snap = engine.seek_by(500).await.expect("seek_by");
        assert_eq!(snap.clock_anchor.position_ms, 2000);
        let snap = engine.toggle_play_pause().await.expect("resume");
        assert!(snap.is_playing);

        // Volume & mute.
        let snap = engine.set_volume(0.45).await.expect("volume");
        assert!((snap.volume - 0.45).abs() < 1e-5);
        let snap = engine.set_muted(true).await.expect("mute");
        assert!(snap.muted);

        // Shuffle & repeat.
        let snap = engine.toggle_shuffle().await.expect("shuffle");
        assert!(snap.shuffle);
        let snap = engine.cycle_repeat().await.expect("repeat");
        assert_eq!(snap.repeat_mode, RepeatMode::All);

        // Skip next & skip previous.
        let snap = engine.skip_next().await.expect("skip_next");
        let after_skip = snap.current_queue_index.expect("index after skip");
        assert_ne!(after_skip, 0);
        let snap = engine.skip_previous().await.expect("skip_previous");
        assert_eq!(snap.current_queue_index, Some(0));

        // Remove active index 0 advances cleanly.
        let snap = engine.remove_queue_indices(&[0]).await.expect("remove active");
        assert_eq!(snap.queue.len(), 3);
        assert!(snap.current_track.is_some());

        // Remove all remaining tracks stops cleanly.
        let snap = engine.remove_queue_indices(&[0, 1, 2]).await.expect("remove all");
        assert!(snap.queue.is_empty());
        assert!(snap.current_track.is_none());
        assert!(!snap.is_playing);

        let _ = std::fs::remove_file(&wav_a);
        let _ = std::fs::remove_file(&wav_b);
        let _ = std::fs::remove_file(&wav_c);
    }

    #[test]
    fn clock_anchor_interpolates_smoothly_and_clamps_to_duration() {
        let playing = PlaybackClockAnchor {
            position_ms: 1_000,
            duration_ms: 5_000,
            captured_monotonic_ms: 10_000,
            is_playing: true,
            playback_speed: 1.0,
        };
        assert_eq!(interpolate_clock_anchor(&playing, 10_250), 1_250);
        assert_eq!(interpolate_clock_anchor(&playing, 20_000), 5_000);

        let paused = PlaybackClockAnchor {
            is_playing: false,
            ..playing
        };
        assert_eq!(interpolate_clock_anchor(&paused, 12_000), 1_000);
    }

    #[cfg(target_os = "linux")]
    fn count_open_fds_for_path(target: &Path) -> usize {
        let Ok(entries) = std::fs::read_dir("/proc/self/fd") else {
            return 0;
        };
        entries
            .flatten()
            .filter_map(|e| std::fs::read_link(e.path()).ok())
            .filter(|link| link == target)
            .count()
    }

    #[tokio::test]
    async fn remove_tracks_by_id_synchronously_drops_active_file_handle() {
        let wav_path = write_temp_wav("sync_drop.wav", 4);
        let engine = PlaybackEngine::new_headless(Client::new(), None);
        let mut track = make_remote_track("drop-1");
        track.local_path = Some(wav_path.to_string_lossy().to_string());

        let snap = engine.play_track(track).await.expect("play local");
        assert!(snap.is_playing);

        #[cfg(target_os = "linux")]
        assert!(
            count_open_fds_for_path(&wav_path) >= 1,
            "expected active audio thread to hold file open while playing"
        );

        let snap = engine
            .remove_tracks_by_id(&["drop-1".to_string()])
            .await
            .expect("remove active track");
        assert!(!snap.is_playing);
        assert!(snap.current_track.is_none());

        #[cfg(target_os = "linux")]
        assert_eq!(
            count_open_fds_for_path(&wav_path),
            0,
            "file descriptor must be closed synchronously before remove_tracks_by_id returns"
        );

        let _ = std::fs::remove_file(&wav_path);
    }

    #[tokio::test]
    async fn monitor_loop_does_not_emit_10hz_snapshot_storm_during_steady_playback() {
        let wav_path = write_temp_wav("no_storm.wav", 4);
        let engine = PlaybackEngine::new_headless(Client::new(), None);
        let mut track = make_remote_track("steady-1");
        track.local_path = Some(wav_path.to_string_lossy().to_string());

        let mut rx = engine.subscribe_snapshots();
        engine.play_track(track).await.expect("play local");
        let _ = rx.borrow_and_update();

        tokio::time::sleep(Duration::from_millis(350)).await;
        assert!(
            !rx.has_changed().unwrap_or(false),
            "monitor must not spam full-queue snapshot clones every 100ms during steady playback"
        );

        let _ = engine.remove_tracks_by_id(&["steady-1".to_string()]).await;
        let _ = std::fs::remove_file(&wav_path);
    }

    #[tokio::test]
    #[ignore = "hits live remote endpoints"]
    async fn live_playback_engine_cold_and_warm_latency_smoke() {
        use crate::providers::CompositeMediaProvider;
        use opentunes_model::MetadataProvider;

        let provider = CompositeMediaProvider::with_default_providers(None);
        provider.warm_up().await;

        let tracks = provider
            .search_tracks("Ed Sheeran Galway Girl", 4)
            .await
            .expect("live search failed");
        assert!(tracks.len() >= 2, "expected at least 2 tracks");

        let engine = PlaybackEngine::new_headless(Client::new(), Some(provider.clone()));

        let t0_cold = std::time::Instant::now();
        let snap1 = engine
            .play_track(tracks[0].clone())
            .await
            .expect("cold live play failed");
        let cold_ms = snap1
            .last_start_latency_ms
            .unwrap_or(t0_cold.elapsed().as_millis() as u64);

        let _ = engine.play_track(tracks[1].clone()).await;

        let t0_warm = std::time::Instant::now();
        let snap2 = engine
            .play_track(tracks[0].clone())
            .await
            .expect("warm cached live play failed");
        let warm_ms = snap2
            .last_start_latency_ms
            .unwrap_or(t0_warm.elapsed().as_millis() as u64);

        println!(
            "LIVE_LATENCY_RESULT cold_T0_to_T4={}ms warm_T0_to_T4={}ms track='{}'",
            cold_ms, warm_ms, tracks[0].title
        );
        assert!(
            cold_ms <= 3000,
            "cold click-to-audio exceeded target (cold={cold_ms}ms)"
        );
        assert!(
            warm_ms <= 1000,
            "warm cached click-to-audio exceeded target (warm={warm_ms}ms)"
        );
    }
}
