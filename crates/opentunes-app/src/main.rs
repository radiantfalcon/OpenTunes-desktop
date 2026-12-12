#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]
//! OpenTunes Desktop entry point powered by pure-CPU Slint (`renderer-software`),
//! pure-Rust audio/streaming/download core, and mimalloc low-footprint allocator.

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

mod backend;
mod state;
mod updater;

pub mod ui {
    slint::include_modules!();
}

use crate::backend::{run_cli_action_sync, UiCommand, Waker};
use crate::state::{ActiveRoute, AppState};
use crate::ui::*;
use opentunes_library::cli::{CliAction, CliArgs, CliParseOutcome};
use opentunes_model::{AudioFormat, PlaylistRecord, TrackMetadata};
use slint::winit_030::{winit, WinitWindowAccessor};
use slint::{ComponentHandle, SharedString, Timer, TimerMode};
use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

fn synthesized_window_icon_rgba(size: u32) -> Vec<u8> {
    let mut rgba = vec![0u8; (size * size * 4) as usize];
    let cx = (size as f32 - 1.0) / 2.0;
    let cy = (size as f32 - 1.0) / 2.0;
    let radius = size as f32 * 0.22;
    let half = size as f32 / 2.0;
    let scale = size as f32 / 64.0;
    let bars: &[(f32, f32, f32)] = &[
        (14.0, 4.0, 7.0),
        (21.0, 4.0, 15.0),
        (28.0, 4.0, 21.0),
        (35.0, 4.0, 18.0),
        (42.0, 4.0, 12.0),
        (49.0, 4.0, 6.0),
    ];
    for y in 0..size {
        for x in 0..size {
            let fx = x as f32;
            let fy = y as f32;
            let dx = (fx - cx).abs() - (half - radius);
            let dy = (fy - cy).abs() - (half - radius);
            let outside = dx.max(0.0).hypot(dy.max(0.0)) + dx.min(dy).min(0.0) - radius;
            let idx = ((y * size + x) * 4) as usize;
            if outside > 0.5 {
                continue;
            }
            let in_bar = bars.iter().any(|&(bx, bw, bh)| {
                fx >= bx * scale && fx <= (bx + bw) * scale && (fy - cy).abs() <= bh * scale
            });
            if in_bar {
                rgba[idx..idx + 4].copy_from_slice(&[255, 255, 255, 255]);
            } else {
                rgba[idx..idx + 4].copy_from_slice(&[9, 9, 11, 255]);
            }
        }
    }
    rgba
}

fn lookup_track_in_list(list: &[TrackMetadata], idx: i32) -> Option<TrackMetadata> {
    usize::try_from(idx).ok().and_then(|i| list.get(i).cloned())
}

fn active_playlist_ref<'a>(s: &'a AppState) -> Option<&'a PlaylistRecord> {
    let ActiveRoute::Playlist(ref pid) = s.route else {
        return None;
    };
    s.library.playlists.iter().find(|p| &p.id == pid)
}

fn wire_ui_callbacks(ui: &MainWindow, state: &Rc<RefCell<AppState>>) {
    // Window controls + borderless drag / edge resize via Winit
    {
        let w = ui.as_weak();
        ui.on_window_drag(move || {
            if let Some(app) = w.upgrade() {
                let _ = app.window().with_winit_window(|win| {
                    let _ = win.drag_window();
                });
            }
        });
    }
    {
        let w = ui.as_weak();
        ui.on_window_minimize(move || {
            if let Some(app) = w.upgrade() {
                let _ = app.window().with_winit_window(|win| {
                    win.set_minimized(true);
                });
            }
        });
    }
    {
        let w = ui.as_weak();
        ui.on_window_toggle_maximize(move || {
            if let Some(app) = w.upgrade() {
                let _ = app.window().with_winit_window(|win| {
                    win.set_maximized(!win.is_maximized());
                });
            }
        });
    }
    {
        let w = ui.as_weak();
        ui.on_window_close(move || {
            if let Some(app) = w.upgrade() {
                let _ = app.hide();
            }
        });
    }
    {
        let w = ui.as_weak();
        ui.on_window_resize(move |dir| {
            use winit::window::ResizeDirection as D;
            let resize_dir = match dir {
                0 => D::North,
                1 => D::South,
                2 => D::West,
                3 => D::East,
                4 => D::NorthWest,
                5 => D::NorthEast,
                6 => D::SouthWest,
                _ => D::SouthEast,
            };
            if let Some(app) = w.upgrade() {
                let _ = app.window().with_winit_window(|win| {
                    let _ = win.drag_resize_window(resize_dir);
                });
            }
        });
    }

    // Navigation
    {
        let st = state.clone();
        let w = ui.as_weak();
        ui.on_navigate(move |route_idx, pid| {
            let Some(app) = w.upgrade() else { return };
            let route = match route_idx {
                1 => ActiveRoute::Library,
                2 => ActiveRoute::Playlist(pid.to_string()),
                3 => ActiveRoute::Settings,
                _ => ActiveRoute::Home,
            };
            st.borrow_mut().navigate(&app, route);
        });
    }

    // Search type-and-drop debounce + immediate link resolution
    {
        let st = state.clone();
        let w = ui.as_weak();
        ui.on_search_changed(move |q| {
            let Some(app) = w.upgrade() else { return };
            let should_debounce = {
                let mut s = st.borrow_mut();
                s.on_search_text_changed(&app, q.to_string());
                s.search_pending_debounce
            };
            if should_debounce {
                let st2 = st.clone();
                let w2 = w.clone();
                Timer::single_shot(Duration::from_millis(200), move || {
                    if let Some(app2) = w2.upgrade() {
                        let mut s = st2.borrow_mut();
                        if s.search_pending_debounce
                            && s.last_edit_at
                                .is_some_and(|t| t.elapsed() >= Duration::from_millis(185))
                        {
                            s.trigger_search_now(&app2);
                        }
                    }
                });
            }
        });
    }
    {
        let st = state.clone();
        let w = ui.as_weak();
        ui.on_search_submitted(move |q| {
            let Some(app) = w.upgrade() else { return };
            let mut s = st.borrow_mut();
            s.search_query = q.to_string();
            s.trigger_search_now(&app);
        });
    }
    {
        let st = state.clone();
        let w = ui.as_weak();
        ui.on_download_all_link(move || {
            let s = st.borrow();
            if let Some(ref pl) = s.link_preview {
                s.send(UiCommand::ResolveUrlAndDownloadAll {
                    url: pl.source_url.clone(),
                    save_to_library: true,
                });
            } else if let Some(app) = w.upgrade() {
                app.set_download_popover_open(true);
            }
        });
    }
    {
        let st = state.clone();
        let w = ui.as_weak();
        ui.on_play_search_track(move |idx| {
            let Some(app) = w.upgrade() else { return };
            let mut s = st.borrow_mut();
            let tr_opt = if let Some(ref pl) = s.link_preview {
                lookup_track_in_list(&pl.tracks, idx)
            } else {
                lookup_track_in_list(&s.search_results, idx)
            };
            if let Some(track) = tr_opt {
                s.search_dropdown_open = false;
                app.set_search_dropdown_open(false);
                s.send(UiCommand::StreamTrack { track });
            }
        });
    }
    {
        let st = state.clone();
        let w = ui.as_weak();
        ui.on_menu_search_track(move |idx| {
            let Some(app) = w.upgrade() else { return };
            let mut s = st.borrow_mut();
            let tr_opt = if let Some(ref pl) = s.link_preview {
                lookup_track_in_list(&pl.tracks, idx)
            } else {
                lookup_track_in_list(&s.search_results, idx)
            };
            if let Some(track) = tr_opt {
                s.open_track_menu(&app, track, None);
            }
        });
    }

    // Home Speed Dial / Most Repeated / Quick Picks / Random Dice
    {
        let st = state.clone();
        let w = ui.as_weak();
        ui.on_speed_dial_prev(move || {
            let Some(app) = w.upgrade() else { return };
            let mut s = st.borrow_mut();
            s.speed_dial_page = s.speed_dial_page.saturating_sub(1);
            s.sync_home_views(&app);
        });
    }
    {
        let st = state.clone();
        let w = ui.as_weak();
        ui.on_speed_dial_next(move || {
            let Some(app) = w.upgrade() else { return };
            let mut s = st.borrow_mut();
            let max_p = s.library.speed_dial_pages.len().saturating_sub(1);
            s.speed_dial_page = (s.speed_dial_page + 1).min(max_p);
            s.sync_home_views(&app);
        });
    }
    {
        let st = state.clone();
        let w = ui.as_weak();
        ui.on_speed_dial_tile_clicked(move |idx| {
            let Some(app) = w.upgrade() else { return };
            let mut s = st.borrow_mut();
            let page_idx = s.speed_dial_page;
            let tile_opt = s
                .library
                .speed_dial_pages
                .get(page_idx)
                .and_then(|p| usize::try_from(idx).ok().and_then(|i| p.tiles.get(i)))
                .cloned();
            match tile_opt {
                Some(t) => match t.kind {
                    opentunes_model::SpeedDialTileKind::RandomDice => {
                        s.send(UiCommand::PlayRandomDice);
                    }
                    opentunes_model::SpeedDialTileKind::Playlist => {
                        if let Some(pid) = t.playlist_id {
                            if !pid.is_empty() {
                                s.navigate(&app, ActiveRoute::Playlist(pid));
                            }
                        }
                    }
                    opentunes_model::SpeedDialTileKind::Track => {
                        if let Some(track) = t.track {
                            s.send(UiCommand::StreamTrack { track });
                        }
                    }
                },
                None => {
                    // Empty-library fallback Random Dice tile sits at slot 0.
                    if idx == 0 {
                        s.send(UiCommand::PlayRandomDice);
                    }
                }
            }
        });
    }
    {
        let st = state.clone();
        ui.on_play_random_dice(move || {
            st.borrow().send(UiCommand::PlayRandomDice);
        });
    }
    {
        let st = state.clone();
        ui.on_play_most_repeated(move |idx| {
            let s = st.borrow();
            let tracks: Vec<TrackMetadata> = s
                .library
                .most_repeated
                .iter()
                .filter(|m| m.repeat_count >= 2)
                .take(12)
                .map(|m| m.track.clone())
                .collect();
            if let Some(start) = usize::try_from(idx).ok().filter(|&i| i < tracks.len()) {
                s.send(UiCommand::PlayTracks {
                    tracks,
                    start_index: start,
                    shuffle: false,
                });
            }
        });
    }
    {
        let st = state.clone();
        let w = ui.as_weak();
        ui.on_menu_most_repeated(move |idx| {
            let Some(app) = w.upgrade() else { return };
            let mut s = st.borrow_mut();
            let tr = usize::try_from(idx).ok().and_then(|i| {
                s.library
                    .most_repeated
                    .iter()
                    .filter(|m| m.repeat_count >= 2)
                    .nth(i)
                    .map(|m| m.track.clone())
            });
            if let Some(track) = tr {
                s.open_track_menu(&app, track, None);
            }
        });
    }
    {
        let st = state.clone();
        ui.on_play_quick_pick(move |idx| {
            let s = st.borrow();
            let picks: Vec<TrackMetadata> = if !s.recommendations.is_empty() {
                s.recommendations.iter().take(8).cloned().collect()
            } else {
                s.library.downloaded_tracks.iter().take(8).cloned().collect()
            };
            if let Some(track) = lookup_track_in_list(&picks, idx) {
                s.send(UiCommand::StreamTrack { track });
            }
        });
    }
    {
        let st = state.clone();
        let w = ui.as_weak();
        ui.on_menu_quick_pick(move |idx| {
            let Some(app) = w.upgrade() else { return };
            let mut s = st.borrow_mut();
            let picks: Vec<TrackMetadata> = if !s.recommendations.is_empty() {
                s.recommendations.iter().take(8).cloned().collect()
            } else {
                s.library.downloaded_tracks.iter().take(8).cloned().collect()
            };
            if let Some(track) = lookup_track_in_list(&picks, idx) {
                s.open_track_menu(&app, track, None);
            }
        });
    }

    // Library & Playlist Actions
    {
        let st = state.clone();
        ui.on_play_library_playlist(move |pid| {
            st.borrow().send(UiCommand::PlayPlaylist {
                playlist_id: pid.to_string(),
                start_index: 0,
                shuffle: false,
            });
        });
    }
    {
        let st = state.clone();
        let w = ui.as_weak();
        ui.on_request_delete_playlist(move |pid, title| {
            let Some(app) = w.upgrade() else { return };
            let mut s = st.borrow_mut();
            s.delete_playlist_confirm = Some((pid.to_string(), title.to_string()));
            app.set_delete_playlist_title(title);
            app.set_delete_playlist_open(true);
        });
    }
    {
        let st = state.clone();
        ui.on_confirm_delete_playlist(move || {
            let mut s = st.borrow_mut();
            if let Some((pid, _)) = s.delete_playlist_confirm.take() {
                s.send(UiCommand::DeletePlaylist { playlist_id: pid });
            }
        });
    }
    {
        let st = state.clone();
        ui.on_play_downloaded_track(move |idx| {
            let s = st.borrow();
            let tracks = s.library.downloaded_tracks.clone();
            if let Some(start) = usize::try_from(idx).ok().filter(|&i| i < tracks.len()) {
                s.send(UiCommand::PlayTracks {
                    tracks,
                    start_index: start,
                    shuffle: false,
                });
            }
        });
    }
    {
        let st = state.clone();
        let w = ui.as_weak();
        ui.on_menu_downloaded_track(move |idx| {
            let Some(app) = w.upgrade() else { return };
            let mut s = st.borrow_mut();
            if let Some(track) = lookup_track_in_list(&s.library.downloaded_tracks, idx) {
                s.open_track_menu(&app, track, None);
            }
        });
    }
    {
        let st = state.clone();
        ui.on_play_playlist(move |shuffle| {
            let s = st.borrow();
            if let Some(pl) = active_playlist_ref(&s) {
                s.send(UiCommand::PlayPlaylist {
                    playlist_id: pl.id.clone(),
                    start_index: 0,
                    shuffle,
                });
            }
        });
    }
    {
        let st = state.clone();
        ui.on_download_playlist_missing(move || {
            let s = st.borrow();
            if let Some(pl) = active_playlist_ref(&s) {
                s.send(UiCommand::DownloadPlaylistTracks {
                    playlist_id: pl.id.clone(),
                });
            }
        });
    }
    {
        let st = state.clone();
        let w = ui.as_weak();
        ui.on_toggle_playlist_edit(move || {
            let Some(app) = w.upgrade() else { return };
            let mut s = st.borrow_mut();
            s.playlist_edit_mode = !s.playlist_edit_mode;
            app.set_playlist_edit_mode(s.playlist_edit_mode);
        });
    }
    {
        let st = state.clone();
        let w = ui.as_weak();
        ui.on_reorder_playlist_track(move |from, to| {
            let Some(app) = w.upgrade() else { return };
            let mut s = st.borrow_mut();
            let ActiveRoute::Playlist(ref pid) = s.route else {
                return;
            };
            let pid_owned = pid.clone();
            if let Some(pl) = s.library.playlists.iter_mut().find(|p| p.id == pid_owned) {
                let (Ok(f), Ok(t)) = (usize::try_from(from), usize::try_from(to)) else {
                    return;
                };
                if f < pl.tracks.len() && t < pl.tracks.len() && f != t {
                    let moved = pl.tracks.remove(f);
                    pl.tracks.insert(t, moved);
                    let ordered_ids: Vec<String> = pl.tracks.iter().map(|tr| tr.id.clone()).collect();
                    s.send(UiCommand::ReorderPlaylistTracks {
                        playlist_id: pid_owned,
                        ordered_track_ids: ordered_ids,
                    });
                    s.sync_playlist_detail(&app);
                }
            }
        });
    }
    {
        let st = state.clone();
        ui.on_play_playlist_track(move |idx| {
            let s = st.borrow();
            if let Some(pl) = active_playlist_ref(&s) {
                if let Some(start) = usize::try_from(idx).ok().filter(|&i| i < pl.tracks.len()) {
                    s.send(UiCommand::PlayPlaylist {
                        playlist_id: pl.id.clone(),
                        start_index: start,
                        shuffle: false,
                    });
                }
            }
        });
    }
    {
        let st = state.clone();
        let w = ui.as_weak();
        ui.on_menu_playlist_track(move |idx| {
            let Some(app) = w.upgrade() else { return };
            let mut s = st.borrow_mut();
            if let Some(pl) = active_playlist_ref(&s).cloned() {
                if let Some(track) = lookup_track_in_list(&pl.tracks, idx) {
                    s.open_track_menu(&app, track, Some(pl.id));
                }
            }
        });
    }

    // Settings & Updates
    {
        let st = state.clone();
        let w = ui.as_weak();
        ui.on_set_format(move |fmt| {
            let Some(app) = w.upgrade() else { return };
            let mut s = st.borrow_mut();
            let mut cfg = s.config.clone();
            cfg.format = AudioFormat::from_str_lossy(fmt.as_str());
            cfg = cfg.normalized();
            s.config = cfg.clone();
            s.sync_settings_views(&app);
            s.send(UiCommand::SaveConfig(cfg));
        });
    }
    {
        let st = state.clone();
        let w = ui.as_weak();
        ui.on_set_bitrate(move |br| {
            let Some(app) = w.upgrade() else { return };
            let mut s = st.borrow_mut();
            let mut cfg = s.config.clone();
            cfg.bitrate = br.to_string();
            cfg = cfg.normalized();
            s.config = cfg.clone();
            s.sync_settings_views(&app);
            s.send(UiCommand::SaveConfig(cfg));
        });
    }
    {
        let st = state.clone();
        let w = ui.as_weak();
        ui.on_set_concurrency(move |n| {
            let Some(app) = w.upgrade() else { return };
            let mut s = st.borrow_mut();
            let mut cfg = s.config.clone();
            cfg.concurrent_downloads = n.clamp(1, 5) as u8;
            s.config = cfg.clone();
            s.sync_settings_views(&app);
            s.send(UiCommand::SaveConfig(cfg));
        });
    }
    {
        let st = state.clone();
        let w = ui.as_weak();
        ui.on_set_save_lrc(move |on| {
            let Some(app) = w.upgrade() else { return };
            let mut s = st.borrow_mut();
            let mut cfg = s.config.clone();
            cfg.save_lrc = on;
            s.config = cfg.clone();
            s.sync_settings_views(&app);
            s.send(UiCommand::SaveConfig(cfg));
        });
    }
    {
        let st = state.clone();
        let w = ui.as_weak();
        ui.on_pick_download_folder(move || {
            let Some(app) = w.upgrade() else { return };
            let initial = st.borrow().config.output_dir.clone();
            if let Some(folder) = rfd::FileDialog::new()
                .set_directory(Path::new(&initial))
                .pick_folder()
            {
                let mut s = st.borrow_mut();
                s.config.output_dir = folder.to_string_lossy().into();
                s.sync_settings_views(&app);
                s.send(UiCommand::SetDownloadFolder(folder));
            }
        });
    }
    {
        let st = state.clone();
        ui.on_check_updates(move || {
            st.borrow().send(UiCommand::CheckUpdates);
        });
    }
    {
        let st = state.clone();
        ui.on_install_update(move || {
            let s = st.borrow();
            if let Some(ref upd) = s.available_update {
                s.send(UiCommand::InstallUpdate(upd.clone()));
            }
        });
    }

    // Player Controls & Gestures
    {
        let st = state.clone();
        ui.on_toggle_play_pause(move || { st.borrow().send(UiCommand::TogglePlayPause); });
    }
    {
        let st = state.clone();
        ui.on_skip_next(move || { st.borrow().send(UiCommand::SkipNext); });
    }
    {
        let st = state.clone();
        ui.on_skip_prev(move || { st.borrow().send(UiCommand::SkipPrevious); });
    }
    {
        let st = state.clone();
        ui.on_toggle_shuffle(move || { st.borrow().send(UiCommand::ToggleShuffle); });
    }
    {
        let st = state.clone();
        ui.on_cycle_repeat(move || { st.borrow().send(UiCommand::CycleRepeat); });
    }
    {
        let st = state.clone();
        let w = ui.as_weak();
        ui.on_seek_preview(move |frac| {
            let Some(app) = w.upgrade() else { return };
            let mut s = st.borrow_mut();
            let dur = s.effective_duration_ms();
            let ms = ((frac.clamp(0.0, 1.0)) * dur as f32).round() as u64;
            s.scrub_override_ms = Some(ms);
            s.sync_playback_clock_and_lyrics_inner(&app, true);
        });
    }
    {
        let st = state.clone();
        let w = ui.as_weak();
        ui.on_seek_frac(move |frac| {
            let Some(app) = w.upgrade() else { return };
            let mut s = st.borrow_mut();
            let dur = s.effective_duration_ms();
            let ms = ((frac.clamp(0.0, 1.0)) * dur as f32).round() as u64;
            s.scrub_override_ms = None;
            s.playback.clock_anchor.position_ms = ms;
            s.clock_received_at = if s.playback.clock_anchor.is_playing {
                Some(std::time::Instant::now())
            } else {
                None
            };
            s.seek_guard_until = Some(std::time::Instant::now() + Duration::from_millis(650));
            s.sync_playback_clock_and_lyrics_inner(&app, true);
            s.send(UiCommand::SeekToMs(ms));
        });
    }
    {
        let st = state.clone();
        let w = ui.as_weak();
        ui.on_seek_by_ms(move |delta| {
            let Some(app) = w.upgrade() else { return };
            let mut s = st.borrow_mut();
            let cur = s.interpolated_position_ms() as i64;
            let dur = s.effective_duration_ms() as i64;
            let next_ms = (cur + i64::from(delta)).clamp(0, dur) as u64;
            s.scrub_override_ms = None;
            s.playback.clock_anchor.position_ms = next_ms;
            s.clock_received_at = if s.playback.clock_anchor.is_playing {
                Some(std::time::Instant::now())
            } else {
                None
            };
            s.seek_guard_until = Some(std::time::Instant::now() + Duration::from_millis(650));
            s.sync_playback_clock_and_lyrics_inner(&app, true);
            s.send(UiCommand::SeekByMs(i64::from(delta)));
        });
    }
    {
        let st = state.clone();
        let w = ui.as_weak();
        ui.on_seek_to_ms(move |ms| {
            let Some(app) = w.upgrade() else { return };
            let mut s = st.borrow_mut();
            let target_ms = ms.max(0) as u64;
            s.scrub_override_ms = None;
            s.playback.clock_anchor.position_ms = target_ms;
            s.clock_received_at = if s.playback.clock_anchor.is_playing {
                Some(std::time::Instant::now())
            } else {
                None
            };
            s.seek_guard_until = Some(std::time::Instant::now() + Duration::from_millis(650));
            s.sync_playback_clock_and_lyrics_inner(&app, true);
            s.send(UiCommand::SeekToMs(target_ms));
        });
    }
    {
        let st = state.clone();
        let w = ui.as_weak();
        ui.on_expanded_state_changed(move |expanded, tab| {
            let Some(app) = w.upgrade() else { return };
            let mut s = st.borrow_mut();
            s.player_expanded = expanded;
            s.expanded_tab = tab;
            if expanded && tab == 1 {
                s.sync_playback_clock_and_lyrics_inner(&app, true);
            }
        });
    }
    {
        let st = state.clone();
        ui.on_set_volume(move |v| {
            st.borrow().send(UiCommand::SetVolume(v.clamp(0.0, 1.0)));
        });
    }
    {
        let st = state.clone();
        ui.on_toggle_mute(move || { st.borrow().send(UiCommand::ToggleMute); });
    }
    {
        let st = state.clone();
        ui.on_jump_queue(move |idx| {
            if let Ok(i) = usize::try_from(idx) {
                st.borrow().send(UiCommand::JumpQueueIndex(i));
            }
        });
    }

    // Download Popover Controls
    {
        let st = state.clone();
        ui.on_pause_resume_downloads(move || {
            let s = st.borrow();
            if s.downloads.is_paused {
                s.send(UiCommand::ResumeDownloads);
            } else {
                s.send(UiCommand::PauseDownloads);
            }
        });
    }
    {
        let st = state.clone();
        ui.on_cancel_downloads(move || { st.borrow().send(UiCommand::CancelDownloads); });
    }
    {
        let st = state.clone();
        ui.on_clear_finished_downloads(move || {
            st.borrow().send(UiCommand::ClearFinishedDownloads);
        });
    }

    // Track Context Menu Actions
    {
        let st = state.clone();
        ui.on_tm_play_next(move || {
            if let Some(tm) = st.borrow_mut().track_menu.take() {
                st.borrow().send(UiCommand::PlayNext(tm.track));
            }
        });
    }
    {
        let st = state.clone();
        ui.on_tm_add_to_queue(move || {
            if let Some(tm) = st.borrow_mut().track_menu.take() {
                st.borrow().send(UiCommand::AddToQueue(tm.track));
            }
        });
    }
    {
        let st = state.clone();
        ui.on_tm_download(move || {
            if let Some(tm) = st.borrow_mut().track_menu.take() {
                st.borrow().send(UiCommand::DownloadTrack {
                    track: tm.track,
                    playlist_id: None,
                    playlist_title: None,
                });
            }
        });
    }
    {
        let st = state.clone();
        let w = ui.as_weak();
        ui.on_tm_add_playlist(move || {
            let Some(app) = w.upgrade() else { return };
            let mut s = st.borrow_mut();
            if let Some(tm) = s.track_menu.take() {
                s.open_playlist_picker(&app, tm.track, false);
            }
        });
    }
    {
        let st = state.clone();
        let w = ui.as_weak();
        ui.on_tm_add_playlist_and_dl(move || {
            let Some(app) = w.upgrade() else { return };
            let mut s = st.borrow_mut();
            if let Some(tm) = s.track_menu.take() {
                s.open_playlist_picker(&app, tm.track, true);
            }
        });
    }
    {
        let st = state.clone();
        ui.on_tm_remove_from_playlist(move || {
            let mut s = st.borrow_mut();
            if let Some(tm) = s.track_menu.take() {
                if let Some(pid) = tm.from_playlist_id {
                    s.send(UiCommand::RemoveTrackFromPlaylist {
                        playlist_id: pid,
                        track_id: tm.track.id,
                    });
                }
            }
        });
    }
    {
        let st = state.clone();
        ui.on_tm_delete_downloaded(move || {
            let mut s = st.borrow_mut();
            if let Some(tm) = s.track_menu.take() {
                s.send(UiCommand::DeleteDownloadedTrack {
                    track_id: tm.track.id,
                });
            }
        });
    }

    // Playlist Picker & New Playlist Modals
    {
        let st = state.clone();
        let w = ui.as_weak();
        ui.on_picker_toggle_item(move |idx| {
            let Some(app) = w.upgrade() else { return };
            let mut s = st.borrow_mut();
            let pid_opt = s
                .library
                .playlists
                .iter()
                .filter(|p| p.id != "all_downloaded")
                .nth(idx.max(0) as usize)
                .map(|p| p.id.clone());
            if let (Some(pid), Some(ref mut pk)) = (pid_opt, s.playlist_picker.as_mut()) {
                if let Some(pos) = pk.selected_ids.iter().position(|x| x == &pid) {
                    pk.selected_ids.remove(pos);
                } else {
                    pk.selected_ids.push(pid);
                }
            }
            s.sync_picker_items(&app);
        });
    }
    {
        let st = state.clone();
        let w = ui.as_weak();
        ui.on_picker_inline_create(move |raw_title| {
            let clean = raw_title.trim().to_string();
            if clean.is_empty() {
                return;
            }
            if let Some(app) = w.upgrade() {
                app.set_playlist_picker_new_title(SharedString::default());
            }
            st.borrow().send(UiCommand::CreatePlaylistAndPick { title: clean });
        });
    }
    {
        let st = state.clone();
        let w = ui.as_weak();
        ui.on_picker_confirm(move || {
            let Some(app) = w.upgrade() else { return };
            let mut s = st.borrow_mut();
            if let Some(pk) = s.playlist_picker.take() {
                if pk.and_download {
                    app.set_download_popover_open(true);
                }
                s.send(UiCommand::AddToPlaylists {
                    track: pk.track,
                    playlist_ids: pk.selected_ids,
                    and_download: pk.and_download,
                });
            }
        });
    }
    {
        let st = state.clone();
        ui.on_create_playlist(move |title| {
            let clean = title.trim().to_string();
            if !clean.is_empty() {
                st.borrow().send(UiCommand::CreatePlaylist { title: clean });
            }
        });
    }
}

fn configure_frameless_window(ui: &MainWindow) {
    let _ = ui.window().with_winit_window(|win| {
        let icon_rgba = synthesized_window_icon_rgba(64);
        if let Ok(icon) = winit::window::Icon::from_rgba(icon_rgba, 64, 64) {
            win.set_window_icon(Some(icon));
        }

        // Clamp startup window dimensions and position strictly within active monitor bounds
        // so 2nd+ launches never place top-right Min/Max/Close controls off-screen.
        if let Some(mon) = win.current_monitor().or_else(|| win.available_monitors().next()) {
            let mpos = mon.position();
            let msize = mon.size();
            let sf = win.scale_factor().max(1.0);
            let target_w = ((1280.0 * sf) as u32).min((msize.width * 94) / 100).max(960);
            let target_h = ((820.0 * sf) as u32).min((msize.height * 92) / 100).max(620);
            let _ = win.request_inner_size(winit::dpi::PhysicalSize::new(target_w, target_h));
            let pos_x = mpos.x + ((msize.width.saturating_sub(target_w)) / 2) as i32;
            let pos_y = mpos.y + ((msize.height.saturating_sub(target_h)) / 2) as i32;
            win.set_outer_position(winit::dpi::PhysicalPosition::new(pos_x, pos_y));
        }
    });
}

fn run_headless_verify(out_dir: &Path) -> Result<(), String> {
    use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor, RepaintBufferType};
    use slint::platform::{Platform, WindowAdapter};

    struct HeadlessSoftwarePlatform {
        window: Rc<MinimalSoftwareWindow>,
    }
    impl Platform for HeadlessSoftwarePlatform {
        fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
            Ok(self.window.clone())
        }
    }

    std::fs::create_dir_all(out_dir).map_err(|e| format!("mkdir failed: {e}"))?;
    let sw_win = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    sw_win.set_size(slint::PhysicalSize::new(1280, 820));
    slint::platform::set_platform(Box::new(HeadlessSoftwarePlatform {
        window: sw_win.clone(),
    }))
    .map_err(|e| format!("set_platform failed: {e:?}"))?;

    let render_to_png = |win_rc: &Rc<MinimalSoftwareWindow>, dest: &Path| -> Result<(), String> {
        slint::platform::update_timers_and_animations();
        let mut buf = vec![PremultipliedRgbaColor::default(); 1280 * 820];
        win_rc.draw_if_needed(|renderer| {
            renderer.render(&mut buf, 1280);
        });
        let mut rgba = Vec::with_capacity(1280 * 820 * 4);
        for px in buf {
            rgba.extend_from_slice(&[px.red, px.green, px.blue, px.alpha.max(255)]);
        }
        let img = image::RgbaImage::from_raw(1280, 820, rgba)
            .ok_or_else(|| "invalid rendered frame buffer".to_string())?;
        img.save(dest).map_err(|e| format!("save PNG failed: {e}"))?;
        Ok(())
    };

    // Simulate 3 consecutive app launches verifying Home route + top-right controls integrity
    for launch in 1..=3 {
        let ui = MainWindow::new().map_err(|e| format!("MainWindow launch {launch} failed: {e:?}"))?;
        let state = Rc::new(RefCell::new(AppState::new()));
        wire_ui_callbacks(&ui, &state);
        state.borrow_mut().apply_demo_scene(&ui, "home");

        if launch == 1 {
            render_to_png(&sw_win, &out_dir.join("01_home.png"))?;
        }
        // Route cycle check: Home -> Library -> Settings -> Playlist -> Home
        ui.invoke_navigate(1, "".into());
        assert_eq!(ui.get_active_route(), 1);
        if launch == 1 {
            render_to_png(&sw_win, &out_dir.join("03_library.png"))?;
        }
        ui.invoke_navigate(3, "".into());
        assert_eq!(ui.get_active_route(), 3);
        ui.invoke_navigate(2, "pl-roadtrip".into());
        assert_eq!(ui.get_active_route(), 2);
        if launch == 1 {
            render_to_png(&sw_win, &out_dir.join("04_playlist.png"))?;
        }
        ui.invoke_navigate(0, "".into());
        assert_eq!(ui.get_active_route(), 0, "launch {launch} must return to Home");
        assert!(!ui.get_search_dropdown_open());
    }

    // Render all key state screenshots
    let ui = MainWindow::new().map_err(|e| format!("MainWindow snapshot init failed: {e:?}"))?;
    let state = Rc::new(RefCell::new(AppState::new()));
    wire_ui_callbacks(&ui, &state);
    for (scene, file) in [
        ("search", "02_search_dropdown.png"),
        ("settings_mp3", "05_settings_mp3.png"),
        ("settings_flac", "06_settings_flac.png"),
        ("expanded_lyrics", "07_expanded_lyrics.png"),
        ("downloads_toast", "08_downloads_toast.png"),
    ] {
        state.borrow_mut().apply_demo_scene(&ui, scene);
        render_to_png(&sw_win, &out_dir.join(file))?;
    }

    println!("Headless Slint software snapshots written to {}", out_dir.display());
    Ok(())
}

fn main() {
    let args: Vec<_> = std::env::args_os().collect();
    if let Some(pos) = args.iter().position(|a| a == "--headless-verify") {
        let out = args
            .get(pos + 1)
            .map(|p| std::path::PathBuf::from(p))
            .unwrap_or_else(|| std::env::temp_dir().join("opentunes-slints"));
        if let Err(e) = run_headless_verify(&out) {
            eprintln!("Headless verification failed: {e}");
            std::process::exit(1);
        }
        return;
    }

    match CliArgs::parse_outcome_from_args(args) {
        Ok(CliParseOutcome::ShowHelp(text)) => {
            println!("{text}");
            return;
        }
        Ok(CliParseOutcome::ShowVersion(ver)) => {
            println!("{ver}");
            return;
        }
        Ok(CliParseOutcome::Args(cli)) => {
            match cli.into_action(opentunes_model::DownloadOptions::default()) {
                Ok(CliAction::LaunchGui) => {}
                Ok(action) => {
                    let code = run_cli_action_sync(action);
                    std::process::exit(code);
                }
                Err(e) => {
                    eprintln!("Error: {e}");
                    std::process::exit(1);
                }
            }
        }
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(2);
        }
    }

    let _ = slint::BackendSelector::new()
        .backend_name("winit".into())
        .select();

    let ui = MainWindow::new().expect("failed initializing Slint MainWindow");
    let state = Rc::new(RefCell::new(AppState::new()));
    wire_ui_callbacks(&ui, &state);
    state.borrow_mut().sync_all_initial(&ui);

    let tick_timer = Rc::new(Timer::default());

    thread_local! {
        static EVENT_LOOP_CTX: RefCell<Option<(slint::Weak<MainWindow>, Rc<RefCell<AppState>>, Rc<Timer>)>> =
            const { RefCell::new(None) };
    }

    EVENT_LOOP_CTX.with(|cell| {
        *cell.borrow_mut() = Some((ui.as_weak(), state.clone(), tick_timer.clone()));
    });

    // Connect backend thread with zero-polling coalesced Slint event-loop wakeup
    let wake_pending = Arc::new(AtomicBool::new(false));
    let waker: Waker = Arc::new(move || {
        if wake_pending.swap(true, Ordering::AcqRel) {
            return;
        }
        let pending = wake_pending.clone();
        let _ = slint::invoke_from_event_loop(move || {
            pending.store(false, Ordering::Release);
            let mut next_tick = None;
            let mut toast_ui = None;
            EVENT_LOOP_CTX.with(|cell| {
                let borrow = cell.borrow();
                let Some((ref uw, ref sw, ref timer)) = *borrow else {
                    return;
                };
                if let Some(app) = uw.upgrade() {
                    let mut s = sw.borrow_mut();
                    s.drain_backend_events(&app);
                    let playing = s.playback.is_playing;
                    let has_toast = s.toast_until.take().is_some();
                    drop(s);
                    next_tick = Some((playing, uw.clone(), sw.clone(), timer.clone()));
                    if has_toast {
                        toast_ui = Some(uw.clone());
                    }
                }
            });
            if let Some((playing, uw, sw, timer)) = next_tick {
                if playing {
                    if !timer.running() {
                        timer.start(TimerMode::Repeated, Duration::from_millis(25), move || {
                            if let Some(app) = uw.upgrade() {
                                let mut s = sw.borrow_mut();
                                if s.playback.is_playing {
                                    s.sync_playback_clock_and_lyrics(&app);
                                }
                            }
                        });
                    }
                } else if timer.running() {
                    timer.stop();
                }
            }
            if let Some(uw2) = toast_ui {
                Timer::single_shot(Duration::from_millis(2850), move || {
                    if let Some(app2) = uw2.upgrade() {
                        app2.set_toast_visible(false);
                    }
                });
            }
        });
    });
    state.borrow_mut().attach_backend(waker);

    configure_frameless_window(&ui);

    ui.run().expect("Slint event loop failed");
    EVENT_LOOP_CTX.with(|cell| {
        *cell.borrow_mut() = None;
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::build_wrapped_lyric_rows;
    use opentunes_model::{LyricsDocument, LyricsLine, LyricsWordSpan};

    #[test]
    fn route_navigation_and_settings_mp3_bitrate_visibility_invariants() {
        slint::platform::set_platform(Box::new({
            struct DummyWin(Rc<slint::platform::software_renderer::MinimalSoftwareWindow>);
            impl slint::platform::Platform for DummyWin {
                fn create_window_adapter(
                    &self,
                ) -> Result<Rc<dyn slint::platform::WindowAdapter>, slint::PlatformError> {
                    Ok(self.0.clone())
                }
            }
            DummyWin(slint::platform::software_renderer::MinimalSoftwareWindow::new(
                slint::platform::software_renderer::RepaintBufferType::ReusedBuffer,
            ))
        }))
        .ok();

        let ui = MainWindow::new().expect("create MainWindow");
        let state = Rc::new(RefCell::new(AppState::new()));
        wire_ui_callbacks(&ui, &state);
        state.borrow_mut().apply_demo_scene(&ui, "home");

        assert_eq!(ui.get_active_route(), 0);
        ui.invoke_navigate(1, "".into());
        assert_eq!(ui.get_active_route(), 1);
        ui.invoke_navigate(3, "".into());
        assert_eq!(ui.get_active_route(), 3);
        ui.invoke_set_format("flac".into());
        assert_eq!(ui.get_settings_format().as_str(), "flac");
        assert!(!AudioFormat::from_str_lossy(&ui.get_settings_format()).uses_selectable_bitrate());
        ui.invoke_set_format("mp3".into());
        assert_eq!(ui.get_settings_format().as_str(), "mp3");
        assert!(AudioFormat::from_str_lossy(&ui.get_settings_format()).uses_selectable_bitrate());
        ui.invoke_navigate(2, "pl-roadtrip".into());
        assert_eq!(ui.get_active_route(), 2);
        ui.invoke_navigate(0, "".into());
        assert_eq!(ui.get_active_route(), 0);
        ui.set_player_expanded(true);
        ui.set_expanded_tab(1);
        assert!(ui.get_player_expanded());
        // Scalar lyrics & clock immediately sync when expanded lyrics opens (Galway Girl at 52_200ms -> "fiddle" word #3)
        assert_eq!(ui.get_active_lyric_line(), 0);
        assert_eq!(ui.get_active_lyric_word(), 3);
        assert!(ui.get_active_lyric_word_frac() > 0.3 && ui.get_active_lyric_word_frac() < 0.7);
        ui.set_player_expanded(false);
        assert!(!ui.get_player_expanded());
    }

    #[test]
    fn word_synced_lyrics_preserve_spaces_across_wrapped_rows() {
        let doc = LyricsDocument {
            track_id: "x".into(),
            plain_lyrics: None,
            synced_lrc: None,
            source: "lrclib".into(),
            has_native_word_sync: true,
            lines: vec![LyricsLine {
                start_ms: 1000,
                end_ms: 5000,
                text: "She played the fiddle in an Irish band and danced all night long".into(),
                is_word_synced: true,
                words: vec![
                    LyricsWordSpan { text: "She ".into(), start_ms: 1000, end_ms: 1300 },
                    LyricsWordSpan { text: "played ".into(), start_ms: 1300, end_ms: 1600 },
                    LyricsWordSpan { text: "the ".into(), start_ms: 1600, end_ms: 1900 },
                    LyricsWordSpan { text: "fiddle ".into(), start_ms: 1900, end_ms: 2300 },
                    LyricsWordSpan { text: "in ".into(), start_ms: 2300, end_ms: 2600 },
                    LyricsWordSpan { text: "an ".into(), start_ms: 2600, end_ms: 2900 },
                    LyricsWordSpan { text: "Irish ".into(), start_ms: 2900, end_ms: 3300 },
                    LyricsWordSpan { text: "band ".into(), start_ms: 3300, end_ms: 3700 },
                    LyricsWordSpan { text: "and ".into(), start_ms: 3700, end_ms: 4000 },
                    LyricsWordSpan { text: "danced ".into(), start_ms: 4000, end_ms: 4400 },
                    LyricsWordSpan { text: "all ".into(), start_ms: 4400, end_ms: 4700 },
                    LyricsWordSpan { text: "night ".into(), start_ms: 4700, end_ms: 4900 },
                    LyricsWordSpan { text: "long".into(), start_ms: 4900, end_ms: 5000 },
                ],
            }],
        };
        let wrapped = build_wrapped_lyric_rows(Some(&doc));
        assert!(wrapped.len() >= 2, "expected clean wrapping at ~48 chars");
        let joined: String = wrapped
            .iter()
            .flat_map(|r| r.words.iter().map(|w| w.1.as_str()))
            .collect();
        assert_eq!(
            joined,
            "She played the fiddle in an Irish band and danced all night long"
        );
    }

    #[test]
    fn playback_clock_advances_immediately_without_boot_skew_and_pinned_covers_stay_cached() {
        let mut s = AppState::new();
        s.playback.current_track = Some(TrackMetadata {
            id: "tr-live-1".into(),
            title: "Track One".into(),
            artists: vec!["Artist".into()],
            album: String::new(),
            album_artist: String::new(),
            duration_seconds: 180.0,
            track_number: 1,
            total_tracks: 1,
            disc_number: 1,
            release_year: None,
            isrc: None,
            genre: None,
            cover_url: Some("https://example.com/a.jpg".into()),
            lyrics: None,
            source_url: None,
            source_id: None,
            source_provider: "catalog-a".into(),
            stream_id: Some("abc".into()),
            local_path: None,
            lrc_path: None,
        });
        // Even if decoder duration_ms starts at 0 and captured_monotonic_ms came from another module's clock,
        // catalog duration fallback and UI-local clock_received_at must advance elapsed position cleanly.
        s.playback.is_playing = true;
        s.playback.clock_anchor = opentunes_model::PlaybackClockAnchor {
            position_ms: 0,
            duration_ms: 0,
            captured_monotonic_ms: 999_999,
            is_playing: true,
            playback_speed: 1.0,
        };
        s.clock_received_at = Some(std::time::Instant::now() - Duration::from_millis(2300));
        assert_eq!(s.effective_duration_ms(), 180_000);
        let pos = s.interpolated_position_ms();
        assert!(pos >= 2200 && pos <= 4500, "unexpected interpolated pos {pos}");

        // Pinned Home cover stays cached in 48-slot LRU even when 55 ephemeral search covers arrive
        let px = vec![255u8; 4 * 4 * 4];
        s.store_cover("https://example.com/a.jpg".into(), 4, 4, &px, [100, 100, 100]);
        for i in 0..55 {
            s.store_cover(format!("https://example.com/search_{i}.jpg"), 4, 4, &px, [50, 50, 50]);
        }
        assert!(s.covers.len() <= crate::state::MAX_UI_COVERS);
        assert!(
            s.cover_image(Some("https://example.com/a.jpg")).1,
            "pinned cover must survive ephemeral search cover churn"
        );
    }
}
