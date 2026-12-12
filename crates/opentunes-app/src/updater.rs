//! Pure-Rust GitHub Releases auto-updater (Release tag filtering + SHA-256 verification +
//! passive installer upgrade with wait-pid & relaunch) and permanent identity lock checks.

use opentunes_model::{AppError, AppResult};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use tokio::io::AsyncWriteExt;

/// GitHub Releases API listing endpoint for standalone desktop releases.
pub const DEFAULT_RELEASES_API_URL: &str =
    "https://api.github.com/repos/radiantfalcon/OpenTunes-desktop/releases";

/// Direct latest-manifest fallback URL if API rate limits or custom mirror is used.
pub const DEFAULT_UPDATE_MANIFEST_URL: &str =
    "https://github.com/radiantfalcon/OpenTunes-desktop/releases/latest/download/latest.json";

/// Environment override useful for local integration tests.
pub const UPDATER_ENDPOINT_ENV: &str = "OPENTUNES_UPDATER_ENDPOINT";
/// Optional runtime override for the Minisign public key (base64 box string).
pub const UPDATER_PUBKEY_ENV: &str = "OPENTUNES_UPDATER_PUBKEY";

/// Release manifest schema supporting both compact `{version, download_url, sha256, release_notes}`
/// and multi-platform `{version, notes, platforms}` formats.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateManifest {
    pub version: String,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub release_notes: Option<String>,
    #[serde(default)]
    pub pub_date: String,
    #[serde(default)]
    pub download_url: Option<String>,
    #[serde(default)]
    pub sha256: Option<String>,
    #[serde(default)]
    pub signature: Option<String>,
    #[serde(default)]
    pub platforms: std::collections::BTreeMap<String, PlatformAsset>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlatformAsset {
    pub url: String,
    #[serde(default)]
    pub signature: String,
    #[serde(default)]
    pub sha256: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct GithubRelease {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    assets: Vec<GithubReleaseAsset>,
}

#[derive(Debug, Clone, Deserialize)]
struct GithubReleaseAsset {
    name: String,
    browser_download_url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AvailableUpdate {
    pub current_version: String,
    pub version: String,
    pub notes: String,
    pub download_url: String,
    pub signature: String,
    pub expected_sha256: Option<String>,
}

pub fn current_platform_key() -> &'static str {
    #[cfg(target_os = "windows")]
    {
        "windows-x86_64"
    }
    #[cfg(not(target_os = "windows"))]
    {
        "linux-x86_64"
    }
}

/// Extracts clean SemVer version from `desktop-v*` or `v*` tags while ignoring `android-v*` tags.
pub fn extract_desktop_release_version(tag: &str) -> Option<&str> {
    let clean = tag.trim();
    if clean.is_empty() || clean.to_ascii_lowercase().starts_with("android") {
        return None;
    }
    let ver = clean
        .strip_prefix("desktop-v")
        .or_else(|| clean.strip_prefix("desktop-"))
        .or_else(|| clean.strip_prefix('v'))
        .unwrap_or(clean);
    if ver.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        Some(ver)
    } else {
        None
    }
}

/// Selects the newest eligible desktop release manifest or installer from a GitHub Releases array.
fn select_desktop_release(releases: &[GithubRelease]) -> Option<(String, &GithubRelease)> {
    let mut best: Option<(String, &GithubRelease)> = None;
    for rel in releases {
        if rel.draft || rel.prerelease {
            continue;
        }
        let Some(ver) = extract_desktop_release_version(&rel.tag_name) else {
            continue;
        };
        let has_asset = rel.assets.iter().any(|a| {
            a.name.eq_ignore_ascii_case("latest.json")
                || a.name.to_ascii_lowercase().ends_with(".exe")
        });
        if !has_asset {
            continue;
        }
        match &best {
            None => best = Some((ver.to_string(), rel)),
            Some((best_ver, _)) if is_newer_semver(best_ver, ver) => {
                best = Some((ver.to_string(), rel));
            }
            _ => {}
        }
    }
    best
}

fn manifest_to_available(current: String, manifest: UpdateManifest) -> AppResult<Option<AvailableUpdate>> {
    if !is_newer_semver(&current, &manifest.version) {
        return Ok(None);
    }

    let pkey = current_platform_key();
    let (download_url, signature, expected_sha256) = if let Some(asset) = manifest.platforms.get(pkey) {
        (
            asset.url.clone(),
            asset.signature.clone(),
            asset.sha256.clone().or(manifest.sha256.clone()),
        )
    } else if let Some(url) = manifest.download_url.clone().filter(|u| !u.trim().is_empty()) {
        (
            url,
            manifest.signature.clone().unwrap_or_default(),
            manifest.sha256.clone(),
        )
    } else {
        return Err(AppError::NotFound(format!(
            "No update asset published for {pkey}"
        )));
    };

    let notes = if !manifest.notes.trim().is_empty() {
        manifest.notes
    } else {
        manifest.release_notes.unwrap_or_default()
    };

    Ok(Some(AvailableUpdate {
        current_version: current,
        version: manifest.version,
        notes,
        download_url,
        signature,
        expected_sha256,
    }))
}

async fn fetch_json_text(client: &reqwest::Client, url: &str) -> AppResult<String> {
    let resp = client
        .get(url)
        .header("User-Agent", "OpenTunes-Updater/1.0")
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|e| AppError::Network(format!("Update check failed: {e}")))?;

    if !resp.status().is_success() {
        return Err(AppError::Network(format!(
            "Update endpoint returned HTTP {}",
            resp.status().as_u16()
        )));
    }

    resp.text()
        .await
        .map_err(|e| AppError::Network(format!("Failed reading update payload: {e}")))
}

async fn resolve_endpoint_text(
    client: &reqwest::Client,
    url: &str,
    current_version: &str,
) -> AppResult<Option<AvailableUpdate>> {
    let raw = fetch_json_text(client, url).await?;
    let trimmed = raw.trim_start();
    if trimmed.starts_with('[') {
        let releases: Vec<GithubRelease> = serde_json::from_str(trimmed)
            .map_err(|e| AppError::ExternalProvider(format!("Invalid GitHub releases response: {e}")))?;
        let Some((tag_ver, rel)) = select_desktop_release(&releases) else {
            return Ok(None);
        };
        if !is_newer_semver(current_version, &tag_ver) {
            return Ok(None);
        }
        if let Some(manifest_asset) = rel
            .assets
            .iter()
            .find(|a| a.name.eq_ignore_ascii_case("latest.json"))
        {
            let mraw = fetch_json_text(client, &manifest_asset.browser_download_url).await?;
            let mut manifest: UpdateManifest = serde_json::from_str(&mraw)
                .map_err(|e| AppError::ExternalProvider(format!("Invalid update manifest: {e}")))?;
            if manifest.notes.trim().is_empty() && manifest.release_notes.is_none() {
                manifest.notes = rel.body.clone().unwrap_or_default();
            }
            return manifest_to_available(current_version.to_string(), manifest);
        }
        if let Some(exe_asset) = rel
            .assets
            .iter()
            .find(|a| a.name.to_ascii_lowercase().ends_with(".exe"))
        {
            return Ok(Some(AvailableUpdate {
                current_version: current_version.to_string(),
                version: tag_ver,
                notes: rel.body.clone().unwrap_or_default(),
                download_url: exe_asset.browser_download_url.clone(),
                signature: String::new(),
                expected_sha256: None,
            }));
        }
        Ok(None)
    } else {
        let manifest: UpdateManifest = serde_json::from_str(trimmed)
            .map_err(|e| AppError::ExternalProvider(format!("Invalid update manifest: {e}")))?;
        manifest_to_available(current_version.to_string(), manifest)
    }
}

/// Checks GitHub Releases (`radiantfalcon/OpenTunes-desktop`, filtering `desktop-v*`/`v*` non-draft releases)
/// or `OPENTUNES_UPDATER_ENDPOINT` for a newer version.
pub async fn check_for_updates(client: &reqwest::Client) -> AppResult<Option<AvailableUpdate>> {
    let current = env!("CARGO_PKG_VERSION").to_string();
    if let Ok(explicit) = std::env::var(UPDATER_ENDPOINT_ENV) {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            return resolve_endpoint_text(client, trimmed, &current).await;
        }
    }

    match resolve_endpoint_text(client, DEFAULT_RELEASES_API_URL, &current).await {
        Ok(res) => Ok(res),
        Err(api_err) => {
            // Fallback to direct `latest.json` release asset if GitHub REST API is rate-limited.
            match resolve_endpoint_text(client, DEFAULT_UPDATE_MANIFEST_URL, &current).await {
                Ok(res) => Ok(res),
                Err(_) => Err(api_err),
            }
        }
    }
}

/// Downloads an installer/update package, verifies SHA-256 + Minisign (when configured),
/// and returns its local path ready for silent in-place execution.
pub async fn download_and_verify_update<F>(
    client: &reqwest::Client,
    update: &AvailableUpdate,
    dest_dir: &Path,
    mut on_progress: F,
) -> AppResult<PathBuf>
where
    F: FnMut(f32),
{
    tokio::fs::create_dir_all(dest_dir).await?;
    let ext = if update.download_url.to_ascii_lowercase().ends_with(".exe") {
        "exe"
    } else {
        "bin"
    };
    let dest = dest_dir.join(format!("OpenTunes-Update-{}.{ext}", update.version));

    let mut resp = client
        .get(&update.download_url)
        .header("User-Agent", "OpenTunes-Updater/1.0")
        .send()
        .await
        .map_err(|e| AppError::Network(format!("Failed downloading update: {e}")))?;
    if !resp.status().is_success() {
        return Err(AppError::Network(format!(
            "Update download returned HTTP {}",
            resp.status().as_u16()
        )));
    }

    let total = resp.content_length().unwrap_or(0);
    let mut file = tokio::fs::File::create(&dest).await?;
    let mut hasher = Sha256::new();
    let mut received: u64 = 0;

    let pubkey_env = std::env::var(UPDATER_PUBKEY_ENV).ok();
    let verify_sig = pubkey_env
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty())
        && !update.signature.trim().is_empty();
    let mut sig_buf = Vec::new();
    let mut last_pct = -1.0_f32;

    while let Some(bytes) = resp
        .chunk()
        .await
        .map_err(|e| AppError::Network(format!("Update read failed: {e}")))?
    {
        file.write_all(&bytes).await?;
        hasher.update(&bytes);
        if verify_sig {
            sig_buf.extend_from_slice(&bytes);
        }
        received = received.saturating_add(bytes.len() as u64);
        if total > 0 {
            let pct = ((received as f32 / total as f32) * 100.0).clamp(0.0, 99.0);
            if pct - last_pct >= 2.0 || last_pct < 0.0 {
                last_pct = pct;
                on_progress(pct);
            }
        }
    }
    file.flush().await?;

    let actual_sha = hex::encode(hasher.finalize());
    if let Some(ref expected) = update.expected_sha256 {
        let clean_exp = expected.trim().to_ascii_lowercase();
        if !clean_exp.is_empty() && clean_exp != actual_sha {
            let _ = tokio::fs::remove_file(&dest).await;
            return Err(AppError::Validation(
                "Downloaded update checksum verification failed".into(),
            ));
        }
    }

    if verify_sig {
        if let Some(ref pubkey_str) = pubkey_env {
            verify_minisign(pubkey_str.trim(), &update.signature, &sig_buf)?;
        }
    }

    on_progress(100.0);
    Ok(dest)
}

fn verify_minisign(pubkey_b64: &str, signature_b64: &str, payload: &[u8]) -> AppResult<()> {
    let pk = minisign_verify::PublicKey::from_base64(pubkey_b64)
        .map_err(|e| AppError::Validation(format!("Invalid updater public key: {e:?}")))?;
    let sig = minisign_verify::Signature::decode(signature_b64)
        .map_err(|e| AppError::Validation(format!("Invalid updater signature: {e:?}")))?;
    pk.verify(payload, &sig, false)
        .map_err(|e| AppError::Validation(format!("Update signature verification failed: {e:?}")))?;
    Ok(())
}

/// Launches the verified silent `/S --wait-pid <pid> --relaunch` upgrade installer without
/// spawning a console window on Windows.
pub fn launch_passive_installer(installer_path: &Path) -> AppResult<()> {
    let pid_str = std::process::id().to_string();
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        std::process::Command::new(installer_path)
            .args(["/S", "--wait-pid", &pid_str, "--relaunch"])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(AppError::Io)?;
        Ok(())
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (installer_path, pid_str);
        Err(AppError::Validation(
            "Automatic passive installer is built for Windows OpenTunes-Setup.exe updates".into(),
        ))
    }
}

pub fn is_newer_semver(current: &str, candidate: &str) -> bool {
    let parse = |s: &str| -> (u64, u64, u64) {
        let clean = s
            .trim()
            .trim_start_matches("desktop-v")
            .trim_start_matches("desktop-")
            .trim_start_matches('v');
        let mut parts = clean.split(['.', '-', '+']);
        let maj = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
        let min = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
        let pat = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
        (maj, min, pat)
    };
    parse(candidate) > parse(current)
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentunes_model::identity::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn semver_comparison_works() {
        assert!(is_newer_semver("1.0.0", "1.0.1"));
        assert!(is_newer_semver("1.0.0", "v1.2.0"));
        assert!(is_newer_semver("1.0.0", "desktop-v1.0.2"));
        assert!(!is_newer_semver("1.2.0", "1.2.0"));
        assert!(!is_newer_semver("1.2.0", "1.1.9"));
    }

    #[test]
    fn desktop_tag_filter_ignores_android_drafts_and_prereleases() {
        assert_eq!(extract_desktop_release_version("desktop-v1.0.2"), Some("1.0.2"));
        assert_eq!(extract_desktop_release_version("v1.0.1"), Some("1.0.1"));
        assert_eq!(extract_desktop_release_version("android-v1.0.9"), None);

        let releases = vec![
            GithubRelease {
                tag_name: "android-v9.9.9".into(),
                draft: false,
                prerelease: false,
                body: None,
                assets: vec![GithubReleaseAsset {
                    name: "latest.json".into(),
                    browser_download_url: "https://example.invalid/android/latest.json".into(),
                }],
            },
            GithubRelease {
                tag_name: "desktop-v2.0.0-draft".into(),
                draft: true,
                prerelease: false,
                body: None,
                assets: vec![GithubReleaseAsset {
                    name: "latest.json".into(),
                    browser_download_url: "https://example.invalid/draft/latest.json".into(),
                }],
            },
            GithubRelease {
                tag_name: "desktop-v1.0.2".into(),
                draft: false,
                prerelease: false,
                body: Some("Bug fixes".into()),
                assets: vec![GithubReleaseAsset {
                    name: "latest.json".into(),
                    browser_download_url: "https://example.invalid/102/latest.json".into(),
                }],
            },
            GithubRelease {
                tag_name: "desktop-v1.0.1".into(),
                draft: false,
                prerelease: false,
                body: None,
                assets: vec![GithubReleaseAsset {
                    name: "latest.json".into(),
                    browser_download_url: "https://example.invalid/101/latest.json".into(),
                }],
            },
        ];

        let (ver, selected) = select_desktop_release(&releases).expect("selects desktop release");
        assert_eq!(ver, "1.0.2");
        assert_eq!(selected.tag_name, "desktop-v1.0.2");
    }

    #[test]
    fn manifest_supports_compact_and_platform_schemas() {
        let compact = serde_json::from_str::<UpdateManifest>(
            r#"{
                "version": "1.0.3",
                "download_url": "https://example.com/OpenTunes-Setup.exe",
                "sha256": "deadbeef",
                "release_notes": "Compact notes"
            }"#,
        )
        .unwrap();
        let avail = manifest_to_available("1.0.0".into(), compact)
            .unwrap()
            .expect("update available");
        assert_eq!(avail.version, "1.0.3");
        assert_eq!(avail.notes, "Compact notes");
        assert_eq!(avail.expected_sha256.as_deref(), Some("deadbeef"));

        let multi = serde_json::from_str::<UpdateManifest>(
            r#"{
                "version": "1.0.4",
                "notes": "Multi notes",
                "platforms": {
                    "windows-x86_64": { "url": "https://example.com/win.exe", "sha256": "aaa" },
                    "linux-x86_64": { "url": "https://example.com/lin.bin", "sha256": "bbb" }
                }
            }"#,
        )
        .unwrap();
        let avail2 = manifest_to_available("1.0.0".into(), multi)
            .unwrap()
            .expect("multi update");
        assert_eq!(avail2.version, "1.0.4");
        assert_eq!(avail2.notes, "Multi notes");
    }

    #[tokio::test]
    async fn end_to_end_github_release_discovery_and_sha256_verification() {
        let payload = b"MZ-MOCK-OPENTUNES-SETUP-EXE-BYTES-1.0.1".to_vec();
        let valid_sha = hex::encode(Sha256::digest(&payload));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://127.0.0.1:{}", addr.port());
        let releases_json = format!(
            r#"[{{"tag_name":"desktop-v9.9.9","draft":false,"prerelease":false,"body":"Fast update","assets":[{{"name":"latest.json","browser_download_url":"{base}/latest.json"}}]}}]"#
        );
        let latest_json = format!(
            r#"{{
                "version":"9.9.9",
                "notes":"Updated release",
                "download_url":"{base}/OpenTunes-Setup.exe",
                "sha256":"{valid_sha}",
                "platforms":{{
                    "windows-x86_64":{{"url":"{base}/OpenTunes-Setup.exe","sha256":"{valid_sha}"}},
                    "linux-x86_64":{{"url":"{base}/OpenTunes-Setup.exe","sha256":"{valid_sha}"}}
                }}
            }}"#
        );

        let payload_c = payload.clone();
        let srv = tokio::spawn(async move {
            for _ in 0..5 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 2048];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                let (ct, body): (&str, Vec<u8>) = match path {
                    "/releases" => ("application/json", releases_json.as_bytes().to_vec()),
                    "/latest.json" => ("application/json", latest_json.as_bytes().to_vec()),
                    "/OpenTunes-Setup.exe" => ("application/octet-stream", payload_c.clone()),
                    _ => ("text/plain", b"not found".to_vec()),
                };
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all(hdr.as_bytes()).await;
                let _ = sock.write_all(&body).await;
            }
        });

        let client = reqwest::Client::new();
        let upd = resolve_endpoint_text(&client, &format!("{base}/releases"), "1.0.0")
            .await
            .expect("resolve mock releases")
            .expect("expected update");
        assert_eq!(upd.version, "9.9.9");

        let tmp_dir = std::env::temp_dir().join(format!("opentunes-upd-test-{}", std::process::id()));
        let mut seen_pcts = Vec::new();
        let downloaded = download_and_verify_update(&client, &upd, &tmp_dir, |p| seen_pcts.push(p))
            .await
            .expect("valid sha256 downloads cleanly");
        assert_eq!(std::fs::read(&downloaded).unwrap(), payload);
        assert_eq!(seen_pcts.last().copied(), Some(100.0));

        // Mismatched checksum must be rejected and partial file deleted!
        let mut bad_upd = upd.clone();
        bad_upd.expected_sha256 = Some("0".repeat(64));
        let err = download_and_verify_update(&client, &bad_upd, &tmp_dir, |_| {})
            .await
            .unwrap_err();
        assert!(err.to_string().contains("checksum verification failed"));
        assert!(!downloaded.exists(), "tampered file must be removed on failure");

        let _ = std::fs::remove_dir_all(&tmp_dir);
        srv.abort();
    }

    #[test]
    fn identity_lock_matches_workspace_docs_and_nsis() {
        assert_eq!(IDENTIFIER, "com.opentunes.desktop");
        assert_eq!(PRODUCT_NAME, "OpenTunes");
        assert_eq!(NSIS_INSTALL_MODE, "currentUser");
        assert_eq!(UPDATER_INSTALL_MODE, "passive");
        assert_eq!(WINDOWS_UPGRADE_GUID, "8F4B9A2E-7C31-4D8E-9A5B-2C6F1E8D4B01");
        assert_eq!(SCHEMA_USER_VERSION, 1);

        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let desktop_root = manifest_dir
            .parent()
            .and_then(|p| p.parent())
            .expect("desktop root");

        let lock_doc = std::fs::read_to_string(desktop_root.join("IDENTITY_LOCK.md")).unwrap();
        assert!(lock_doc.contains(IDENTIFIER));
        assert!(lock_doc.contains(PRODUCT_NAME));
        assert!(lock_doc.contains(WINDOWS_UPGRADE_GUID));
        assert!(lock_doc.contains(NSIS_INSTALL_MODE));
        assert!(lock_doc.contains(UPDATER_INSTALL_MODE));
    }
}
