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
        embed_windows_icon(&manifest_dir, &out_dir);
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

fn embed_windows_icon(manifest_dir: &Path, out_dir: &Path) {
    let icon_path = manifest_dir.join("../../assets/icons/icon.ico");
    println!("cargo:rerun-if-changed={}", icon_path.display());
    if !icon_path.is_file() {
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
