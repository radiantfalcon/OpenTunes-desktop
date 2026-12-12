# OpenTunes Desktop

OpenTunes Desktop is a music player and downloader for Windows written in Rust.

You can search for tracks and stream them directly, or paste song and playlist links to save music to your computer. Downloads run in the background, add album art and metadata tags, and save synced lyrics alongside the audio files. Your playlists and offline tracks stay stored locally, and updates can be installed from Settings.

## Install

Download `OpenTunes-Setup.exe` from the [releases page](https://github.com/radiantfalcon/OpenTunes-desktop/releases) and run it. Updating replaces the application files while keeping your playlists and downloaded music intact.

## Build from source

```bash
cargo test --workspace
cargo build --release -p opentunes-app
```

## License

GPL-3.0-only. See [LICENSE](LICENSE).
