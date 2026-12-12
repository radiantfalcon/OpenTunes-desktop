//! Download progress aggregation with EMA speed smoothing and sticky active task selection.

use opentunes_model::{DownloadBatchSummary, DownloadTaskSnapshot, TrackStatus};
use std::time::Instant;

const EMA_PREV_WEIGHT: f64 = 0.35;
const EMA_RAW_WEIGHT: f64 = 0.65;

/// Aggregates concurrent download tasks into a stable, flicker-free [`DownloadBatchSummary`].
#[derive(Debug, Clone)]
pub struct DownloadProgressAggregator {
    sticky_active_task_id: Option<String>,
    smoothed_speed_mb_s: f64,
    last_nonzero_speed_ms: Option<u64>,
    speed_hold_window_ms: u64,
    created_at: Instant,
}

impl Default for DownloadProgressAggregator {
    fn default() -> Self {
        Self::new()
    }
}

impl DownloadProgressAggregator {
    pub fn new() -> Self {
        Self {
            sticky_active_task_id: None,
            smoothed_speed_mb_s: 0.0,
            last_nonzero_speed_ms: None,
            speed_hold_window_ms: 2_500,
            created_at: Instant::now(),
        }
    }

    pub fn with_speed_hold_window_ms(mut self, window_ms: u64) -> Self {
        self.speed_hold_window_ms = window_ms;
        self
    }

    pub fn reset(&mut self) {
        self.sticky_active_task_id = None;
        self.smoothed_speed_mb_s = 0.0;
        self.last_nonzero_speed_ms = None;
    }

    pub fn aggregate(&mut self, tasks: &[DownloadTaskSnapshot]) -> DownloadBatchSummary {
        let now_ms = self.created_at.elapsed().as_millis() as u64;
        self.aggregate_at(tasks, now_ms)
    }

    pub fn aggregate_at(
        &mut self,
        tasks: &[DownloadTaskSnapshot],
        now_ms: u64,
    ) -> DownloadBatchSummary {
        let visible: Vec<DownloadTaskSnapshot> = tasks
            .iter()
            .filter(|t| t.status != TrackStatus::Cancelled)
            .cloned()
            .collect();

        if visible.is_empty() {
            self.reset();
            return DownloadBatchSummary {
                is_visible: false,
                ..Default::default()
            };
        }

        let total_count = visible.len();
        let completed_count = visible
            .iter()
            .filter(|t| matches!(t.status, TrackStatus::Completed | TrackStatus::Skipped))
            .count();
        let failed_count = visible
            .iter()
            .filter(|t| t.status == TrackStatus::Failed)
            .count();

        let has_active = visible.iter().any(|t| t.status.is_active());
        let has_paused = visible.iter().any(|t| t.status == TrackStatus::Paused);
        let is_paused = !has_active && has_paused;
        let is_finished = !has_active && !has_paused;

        let header_label = if is_finished {
            if completed_count == 0 && failed_count > 0 {
                "Download Failed".to_string()
            } else if failed_count > 0 {
                format!(
                    "Downloaded {completed_count} of {total_count} ({failed_count} failed)"
                )
            } else {
                "Finished Downloading".to_string()
            }
        } else if is_paused {
            "Downloads Paused".to_string()
        } else {
            "Currently Downloading".to_string()
        };

        let (active_task_id, active_track_title) =
            self.resolve_sticky_task(&visible, is_paused, is_finished);

        let overall_progress = if is_finished {
            if failed_count == 0 {
                100.0
            } else if total_count == 0 {
                0.0
            } else {
                ((completed_count as f32 / total_count as f32) * 100.0).clamp(0.0, 100.0)
            }
        } else {
            let sum: f32 = visible.iter().map(weighted_task_progress).sum();
            (sum / total_count as f32).clamp(0.0, 100.0)
        };

        self.update_speed(&visible, is_paused, is_finished, now_ms);
        let speed_label = format!("{:.1} MB/s", self.smoothed_speed_mb_s);

        DownloadBatchSummary {
            is_visible: true,
            header_label,
            active_task_id,
            active_track_title,
            completed_count,
            failed_count,
            total_count,
            overall_progress,
            smoothed_speed_mb_s: self.smoothed_speed_mb_s,
            speed_label,
            is_paused,
            is_finished,
            tasks: visible,
        }
    }

    fn resolve_sticky_task(
        &mut self,
        visible: &[DownloadTaskSnapshot],
        is_paused: bool,
        is_finished: bool,
    ) -> (Option<String>, String) {
        if is_finished {
            self.sticky_active_task_id = None;
            return (None, String::new());
        }

        if is_paused {
            if let Some(ref sticky_id) = self.sticky_active_task_id {
                if let Some(found) = visible
                    .iter()
                    .find(|t| &t.id == sticky_id && t.status == TrackStatus::Paused)
                {
                    return (Some(found.id.clone()), found.track.title.clone());
                }
            }
            if let Some(paused_task) = visible.iter().find(|t| t.status == TrackStatus::Paused) {
                self.sticky_active_task_id = Some(paused_task.id.clone());
                return (Some(paused_task.id.clone()), paused_task.track.title.clone());
            }
            self.sticky_active_task_id = None;
            return (None, String::new());
        }

        if let Some(ref sticky_id) = self.sticky_active_task_id {
            if let Some(found) = visible
                .iter()
                .find(|t| &t.id == sticky_id && is_running_stage(t.status))
            {
                return (Some(found.id.clone()), found.track.title.clone());
            }
        }

        let picked = visible
            .iter()
            .find(|t| t.status == TrackStatus::Downloading)
            .or_else(|| {
                visible
                    .iter()
                    .find(|t| matches!(t.status, TrackStatus::Converting | TrackStatus::Tagging))
            })
            .or_else(|| visible.iter().find(|t| t.status == TrackStatus::Matching))
            .or_else(|| visible.iter().find(|t| t.status == TrackStatus::Queued));

        if let Some(task) = picked {
            self.sticky_active_task_id = Some(task.id.clone());
            (Some(task.id.clone()), task.track.title.clone())
        } else {
            self.sticky_active_task_id = None;
            (None, String::new())
        }
    }

    fn update_speed(
        &mut self,
        visible: &[DownloadTaskSnapshot],
        is_paused: bool,
        is_finished: bool,
        now_ms: u64,
    ) {
        if is_paused || is_finished {
            self.smoothed_speed_mb_s = 0.0;
            self.last_nonzero_speed_ms = None;
            return;
        }

        let raw_speed: f64 = visible
            .iter()
            .filter(|t| t.status == TrackStatus::Downloading)
            .map(|t| {
                if t.speed_mb_s.is_finite() && t.speed_mb_s > 0.0 {
                    t.speed_mb_s
                } else {
                    0.0
                }
            })
            .sum();

        if raw_speed > 0.0 {
            if self.smoothed_speed_mb_s <= 0.0 {
                self.smoothed_speed_mb_s = raw_speed;
            } else {
                self.smoothed_speed_mb_s =
                    self.smoothed_speed_mb_s * EMA_PREV_WEIGHT + raw_speed * EMA_RAW_WEIGHT;
            }
            self.last_nonzero_speed_ms = Some(now_ms);
            return;
        }

        let is_post_processing = visible
            .iter()
            .any(|t| matches!(t.status, TrackStatus::Converting | TrackStatus::Tagging));
        let within_hold_window = self
            .last_nonzero_speed_ms
            .is_some_and(|prev| now_ms.saturating_sub(prev) <= self.speed_hold_window_ms);

        if !is_post_processing && !within_hold_window {
            self.smoothed_speed_mb_s = 0.0;
        }
    }
}

fn is_running_stage(status: TrackStatus) -> bool {
    matches!(
        status,
        TrackStatus::Matching
            | TrackStatus::Downloading
            | TrackStatus::Converting
            | TrackStatus::Tagging
    )
}

fn weighted_task_progress(task: &DownloadTaskSnapshot) -> f32 {
    match task.status {
        TrackStatus::Completed | TrackStatus::Skipped => 100.0,
        TrackStatus::Tagging => task.progress_percent.max(95.0).min(99.0),
        TrackStatus::Converting => task.progress_percent.max(90.0).min(99.0),
        TrackStatus::Downloading | TrackStatus::Matching | TrackStatus::Paused => {
            task.progress_percent.clamp(0.0, 100.0)
        }
        TrackStatus::Queued | TrackStatus::Cancelled | TrackStatus::Failed => 0.0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentunes_model::{TrackMetadata, TrackStatus};

    fn make_task(
        id: &str,
        title: &str,
        status: TrackStatus,
        progress_percent: f32,
        speed_mb_s: f64,
    ) -> DownloadTaskSnapshot {
        DownloadTaskSnapshot {
            id: id.into(),
            track: TrackMetadata {
                id: id.into(),
                title: title.into(),
                artists: vec!["Artist".into()],
                album: "Album".into(),
                album_artist: "Artist".into(),
                duration_seconds: 180.0,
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
                source_provider: "catalog".into(),
                stream_id: None,
                local_path: None,
                lrc_path: None,
            },
            playlist_id: "pl1".into(),
            playlist_title: "Playlist".into(),
            index: 1,
            total_tracks: 3,
            status,
            progress_percent,
            speed_mb_s,
            speed_label: format!("{speed_mb_s:.1} MB/s"),
            eta_seconds: None,
            error_message: None,
            output_path: None,
        }
    }

    #[test]
    fn filters_cancelled_and_computes_headers_and_weighted_progress() {
        let mut agg = DownloadProgressAggregator::new();

        let tasks = vec![
            make_task("1", "Track 1", TrackStatus::Completed, 100.0, 0.0),
            make_task("2", "Track 2", TrackStatus::Downloading, 50.0, 4.0),
            make_task("3", "Track 3", TrackStatus::Cancelled, 0.0, 0.0),
        ];

        let summary = agg.aggregate_at(&tasks, 100);
        assert!(summary.is_visible);
        assert_eq!(summary.header_label, "Currently Downloading");
        assert_eq!(summary.total_count, 2);
        assert_eq!(summary.completed_count, 1);
        assert_eq!(summary.tasks.len(), 2);
        assert!((summary.overall_progress - 75.0).abs() < 0.01);

        // All paused
        let paused = vec![
            make_task("1", "Track 1", TrackStatus::Completed, 100.0, 0.0),
            make_task("2", "Track 2", TrackStatus::Paused, 50.0, 0.0),
        ];
        let p_sum = agg.aggregate_at(&paused, 200);
        assert_eq!(p_sum.header_label, "Downloads Paused");
        assert!(p_sum.is_paused);
        assert_eq!(p_sum.smoothed_speed_mb_s, 0.0);

        // All finished
        let finished = vec![
            make_task("1", "Track 1", TrackStatus::Completed, 100.0, 0.0),
            make_task("2", "Track 2", TrackStatus::Skipped, 100.0, 0.0),
        ];
        let f_sum = agg.aggregate_at(&finished, 300);
        assert_eq!(f_sum.header_label, "Finished Downloading");
        assert!(f_sum.is_finished);
        assert_eq!(f_sum.overall_progress, 100.0);
        assert_eq!(f_sum.active_task_id, None);
    }

    #[test]
    fn ema_speed_smoothing_and_anti_flicker_hold_prevent_false_zero() {
        let mut agg = DownloadProgressAggregator::new();

        // First speed sample initializes directly (10.0 MB/s)
        let t1 = vec![make_task("1", "Song A", TrackStatus::Downloading, 10.0, 10.0)];
        let s1 = agg.aggregate_at(&t1, 100);
        assert!((s1.smoothed_speed_mb_s - 10.0).abs() < 1e-6);

        // Second sample: prev * 0.35 + raw * 0.65 = 10.0 * 0.35 + 20.0 * 0.65 = 16.5
        let t2 = vec![make_task("1", "Song A", TrackStatus::Downloading, 30.0, 20.0)];
        let s2 = agg.aggregate_at(&t2, 300);
        assert!((s2.smoothed_speed_mb_s - 16.5).abs() < 1e-6);
        assert_eq!(s2.speed_label, "16.5 MB/s");

        // Brief 0.0 speed poll within grace window holds smoothed speed instead of flashing 0.0 MB/s
        let t3 = vec![make_task("1", "Song A", TrackStatus::Downloading, 30.0, 0.0)];
        let s3 = agg.aggregate_at(&t3, 1_000);
        assert!((s3.smoothed_speed_mb_s - 16.5).abs() < 1e-6);

        // Converting stage also retains speed without false zero
        let t4 = vec![make_task("1", "Song A", TrackStatus::Converting, 92.0, 0.0)];
        let s4 = agg.aggregate_at(&t4, 5_000);
        assert!(s4.smoothed_speed_mb_s > 0.0);

        // Prolonged 0.0 speed during Downloading past hold window resets to 0.0
        let t5 = vec![make_task("1", "Song A", TrackStatus::Downloading, 30.0, 0.0)];
        let s5 = agg.aggregate_at(&t5, 5_000);
        assert_eq!(s5.smoothed_speed_mb_s, 0.0);
    }

    #[test]
    fn sticky_active_task_stays_locked_until_completion() {
        let mut agg = DownloadProgressAggregator::new();

        // Task 2 starts downloading first -> sticky locks to "2"
        let step1 = vec![
            make_task("1", "First Queued", TrackStatus::Queued, 0.0, 0.0),
            make_task("2", "Active Two", TrackStatus::Downloading, 25.0, 3.0),
        ];
        let s1 = agg.aggregate_at(&step1, 100);
        assert_eq!(s1.active_task_id.as_deref(), Some("2"));
        assert_eq!(s1.active_track_title, "Active Two");

        // Task 1 also starts downloading -> sticky remains locked on "2" (no title flicker!)
        let step2 = vec![
            make_task("1", "First Queued", TrackStatus::Downloading, 10.0, 2.0),
            make_task("2", "Active Two", TrackStatus::Downloading, 60.0, 3.0),
        ];
        let s2 = agg.aggregate_at(&step2, 200);
        assert_eq!(s2.active_task_id.as_deref(), Some("2"));

        // Task 2 finishes -> sticky advances cleanly to "1"
        let step3 = vec![
            make_task("1", "First Queued", TrackStatus::Downloading, 40.0, 4.0),
            make_task("2", "Active Two", TrackStatus::Completed, 100.0, 0.0),
        ];
        let s3 = agg.aggregate_at(&step3, 300);
        assert_eq!(s3.active_task_id.as_deref(), Some("1"));
        assert_eq!(s3.active_track_title, "First Queued");
    }

    #[test]
    fn failed_batch_reports_download_failed_instead_of_100_percent() {
        let mut agg = DownloadProgressAggregator::new();
        let failed = vec![make_task("1", "Broken Song", TrackStatus::Failed, 0.0, 0.0)];
        let sum = agg.aggregate_at(&failed, 100);
        assert_eq!(sum.header_label, "Download Failed");
        assert_eq!(sum.completed_count, 0);
        assert_eq!(sum.failed_count, 1);
        assert_eq!(sum.overall_progress, 0.0);

        let partial = vec![
            make_task("1", "Good Song", TrackStatus::Completed, 100.0, 0.0),
            make_task("2", "Bad Song", TrackStatus::Failed, 0.0, 0.0),
        ];
        let p_sum = agg.aggregate_at(&partial, 200);
        assert_eq!(p_sum.header_label, "Downloaded 1 of 2 (1 failed)");
        assert_eq!(p_sum.completed_count, 1);
        assert_eq!(p_sum.failed_count, 1);
        assert!((p_sum.overall_progress - 50.0).abs() < 0.01);
    }
}
