# OpenTunes Desktop

Pure-Rust desktop music player and library manager built with Slint (pure-CPU software renderer).

## Features
- Instant live streaming and local offline playback
- Concurrent track & playlist downloads with synced `.lrc` lyrics and cover art tagging
- SQLite-backed playlists, Speed Dial, Most Repeated, drag-to-reorder, and interactive word-synced lyrics
- Modern dark per-user Windows installer (`OpenTunes-Setup.exe`) and seamless in-place updates

## Build & Test
```bash
cargo test --workspace
cargo build --release -p opentunes-app
```

## License
GPL-3.0-only
