use flate2::write::GzEncoder;
use flate2::Compression;
use std::env;
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    slint_build::compile("ui/installer.slint").expect("Slint installer UI compilation failed");
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());

    println!("cargo:rerun-if-env-changed=OPENTUNES_PAYLOAD_EXE");

    if target_os == "windows" {
        embed_windows_icon(&out_dir);
    }

    let payload_src = find_payload_binary(&manifest_dir, &out_dir, &target_os);
    let gz_path = out_dir.join("opentunes_payload.gz");
    let meta_path = out_dir.join("payload_meta.rs");

    if let Some(src) = payload_src {
        println!("cargo:rerun-if-changed={}", src.display());
        let raw_len = fs::metadata(&src).map(|m| m.len()).unwrap_or(0);
        if raw_len > 65_536 && compress_payload(&src, &gz_path).is_ok() {
            let meta = format!(
                "pub const HAS_EMBEDDED_PAYLOAD: bool = true;\npub const UNCOMPRESSED_BYTES: u64 = {raw_len};\n"
            );
            let _ = fs::write(&meta_path, meta);
            return;
        }
    }

    let _ = fs::write(&gz_path, []);
    let _ = fs::write(
        &meta_path,
        "pub const HAS_EMBEDDED_PAYLOAD: bool = false;\npub const UNCOMPRESSED_BYTES: u64 = 0;\n",
    );
}

fn find_payload_binary(manifest_dir: &Path, out_dir: &Path, target_os: &str) -> Option<PathBuf> {
    if let Ok(explicit) = env::var("OPENTUNES_PAYLOAD_EXE") {
        let p = PathBuf::from(explicit.trim());
        if p.is_file() {
            return Some(p);
        }
    }
    if target_os != "windows" {
        return None;
    }

    // OUT_DIR is <target>/[triple]/[profile]/build/opentunes-installer-<hash>/out
    let mut candidates = Vec::new();
    if let Some(profile_dir) = out_dir.ancestors().nth(3) {
        candidates.push(profile_dir.join("OpenTunes.exe"));
        candidates.push(profile_dir.with_file_name("release").join("OpenTunes.exe"));
    }
    if let Some(desktop_root) = manifest_dir.parent().and_then(|p| p.parent()) {
        candidates.push(desktop_root.join("target/x86_64-pc-windows-msvc/release/OpenTunes.exe"));
        candidates.push(desktop_root.join("target/release/OpenTunes.exe"));
    }

    candidates.into_iter().find(|p| p.is_file())
}

fn compress_payload(src: &Path, dst: &Path) -> std::io::Result<()> {
    let mut reader = BufReader::new(File::open(src)?);
    let out = File::create(dst)?;
    let mut encoder = GzEncoder::new(BufWriter::new(out), Compression::best());
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        encoder.write_all(&buf[..n])?;
    }
    encoder.finish()?.flush()?;
    Ok(())
}

fn embed_windows_icon(out_dir: &Path) {
    let icon_path = out_dir.join("opentunes_setup_generated.ico");
    let size = 64usize;
    let mut bgra = vec![0u8; size * size * 4];
    let cx = (size as f32 - 1.0) / 2.0;
    let cy = (size as f32 - 1.0) / 2.0;
    let radius = 14.0f32;
    let half = size as f32 / 2.0;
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
            let fy = (size - 1 - y) as f32;
            let fx = x as f32;
            let dx = (fx - cx).abs() - (half - radius);
            let dy = (fy - cy).abs() - (half - radius);
            if dx.max(0.0).hypot(dy.max(0.0)) + dx.min(dy).min(0.0) - radius > 0.5 {
                continue;
            }
            let idx = (y * size + x) * 4;
            let in_bar = bars.iter().any(|&(bx, bw, bh)| fx >= bx && fx <= bx + bw && (fy - cy).abs() <= bh);
            bgra[idx..idx + 4].copy_from_slice(if in_bar { &[255, 255, 255, 255] } else { &[9, 9, 11, 255] });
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
    if fs::write(&icon_path, ico).is_err() {
        return;
    }

    let rc_path = out_dir.join("opentunes_setup_icon.rc");
    let res_path = out_dir.join("opentunes_setup_icon.res");
    let escaped = icon_path.to_string_lossy().replace('\\', "\\\\");
    if fs::write(&rc_path, format!("1 ICON \"{escaped}\"\n")).is_err() {
        return;
    }

    for compiler in ["llvm-rc", "rc.exe", "x86_64-w64-mingw32-windres"] {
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
                println!(
                    "cargo:rustc-link-arg-bin=OpenTunes-Setup={}",
                    res_path.display()
                );
                return;
            }
        }
    }
}
