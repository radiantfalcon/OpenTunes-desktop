//! Throttled persistent download notification coordinator with urgent transition bypass.

use opentunes_model::{DownloadBatchSummary, TrackStatus};
use serde::{Deserialize, Serialize};
use std::time::Instant;

/// Default minimum interval between non-urgent notification progress updates.
pub const DEFAULT_NOTIFICATION_THROTTLE_MS: u64 = 650;

/// Transition category explaining why a notification payload was emitted.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum NotificationTransitionKind {
    Started,
    Progress,
    TaskChanged,
    Paused,
    Resumed,
    Finished,
    Cancelled,
}

/// Persistent desktop notification state payload emitted to UI / OS notification layers.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DownloadNotificationPayload {
    pub kind: NotificationTransitionKind,
    pub active_task_id: Option<String>,
    pub active_track_title: String,
    pub header_label: String,
    pub title: String,
    pub body: String,
    pub completed_count: usize,
    pub total_count: usize,
    pub overall_progress: f32,
    pub speed_label: String,
    pub is_paused: bool,
    pub is_finished: bool,
    pub should_dismiss: bool,
}

/// Coordinates persistent download notifications (`>= 650ms` throttle + immediate urgent transitions).
#[derive(Debug, Clone)]
pub struct DownloadNotificationCoordinator {
    throttle_ms: u64,
    created_at: Instant,
    last_emitted_at_ms: Option<u64>,
    last_visible: bool,
    sticky_active_task_id: Option<String>,
    last_completed_count: usize,
    last_total_count: usize,
    last_is_paused: bool,
    last_is_finished: bool,
}

impl Default for DownloadNotificationCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

impl DownloadNotificationCoordinator {
    pub fn new() -> Self {
        Self::with_throttle_ms(DEFAULT_NOTIFICATION_THROTTLE_MS)
    }

    pub fn with_throttle_ms(throttle_ms: u64) -> Self {
        Self {
            throttle_ms,
            created_at: Instant::now(),
            last_emitted_at_ms: None,
            last_visible: false,
            sticky_active_task_id: None,
            last_completed_count: 0,
            last_total_count: 0,
            last_is_paused: false,
            last_is_finished: false,
        }
    }

    pub fn reset(&mut self) {
        self.last_emitted_at_ms = None;
        self.last_visible = false;
        self.sticky_active_task_id = None;
        self.last_completed_count = 0;
        self.last_total_count = 0;
        self.last_is_paused = false;
        self.last_is_finished = false;
    }

    pub fn sticky_active_task_id(&self) -> Option<&str> {
        self.sticky_active_task_id.as_deref()
    }

    pub fn evaluate(&mut self, summary: &DownloadBatchSummary) -> Option<DownloadNotificationPayload> {
        let now_ms = self.created_at.elapsed().as_millis() as u64;
        self.evaluate_at(summary, now_ms)
    }

    pub fn evaluate_at(
        &mut self,
        summary: &DownloadBatchSummary,
        now_ms: u64,
    ) -> Option<DownloadNotificationPayload> {
        if !summary.is_visible {
            if !self.last_visible {
                return None;
            }
            let completed = self.last_completed_count;
            self.last_visible = false;
            self.sticky_active_task_id = None;
            self.last_completed_count = 0;
            self.last_total_count = 0;
            self.last_is_paused = false;
            self.last_is_finished = false;
            self.last_emitted_at_ms = Some(now_ms);

            return Some(DownloadNotificationPayload {
                kind: NotificationTransitionKind::Cancelled,
                active_task_id: None,
                active_track_title: String::new(),
                header_label: "Downloads Cancelled".to_string(),
                title: "Downloads Cancelled".to_string(),
                body: format!("{completed} completed"),
                completed_count: completed,
                total_count: 0,
                overall_progress: 0.0,
                speed_label: "0.0 MB/s".to_string(),
                is_paused: false,
                is_finished: false,
                should_dismiss: true,
            });
        }

        let (effective_task_id, effective_track_title) = self.resolve_sticky_task(summary);

        let started = !self.last_visible;
        let finished_transition = summary.is_finished && !self.last_is_finished;
        let resumed_from_finished = !summary.is_finished && self.last_is_finished;
        let paused_transition = summary.is_paused && !self.last_is_paused;
        let resumed_transition = !summary.is_paused && self.last_is_paused;
        let completed_changed = summary.completed_count != self.last_completed_count;
        let total_changed = summary.total_count != self.last_total_count;
        let task_changed = effective_task_id != self.sticky_active_task_id;

        let is_urgent = started
            || finished_transition
            || resumed_from_finished
            || paused_transition
            || resumed_transition
            || completed_changed
            || total_changed
            || task_changed;

        if !is_urgent {
            if summary.is_paused || summary.is_finished {
                return None;
            }
            let elapsed = self
                .last_emitted_at_ms
                .map_or(u64::MAX, |prev| now_ms.saturating_sub(prev));
            if elapsed < self.throttle_ms {
                return None;
            }
        }

        let kind = if finished_transition || (summary.is_finished && started) {
            NotificationTransitionKind::Finished
        } else if paused_transition {
            NotificationTransitionKind::Paused
        } else if resumed_transition {
            NotificationTransitionKind::Resumed
        } else if started || resumed_from_finished {
            NotificationTransitionKind::Started
        } else if total_changed && summary.total_count < self.last_total_count && !completed_changed
        {
            NotificationTransitionKind::Cancelled
        } else if task_changed {
            NotificationTransitionKind::TaskChanged
        } else {
            NotificationTransitionKind::Progress
        };

        let title = if summary.is_finished {
            "Finished Downloading".to_string()
        } else if summary.is_paused {
            "Downloads Paused".to_string()
        } else if !effective_track_title.is_empty() {
            effective_track_title.clone()
        } else {
            summary.header_label.clone()
        };

        let body = if summary.is_finished {
            format!("{}/{} completed", summary.completed_count, summary.total_count)
        } else if summary.is_paused {
            format!(
                "{}/{} • {:.0}% • Paused",
                summary.completed_count, summary.total_count, summary.overall_progress
            )
        } else {
            format!(
                "{}/{} • {:.0}% • {}",
                summary.completed_count,
                summary.total_count,
                summary.overall_progress,
                summary.speed_label
            )
        };

        self.last_emitted_at_ms = Some(now_ms);
        self.last_visible = true;
        self.sticky_active_task_id = effective_task_id.clone();
        self.last_completed_count = summary.completed_count;
        self.last_total_count = summary.total_count;
        self.last_is_paused = summary.is_paused;
        self.last_is_finished = summary.is_finished;

        Some(DownloadNotificationPayload {
            kind,
            active_task_id: effective_task_id,
            active_track_title: effective_track_title,
            header_label: summary.header_label.clone(),
            title,
            body,
            completed_count: summary.completed_count,
            total_count: summary.total_count,
            overall_progress: summary.overall_progress,
            speed_label: summary.speed_label.clone(),
            is_paused: summary.is_paused,
            is_finished: summary.is_finished,
            should_dismiss: false,
        })
    }

    fn resolve_sticky_task(&self, summary: &DownloadBatchSummary) -> (Option<String>, String) {
        if summary.is_finished {
            return (None, String::new());
        }

        if summary.tasks.is_empty() {
            return (
                summary.active_task_id.clone(),
                summary.active_track_title.clone(),
            );
        }

        if summary.is_paused {
            if let Some(ref sticky_id) = self.sticky_active_task_id {
                if let Some(found) = summary
                    .tasks
                    .iter()
                    .find(|t| &t.id == sticky_id && t.status == TrackStatus::Paused)
                {
                    return (Some(found.id.clone()), found.track.title.clone());
                }
            }
            if let Some(ref active_id) = summary.active_task_id {
                if let Some(found) = summary
                    .tasks
                    .iter()
                    .find(|t| &t.id == active_id && t.status == TrackStatus::Paused)
                {
                    return (Some(found.id.clone()), found.track.title.clone());
                }
            }
            if let Some(found) = summary
                .tasks
                .iter()
                .find(|t| t.status == TrackStatus::Paused)
            {
                return (Some(found.id.clone()), found.track.title.clone());
            }
            return (None, String::new());
        }

        if let Some(ref sticky_id) = self.sticky_active_task_id {
            if let Some(found) = summary
                .tasks
                .iter()
                .find(|t| &t.id == sticky_id && is_running_stage(t.status))
            {
                return (Some(found.id.clone()), found.track.title.clone());
            }
        }

        if let Some(ref active_id) = summary.active_task_id {
            if let Some(found) = summary
                .tasks
                .iter()
                .find(|t| &t.id == active_id && is_running_stage(t.status))
            {
                return (Some(found.id.clone()), found.track.title.clone());
            }
        }

        let picked = summary
            .tasks
            .iter()
            .find(|t| t.status == TrackStatus::Downloading)
            .or_else(|| {
                summary
                    .tasks
                    .iter()
                    .find(|t| matches!(t.status, TrackStatus::Converting | TrackStatus::Tagging))
            })
            .or_else(|| {
                summary
                    .tasks
                    .iter()
                    .find(|t| t.status == TrackStatus::Matching)
            })
            .or_else(|| {
                summary
                    .tasks
                    .iter()
                    .find(|t| t.status == TrackStatus::Queued)
            });

        if let Some(task) = picked {
            (Some(task.id.clone()), task.track.title.clone())
        } else {
            (None, String::new())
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

#[cfg(test)]
mod tests {
    use super::*;
    use opentunes_model::{DownloadTaskSnapshot, TrackMetadata};

    fn make_task(id: &str, title: &str, status: TrackStatus, progress: f32) -> DownloadTaskSnapshot {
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
            playlist_title: "Mix".into(),
            index: 1,
            total_tracks: 2,
            status,
            progress_percent: progress,
            speed_mb_s: 3.5,
            speed_label: "3.5 MB/s".into(),
            eta_seconds: Some(12),
            error_message: None,
            output_path: None,
        }
    }

    fn make_summary(
        active_id: Option<&str>,
        active_title: &str,
        completed: usize,
        total: usize,
        progress: f32,
        is_paused: bool,
        is_finished: bool,
        tasks: Vec<DownloadTaskSnapshot>,
    ) -> DownloadBatchSummary {
        DownloadBatchSummary {
            is_visible: total > 0 || !tasks.is_empty(),
            header_label: if is_finished {
                "Finished Downloading".into()
            } else if is_paused {
                "Downloads Paused".into()
            } else {
                "Currently Downloading".into()
            },
            active_task_id: active_id.map(str::to_string),
            active_track_title: active_title.into(),
            completed_count: completed,
            failed_count: 0,
            total_count: total,
            overall_progress: progress,
            smoothed_speed_mb_s: if is_paused || is_finished { 0.0 } else { 3.5 },
            speed_label: if is_paused || is_finished {
                "0.0 MB/s".into()
            } else {
                "3.5 MB/s".into()
            },
            is_paused,
            is_finished,
            tasks,
        }
    }

    #[test]
    fn emits_immediately_on_start_and_throttles_progress_within_650ms() {
        let mut coord = DownloadNotificationCoordinator::new();
        let t1 = make_task("t1", "Midnight Echo", TrackStatus::Downloading, 5.0);
        let t2 = make_task("t2", "Solar Wind", TrackStatus::Queued, 0.0);

        let s0 = make_summary(
            Some("t1"),
            "Midnight Echo",
            0,
            2,
            2.5,
            false,
            false,
            vec![t1.clone(), t2.clone()],
        );
        let p0 = coord.evaluate_at(&s0, 0).expect("initial start emits");
        assert_eq!(p0.kind, NotificationTransitionKind::Started);
        assert_eq!(p0.active_task_id.as_deref(), Some("t1"));
        assert_eq!(p0.active_track_title, "Midnight Echo");
        assert!(!p0.should_dismiss);

        // Throttled at 200ms and 649ms
        let s1 = make_summary(
            Some("t1"),
            "Midnight Echo",
            0,
            2,
            15.0,
            false,
            false,
            vec![make_task("t1", "Midnight Echo", TrackStatus::Downloading, 30.0), t2.clone()],
        );
        assert_eq!(coord.evaluate_at(&s1, 200), None);
        assert_eq!(coord.evaluate_at(&s1, 649), None);

        // Exact 650ms boundary emits progress
        let s2 = make_summary(
            Some("t1"),
            "Midnight Echo",
            0,
            2,
            40.0,
            false,
            false,
            vec![make_task("t1", "Midnight Echo", TrackStatus::Downloading, 80.0), t2],
        );
        let p2 = coord.evaluate_at(&s2, 650).expect("650ms window allows emit");
        assert_eq!(p2.kind, NotificationTransitionKind::Progress);
        assert!((p2.overall_progress - 40.0).abs() < 0.01);

        // Next window resets relative to 650ms
        assert_eq!(coord.evaluate_at(&s2, 1_100), None);
        assert!(coord.evaluate_at(&s2, 1_300).is_some());
    }

    #[test]
    fn urgent_transitions_bypass_650ms_throttle_and_avoid_idle_spam() {
        let mut coord = DownloadNotificationCoordinator::new();

        let s0 = make_summary(
            Some("t1"),
            "Track One",
            0,
            2,
            10.0,
            false,
            false,
            vec![
                make_task("t1", "Track One", TrackStatus::Downloading, 20.0),
                make_task("t2", "Track Two", TrackStatus::Queued, 0.0),
            ],
        );
        assert!(coord.evaluate_at(&s0, 0).is_some());

        // Completed count changes at t=50 -> immediate emit even before 650ms
        let s1 = make_summary(
            Some("t2"),
            "Track Two",
            1,
            2,
            55.0,
            false,
            false,
            vec![
                make_task("t1", "Track One", TrackStatus::Completed, 100.0),
                make_task("t2", "Track Two", TrackStatus::Downloading, 10.0),
            ],
        );
        let p1 = coord.evaluate_at(&s1, 50).expect("task/completed transition emits immediately");
        assert_eq!(p1.active_task_id.as_deref(), Some("t2"));
        assert_eq!(p1.completed_count, 1);

        // Total count increases at t=80 -> immediate emit
        let s2 = make_summary(
            Some("t2"),
            "Track Two",
            1,
            3,
            37.0,
            false,
            false,
            vec![
                make_task("t1", "Track One", TrackStatus::Completed, 100.0),
                make_task("t2", "Track Two", TrackStatus::Downloading, 12.0),
                make_task("t3", "Track Three", TrackStatus::Queued, 0.0),
            ],
        );
        let p2 = coord.evaluate_at(&s2, 80).expect("total count change emits immediately");
        assert_eq!(p2.total_count, 3);

        // Pause at t=120 -> immediate Paused; polling again at t=1_000 does NOT spam
        let s_pause = make_summary(
            Some("t2"),
            "Track Two",
            1,
            3,
            37.0,
            true,
            false,
            vec![
                make_task("t1", "Track One", TrackStatus::Completed, 100.0),
                make_task("t2", "Track Two", TrackStatus::Paused, 12.0),
                make_task("t3", "Track Three", TrackStatus::Paused, 0.0),
            ],
        );
        let p_pause = coord.evaluate_at(&s_pause, 120).expect("pause emits immediately");
        assert_eq!(p_pause.kind, NotificationTransitionKind::Paused);
        assert!(p_pause.is_paused);
        assert_eq!(coord.evaluate_at(&s_pause, 1_000), None);

        // Resume at t=1_050 -> immediate Resumed
        let p_resume = coord.evaluate_at(&s2, 1_050).expect("resume emits immediately");
        assert_eq!(p_resume.kind, NotificationTransitionKind::Resumed);
        assert!(!p_resume.is_paused);

        // Finish at t=1_100 -> immediate Finished; polling again at t=2_000 does NOT spam
        let s_done = make_summary(
            None,
            "",
            3,
            3,
            100.0,
            false,
            true,
            vec![
                make_task("t1", "Track One", TrackStatus::Completed, 100.0),
                make_task("t2", "Track Two", TrackStatus::Completed, 100.0),
                make_task("t3", "Track Three", TrackStatus::Completed, 100.0),
            ],
        );
        let p_done = coord.evaluate_at(&s_done, 1_100).expect("finish emits immediately");
        assert_eq!(p_done.kind, NotificationTransitionKind::Finished);
        assert!(p_done.is_finished);
        assert!(!p_done.should_dismiss);
        assert_eq!(coord.evaluate_at(&s_done, 2_000), None);

        // Cancel / clear all (visible -> invisible) -> immediate Cancelled with should_dismiss = true
        let s_empty = DownloadBatchSummary::default();
        let p_cancel = coord.evaluate_at(&s_empty, 2_050).expect("cancel/clear emits dismiss");
        assert_eq!(p_cancel.kind, NotificationTransitionKind::Cancelled);
        assert!(p_cancel.should_dismiss);
        assert_eq!(coord.evaluate_at(&s_empty, 3_000), None);
    }

    #[test]
    fn sticky_task_tracking_prevents_flicker_when_multiple_workers_download() {
        let mut coord = DownloadNotificationCoordinator::new();

        // t2 starts downloading first -> sticky locks onto t2
        let s1 = make_summary(
            Some("t2"),
            "Second Track",
            0,
            2,
            10.0,
            false,
            false,
            vec![
                make_task("t1", "First Track", TrackStatus::Queued, 0.0),
                make_task("t2", "Second Track", TrackStatus::Downloading, 20.0),
            ],
        );
        let p1 = coord.evaluate_at(&s1, 0).unwrap();
        assert_eq!(p1.active_task_id.as_deref(), Some("t2"));
        assert_eq!(coord.sticky_active_task_id(), Some("t2"));

        // Even if upstream summary flips active_task_id to t1 while t2 is still Downloading,
        // coordinator retains sticky t2 and keeps throttling inside 650ms!
        let s2 = make_summary(
            Some("t1"),
            "First Track",
            0,
            2,
            25.0,
            false,
            false,
            vec![
                make_task("t1", "First Track", TrackStatus::Downloading, 10.0),
                make_task("t2", "Second Track", TrackStatus::Downloading, 40.0),
            ],
        );
        assert_eq!(coord.evaluate_at(&s2, 100), None);
        let p2 = coord.evaluate_at(&s2, 700).unwrap();
        assert_eq!(p2.active_task_id.as_deref(), Some("t2"));
        assert_eq!(p2.active_track_title, "Second Track");

        // Once t2 finishes, sticky unlocks and switches immediately to t1
        let s3 = make_summary(
            Some("t1"),
            "First Track",
            1,
            2,
            60.0,
            false,
            false,
            vec![
                make_task("t1", "First Track", TrackStatus::Downloading, 20.0),
                make_task("t2", "Second Track", TrackStatus::Completed, 100.0),
            ],
        );
        let p3 = coord.evaluate_at(&s3, 750).unwrap();
        assert_eq!(p3.active_task_id.as_deref(), Some("t1"));
        assert_eq!(p3.active_track_title, "First Track");
        assert_eq!(coord.sticky_active_task_id(), Some("t1"));
    }

    #[test]
    fn partial_cancellation_reduces_total_and_emits_immediately_without_dismiss() {
        let mut coord = DownloadNotificationCoordinator::new();
        let s1 = make_summary(
            Some("t1"),
            "Track 1",
            0,
            3,
            10.0,
            false,
            false,
            vec![
                make_task("t1", "Track 1", TrackStatus::Downloading, 30.0),
                make_task("t2", "Track 2", TrackStatus::Queued, 0.0),
                make_task("t3", "Track 3", TrackStatus::Queued, 0.0),
            ],
        );
        assert!(coord.evaluate_at(&s1, 0).is_some());

        // t3 cancelled -> total drops 3 -> 2 while t1 & t2 remain
        let s2 = make_summary(
            Some("t1"),
            "Track 1",
            0,
            2,
            15.0,
            false,
            false,
            vec![
                make_task("t1", "Track 1", TrackStatus::Downloading, 30.0),
                make_task("t2", "Track 2", TrackStatus::Queued, 0.0),
            ],
        );
        let p2 = coord.evaluate_at(&s2, 50).expect("partial cancel emits immediately");
        assert_eq!(p2.total_count, 2);
        assert!(!p2.should_dismiss);
    }
}
