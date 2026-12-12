//! OS media transport controls (`souvlaki` SMTC / MPRIS / NowPlaying) with headless-safe fallback.

use opentunes_model::TrackMetadata;
use parking_lot::Mutex;
use souvlaki::{
    MediaControlEvent, MediaControls, MediaMetadata, MediaPlayback, MediaPosition, PlatformConfig,
    SeekDirection,
};
use std::ffi::c_void;
use std::sync::Arc;
use std::time::Duration;

/// Configuration for OS media transport controls integration.
#[derive(Debug, Clone)]
pub struct MediaControlsConfig {
    pub display_name: String,
    pub dbus_name: String,
    pub hwnd: Option<isize>,
    pub headless_fallback: bool,
}

impl Default for MediaControlsConfig {
    fn default() -> Self {
        Self {
            display_name: "OpenTunes".to_string(),
            dbus_name: "com.opentunes.desktop".to_string(),
            hwnd: None,
            headless_fallback: false,
        }
    }
}

/// Normalized action emitted from OS media keys, SMTC, or MPRIS.
#[derive(Debug, Clone, PartialEq)]
pub enum MediaControlAction {
    Play,
    Pause,
    Toggle,
    Next,
    Previous,
    Stop,
    SeekForward,
    SeekBackward,
    SeekBy(i64),
    SetPosition(u64),
    SetVolume(f32),
}

#[cfg(any(target_os = "linux", test))]
fn dbus_address_reachable(addr: &str) -> bool {
    let trimmed = addr.trim();
    if trimmed.is_empty() {
        return false;
    }
    #[cfg(unix)]
    {
        for part in trimmed.split(';') {
            if let Some(rest) = part.strip_prefix("unix:path=") {
                let sock = rest.split(',').next().unwrap_or(rest);
                return std::os::unix::net::UnixStream::connect(sock).is_ok();
            }
        }
        true
    }
    #[cfg(not(unix))]
    {
        let _ = trimmed;
        false
    }
}

fn platform_prereqs_ready(config: &MediaControlsConfig) -> bool {
    if config.headless_fallback {
        return false;
    }

    #[cfg(target_os = "windows")]
    {
        return config.hwnd.is_some();
    }

    #[cfg(all(
        unix,
        not(any(target_os = "macos", target_os = "ios", target_os = "android"))
    ))]
    {
        let Ok(addr) = std::env::var("DBUS_SESSION_BUS_ADDRESS") else {
            return false;
        };
        return dbus_address_reachable(&addr);
    }

    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        true
    }

    #[cfg(all(
        not(target_os = "windows"),
        not(target_os = "macos"),
        not(target_os = "ios"),
        not(unix)
    ))]
    {
        false
    }
}

/// Thread-safe, headless-safe wrapper around `souvlaki::MediaControls`.
pub struct MediaControlsBridge {
    inner: Mutex<Option<MediaControls>>,
}

impl MediaControlsBridge {
    /// Creates an inactive no-op bridge for headless environments and deterministic tests.
    pub fn noop() -> Self {
        Self {
            inner: Mutex::new(None),
        }
    }

    /// Initializes OS media controls if display/D-Bus/window prerequisites are met, else falls back cleanly.
    pub fn new<F>(config: MediaControlsConfig, on_action: F) -> Self
    where
        F: Fn(MediaControlAction) + Send + Sync + 'static,
    {
        if !platform_prereqs_ready(&config) {
            return Self::noop();
        }

        let platform_cfg = PlatformConfig {
            display_name: &config.display_name,
            dbus_name: &config.dbus_name,
            hwnd: config.hwnd.map(|h| h as *mut c_void),
        };

        let mut controls = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            MediaControls::new(platform_cfg)
        })) {
            Ok(Ok(c)) => c,
            Ok(Err(err)) => {
                tracing::warn!("OS media controls unavailable, using headless fallback: {err}");
                return Self::noop();
            }
            Err(_) => {
                tracing::warn!("OS media controls backend panicked during init (e.g. D-Bus NameTaken), using headless fallback");
                return Self::noop();
            }
        };

        let handler = Arc::new(on_action);
        if let Err(err) = controls.attach(move |ev| {
            if let Some(action) = Self::map_souvlaki_event(ev) {
                handler(action);
            }
        }) {
            tracing::warn!("OS media controls attach failed, using headless fallback: {err}");
            return Self::noop();
        }

        Self {
            inner: Mutex::new(Some(controls)),
        }
    }

    /// Re-initializes OS media controls once a native window handle (`HWND`) becomes available.
    pub fn attach_hwnd<F>(&self, config: &MediaControlsConfig, hwnd: isize, on_action: F) -> bool
    where
        F: Fn(MediaControlAction) + Send + Sync + 'static,
    {
        if config.headless_fallback {
            return false;
        }
        let mut updated_cfg = config.clone();
        updated_cfg.hwnd = Some(hwnd);
        if !platform_prereqs_ready(&updated_cfg) {
            return false;
        }
        let platform_cfg = PlatformConfig {
            display_name: &updated_cfg.display_name,
            dbus_name: &updated_cfg.dbus_name,
            hwnd: Some(hwnd as *mut c_void),
        };
        let mut controls = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            MediaControls::new(platform_cfg)
        })) {
            Ok(Ok(c)) => c,
            Ok(Err(err)) => {
                tracing::warn!("OS media controls attach_hwnd init failed: {err}");
                return false;
            }
            Err(_) => {
                tracing::warn!("OS media controls attach_hwnd panicked during init");
                return false;
            }
        };
        let handler = Arc::new(on_action);
        if let Err(err) = controls.attach(move |ev| {
            if let Some(action) = Self::map_souvlaki_event(ev) {
                handler(action);
            }
        }) {
            tracing::warn!("OS media controls attach_hwnd handler failed: {err}");
            return false;
        }
        *self.inner.lock() = Some(controls);
        true
    }

    /// Returns `true` when OS media controls are actively attached.
    pub fn is_active(&self) -> bool {
        self.inner.lock().is_some()
    }

    /// Updates track metadata shown in the OS media overlay.
    pub fn update_metadata(&self, track: Option<&TrackMetadata>) {
        let mut guard = self.inner.lock();
        let Some(controls) = guard.as_mut() else {
            return;
        };

        let res = match track {
            Some(t) => {
                let artist = t.artist_str();
                let cover = Self::normalize_cover_url(t.cover_url.as_deref());
                let duration = if t.duration_seconds > 0.0 {
                    Some(Duration::from_secs_f64(t.duration_seconds))
                } else {
                    None
                };
                controls.set_metadata(MediaMetadata {
                    title: Some(t.title.as_str()),
                    album: Some(t.album.as_str()),
                    artist: Some(artist.as_str()),
                    cover_url: cover.as_deref(),
                    duration,
                })
            }
            None => controls.set_metadata(MediaMetadata::default()),
        };

        if let Err(err) = res {
            tracing::debug!("failed to update OS media metadata: {err}");
        }
    }

    /// Updates playback state and timeline position in the OS media overlay.
    pub fn update_playback(&self, is_playing: bool, position_ms: u64, has_track: bool) {
        let mut guard = self.inner.lock();
        let Some(controls) = guard.as_mut() else {
            return;
        };

        let playback = if !has_track {
            MediaPlayback::Stopped
        } else {
            let pos = Some(MediaPosition(Duration::from_millis(position_ms)));
            if is_playing {
                MediaPlayback::Playing { progress: pos }
            } else {
                MediaPlayback::Paused { progress: pos }
            }
        };

        if let Err(err) = controls.set_playback(playback) {
            tracing::debug!("failed to update OS playback status: {err}");
        }
    }

    /// Updates volume in the OS media overlay when supported by the platform backend.
    pub fn update_volume(&self, volume: f32) {
        #[cfg(all(
            unix,
            not(any(target_os = "macos", target_os = "ios", target_os = "android"))
        ))]
        {
            let mut guard = self.inner.lock();
            if let Some(controls) = guard.as_mut() {
                let clamped = f64::from(volume.clamp(0.0, 1.0));
                if let Err(err) = controls.set_volume(clamped) {
                    tracing::debug!("failed to update OS media volume: {err}");
                }
            }
        }
        #[cfg(not(all(
            unix,
            not(any(target_os = "macos", target_os = "ios", target_os = "android"))
        )))]
        {
            let _ = volume;
        }
    }

    /// Maps a raw `souvlaki::MediaControlEvent` into a platform-neutral `MediaControlAction`.
    pub fn map_souvlaki_event(event: MediaControlEvent) -> Option<MediaControlAction> {
        match event {
            MediaControlEvent::Play => Some(MediaControlAction::Play),
            MediaControlEvent::Pause => Some(MediaControlAction::Pause),
            MediaControlEvent::Toggle => Some(MediaControlAction::Toggle),
            MediaControlEvent::Next => Some(MediaControlAction::Next),
            MediaControlEvent::Previous => Some(MediaControlAction::Previous),
            MediaControlEvent::Stop => Some(MediaControlAction::Stop),
            MediaControlEvent::Seek(SeekDirection::Forward) => {
                Some(MediaControlAction::SeekForward)
            }
            MediaControlEvent::Seek(SeekDirection::Backward) => {
                Some(MediaControlAction::SeekBackward)
            }
            MediaControlEvent::SeekBy(dir, dur) => {
                let ms = i64::try_from(dur.as_millis()).unwrap_or(i64::MAX);
                Some(MediaControlAction::SeekBy(match dir {
                    SeekDirection::Forward => ms,
                    SeekDirection::Backward => -ms,
                }))
            }
            MediaControlEvent::SetPosition(MediaPosition(dur)) => {
                Some(MediaControlAction::SetPosition(dur.as_millis() as u64))
            }
            MediaControlEvent::SetVolume(vol) => {
                Some(MediaControlAction::SetVolume((vol as f32).clamp(0.0, 1.0)))
            }
            MediaControlEvent::OpenUri(_) | MediaControlEvent::Raise | MediaControlEvent::Quit => {
                None
            }
        }
    }

    /// Normalizes local cover file paths into `file://` URLs while preserving remote URLs.
    pub fn normalize_cover_url(raw: Option<&str>) -> Option<String> {
        let trimmed = raw?.trim();
        if trimmed.is_empty() {
            return None;
        }
        let lower = trimmed.to_ascii_lowercase();
        if lower.starts_with("http://")
            || lower.starts_with("https://")
            || lower.starts_with("file://")
            || lower.starts_with("data:")
        {
            return Some(trimmed.to_string());
        }

        let normalized = trimmed.replace('\\', "/");
        if normalized.starts_with('/') {
            Some(format!("file://{normalized}"))
        } else {
            Some(format!("file:///{normalized}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use souvlaki::{MediaPosition, SeekDirection};
    use std::time::Duration;

    #[test]
    fn headless_fallback_degrades_gracefully_and_updates_do_not_fail() {
        let bridge = MediaControlsBridge::new(
            MediaControlsConfig {
                headless_fallback: true,
                ..Default::default()
            },
            |_| {},
        );
        assert!(!bridge.is_active());

        let track = TrackMetadata {
            id: "t1".into(),
            title: "Headless Track".into(),
            artists: vec!["Artist".into()],
            album: "Album".into(),
            album_artist: String::new(),
            duration_seconds: 120.0,
            track_number: 1,
            total_tracks: 1,
            disc_number: 1,
            release_year: None,
            isrc: None,
            genre: None,
            cover_url: Some("https://img.example/cover.jpg".into()),
            lyrics: None,
            source_url: None,
            source_id: None,
            source_provider: "local".into(),
            stream_id: None,
            local_path: None,
            lrc_path: None,
        };
        bridge.update_metadata(Some(&track));
        bridge.update_playback(true, 15_000, true);
        bridge.update_volume(0.8);
        bridge.update_metadata(None);
        bridge.update_playback(false, 0, false);
    }

    #[test]
    fn maps_souvlaki_events_to_media_control_actions() {
        assert_eq!(
            MediaControlsBridge::map_souvlaki_event(MediaControlEvent::Play),
            Some(MediaControlAction::Play)
        );
        assert_eq!(
            MediaControlsBridge::map_souvlaki_event(MediaControlEvent::Pause),
            Some(MediaControlAction::Pause)
        );
        assert_eq!(
            MediaControlsBridge::map_souvlaki_event(MediaControlEvent::Toggle),
            Some(MediaControlAction::Toggle)
        );
        assert_eq!(
            MediaControlsBridge::map_souvlaki_event(MediaControlEvent::Next),
            Some(MediaControlAction::Next)
        );
        assert_eq!(
            MediaControlsBridge::map_souvlaki_event(MediaControlEvent::Previous),
            Some(MediaControlAction::Previous)
        );
        assert_eq!(
            MediaControlsBridge::map_souvlaki_event(MediaControlEvent::SeekBy(
                SeekDirection::Forward,
                Duration::from_secs(10),
            )),
            Some(MediaControlAction::SeekBy(10_000))
        );
        assert_eq!(
            MediaControlsBridge::map_souvlaki_event(MediaControlEvent::SeekBy(
                SeekDirection::Backward,
                Duration::from_secs(5),
            )),
            Some(MediaControlAction::SeekBy(-5_000))
        );
        assert_eq!(
            MediaControlsBridge::map_souvlaki_event(MediaControlEvent::SetPosition(MediaPosition(
                Duration::from_millis(42_500)
            ))),
            Some(MediaControlAction::SetPosition(42_500))
        );
        assert_eq!(
            MediaControlsBridge::map_souvlaki_event(MediaControlEvent::SetVolume(0.65)),
            Some(MediaControlAction::SetVolume(0.65))
        );
        assert_eq!(
            MediaControlsBridge::map_souvlaki_event(MediaControlEvent::Raise),
            None
        );
    }

    #[test]
    fn normalizes_cover_urls_for_mpris_and_smtc() {
        assert_eq!(
            MediaControlsBridge::normalize_cover_url(Some("https://cdn.example/a.jpg")).as_deref(),
            Some("https://cdn.example/a.jpg")
        );
        assert_eq!(
            MediaControlsBridge::normalize_cover_url(Some("file:///tmp/cover.png")).as_deref(),
            Some("file:///tmp/cover.png")
        );
        assert_eq!(
            MediaControlsBridge::normalize_cover_url(Some("/home/user/cover.jpg")).as_deref(),
            Some("file:///home/user/cover.jpg")
        );
        assert_eq!(
            MediaControlsBridge::normalize_cover_url(Some(r"C:\Music\cover.jpg")).as_deref(),
            Some("file:///C:/Music/cover.jpg")
        );
        assert_eq!(MediaControlsBridge::normalize_cover_url(Some("   ")), None);
        assert!(!dbus_address_reachable(""));
        assert!(!dbus_address_reachable("unix:path=/nonexistent/opentunes_dbus.sock"));
    }
}
