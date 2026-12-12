//! Progressive local-file and HTTP range-buffered `MediaSource` reader.

use bytes::Bytes;
use opentunes_model::{AppError, AppResult, ResolvedStream, StreamResolver, TrackMetadata};
use parking_lot::{Condvar, Mutex};
use reqwest::header::{ACCEPT_RANGES, CONTENT_LENGTH, CONTENT_RANGE, RANGE};
use reqwest::Client;
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use symphonia::core::io::MediaSource;
use tokio::sync::Notify;

/// Initial HTTP range burst fetched on open (64 KiB) for immediate header/frame decode.
pub const INITIAL_BURST_BYTES: usize = 64 * 1024;

/// Subsequent range request chunk size (128 KiB).
pub const PREFETCH_CHUNK_BYTES: usize = 128 * 1024;

/// Target prefetch lead ahead of the active read cursor (256 KiB).
pub const PREFETCH_AHEAD_BYTES: u64 = 256 * 1024;

/// Maximum buffered payload retained in memory per stream reader (2 MiB).
pub const MAX_BUFFER_BYTES: usize = 2 * 1024 * 1024;

#[derive(Debug, Default)]
struct ChunkBuffer {
    segments: BTreeMap<u64, Bytes>,
    total_bytes: usize,
}

impl ChunkBuffer {
    fn insert(&mut self, start: u64, data: Bytes, read_cursor: u64) {
        if data.is_empty() {
            return;
        }
        let end = start.saturating_add(data.len() as u64);

        // Remove any existing segments fully enclosed by [start, end).
        let keys: Vec<u64> = self
            .segments
            .range(start..end)
            .filter_map(|(&seg_start, seg)| {
                let seg_end = seg_start.saturating_add(seg.len() as u64);
                if seg_end <= end {
                    Some(seg_start)
                } else {
                    None
                }
            })
            .collect();
        for k in keys {
            if let Some(removed) = self.segments.remove(&k) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.len());
            }
        }

        // Check if an earlier segment already covers [start, end) or overlaps start.
        let mut insert_start = start;
        let mut insert_data = data;
        if let Some((&prev_start, prev_seg)) = self.segments.range(..=insert_start).next_back() {
            let prev_end = prev_start.saturating_add(prev_seg.len() as u64);
            if prev_end >= end {
                return;
            }
            if prev_end > insert_start {
                let trim = (prev_end - insert_start) as usize;
                if trim >= insert_data.len() {
                    return;
                }
                insert_data = insert_data.slice(trim..);
                insert_start = prev_end;
            }
        }

        // Check if a following segment overlaps the tail of [insert_start, end).
        if let Some((&next_start, _)) = self.segments.range(insert_start..end).next() {
            let keep = (next_start - insert_start) as usize;
            if keep == 0 {
                return;
            }
            insert_data = insert_data.slice(..keep);
        }

        self.total_bytes += insert_data.len();
        self.segments.insert(insert_start, insert_data);

        while self.total_bytes > MAX_BUFFER_BYTES && self.segments.len() > 1 {
            let evict_key = self
                .segments
                .keys()
                .copied()
                .max_by_key(|&k| {
                    // Prefer evicting historical segments well behind the read cursor first.
                    if k < read_cursor {
                        (1u8, read_cursor - k)
                    } else {
                        (0u8, k - read_cursor)
                    }
                });
            if let Some(k) = evict_key {
                if let Some(removed) = self.segments.remove(&k) {
                    self.total_bytes = self.total_bytes.saturating_sub(removed.len());
                }
            } else {
                break;
            }
        }
    }

    fn read_at(&self, pos: u64, dst: &mut [u8]) -> usize {
        if dst.is_empty() {
            return 0;
        }
        let Some((&seg_start, seg)) = self.segments.range(..=pos).next_back() else {
            return 0;
        };
        let seg_end = seg_start.saturating_add(seg.len() as u64);
        if pos >= seg_end {
            return 0;
        }
        let offset = (pos - seg_start) as usize;
        let available = seg.len() - offset;
        let to_copy = available.min(dst.len());
        dst[..to_copy].copy_from_slice(&seg[offset..offset + to_copy]);
        to_copy
    }

    fn next_missing(&self, from: u64, limit_end: u64) -> Option<u64> {
        if from >= limit_end {
            return None;
        }
        let mut cursor = from;
        while cursor < limit_end {
            if let Some((&seg_start, seg)) = self.segments.range(..=cursor).next_back() {
                let seg_end = seg_start.saturating_add(seg.len() as u64);
                if seg_end > cursor {
                    cursor = seg_end;
                    continue;
                }
            }
            return Some(cursor);
        }
        None
    }
}

struct SharedRangeInner {
    stream: ResolvedStream,
    total_len: Option<u64>,
    supports_range: bool,
    chunks: ChunkBuffer,
    read_cursor: u64,
    demand_offset: Option<u64>,
    fatal_error: Option<(io::ErrorKind, String)>,
    refreshed_once: bool,
}

struct SharedRangeState {
    inner: Mutex<SharedRangeInner>,
    wait_cv: Condvar,
    worker_notify: Notify,
    demand_notify: Notify,
    closed: AtomicBool,
    worker_exited: AtomicBool,
    probe_unseekable: AtomicBool,
}

/// RAII guard that temporarily exposes an HTTP range stream as unseekable during
/// initial container probing (preventing demuxers like ISOBMFF from scanning to EOF)
/// and automatically restores true range seekability once dropped.
pub struct ProbeSeekGuard(Arc<SharedRangeState>);

impl Drop for ProbeSeekGuard {
    fn drop(&mut self) {
        self.0.probe_unseekable.store(false, Ordering::Release);
    }
}

struct WorkerExitGuard(Arc<SharedRangeState>);

impl Drop for WorkerExitGuard {
    fn drop(&mut self) {
        self.0.worker_exited.store(true, Ordering::Release);
        self.0.wait_cv.notify_all();
    }
}

struct RefreshCancelGuard {
    shared: Arc<SharedRangeState>,
    committed: bool,
}

impl Drop for RefreshCancelGuard {
    fn drop(&mut self) {
        if !self.committed {
            self.shared.inner.lock().refreshed_once = false;
        }
    }
}

struct HttpFetchContext {
    client: Client,
    track: Option<TrackMetadata>,
    resolver: Option<Arc<dyn StreamResolver>>,
}

enum ReaderBackend {
    LocalFile {
        file: File,
        len: Option<u64>,
        seekable: bool,
    },
    RemoteHttp {
        shared: Arc<SharedRangeState>,
        position: u64,
        worker_handle: Option<tokio::task::JoinHandle<()>>,
    },
}

impl Drop for ReaderBackend {
    fn drop(&mut self) {
        if let Self::RemoteHttp {
            shared,
            worker_handle,
            ..
        } = self
        {
            shared.closed.store(true, Ordering::Release);
            shared.worker_notify.notify_waiters();
            shared.demand_notify.notify_waiters();
            shared.wait_cv.notify_all();
            if let Some(handle) = worker_handle.take() {
                handle.abort();
            }
        }
    }
}

/// `MediaSource` backed either by a local `File` or a progressive HTTP range stream.
pub struct ProgressiveRangeReader {
    backend: ReaderBackend,
}

fn parse_content_range_total(header_val: &str) -> Option<u64> {
    let (_, total_part) = header_val.split_once('/')?;
    let trimmed = total_part.trim();
    if trimmed == "*" {
        None
    } else {
        trimmed.parse::<u64>().ok()
    }
}

enum FetchOutcome {
    Bytes {
        actual_start: u64,
        data: Bytes,
        total_len: Option<u64>,
        supports_range: bool,
    },
    Eof {
        total_len: Option<u64>,
    },
    AuthRejected {
        status: u16,
        message: String,
    },
    Failed {
        kind: io::ErrorKind,
        message: String,
    },
}

async fn fetch_range_once(
    client: &Client,
    stream: &ResolvedStream,
    start: u64,
    end: u64,
) -> FetchOutcome {
    let mut req = client
        .get(&stream.stream_url)
        .header(RANGE, format!("bytes={start}-{end}"));
    for (k, v) in &stream.headers {
        req = req.header(k, v);
    }

    let mut resp = match req.send().await {
        Ok(r) => r,
        Err(e) => {
            return FetchOutcome::Failed {
                kind: io::ErrorKind::Other,
                message: format!("range request failed: {e}"),
            };
        }
    };

    let status = resp.status().as_u16();
    if status == 403 || status == 410 {
        return FetchOutcome::AuthRejected {
            status,
            message: format!("HTTP {status} while fetching range bytes={start}-{end}"),
        };
    }

    if status == 416 {
        let total_len = resp
            .headers()
            .get(CONTENT_RANGE)
            .and_then(|h| h.to_str().ok())
            .and_then(parse_content_range_total);
        return FetchOutcome::Eof { total_len };
    }

    if status != 200 && status != 206 {
        return FetchOutcome::Failed {
            kind: io::ErrorKind::Other,
            message: format!("unexpected HTTP {status} for range bytes={start}-{end}"),
        };
    }

    let accept_ranges_bytes = resp
        .headers()
        .get(ACCEPT_RANGES)
        .and_then(|h| h.to_str().ok())
        .is_some_and(|v| v.to_ascii_lowercase().contains("bytes"));
    let content_range_total = resp
        .headers()
        .get(CONTENT_RANGE)
        .and_then(|h| h.to_str().ok())
        .and_then(parse_content_range_total);
    let content_length = resp
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|h| h.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
        .or_else(|| resp.content_length());

    let bytes = if status == 206 {
        match resp.bytes().await {
            Ok(b) => b,
            Err(e) => {
                return FetchOutcome::Failed {
                    kind: io::ErrorKind::UnexpectedEof,
                    message: format!("failed reading range body: {e}"),
                };
            }
        }
    } else {
        // Bound non-range 200 OK reads strictly to `MAX_BUFFER_BYTES` so large streams cannot blow RAM.
        let mut buf = Vec::with_capacity(
            content_length
                .map(|cl| (cl as usize).min(MAX_BUFFER_BYTES))
                .unwrap_or(INITIAL_BURST_BYTES),
        );
        loop {
            match resp.chunk().await {
                Ok(Some(c)) => {
                    let room = MAX_BUFFER_BYTES.saturating_sub(buf.len());
                    if room == 0 {
                        break;
                    }
                    let take = c.len().min(room);
                    buf.extend_from_slice(&c[..take]);
                    if buf.len() >= MAX_BUFFER_BYTES {
                        break;
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    if buf.is_empty() {
                        return FetchOutcome::Failed {
                            kind: io::ErrorKind::UnexpectedEof,
                            message: format!("failed reading body chunks: {e}"),
                        };
                    }
                    break;
                }
            }
        }
        Bytes::from(buf)
    };

    if status == 206 {
        return FetchOutcome::Bytes {
            actual_start: start,
            data: bytes,
            total_len: content_range_total.or(stream.content_length),
            supports_range: true,
        };
    }

    // Server responded 200 OK (full object instead of 206 Partial Content).
    let full_len = content_length.unwrap_or(bytes.len() as u64);
    let sliced = if start as usize >= bytes.len() {
        Bytes::new()
    } else {
        bytes.slice(start as usize..)
    };
    FetchOutcome::Bytes {
        actual_start: start,
        data: sliced,
        total_len: Some(full_len),
        supports_range: accept_ranges_bytes,
    }
}

async fn fetch_range_resilient(
    ctx: &HttpFetchContext,
    shared: &Arc<SharedRangeState>,
    start: u64,
    end: u64,
) -> Result<(u64, Bytes, Option<u64>, bool), (io::ErrorKind, String)> {
    let stream_snapshot = shared.inner.lock().stream.clone();
    match fetch_range_once(&ctx.client, &stream_snapshot, start, end).await {
        FetchOutcome::Bytes {
            actual_start,
            data,
            total_len,
            supports_range,
        } => Ok((actual_start, data, total_len, supports_range)),
        FetchOutcome::Eof { total_len } => Ok((start, Bytes::new(), total_len, true)),
        FetchOutcome::Failed { kind, message } => Err((kind, message)),
        FetchOutcome::AuthRejected { status, message } => {
            let (resolver, track) = {
                let mut guard = shared.inner.lock();
                if guard.refreshed_once {
                    return Err((io::ErrorKind::PermissionDenied, message));
                }
                let Some(ref resolver) = ctx.resolver else {
                    return Err((io::ErrorKind::PermissionDenied, message));
                };
                let Some(ref track) = ctx.track else {
                    return Err((io::ErrorKind::PermissionDenied, message));
                };
                guard.refreshed_once = true;
                (resolver.clone(), track.clone())
            };

            let mut refresh_guard = RefreshCancelGuard {
                shared: Arc::clone(shared),
                committed: false,
            };

            resolver.invalidate_url(&stream_snapshot.stream_url);

            let refreshed = resolver
                .resolve_stream(&track, true)
                .await
                .map_err(|e| {
                    refresh_guard.committed = true;
                    (io::ErrorKind::PermissionDenied, e.to_string())
                })?;

            refresh_guard.committed = true;
            {
                let mut guard = shared.inner.lock();
                guard.stream = refreshed.clone();
            }

            match fetch_range_once(&ctx.client, &refreshed, start, end).await {
                FetchOutcome::Bytes {
                    actual_start,
                    data,
                    total_len,
                    supports_range,
                } => Ok((actual_start, data, total_len, supports_range)),
                FetchOutcome::Eof { total_len } => Ok((start, Bytes::new(), total_len, true)),
                FetchOutcome::AuthRejected {
                    status: s2,
                    message: m2,
                } => Err((
                    io::ErrorKind::PermissionDenied,
                    format!("HTTP {s2} after one-shot refresh (initial HTTP {status}): {m2}"),
                )),
                FetchOutcome::Failed { kind, message } => Err((kind, message)),
            }
        }
    }
}

async fn run_prefetch_worker(ctx: HttpFetchContext, shared: Arc<SharedRangeState>) {
    while !shared.closed.load(Ordering::Acquire) {
        let next_job = {
            let mut guard = shared.inner.lock();
            if guard.fatal_error.is_some() || !guard.supports_range {
                None
            } else if let Some(demand) = guard.demand_offset {
                let limit_end = guard
                    .total_len
                    .unwrap_or_else(|| demand.saturating_add(PREFETCH_CHUNK_BYTES as u64));
                if demand >= limit_end {
                    guard.demand_offset = None;
                    None
                } else if let Some(missing) = guard.chunks.next_missing(
                    demand,
                    limit_end.min(demand.saturating_add(PREFETCH_CHUNK_BYTES as u64)),
                ) {
                    let end = missing
                        .saturating_add(PREFETCH_CHUNK_BYTES as u64 - 1)
                        .min(limit_end.saturating_sub(1));
                    Some((missing, end, true))
                } else {
                    guard.demand_offset = None;
                    None
                }
            } else {
                let cursor = guard.read_cursor;
                let window_end = cursor.saturating_add(PREFETCH_AHEAD_BYTES);
                let limit_end = guard
                    .total_len
                    .map(|t| t.min(window_end))
                    .unwrap_or(window_end);
                guard.chunks.next_missing(cursor, limit_end).map(|missing| {
                    let end = missing
                        .saturating_add(PREFETCH_CHUNK_BYTES as u64 - 1)
                        .min(limit_end.saturating_sub(1));
                    (missing, end, false)
                })
            }
        };

        let Some((start, end, is_demand)) = next_job else {
            tokio::select! {
                _ = shared.worker_notify.notified() => {}
                _ = shared.demand_notify.notified() => {}
            }
            continue;
        };

        let fetch_fut = fetch_range_resilient(&ctx, &shared, start, end);
        let outcome = if is_demand {
            fetch_fut.await
        } else {
            tokio::select! {
                res = fetch_fut => res,
                _ = shared.demand_notify.notified() => {
                    // Instant seek preempts background prefetch.
                    continue;
                }
            }
        };

        match outcome {
            Ok((actual_start, data, total_len, supports_range)) => {
                let mut guard = shared.inner.lock();
                if let Some(total) = total_len {
                    guard.total_len = Some(total);
                }
                guard.supports_range = guard.supports_range && supports_range;
                if data.is_empty() && guard.total_len.is_none() {
                    guard.total_len = Some(actual_start);
                }
                let cursor = guard.read_cursor;
                guard.chunks.insert(actual_start, data, cursor);
                if is_demand {
                    guard.demand_offset = None;
                }
                shared.wait_cv.notify_all();
            }
            Err((kind, msg)) => {
                let mut guard = shared.inner.lock();
                guard.fatal_error = Some((kind, msg));
                guard.demand_offset = None;
                shared.wait_cv.notify_all();
                break;
            }
        }
    }
}

impl ProgressiveRangeReader {
    /// Opens a local audio file directly with zero network overhead.
    pub fn open_file(path: &Path) -> AppResult<Self> {
        let file = File::open(path)?;
        let meta = file.metadata().ok();
        let len = meta.as_ref().map(|m| m.len());
        let seekable = meta.as_ref().is_some_and(|m| m.is_file());
        Ok(Self {
            backend: ReaderBackend::LocalFile {
                file,
                len,
                seekable,
            },
        })
    }

    /// Opens an HTTP range-buffered stream starting with a 64 KiB initial burst.
    pub async fn open_http(
        client: Client,
        stream: ResolvedStream,
        track: Option<TrackMetadata>,
        resolver: Option<Arc<dyn StreamResolver>>,
    ) -> AppResult<Self> {
        let initial_len = stream.content_length;
        let shared = Arc::new(SharedRangeState {
            inner: Mutex::new(SharedRangeInner {
                stream,
                total_len: initial_len,
                supports_range: true,
                chunks: ChunkBuffer::default(),
                read_cursor: 0,
                demand_offset: None,
                fatal_error: None,
                refreshed_once: false,
            }),
            wait_cv: Condvar::new(),
            worker_notify: Notify::new(),
            demand_notify: Notify::new(),
            closed: AtomicBool::new(false),
            worker_exited: AtomicBool::new(false),
            probe_unseekable: AtomicBool::new(false),
        });

        let ctx = HttpFetchContext {
            client,
            track,
            resolver,
        };

        let burst_end = (INITIAL_BURST_BYTES as u64).saturating_sub(1);
        let (actual_start, burst_data, parsed_total, supports_range) =
            fetch_range_resilient(&ctx, &shared, 0, burst_end)
                .await
                .map_err(|(kind, msg)| {
                    if kind == io::ErrorKind::PermissionDenied {
                        AppError::HttpStatus {
                            status: 403,
                            message: msg,
                        }
                    } else {
                        AppError::Network(msg)
                    }
                })?;

        {
            let mut guard = shared.inner.lock();
            if let Some(total) = parsed_total {
                guard.total_len = Some(total);
            } else if burst_data.len() < INITIAL_BURST_BYTES && !supports_range {
                guard.total_len = Some(burst_data.len() as u64);
            }
            guard.supports_range = supports_range;
            guard.chunks.insert(actual_start, burst_data, 0);
        }

        let worker_shared = shared.clone();
        let worker_guard = WorkerExitGuard(shared.clone());
        let worker_handle = tokio::spawn(async move {
            let _exit_guard = worker_guard;
            run_prefetch_worker(ctx, worker_shared).await;
        });

        Ok(Self {
            backend: ReaderBackend::RemoteHttp {
                shared,
                position: 0,
                worker_handle: Some(worker_handle),
            },
        })
    }

    /// Temporarily reports `is_seekable() == false` for HTTP streams while the dropped guard
    /// is alive, preventing container probings (e.g. fragmented MP4) from scanning to EOF.
    pub fn probe_unseekable_guard(&self) -> Option<ProbeSeekGuard> {
        match &self.backend {
            ReaderBackend::LocalFile { .. } => None,
            ReaderBackend::RemoteHttp { shared, .. } => {
                shared.probe_unseekable.store(true, Ordering::Release);
                Some(ProbeSeekGuard(Arc::clone(shared)))
            }
        }
    }

    /// Returns total bytes currently cached in memory (0 for direct local files).
    pub fn buffered_bytes(&self) -> usize {
        match &self.backend {
            ReaderBackend::LocalFile { .. } => 0,
            ReaderBackend::RemoteHttp { shared, .. } => {
                shared.inner.lock().chunks.total_bytes
            }
        }
    }

    /// Returns the active remote stream URL if this reader is HTTP-backed.
    pub fn current_stream_url(&self) -> Option<String> {
        match &self.backend {
            ReaderBackend::LocalFile { .. } => None,
            ReaderBackend::RemoteHttp { shared, .. } => {
                Some(shared.inner.lock().stream.stream_url.clone())
            }
        }
    }
}

impl Read for ProgressiveRangeReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }

        match &mut self.backend {
            ReaderBackend::LocalFile { file, .. } => file.read(buf),
            ReaderBackend::RemoteHttp {
                shared, position, ..
            } => {
                let mut guard = shared.inner.lock();
                loop {
                    if let Some(total) = guard.total_len {
                        if *position >= total {
                            return Ok(0);
                        }
                    }

                    guard.read_cursor = *position;
                    let copied = guard.chunks.read_at(*position, buf);
                    if copied > 0 {
                        *position += copied as u64;
                        guard.read_cursor = *position;
                        shared.worker_notify.notify_one();
                        return Ok(copied);
                    }

                    if let Some((kind, ref msg)) = guard.fatal_error {
                        return Err(io::Error::new(kind, msg.clone()));
                    }

                    if !guard.supports_range {
                        return Ok(0);
                    }

                    if shared.closed.load(Ordering::Acquire) {
                        return Err(io::Error::new(
                            io::ErrorKind::BrokenPipe,
                            "range reader closed",
                        ));
                    }

                    if shared.worker_exited.load(Ordering::Acquire) {
                        return Err(io::Error::new(
                            io::ErrorKind::BrokenPipe,
                            "prefetch worker exited unexpectedly",
                        ));
                    }

                    guard.demand_offset = Some(*position);
                    shared.demand_notify.notify_one();
                    shared.worker_notify.notify_one();

                    let _ = shared.wait_cv.wait_for(&mut guard, std::time::Duration::from_millis(250));
                }
            }
        }
    }
}

impl Seek for ProgressiveRangeReader {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        match &mut self.backend {
            ReaderBackend::LocalFile { file, .. } => file.seek(pos),
            ReaderBackend::RemoteHttp {
                shared, position, ..
            } => {
                let mut guard = shared.inner.lock();
                let target = match pos {
                    SeekFrom::Start(offset) => offset,
                    SeekFrom::Current(delta) => {
                        let signed = i128::from(*position) + i128::from(delta);
                        u64::try_from(signed).map_err(|_| {
                            io::Error::new(io::ErrorKind::InvalidInput, "seek before start")
                        })?
                    }
                    SeekFrom::End(delta) => {
                        let total = guard.total_len.ok_or_else(|| {
                            io::Error::new(
                                io::ErrorKind::Unsupported,
                                "cannot seek from end when total length is unknown",
                            )
                        })?;
                        let signed = i128::from(total) + i128::from(delta);
                        u64::try_from(signed).map_err(|_| {
                            io::Error::new(io::ErrorKind::InvalidInput, "seek before start")
                        })?
                    }
                };
                *position = target;
                guard.read_cursor = target;
                shared.worker_notify.notify_one();
                Ok(target)
            }
        }
    }
}

impl MediaSource for ProgressiveRangeReader {
    fn is_seekable(&self) -> bool {
        match &self.backend {
            ReaderBackend::LocalFile { seekable, .. } => *seekable,
            ReaderBackend::RemoteHttp { shared, .. } => {
                if shared.probe_unseekable.load(Ordering::Acquire) {
                    false
                } else {
                    shared.inner.lock().supports_range
                }
            }
        }
    }

    fn byte_len(&self) -> Option<u64> {
        match &self.backend {
            ReaderBackend::LocalFile { len, .. } => *len,
            ReaderBackend::RemoteHttp { shared, .. } => {
                shared.inner.lock().total_len
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use parking_lot::Mutex;
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn deterministic_payload(len: usize) -> Vec<u8> {
        (0..len).map(|i| ((i * 31 + 17) % 251) as u8).collect()
    }

    struct MockRefreshResolver {
        next_stream: Mutex<Option<ResolvedStream>>,
        invalidated_urls: Mutex<Vec<String>>,
        refresh_calls: AtomicUsize,
    }

    impl MockRefreshResolver {
        fn new(next_stream: Option<ResolvedStream>) -> Self {
            Self {
                next_stream: Mutex::new(next_stream),
                invalidated_urls: Mutex::new(Vec::new()),
                refresh_calls: AtomicUsize::new(0),
            }
        }
    }

    #[async_trait]
    impl StreamResolver for MockRefreshResolver {
        async fn resolve_stream(
            &self,
            _track: &TrackMetadata,
            force_refresh: bool,
        ) -> AppResult<ResolvedStream> {
            assert!(force_refresh, "403/410 recovery must request force_refresh");
            self.refresh_calls.fetch_add(1, Ordering::SeqCst);
            self.next_stream
                .lock()
                .clone()
                .ok_or_else(|| AppError::StreamUnavailable("no replacement stream".into()))
        }

        async fn pre_resolve_top(&self, _tracks: &[TrackMetadata]) {}
        async fn warm_up(&self) {}

        fn invalidate_url(&self, url: &str) {
            self.invalidated_urls.lock().push(url.to_string());
        }
    }

    fn dummy_track(id: &str) -> TrackMetadata {
        TrackMetadata {
            id: id.into(),
            title: "Range Test".into(),
            artists: vec!["Tester".into()],
            album: "Test".into(),
            album_artist: String::new(),
            duration_seconds: 10.0,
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

    fn resolved(url: String, len: Option<u64>) -> ResolvedStream {
        ResolvedStream {
            cache_key: "k".into(),
            stream_url: url,
            mime_type: "application/octet-stream".into(),
            codec: "pcm".into(),
            bitrate_bps: 128_000,
            expires_at_ms: i64::MAX / 2,
            content_length: len,
            headers: BTreeMap::new(),
            client_name: "mock".into(),
        }
    }

    async fn spawn_range_server<F>(payload: Vec<u8>, policy: F) -> (String, Arc<Mutex<Vec<String>>>)
    where
        F: Fn(&str, u64, u64) -> Option<u16> + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let payload = Arc::new(payload);
        let policy = Arc::new(policy);
        let ranges_seen = Arc::new(Mutex::new(Vec::new()));
        let ranges_ref = ranges_seen.clone();

        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let payload = payload.clone();
                let policy = policy.clone();
                let ranges_ref = ranges_ref.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let range_hdr = req
                        .lines()
                        .find(|l| l.to_ascii_lowercase().starts_with("range:"))
                        .and_then(|l| l.split_once(':').map(|(_, v)| v.trim().to_string()));

                    if let Some(ref rh) = range_hdr {
                        ranges_ref.lock().push(format!("{path} {rh}"));
                    }

                    let total = payload.len() as u64;
                    let (start, end) = if let Some(rh) = range_hdr {
                        let spec = rh.strip_prefix("bytes=").unwrap_or("0-");
                        let (s, e) = spec.split_once('-').unwrap_or(("0", ""));
                        let start = s.parse::<u64>().unwrap_or(0);
                        let end = if e.is_empty() {
                            total.saturating_sub(1)
                        } else {
                            e.parse::<u64>().unwrap_or(total.saturating_sub(1)).min(total.saturating_sub(1))
                        };
                        (start, end)
                    } else {
                        (0, total.saturating_sub(1))
                    };

                    if let Some(err_status) = policy(path, start, end) {
                        let reason = match err_status {
                            403 => "Forbidden",
                            410 => "Gone",
                            _ => "Error",
                        };
                        let resp = format!(
                            "HTTP/1.1 {err_status} {reason}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        );
                        let _ = socket.write_all(resp.as_bytes()).await;
                        return;
                    }

                    if start >= total {
                        let resp = format!(
                            "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{total}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        );
                        let _ = socket.write_all(resp.as_bytes()).await;
                        return;
                    }

                    let slice = &payload[start as usize..=end as usize];
                    let hdr = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{total}\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                        slice.len()
                    );
                    let _ = socket.write_all(hdr.as_bytes()).await;
                    let _ = socket.write_all(slice).await;
                });
            }
        });

        (format!("http://{addr}"), ranges_seen)
    }

    #[test]
    fn local_file_media_source_reads_and_seeks_accurately() {
        let dir = std::env::temp_dir().join(format!("opentunes_range_local_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let file_path = dir.join("sample.bin");
        let data = deterministic_payload(8192);
        std::fs::write(&file_path, &data).expect("write temp file");

        let mut reader = ProgressiveRangeReader::open_file(&file_path).expect("open local file");
        assert!(reader.is_seekable());
        assert_eq!(reader.byte_len(), Some(8192));

        let mut head = [0u8; 64];
        reader.read_exact(&mut head).expect("read head");
        assert_eq!(&head[..], &data[..64]);

        assert_eq!(reader.seek(SeekFrom::End(-128)).expect("seek end"), 8064);
        let mut tail = Vec::new();
        reader.read_to_end(&mut tail).expect("read tail");
        assert_eq!(tail, data[8064..]);

        assert_eq!(reader.seek(SeekFrom::Start(4096)).expect("seek start"), 4096);
        assert_eq!(reader.seek(SeekFrom::Current(-64)).expect("seek current"), 4032);
        let mut mid = [0u8; 32];
        reader.read_exact(&mut mid).expect("read mid");
        assert_eq!(&mid[..], &data[4032..4064]);

        let _ = std::fs::remove_file(&file_path);
        let _ = std::fs::remove_dir(&dir);
    }

    #[tokio::test]
    async fn http_range_reader_fetches_64kib_initial_burst_and_prefetches_sequentially() {
        let data = deterministic_payload(320 * 1024);
        let (base, ranges_seen) = spawn_range_server(data.clone(), |_, _, _| None).await;
        let client = Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .expect("client");

        let mut reader = ProgressiveRangeReader::open_http(
            client,
            resolved(format!("{base}/audio.bin"), Some(data.len() as u64)),
            None,
            None,
        )
        .await
        .expect("open http");

        assert!(reader.is_seekable());
        assert_eq!(reader.byte_len(), Some(data.len() as u64));
        {
            let seen = ranges_seen.lock();
            assert!(!seen.is_empty());
            assert_eq!(seen[0], "/audio.bin bytes=0-65535");
        }

        let read_back = tokio::task::spawn_blocking(move || {
            let mut out = Vec::new();
            reader.read_to_end(&mut out).expect("read full stream");
            out
        })
        .await
        .expect("join");

        assert_eq!(read_back, data);
    }

    #[tokio::test]
    async fn http_range_reader_supports_instant_seek_forward_and_backward() {
        let data = deterministic_payload(300 * 1024);
        let (base, _) = spawn_range_server(data.clone(), |_, _, _| None).await;
        let client = Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .expect("client");

        let mut reader = ProgressiveRangeReader::open_http(
            client,
            resolved(format!("{base}/seek.bin"), Some(data.len() as u64)),
            None,
            None,
        )
        .await
        .expect("open http");

        tokio::task::spawn_blocking(move || {
            let pos = reader.seek(SeekFrom::End(-4096)).expect("seek near end");
            assert_eq!(pos, (data.len() - 4096) as u64);
            let mut tail = vec![0u8; 4096];
            reader.read_exact(&mut tail).expect("read tail");
            assert_eq!(tail, data[data.len() - 4096..]);

            let back = reader.seek(SeekFrom::Start(128)).expect("seek back");
            assert_eq!(back, 128);
            let mut early = vec![0u8; 256];
            reader.read_exact(&mut early).expect("read early");
            assert_eq!(early, data[128..384]);

            reader.seek(SeekFrom::Start(data.len() as u64 + 50)).expect("seek past eof");
            let mut empty = [0u8; 16];
            assert_eq!(reader.read(&mut empty).expect("eof read"), 0);
        })
        .await
        .expect("join");
    }

    #[tokio::test]
    async fn http_range_reader_recovers_from_403_and_enforces_oneshot_refresh_on_410() {
        let data = deterministic_payload(200 * 1024);
        let (base, _) = spawn_range_server(data.clone(), |path, start, _| {
            if path == "/v1/expired" && start >= 65_536 {
                Some(403)
            } else if path == "/v1/gone" && start >= 65_536 {
                Some(410)
            } else if path == "/v2/still-forbidden" && start >= 65_536 {
                Some(403)
            } else {
                None
            }
        })
        .await;

        let client = Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .expect("client");

        // Case 1: 403 mid-stream triggers cache invalidation + force_refresh and resumes cleanly.
        let v1_url = format!("{base}/v1/expired");
        let v2_url = format!("{base}/v2/refreshed");
        let resolver = Arc::new(MockRefreshResolver::new(Some(resolved(
            v2_url.clone(),
            Some(data.len() as u64),
        ))));
        let mut reader = ProgressiveRangeReader::open_http(
            client.clone(),
            resolved(v1_url.clone(), Some(data.len() as u64)),
            Some(dummy_track("t-recover")),
            Some(resolver.clone()),
        )
        .await
        .expect("open http");

        let recovered = tokio::task::spawn_blocking(move || {
            let mut out = Vec::new();
            reader.read_to_end(&mut out).expect("recover across 403");
            (out, reader.current_stream_url())
        })
        .await
        .expect("join");

        assert_eq!(recovered.0, data);
        assert_eq!(recovered.1.as_deref(), Some(v2_url.as_str()));
        assert_eq!(resolver.refresh_calls.load(Ordering::SeqCst), 1);
        assert_eq!(resolver.invalidated_urls.lock().as_slice(), &[v1_url]);

        // Case 2: 410 refreshes ONCE; if replacement also returns 403, errors cleanly without looping.
        let resolver_oneshot = Arc::new(MockRefreshResolver::new(Some(resolved(
            format!("{base}/v2/still-forbidden"),
            Some(data.len() as u64),
        ))));
        let mut reader_fail = ProgressiveRangeReader::open_http(
            client,
            resolved(format!("{base}/v1/gone"), Some(data.len() as u64)),
            Some(dummy_track("t-fail")),
            Some(resolver_oneshot.clone()),
        )
        .await
        .expect("open http");

        let err = tokio::task::spawn_blocking(move || {
            let mut out = Vec::new();
            reader_fail.read_to_end(&mut out)
        })
        .await
        .expect("join")
        .expect_err("second 403 after oneshot refresh must error");

        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(resolver_oneshot.refresh_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn read_unblocks_with_error_if_prefetch_worker_exits_abnormally() {
        let data = deterministic_payload(256 * 1024);
        let (base, _) = spawn_range_server(data.clone(), |_, _, _| None).await;
        let client = Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .expect("client");

        let mut reader = ProgressiveRangeReader::open_http(
            client,
            resolved(format!("{base}/abort.bin"), Some(data.len() as u64)),
            None,
            None,
        )
        .await
        .expect("open http");

        // Abort the background prefetch worker forcibly to simulate abnormal exit.
        if let ReaderBackend::RemoteHttp {
            ref mut worker_handle,
            ..
        } = reader.backend
        {
            if let Some(handle) = worker_handle.take() {
                handle.abort();
                let _ = handle.await;
            }
        }

        // Seek beyond cached 64 KiB burst and attempt read; must return Err promptly instead of hanging.
        let res = tokio::time::timeout(
            Duration::from_secs(2),
            tokio::task::spawn_blocking(move || {
                reader.seek(SeekFrom::Start(200 * 1024)).expect("seek");
                let mut buf = [0u8; 64];
                reader.read(&mut buf)
            }),
        )
        .await
        .expect("read must not deadlock when worker exits")
        .expect("join");

        assert!(res.is_err(), "expected read error when prefetch worker exited");
    }
}
