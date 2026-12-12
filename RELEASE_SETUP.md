# Desktop Release & Updater Guide

## Auto-Update Flow
1. `updater.rs` queries `https://api.github.com/repos/radiantfalcon/OpenTunes-desktop/releases` (accepting non-draft, non-prerelease `desktop-v*` / `v*` tags, with `releases/latest/download/latest.json` fallback).
2. Clicking **Update & Restart** downloads `OpenTunes-Setup.exe`, verifies exact SHA-256 digest (plus optional Minisign when enabled), pauses playback cleanly, runs `PRAGMA wal_checkpoint(TRUNCATE)` on SQLite, launches the installer silently (`/S --wait-pid <pid> --relaunch` with `CREATE_NO_WINDOW`), and exits so the installer replaces binaries in place and relaunches cleanly.
3. Running `OpenTunes-Setup.exe` manually reads `HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\com.opentunes.desktop`, closes running `OpenTunes.exe` instances if needed, upgrades files in the existing directory, preserves `%LOCALAPPDATA%\OpenTunes\`, and updates `DisplayVersion`.

## Creating a Release
1. Bump `version` in `Cargo.toml`.
2. Push tag `desktop-v<version>` (or `v<version>`) to trigger `.github/workflows/desktop-release.yml`.
3. No extra GitHub secrets are needed for SHA-256 verified updates (`latest.json` embeds the computed SHA-256 automatically).
