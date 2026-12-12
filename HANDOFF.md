# OpenTunes Desktop — Engineering Handoff & Continuity Guide

## 1. Repository Overview
Standalone pure-Rust + Slint CPU software-rendered desktop client (`https://github.com/radiantfalcon/OpenTunes-desktop`, Current version: **`v1.0.0`**, `com.opentunes.desktop`).
Companion mobile/CLI repository: `https://github.com/radiantfalcon/OpenTunes`.

## 2. Crate Layout
- `crates/opentunes-model`: Domain structs, provider traits, identity lock constants (`identity.rs`).
- `crates/opentunes-audio`: Catalog search, link importer, progressive stream resolver, playback engine (`symphonia`, `mousiki`, `rodio`), OS media controls (`souvlaki`), disk thumbnail cache.
- `crates/opentunes-download`: Concurrent batch download manager (1–5 workers), pure-Rust transcoding & container muxing (`MP3`, `M4A`, `Opus`, `FLAC`, `WAV`), `lofty` tagging + cover embedding, synced `.lrc` lyrics fetcher/parser.
- `crates/opentunes-library`: SQLite WAL database (`PRAGMA user_version` migrations), custom playlists, drag-reorder persistence, Speed Dial & Most Repeated stats, Settings config (`%LOCALAPPDATA%\OpenTunes`).
- `crates/opentunes-app`: Slint pure-black UI shell (`main_window.slint`), high-Hz playback/lyrics clock, backend command worker, pure-Rust GitHub Releases auto-updater (`updater.rs`).
- `crates/opentunes-installer`: Self-extracting dark Slint installer (`OpenTunes-Setup.exe`) supporting smart in-place updates, `--wait-pid`, `--relaunch`, `/S`, Registry metadata, and data-preserving uninstall.

## 3. Resuming Development on a Fresh Clone
```bash
git clone https://github.com/radiantfalcon/OpenTunes-desktop.git
cd OpenTunes-desktop

# Run unit tests, identity-lock tests, and mock updater verification:
cargo test --workspace

# Build OpenTunes.exe (Windows target):
cargo build --release --target x86_64-pc-windows-msvc -p opentunes-app

# Build self-extracting dark OpenTunes-Setup.exe (Windows target):
OPENTUNES_PAYLOAD_EXE=target/x86_64-pc-windows-msvc/release/OpenTunes.exe \
  cargo build --release --target x86_64-pc-windows-msvc -p opentunes-installer
```

## 4. Shipping a New Desktop Release via GitHub Actions
1. Bump workspace `version` in `Cargo.toml` (e.g. `1.0.1`).
2. Run `cargo test --workspace` cleanly.
3. Commit on `main` and push a matching release tag:
   ```bash
   git tag desktop-v1.0.1
   git push origin main desktop-v1.0.1
   ```
4. `.github/workflows/desktop-release.yml` verifies tests + clean-room scan, compiles `OpenTunes.exe` and `OpenTunes-Setup.exe` (`< 100 MB`), generates SHA-256 + `latest.json`, and publishes the GitHub Release for one-click in-app updates.
