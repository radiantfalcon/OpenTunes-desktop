//! Pure-Rust self-extracting install, in-place upgrade, and uninstall engine.
//! Preserves user SQLite DB (`library.db`), playlists, cached artwork, and downloaded music.

use flate2::read::GzDecoder;
#[allow(unused_imports)]
use opentunes_model::identity::{IDENTIFIER, PRODUCT_NAME, WINDOWS_UPGRADE_GUID};
use std::fs::{self, File};
use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};

#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct InstallConfig {
    pub install_dir: PathBuf,
    pub create_desktop_shortcut: bool,
    pub silent: bool,
}

impl Default for InstallConfig {
    fn default() -> Self {
        Self {
            install_dir: default_install_dir(),
            create_desktop_shortcut: true,
            silent: false,
        }
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct InstallReceipt {
    pub install_dir: PathBuf,
    pub exe_path: PathBuf,
    pub installed_bytes: u64,
}

pub fn default_install_dir() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(PRODUCT_NAME)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExistingInstallation {
    pub install_dir: PathBuf,
    pub version: Option<String>,
}

pub fn parse_reg_query_sz(output: &str, value_name: &str) -> Option<String> {
    for line in output.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with(value_name) {
            continue;
        }
        if let Some(pos) = trimmed.find("REG_SZ") {
            let val = trimmed[pos + "REG_SZ".len()..].trim();
            if !val.is_empty() {
                return Some(val.to_string());
            }
        }
    }
    None
}

#[cfg(target_os = "windows")]
fn reg_query_sz(key: &str, value_name: &str) -> Option<String> {
    let out = std::process::Command::new("reg")
        .args(["query", key, "/v", value_name])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    parse_reg_query_sz(&String::from_utf8_lossy(&out.stdout), value_name)
}

pub fn detect_existing_installation() -> Option<ExistingInstallation> {
    #[cfg(target_os = "windows")]
    {
        let uninst_key = uninstall_registry_key();
        let ver = reg_query_sz(&uninst_key, "DisplayVersion");
        let loc = reg_query_sz(&uninst_key, "InstallLocation")
            .or_else(|| reg_query_sz(&app_config_registry_key(), "InstallDir"))
            .map(PathBuf::from)
            .filter(|p| p.join("OpenTunes.exe").is_file() || p.is_dir());
        if let Some(install_dir) = loc {
            return Some(ExistingInstallation {
                install_dir,
                version: ver,
            });
        }
        let def = default_install_dir();
        if def.join("OpenTunes.exe").is_file() {
            return Some(ExistingInstallation {
                install_dir: def,
                version: ver,
            });
        }
        None
    }
    #[cfg(not(target_os = "windows"))]
    {
        let def = default_install_dir();
        if def.join("OpenTunes.exe").is_file() {
            Some(ExistingInstallation {
                install_dir: def,
                version: None,
            })
        } else {
            None
        }
    }
}

pub fn wait_for_pid_exit(pid: u32, max_wait: std::time::Duration) {
    let deadline = std::time::Instant::now() + max_wait;
    while std::time::Instant::now() < deadline && is_pid_running(pid) {
        std::thread::sleep(std::time::Duration::from_millis(80));
    }
}

fn is_pid_running(pid: u32) -> bool {
    #[cfg(target_os = "windows")]
    {
        let filter = format!("PID eq {pid}");
        let Ok(out) = std::process::Command::new("tasklist")
            .args(["/FI", &filter, "/FO", "CSV", "/NH"])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
        else {
            return false;
        };
        String::from_utf8_lossy(&out.stdout).contains(&format!("\"{pid}\""))
    }
    #[cfg(target_os = "linux")]
    {
        let stat_path = format!("/proc/{pid}/stat");
        match fs::read_to_string(&stat_path) {
            Ok(s) => !s.contains(") Z "),
            Err(_) => false,
        }
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "linux")))]
    {
        let _ = pid;
        false
    }
}

#[allow(dead_code)]
pub fn app_config_registry_key() -> String {
    format!("HKCU\\Software\\{IDENTIFIER}")
}

#[allow(dead_code)]
pub fn uninstall_registry_key() -> String {
    format!("HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\{IDENTIFIER}")
}

pub fn install_with_progress<F>(
    payload_gz: &[u8],
    uncompressed_hint: u64,
    icon_ico: &[u8],
    current_exe: Option<&Path>,
    cfg: &InstallConfig,
    on_progress: F,
) -> Result<InstallReceipt, String>
where
    F: FnMut(f32, &str),
{
    install_with_progress_opts(
        payload_gz,
        uncompressed_hint,
        icon_ico,
        current_exe,
        cfg,
        true,
        on_progress,
    )
}

fn install_with_progress_opts<F>(
    payload_gz: &[u8],
    uncompressed_hint: u64,
    icon_ico: &[u8],
    current_exe: Option<&Path>,
    cfg: &InstallConfig,
    apply_os_integrations: bool,
    mut on_progress: F,
) -> Result<InstallReceipt, String>
where
    F: FnMut(f32, &str),
{
    if payload_gz.is_empty() {
        return Err(
            "No embedded OpenTunes binary found in this build. Rebuild with OpenTunes.exe first."
                .into(),
        );
    }

    on_progress(0.08, "Preparing install directory...");
    fs::create_dir_all(&cfg.install_dir)
        .map_err(|e| format!("Failed creating install folder: {e}"))?;

    let exe_path = cfg.install_dir.join("OpenTunes.exe");
    let ico_path = cfg.install_dir.join("icon.ico");
    let uninstall_path = cfg.install_dir.join("Uninstall.exe");

    on_progress(0.16, "Closing active OpenTunes instance...");
    if apply_os_integrations {
        stop_running_app();
    }

    on_progress(0.24, "Extracting OpenTunes...");
    let tmp_exe = cfg.install_dir.join("OpenTunes.exe.tmp");
    let mut decoder = GzDecoder::new(payload_gz);
    let out_file = File::create(&tmp_exe)
        .map_err(|e| format!("Could not write temporary executable: {e}"))?;
    let mut writer = BufWriter::new(out_file);
    let mut buf = [0u8; 64 * 1024];
    let mut written: u64 = 0;

    loop {
        let n = decoder
            .read(&mut buf)
            .map_err(|e| format!("Failed decompressing installer payload: {e}"))?;
        if n == 0 {
            break;
        }
        writer
            .write_all(&buf[..n])
            .map_err(|e| format!("Disk write error while extracting: {e}"))?;
        written += n as u64;
        if uncompressed_hint > 0 {
            let frac = (written as f32 / uncompressed_hint as f32).clamp(0.0, 1.0);
            on_progress(0.24 + frac * 0.52, "Extracting OpenTunes...");
        }
    }
    writer
        .flush()
        .map_err(|e| format!("Failed flushing OpenTunes binary: {e}"))?;
    drop(writer);

    replace_file_atomically(&tmp_exe, &exe_path)
        .map_err(|e| format!("Could not finalize OpenTunes.exe: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&exe_path, fs::Permissions::from_mode(0o755));
    }

    on_progress(0.82, "Writing icon & self-uninstaller...");
    if !icon_ico.is_empty() {
        fs::write(&ico_path, icon_ico)
            .map_err(|e| format!("Failed writing application icon: {e}"))?;
    }

    if let Some(self_exe) = current_exe {
        if self_exe.is_file() && self_exe != uninstall_path {
            let _ = fs::copy(self_exe, &uninstall_path);
        }
    }

    on_progress(0.92, "Registering Windows shortcuts & app metadata...");
    if apply_os_integrations {
        register_windows_metadata(&cfg.install_dir, &ico_path, &uninstall_path, written)?;
        create_windows_shortcuts(&cfg.install_dir, &exe_path, &ico_path, &uninstall_path, cfg.create_desktop_shortcut);
    }

    on_progress(1.0, "OpenTunes installed successfully.");
    Ok(InstallReceipt {
        install_dir: cfg.install_dir.clone(),
        exe_path,
        installed_bytes: written,
    })
}

pub fn uninstall_with_progress<F>(
    install_dir: &Path,
    current_exe: Option<&Path>,
    on_progress: F,
) -> Result<(), String>
where
    F: FnMut(f32, &str),
{
    uninstall_with_progress_opts(install_dir, current_exe, true, on_progress)
}

fn uninstall_with_progress_opts<F>(
    install_dir: &Path,
    current_exe: Option<&Path>,
    apply_os_integrations: bool,
    mut on_progress: F,
) -> Result<(), String>
where
    F: FnMut(f32, &str),
{
    on_progress(0.15, "Closing running OpenTunes instance...");
    if apply_os_integrations {
        stop_running_app();
    }

    on_progress(0.45, "Removing OpenTunes executable & icons...");
    let exe_path = install_dir.join("OpenTunes.exe");
    let ico_path = install_dir.join("icon.ico");
    let uninstall_path = install_dir.join("Uninstall.exe");
    let _ = fs::remove_file(&exe_path);
    let _ = fs::remove_file(&ico_path);

    on_progress(0.75, "Cleaning Start Menu shortcuts & Registry keys...");
    if apply_os_integrations {
        remove_windows_shortcuts();
        remove_windows_registry();
    }

    // Remove the install folder only if empty so user library.db and cache remain untouched.
    let _ = fs::remove_dir(install_dir);

    if let Some(self_exe) = current_exe {
        if self_exe == uninstall_path {
            schedule_self_delete(self_exe, install_dir);
        } else {
            let _ = fs::remove_file(&uninstall_path);
        }
    }

    on_progress(1.0, "OpenTunes uninstalled. Your music and library remain safe.");
    Ok(())
}

pub fn launch_installed_app(install_dir: &Path) -> Result<(), String> {
    let exe = install_dir.join("OpenTunes.exe");
    if !exe.is_file() {
        return Err(format!("Missing executable at {}", exe.display()));
    }
    #[cfg(target_os = "windows")]
    {
        std::process::Command::new(&exe)
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| format!("Failed launching OpenTunes: {e}"))?;
        return Ok(());
    }
    #[cfg(not(target_os = "windows"))]
    {
        std::process::Command::new(&exe)
            .spawn()
            .map_err(|e| format!("Failed launching OpenTunes: {e}"))?;
        Ok(())
    }
}

fn replace_file_atomically(src: &Path, dst: &Path) -> std::io::Result<()> {
    if fs::rename(src, dst).is_ok() {
        return Ok(());
    }
    #[cfg(target_os = "windows")]
    {
        // Retry briefly if an exiting OpenTunes process is releasing its file lock.
        for _ in 0..8 {
            let _ = fs::remove_file(dst);
            if fs::rename(src, dst).is_ok() {
                return Ok(());
            }
            std::thread::sleep(std::time::Duration::from_millis(80));
        }
    }
    let _ = fs::remove_file(dst);
    fs::rename(src, dst)
}

fn stop_running_app() {
    #[cfg(target_os = "windows")]
    {
        if let Ok(status) = std::process::Command::new("taskkill")
            .args(["/IM", "OpenTunes.exe", "/F"])
            .creation_flags(CREATE_NO_WINDOW)
            .status()
        {
            if status.success() {
                std::thread::sleep(std::time::Duration::from_millis(180));
            }
        }
    }
}

fn register_windows_metadata(
    install_dir: &Path,
    ico_path: &Path,
    uninstall_path: &Path,
    installed_bytes: u64,
) -> Result<(), String> {
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (install_dir, ico_path, uninstall_path, installed_bytes);
        Ok(())
    }
    #[cfg(target_os = "windows")]
    {
        let inst = install_dir.to_string_lossy().into_owned();
        let ico = ico_path.to_string_lossy().into_owned();
        let uninst_cmd = format!("\"{}\" --uninstall", uninstall_path.display());
        let quiet_uninst_cmd = format!("\"{}\" --uninstall /S", uninstall_path.display());
        let kb = ((installed_bytes / 1024).max(1)).to_string();

        let cfg_key = app_config_registry_key();
        reg_add(&cfg_key, "InstallDir", "REG_SZ", &inst)?;
        reg_add(&cfg_key, "UpgradeGuid", "REG_SZ", WINDOWS_UPGRADE_GUID)?;

        let uninst_key = uninstall_registry_key();
        reg_add(&uninst_key, "DisplayName", "REG_SZ", PRODUCT_NAME)?;
        reg_add(&uninst_key, "DisplayVersion", "REG_SZ", APP_VERSION)?;
        reg_add(&uninst_key, "Publisher", "REG_SZ", PRODUCT_NAME)?;
        reg_add(&uninst_key, "DisplayIcon", "REG_SZ", &ico)?;
        reg_add(&uninst_key, "UninstallString", "REG_SZ", &uninst_cmd)?;
        reg_add(&uninst_key, "QuietUninstallString", "REG_SZ", &quiet_uninst_cmd)?;
        reg_add(&uninst_key, "InstallLocation", "REG_SZ", &inst)?;
        reg_add(&uninst_key, "UpgradeGuid", "REG_SZ", WINDOWS_UPGRADE_GUID)?;
        reg_add(&uninst_key, "EstimatedSize", "REG_DWORD", &kb)?;
        reg_add(&uninst_key, "NoModify", "REG_DWORD", "1")?;
        reg_add(&uninst_key, "NoRepair", "REG_DWORD", "1")?;
        Ok(())
    }
}

#[cfg(target_os = "windows")]
fn reg_add(key: &str, name: &str, kind: &str, data: &str) -> Result<(), String> {
    let status = std::process::Command::new("reg")
        .args(["add", key, "/v", name, "/t", kind, "/d", data, "/f"])
        .creation_flags(CREATE_NO_WINDOW)
        .status()
        .map_err(|e| format!("Failed updating Windows registry ({name}): {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("Registry write failed for {key}\\{name}"))
    }
}

fn create_windows_shortcuts(
    install_dir: &Path,
    exe_path: &Path,
    ico_path: &Path,
    uninstall_path: &Path,
    desktop: bool,
) {
    #[cfg(target_os = "windows")]
    {
        let ps_script = r#"
$ErrorActionPreference = 'SilentlyContinue'
$wsh = New-Object -ComObject WScript.Shell
$sm = Join-Path $env:APPDATA ('Microsoft\Windows\Start Menu\Programs\' + $env:OT_NAME)
New-Item -ItemType Directory -Force -Path $sm | Out-Null

$lnk = $wsh.CreateShortcut((Join-Path $sm ($env:OT_NAME + '.lnk')))
$lnk.TargetPath = $env:OT_EXE
$lnk.WorkingDirectory = $env:OT_DIR
$lnk.IconLocation = ($env:OT_ICO + ',0')
$lnk.Save()

$ulnk = $wsh.CreateShortcut((Join-Path $sm ('Uninstall ' + $env:OT_NAME + '.lnk')))
$ulnk.TargetPath = $env:OT_UNINST
$ulnk.Arguments = '--uninstall'
$ulnk.WorkingDirectory = $env:OT_DIR
$ulnk.IconLocation = ($env:OT_ICO + ',0')
$ulnk.Save()

if ($env:OT_DESKTOP -eq '1') {
    $desk = [Environment]::GetFolderPath('Desktop')
    if ($desk) {
        $dlnk = $wsh.CreateShortcut((Join-Path $desk ($env:OT_NAME + '.lnk')))
        $dlnk.TargetPath = $env:OT_EXE
        $dlnk.WorkingDirectory = $env:OT_DIR
        $dlnk.IconLocation = ($env:OT_ICO + ',0')
        $dlnk.Save()
    }
}
"#;
        let _ = std::process::Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-Command", ps_script])
            .env("OT_NAME", PRODUCT_NAME)
            .env("OT_DIR", install_dir)
            .env("OT_EXE", exe_path)
            .env("OT_ICO", ico_path)
            .env("OT_UNINST", uninstall_path)
            .env("OT_DESKTOP", if desktop { "1" } else { "0" })
            .creation_flags(CREATE_NO_WINDOW)
            .status();
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (install_dir, exe_path, ico_path, uninstall_path, desktop);
    }
}

fn remove_windows_shortcuts() {
    #[cfg(target_os = "windows")]
    {
        if let Some(appdata) = std::env::var_os("APPDATA") {
            let sm_dir = PathBuf::from(appdata)
                .join("Microsoft\\Windows\\Start Menu\\Programs")
                .join(PRODUCT_NAME);
            let _ = fs::remove_dir_all(sm_dir);
        }
        if let Some(userprofile) = std::env::var_os("USERPROFILE") {
            let desk_lnk = PathBuf::from(userprofile)
                .join("Desktop")
                .join(format!("{PRODUCT_NAME}.lnk"));
            let _ = fs::remove_file(desk_lnk);
        }
    }
}

fn remove_windows_registry() {
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("reg")
            .args(["delete", &uninstall_registry_key(), "/f"])
            .creation_flags(CREATE_NO_WINDOW)
            .status();
        let _ = std::process::Command::new("reg")
            .args(["delete", &app_config_registry_key(), "/f"])
            .creation_flags(CREATE_NO_WINDOW)
            .status();
    }
}

fn schedule_self_delete(self_exe: &Path, install_dir: &Path) {
    #[cfg(target_os = "windows")]
    {
        let script = format!(
            "timeout /T 1 /NOBREAK >NUL & del /F /Q \"{}\" & rmdir \"{}\"",
            self_exe.display(),
            install_dir.display()
        );
        let _ = std::process::Command::new("cmd")
            .args(["/C", &script])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (self_exe, install_dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::GzEncoder;
    use flate2::Compression;

    fn make_gzip_bytes(raw: &[u8]) -> Vec<u8> {
        let mut enc = GzEncoder::new(Vec::new(), Compression::fast());
        enc.write_all(raw).unwrap();
        enc.finish().unwrap()
    }

    #[test]
    fn identity_constants_match_immutable_lock() {
        assert_eq!(IDENTIFIER, "com.opentunes.desktop");
        assert_eq!(PRODUCT_NAME, "OpenTunes");
        assert_eq!(WINDOWS_UPGRADE_GUID, "8F4B9A2E-7C31-4D8E-9A5B-2C6F1E8D4B01");
        assert_eq!(
            uninstall_registry_key(),
            "HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\com.opentunes.desktop"
        );
    }

    #[test]
    fn install_and_uninstall_preserve_user_database_and_cache() {
        let tmp = std::env::temp_dir().join(format!(
            "opentunes-installer-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(tmp.join("cache/artwork")).unwrap();
        let db_path = tmp.join("library.db");
        fs::write(&db_path, b"SQLite format 3\0user-playlists").unwrap();
        fs::write(tmp.join("cache/artwork/t1.jpg"), b"cover-bytes").unwrap();

        let fake_exe = vec![b'M', b'Z', 0x90, 0x00, 1, 2, 3, 4];
        let gz = make_gzip_bytes(&fake_exe);
        let cfg = InstallConfig {
            install_dir: tmp.clone(),
            create_desktop_shortcut: false,
            silent: true,
        };

        let mut stages = Vec::new();
        let receipt = install_with_progress_opts(
            &gz,
            fake_exe.len() as u64,
            b"ICO",
            None,
            &cfg,
            false,
            |p, msg| stages.push((p, msg.to_string())),
        )
        .expect("install succeeds");

        assert_eq!(fs::read(&receipt.exe_path).unwrap(), fake_exe);
        assert_eq!(fs::read(tmp.join("icon.ico")).unwrap(), b"ICO");
        assert!(stages.last().unwrap().0 >= 1.0);
        // Existing database & cache untouched!
        assert_eq!(fs::read(&db_path).unwrap(), b"SQLite format 3\0user-playlists");
        assert_eq!(fs::read(tmp.join("cache/artwork/t1.jpg")).unwrap(), b"cover-bytes");

        // Uninstall must remove binaries while keeping library.db & cache intact!
        uninstall_with_progress_opts(&tmp, None, false, |_, _| {}).expect("uninstall succeeds");
        assert!(!tmp.join("OpenTunes.exe").exists());
        assert!(!tmp.join("icon.ico").exists());
        assert!(db_path.is_file());
        assert!(tmp.join("cache/artwork/t1.jpg").is_file());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn reg_query_parser_and_wait_pid_and_inplace_upgrade_work() {
        let sample = "\r\nHKEY_CURRENT_USER\\Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\com.opentunes.desktop\r\n    InstallLocation    REG_SZ    C:\\Users\\demo\\AppData\\Local\\OpenTunes\r\n    DisplayVersion    REG_SZ    1.0.0\r\n";
        assert_eq!(
            parse_reg_query_sz(sample, "InstallLocation").as_deref(),
            Some("C:\\Users\\demo\\AppData\\Local\\OpenTunes")
        );
        assert_eq!(parse_reg_query_sz(sample, "DisplayVersion").as_deref(), Some("1.0.0"));

        // Verify wait_for_pid_exit waits cleanly on an exiting child process
        #[cfg(unix)]
        {
            let mut child = std::process::Command::new("sh")
                .args(["-c", "sleep 0.15"])
                .spawn()
                .expect("spawn sleep child");
            let cpid = child.id();
            let waiter = std::thread::spawn(move || {
                wait_for_pid_exit(cpid, std::time::Duration::from_secs(3));
            });
            let _ = child.wait();
            waiter.join().unwrap();
            assert!(!is_pid_running(cpid));
        }

        // Verify in-place upgrade replaces v1 binary with v2 while preserving library.db & music
        let tmp = std::env::temp_dir().join(format!(
            "opentunes-upgrade-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(tmp.join("music")).unwrap();
        let db = tmp.join("library.db");
        let track = tmp.join("music/song.mp3");
        fs::write(&db, b"SQLite-user-db-v1").unwrap();
        fs::write(&track, b"audio-bytes").unwrap();

        let gz1 = make_gzip_bytes(b"OPENTUNES-V1-BIN");
        let cfg = InstallConfig {
            install_dir: tmp.clone(),
            create_desktop_shortcut: false,
            silent: true,
        };
        install_with_progress_opts(&gz1, 16, b"ICO1", None, &cfg, false, |_, _| {}).unwrap();
        assert_eq!(fs::read(tmp.join("OpenTunes.exe")).unwrap(), b"OPENTUNES-V1-BIN");

        let gz2 = make_gzip_bytes(b"OPENTUNES-V2-BIN");
        install_with_progress_opts(&gz2, 16, b"ICO2", None, &cfg, false, |_, _| {}).unwrap();
        assert_eq!(fs::read(tmp.join("OpenTunes.exe")).unwrap(), b"OPENTUNES-V2-BIN");
        assert_eq!(fs::read(&db).unwrap(), b"SQLite-user-db-v1");
        assert_eq!(fs::read(&track).unwrap(), b"audio-bytes");

        let _ = fs::remove_dir_all(&tmp);
    }
}
