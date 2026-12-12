use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn write_waveform_ico(dest: &std::path::Path) -> std::io::Result<()> {
    let size = 64usize;
    let mut bgra = vec![0u8; size * size * 4];
    let cx = (size as f32 - 1.0) / 2.0;
    let cy = (size as f32 - 1.0) / 2.0;
    let radius = 14.0f32;
    let half = (size as f32) / 2.0;

    // Symmetric audio waveform bars matching the vector OpenTunes emblem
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
            let fy = (size - 1 - y) as f32; // bottom-up DIB rows
            let fx = x as f32;
            let dx = (fx - cx).abs() - (half - radius);
            let dy = (fy - cy).abs() - (half - radius);
            let outside = dx.max(0.0).hypot(dy.max(0.0)) + dx.min(dy).min(0.0) - radius;
            let idx = (y * size + x) * 4;
            if outside > 0.5 {
                continue;
            }
            let in_bar = bars.iter().any(|&(bx, bw, bh)| {
                fx >= bx && fx <= bx + bw && (fy - cy).abs() <= bh
            });
            if in_bar {
                bgra[idx..idx + 4].copy_from_slice(&[255, 255, 255, 255]);
            } else {
                bgra[idx..idx + 4].copy_from_slice(&[9, 9, 11, 255]);
            }
        }
    }

    let and_row_bytes = ((size + 31) / 32) * 4;
    let and_size = and_row_bytes * size;
    let dib_size = 40 + bgra.len() + and_size;

    let mut ico = Vec::with_capacity(22 + dib_size);
    ico.extend_from_slice(&0u16.to_le_bytes()); // reserved
    ico.extend_from_slice(&1u16.to_le_bytes()); // type = ICO
    ico.extend_from_slice(&1u16.to_le_bytes()); // count = 1
    ico.push(size as u8);
    ico.push(size as u8);
    ico.push(0);
    ico.push(0);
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
    fs::write(dest, ico)
}

fn main() {
    slint_build::compile("ui/main_window.slint").expect("Slint UI compilation failed");

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "windows" {
        return;
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let icon_path = out_dir.join("opentunes_generated.ico");
    if write_waveform_ico(&icon_path).is_err() {
        return;
    }

    let rc_path = out_dir.join("opentunes_icon.rc");
    let res_path = out_dir.join("opentunes_icon.res");
    let escaped = icon_path.to_string_lossy().replace('\\', "\\\\");
    if fs::write(&rc_path, format!("1 ICON \"{escaped}\"\n")).is_err() {
        return;
    }

    let compilers = ["llvm-rc", "rc.exe", "x86_64-w64-mingw32-windres"];
    for compiler in compilers {
        let mut cmd = Command::new(compiler);
        if compiler.contains("windres") {
            cmd.arg("-i")
                .arg(&rc_path)
                .arg("-O")
                .arg("coff")
                .arg("-o")
                .arg(&res_path);
        } else {
            cmd.arg("/fo").arg(&res_path).arg(&rc_path);
        }
        if let Ok(status) = cmd.status() {
            if status.success() && res_path.is_file() {
                println!("cargo:rustc-link-arg-bin=OpenTunes={}", res_path.display());
                return;
            }
        }
    }
}
