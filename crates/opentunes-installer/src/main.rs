#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]
//! Modern dark pure-CPU Slint OpenTunes Desktop Windows Installer (`OpenTunes-Setup.exe`).

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

mod engine;

slint::include_modules!();

use engine::{
    default_install_dir, detect_existing_installation, install_with_progress,
    launch_installed_app, uninstall_with_progress, wait_for_pid_exit, InstallConfig, APP_VERSION,
};
use slint::winit_030::{winit, WinitWindowAccessor};
use slint::{ComponentHandle, Image, Rgba8Pixel, SharedPixelBuffer, SharedString};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

include!(concat!(env!("OUT_DIR"), "/payload_meta.rs"));

static PAYLOAD_GZ: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/opentunes_payload.gz"));
fn synthesized_rgba_icon(size: u32) -> Vec<u8> {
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
            if dx.max(0.0).hypot(dy.max(0.0)) + dx.min(dy).min(0.0) - radius > 0.5 {
                continue;
            }
            let idx = ((y * size + x) * 4) as usize;
            let in_bar = bars
                .iter()
                .any(|&(bx, bw, bh)| fx >= bx * scale && fx <= (bx + bw) * scale && (fy - cy).abs() <= bh * scale);
            rgba[idx..idx + 4].copy_from_slice(if in_bar { &[255, 255, 255, 255] } else { &[9, 9, 11, 255] });
        }
    }
    rgba
}

fn synthesized_ico_bytes() -> Vec<u8> {
    let size = 64usize;
    let rgba = synthesized_rgba_icon(size as u32);
    let mut bgra = vec![0u8; size * size * 4];
    for y in 0..size {
        let src_y = size - 1 - y;
        for x in 0..size {
            let s = (src_y * size + x) * 4;
            let d = (y * size + x) * 4;
            bgra[d] = rgba[s + 2];
            bgra[d + 1] = rgba[s + 1];
            bgra[d + 2] = rgba[s];
            bgra[d + 3] = rgba[s + 3];
        }
    }
    let and_size = (((size + 31) / 32) * 4) * size;
    let dib_size = 40 + bgra.len() + and_size;
    let mut ico = Vec::with_capacity(22 + dib_size);
    ico.extend_from_slice(&0u16.to_le_bytes());
    ico.extend_from_slice(&1u16.to_le_bytes());
    ico.extend_from_slice(&1u16.to_le_bytes());
    ico.extend_from_slice(&[size as u8, size as u8, 0, 0]);
    ico.extend_from_slice(&1u16.to_le_bytes());
    ico.extend_from_slice(&32u16.to_le_bytes());
    ico.extend_from_slice(&(dib_size as u32).to_le_bytes());
    ico.extend_from_slice(&22u32.to_le_bytes());
    ico.extend_from_slice(&40u32.to_le_bytes());
    ico.extend_from_slice(&(size as i32).to_le_bytes());
    ico.extend_from_slice(&((size * 2) as i32).to_le_bytes());
    ico.extend_from_slice(&1u16.to_le_bytes());
    ico.extend_from_slice(&32u16.to_le_bytes());
    ico.extend_from_slice(&0u32.to_le_bytes());
    ico.extend_from_slice(&((bgra.len() + and_size) as u32).to_le_bytes());
    ico.extend_from_slice(&[0u8; 16]);
    ico.extend_from_slice(&bgra);
    ico.extend(std::iter::repeat_n(0u8, and_size));
    ico
}

fn has_arg(flag: &str) -> bool {
    std::env::args()
        .skip(1)
        .any(|a| a.eq_ignore_ascii_case(flag))
}

fn is_silent_arg() -> bool {
    std::env::args()
        .skip(1)
        .any(|a| a.eq_ignore_ascii_case("/S") || a.eq_ignore_ascii_case("--silent"))
}

fn parse_arg_value(flag: &str) -> Option<String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let eq_prefix = format!("{flag}=");
    for i in 0..args.len() {
        let a = &args[i];
        if let Some(rest) = a.strip_prefix(&eq_prefix) {
            if !rest.is_empty() {
                return Some(rest.to_string());
            }
        }
        if a.eq_ignore_ascii_case(flag) {
            if let Some(next) = args.get(i + 1) {
                return Some(next.clone());
            }
        }
    }
    None
}

fn decode_logo_image() -> (Image, bool) {
    let raw = synthesized_rgba_icon(128);
    let px = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&raw, 128, 128);
    (Image::from_rgba8(px), true)
}

fn run_silent_cli() -> i32 {
    if let Some(pid) = parse_arg_value("--wait-pid").and_then(|v| v.parse::<u32>().ok()) {
        wait_for_pid_exit(pid, std::time::Duration::from_secs(15));
    }
    let dir = parse_arg_value("--install-dir")
        .map(PathBuf::from)
        .or_else(|| detect_existing_installation().map(|e| e.install_dir))
        .unwrap_or_else(default_install_dir);
    let self_exe = std::env::current_exe().ok();
    if has_arg("--uninstall") {
        match uninstall_with_progress(&dir, self_exe.as_deref(), |_, _| {}) {
            Ok(()) => 0,
            Err(_) => 1,
        }
    } else {
        let cfg = InstallConfig {
            install_dir: dir.clone(),
            create_desktop_shortcut: true,
            silent: true,
        };
        let ico_bytes = synthesized_ico_bytes();
        match install_with_progress(
            PAYLOAD_GZ,
            UNCOMPRESSED_BYTES,
            &ico_bytes,
            self_exe.as_deref(),
            &cfg,
            |_, _| {},
        ) {
            Ok(_) => {
                if has_arg("--relaunch") {
                    let _ = launch_installed_app(&dir);
                }
                0
            }
            Err(_) => 1,
        }
    }
}

fn wire_installer_callbacks(ui: &InstallerWindow) {
    let busy = Arc::new(AtomicBool::new(false));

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
        ui.on_window_close(move || {
            if let Some(app) = w.upgrade() {
                let _ = app.hide();
            }
        });
    }
    {
        let w = ui.as_weak();
        ui.on_browse_folder(move || {
            let Some(app) = w.upgrade() else { return };
            let cur = app.get_install_path().to_string();
            if let Some(folder) = rfd::FileDialog::new()
                .set_directory(Path::new(&cur))
                .pick_folder()
            {
                app.set_install_path(SharedString::from(folder.to_string_lossy().as_ref()));
            }
        });
    }
    {
        let w = ui.as_weak();
        let b = busy.clone();
        ui.on_start_install(move || {
            if b.swap(true, Ordering::AcqRel) {
                return;
            }
            let Some(app) = w.upgrade() else {
                b.store(false, Ordering::Release);
                return;
            };
            let raw_dir = app.get_install_path().to_string();
            let dir = if raw_dir.trim().is_empty() {
                default_install_dir()
            } else {
                PathBuf::from(raw_dir.trim())
            };
            let cfg = InstallConfig {
                install_dir: dir,
                create_desktop_shortcut: app.get_desktop_shortcut(),
                silent: false,
            };
            app.set_phase(1);
            app.set_progress(0.05);
            app.set_status_text(SharedString::from("Preparing installation..."));

            let w_bg = w.clone();
            let b_bg = b.clone();
            std::thread::spawn(move || {
                let current_exe = std::env::current_exe().ok();
                let ico_bytes = synthesized_ico_bytes();
                let res = install_with_progress(
                    PAYLOAD_GZ,
                    UNCOMPRESSED_BYTES,
                    &ico_bytes,
                    current_exe.as_deref(),
                    &cfg,
                    |p, msg| {
                        let ww = w_bg.clone();
                        let txt = msg.to_string();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(a) = ww.upgrade() {
                                a.set_progress(p);
                                a.set_status_text(SharedString::from(txt));
                            }
                        });
                    },
                );
                b_bg.store(false, Ordering::Release);
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(a) = w_bg.upgrade() {
                        match res {
                            Ok(_) => {
                                a.set_progress(1.0);
                                a.set_phase(2);
                                a.set_status_text(SharedString::from("OpenTunes installed successfully."));
                            }
                            Err(e) => {
                                a.set_phase(3);
                                a.set_status_text(SharedString::from(e));
                            }
                        }
                    }
                });
            });
        });
    }
    {
        let w = ui.as_weak();
        let b = busy.clone();
        ui.on_start_uninstall(move || {
            if b.swap(true, Ordering::AcqRel) {
                return;
            }
            let Some(app) = w.upgrade() else {
                b.store(false, Ordering::Release);
                return;
            };
            let raw_dir = app.get_install_path().to_string();
            let dir = if raw_dir.trim().is_empty() {
                default_install_dir()
            } else {
                PathBuf::from(raw_dir.trim())
            };
            app.set_phase(5);
            app.set_progress(0.1);
            app.set_status_text(SharedString::from("Removing OpenTunes files..."));

            let w_bg = w.clone();
            let b_bg = b.clone();
            std::thread::spawn(move || {
                let self_exe = std::env::current_exe().ok();
                let res = uninstall_with_progress(&dir, self_exe.as_deref(), |p, msg| {
                    let ww = w_bg.clone();
                    let txt = msg.to_string();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(a) = ww.upgrade() {
                            a.set_progress(p);
                            a.set_status_text(SharedString::from(txt));
                        }
                    });
                });
                b_bg.store(false, Ordering::Release);
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(a) = w_bg.upgrade() {
                        match res {
                            Ok(()) => {
                                a.set_progress(1.0);
                                a.set_phase(6);
                            }
                            Err(e) => {
                                a.set_phase(3);
                                a.set_status_text(SharedString::from(e));
                            }
                        }
                    }
                });
            });
        });
    }
    {
        let w = ui.as_weak();
        ui.on_launch_app(move || {
            if let Some(app) = w.upgrade() {
                let dir = PathBuf::from(app.get_install_path().as_str());
                if let Err(e) = launch_installed_app(&dir) {
                    app.set_phase(3);
                    app.set_status_text(SharedString::from(e));
                } else {
                    let _ = app.hide();
                }
            }
        });
    }
}

fn run_headless_verify(out_dir: &Path) -> Result<(), String> {
    use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor, RepaintBufferType};
    use slint::platform::{Platform, WindowAdapter};

    struct HeadlessPlatform(std::rc::Rc<MinimalSoftwareWindow>);
    impl Platform for HeadlessPlatform {
        fn create_window_adapter(
            &self,
        ) -> Result<std::rc::Rc<dyn WindowAdapter>, slint::PlatformError> {
            Ok(self.0.clone())
        }
    }

    std::fs::create_dir_all(out_dir).map_err(|e| format!("mkdir failed: {e}"))?;
    let sw_win = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    sw_win.set_size(slint::PhysicalSize::new(560, 420));
    slint::platform::set_platform(Box::new(HeadlessPlatform(sw_win.clone())))
        .map_err(|e| format!("set_platform failed: {e:?}"))?;

    let render_png = |dest: &Path| -> Result<(), String> {
        slint::platform::update_timers_and_animations();
        let mut buf = vec![PremultipliedRgbaColor::default(); 560 * 420];
        sw_win.draw_if_needed(|r| {
            r.render(&mut buf, 560);
        });
        let mut rgba = Vec::with_capacity(560 * 420 * 4);
        for px in buf {
            rgba.extend_from_slice(&[px.red, px.green, px.blue, px.alpha.max(255)]);
        }
        let img = image::RgbaImage::from_raw(560, 420, rgba)
            .ok_or_else(|| "invalid installer image buffer".to_string())?;
        img.save(dest).map_err(|e| format!("save PNG failed: {e}"))?;
        Ok(())
    };

    let ui = InstallerWindow::new().map_err(|e| format!("InstallerWindow init failed: {e:?}"))?;
    let (logo, has_logo) = decode_logo_image();
    ui.set_app_version(SharedString::from(APP_VERSION));
    ui.set_logo_image(logo);
    ui.set_has_logo(has_logo);
    ui.set_install_path(SharedString::from(default_install_dir().to_string_lossy().as_ref()));
    wire_installer_callbacks(&ui);

    ui.set_phase(0);
    ui.set_options_open(false);
    render_png(&out_dir.join("00_installer_welcome.png"))?;

    ui.set_options_open(true);
    render_png(&out_dir.join("00_installer_options.png"))?;

    ui.set_phase(2);
    ui.set_status_text(SharedString::from("Installed OpenTunes v1.0.0 cleanly."));
    render_png(&out_dir.join("00_installer_complete.png"))?;
    Ok(())
}

fn main() {
    let args: Vec<_> = std::env::args_os().collect();
    if let Some(pos) = args.iter().position(|a| a == "--headless-verify") {
        let out = args
            .get(pos + 1)
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::temp_dir().join("opentunes-inst-snaps"));
        if let Err(e) = run_headless_verify(&out) {
            eprintln!("Installer headless verify failed: {e}");
            std::process::exit(1);
        }
        return;
    }

    if is_silent_arg() {
        std::process::exit(run_silent_cli());
    }

    let _ = slint::BackendSelector::new()
        .backend_name("winit".into())
        .select();

    let existing = detect_existing_installation();
    let ui = InstallerWindow::new().expect("failed initializing Slint InstallerWindow");
    let (logo, has_logo) = decode_logo_image();
    ui.set_app_version(SharedString::from(APP_VERSION));
    ui.set_logo_image(logo);
    ui.set_has_logo(has_logo);
    ui.set_is_update(existing.is_some());
    ui.set_existing_version(SharedString::from(
        existing
            .as_ref()
            .and_then(|e| e.version.as_deref())
            .unwrap_or(""),
    ));
    ui.set_install_path(SharedString::from(
        existing
            .as_ref()
            .map(|e| e.install_dir.clone())
            .unwrap_or_else(default_install_dir)
            .to_string_lossy()
            .as_ref(),
    ));
    ui.set_phase(if has_arg("--uninstall") { 4 } else { 0 });

    let _ = ui.window().with_winit_window(|win| {
        let icon_rgba = synthesized_rgba_icon(64);
        if let Ok(icon) = winit::window::Icon::from_rgba(icon_rgba, 64, 64) {
            win.set_window_icon(Some(icon));
        }
        if let Some(mon) = win.current_monitor().or_else(|| win.available_monitors().next()) {
            let mpos = mon.position();
            let msize = mon.size();
            let sf = win.scale_factor().max(1.0);
            let w_px = (560.0 * sf) as i32;
            let h_px = (420.0 * sf) as i32;
            win.set_outer_position(winit::dpi::PhysicalPosition::new(
                mpos.x + (msize.width as i32 - w_px) / 2,
                mpos.y + (msize.height as i32 - h_px) / 2,
            ));
        }
    });

    wire_installer_callbacks(&ui);
    ui.run().expect("Installer event loop failed");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installer_welcome_and_uninstall_ui_initialize_cleanly() {
        slint::platform::set_platform(Box::new({
            struct DummyWin(std::rc::Rc<slint::platform::software_renderer::MinimalSoftwareWindow>);
            impl slint::platform::Platform for DummyWin {
                fn create_window_adapter(
                    &self,
                ) -> Result<std::rc::Rc<dyn slint::platform::WindowAdapter>, slint::PlatformError>
                {
                    Ok(self.0.clone())
                }
            }
            DummyWin(slint::platform::software_renderer::MinimalSoftwareWindow::new(
                slint::platform::software_renderer::RepaintBufferType::ReusedBuffer,
            ))
        }))
        .ok();

        let ui = InstallerWindow::new().expect("create InstallerWindow");
        let (logo, has_logo) = decode_logo_image();
        ui.set_logo_image(logo);
        ui.set_has_logo(has_logo);
        ui.set_install_path(SharedString::from(default_install_dir().to_string_lossy().as_ref()));
        wire_installer_callbacks(&ui);
        assert!(ui.get_has_logo());
        assert_eq!(ui.get_phase(), 0);
        ui.set_phase(4);
        assert_eq!(ui.get_phase(), 4);
    }
}
