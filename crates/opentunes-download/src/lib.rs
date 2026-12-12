//! Pure-Rust downloader, tagger, lyrics parser/provider, and progress/notification coordinator.

pub mod lrc_parser;
pub mod lyrics_provider;
pub mod manager;
pub mod mp4_remux;
pub mod notifications;
pub mod pipeline;
pub mod progress;

pub use lrc_parser::{
    LrcParser, compute_word_fill_progress, find_active_line_index, generate_weighted_word_timings,
    resolve_local_lrc_path, sidecar_lrc_path,
};
pub use lyrics_provider::{
    LrclibLyricsProvider, resolve_lyrics_for_track, resolve_lyrics_for_track_with_roots,
};
pub use manager::{
    CompletedTrackEvent, DEFAULT_CHUNK_SIZE_BYTES, DEFAULT_MAX_RETRIES, DownloadManager,
    DownloadManagerConfig, NotificationCallback, SKIP_EXISTING_MIN_BYTES, TrackCompletedHook,
    parse_content_range_total, partial_download_path, resolve_track_output_path,
};
pub use notifications::{
    DEFAULT_NOTIFICATION_THROTTLE_MS, DownloadNotificationCoordinator, DownloadNotificationPayload,
    NotificationTransitionKind,
};
pub use pipeline::{PureRustAudioPipeline, optimize_cover_image};
pub use progress::DownloadProgressAggregator;
