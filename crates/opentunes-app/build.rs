use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    slint_build::compile("ui/main_window.slint").expect("Slint UI compilation failed");

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "windows" {
        return;
    }

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let icon_path = manifest_dir.join("../../assets/icons/icon.ico");
    println!("cargo:rerun-if-changed={}", icon_path.display());
    if !icon_path.is_file() {
        return;
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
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
