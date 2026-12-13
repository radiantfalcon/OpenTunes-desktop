<p align="center">
  <img src="docs/banner.webp" alt="OpenTunes Desktop" width="100%">
</p>

<h3 align="center">Fast, offline-first music player and downloader for Windows.</h3>

<p align="center">
  OpenTunes Desktop is written in pure Rust with Slint UI. Search and stream tracks, save playlists with embedded artwork and synced lyrics, and keep your music library local.
</p>

<p align="center">
  <a href="https://github.com/radiantfalcon/OpenTunes-desktop/releases/latest"><img src="https://img.shields.io/github/v/release/radiantfalcon/OpenTunes-desktop?label=latest%20release&color=3eb464" alt="Latest release"></a>
  <a href="https://github.com/radiantfalcon/OpenTunes-desktop/releases"><img src="https://img.shields.io/github/downloads/radiantfalcon/OpenTunes-desktop/total?label=downloads&color=3eb464" alt="Downloads"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-GPL--3.0-blue" alt="License: GPL-3.0"></a>
  <img src="https://img.shields.io/badge/Rust-Slint%20UI-orange?logo=rust&logoColor=white" alt="Rust and Slint UI">
  <img src="https://img.shields.io/badge/Windows-x86__64-0078D6?logo=windows&logoColor=white" alt="Windows x86_64">
  <a href="https://github.com/radiantfalcon/OpenTunes-desktop/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/radiantfalcon/OpenTunes-desktop/ci.yml?label=CI" alt="CI status"></a>
</p>

<!-- Trendshift badges (uncomment and replace YOUR_TRENDSHIFT_ID once indexed on trendshift.io):
<p align="center">
  <a href="https://trendshift.io/repositories/YOUR_TRENDSHIFT_ID?utm_source=trendshift-badge&amp;utm_medium=badge&amp;utm_campaign=badge-trendshift-YOUR_TRENDSHIFT_ID" target="_blank" rel="noopener noreferrer"><img src="https://trendshift.io/api/badge/trendshift/repositories/YOUR_TRENDSHIFT_ID/daily?language=Rust" alt="radiantfalcon/OpenTunes-desktop | Trendshift" width="250" height="55"/></a>
  <a href="https://trendshift.io/repositories/YOUR_TRENDSHIFT_ID?utm_source=trendshift-badge&amp;utm_medium=badge&amp;utm_campaign=badge-trendshift-YOUR_TRENDSHIFT_ID" target="_blank" rel="noopener noreferrer"><img src="https://trendshift.io/api/badge/trendshift/repositories/YOUR_TRENDSHIFT_ID/weekly?language=Rust" alt="radiantfalcon/OpenTunes-desktop | Trendshift" width="250" height="55"/></a>
  <a href="https://trendshift.io/repositories/YOUR_TRENDSHIFT_ID?utm_source=repository-badge&amp;utm_medium=badge&amp;utm_campaign=badge-repository-YOUR_TRENDSHIFT_ID" target="_blank" rel="noopener noreferrer"><img src="https://trendshift.io/api/badge/repositories/YOUR_TRENDSHIFT_ID" alt="radiantfalcon/OpenTunes-desktop | Trendshift" width="250" height="55"/></a>
</p>
-->

<p align="center">
  <a href="https://github.com/radiantfalcon/OpenTunes-desktop/releases/latest"><b>Download</b></a>
  &nbsp;·&nbsp;
  <a href="#features">Features</a>
  &nbsp;·&nbsp;
  <a href="#cli-usage">CLI</a>
  &nbsp;·&nbsp;
  <a href="#build-it-yourself">Build</a>
  &nbsp;·&nbsp;
  <a href="https://github.com/radiantfalcon/OpenTunes">Android App</a>
  &nbsp;·&nbsp;
  <a href="https://github.com/radiantfalcon/OpenTunes-desktop/issues">Issues</a>
</p>

<h2 align="center"><picture><source media="(prefers-color-scheme: dark)" srcset="docs/icons/devices-dark.svg"><img src="docs/icons/devices-light.svg" width="38" height="38" align="absmiddle" alt=""></picture> Available on</h2>

<table align="center">
  <tr>
    <td align="center"><picture><source media="(prefers-color-scheme: dark)" srcset="docs/icons/platform-windows-dark.svg"><img src="docs/icons/platform-windows-light.svg" width="48" height="48" alt=""></picture><br><b>Windows</b></td>
    <td align="center"><picture><source media="(prefers-color-scheme: dark)" srcset="docs/icons/terminal-dark.svg"><img src="docs/icons/terminal-light.svg" width="48" height="48" alt=""></picture><br><b>CLI Mode</b></td>
    <td align="center"><a href="https://github.com/radiantfalcon/OpenTunes"><picture><source media="(prefers-color-scheme: dark)" srcset="docs/icons/code-dark.svg"><img src="docs/icons/code-light.svg" width="48" height="48" alt=""></picture></a><br><a href="https://github.com/radiantfalcon/OpenTunes"><b>Android App</b></a></td>
  </tr>
</table>

<h2 align="center"><picture><source media="(prefers-color-scheme: dark)" srcset="docs/icons/screenshots-dark.svg"><img src="docs/icons/screenshots-light.svg" width="38" height="38" align="absmiddle" alt=""></picture> Screenshots</h2>

<p align="center">
  <img src="docs/cards/01-home.webp" alt="Home and Speed Dial" width="48%">
  <img src="docs/cards/02-search.webp" alt="Instant catalog search" width="48%">
<br>
  <img src="docs/cards/03-lyrics.webp" alt="Expanded player and lyrics" width="48%">
  <img src="docs/cards/04-library.webp" alt="Local SQLite library" width="48%">
<br>
  <img src="docs/cards/05-playlist.webp" alt="Playlist management" width="48%">
  <img src="docs/cards/06-settings.webp" alt="Pure-Rust audio and tags" width="48%">
</p>

## <picture><source media="(prefers-color-scheme: dark)" srcset="docs/icons/star-dark.svg"><img src="docs/icons/star-light.svg" width="38" height="38" align="absmiddle" alt=""></picture> Features

| Feature | What it does |
|---|---|
| **Pure-Rust audio & streaming** | Streams progressive HTTP ranges and decodes audio directly in memory via `rodio` and `symphonia` with stream pre-warming and disk caching |
| **Five formats, zero external tools** | Encodes `MP3`, `FLAC`, `Opus`, `WAV`, and `M4A` natively using `rusty_mp3`, `flacenc`, `mousiki`, `hound`, and `ogg`, and embeds cover art and tags with `lofty` |
| **Instant catalog search & links** | Press `Ctrl+K` or use the top bar to search tracks or paste a track, album, or playlist URL for quick playback or batch downloading |
| **Concurrent download manager** | Runs 1 to 5 background download workers with live speed, per-track progress, pause/resume/cancel controls, and `.lrc` sidecar export |
| **Expanded player & synced lyrics** | Adapts the backdrop color to album artwork, includes an `Up Next` queue, highlights line and word-level lyrics, and lets you click any lyric line to seek |
| **Local SQLite WAL library** | Automatically scans your download folder, groups subfolder playlists into four-cover mosaics, tracks `Most repeated` plays, and supports drag-to-reorder |
| **Lightweight Slint UI & SMTC** | Renders cleanly on CPU with `mimalloc` (`< 100 MB` binary and installer budget) and integrates with Windows System Media Transport Controls via `souvlaki` |
| **Signed in-app updates** | Checks `latest.json` from Settings, verifies SHA-256 and `minisign` signatures, and upgrades cleanly while preserving your playlists and music |

<p align="center">
  <img src="docs/wave-loop.webp" alt="" width="100%">
</p>

## <picture><source media="(prefers-color-scheme: dark)" srcset="docs/icons/download-dark.svg"><img src="docs/icons/download-light.svg" width="38" height="38" align="absmiddle" alt=""></picture> Download & install

Download `OpenTunes-Setup.exe` from the [latest release](https://github.com/radiantfalcon/OpenTunes-desktop/releases/latest) and run the installer.

- Installs per user under `%LOCALAPPDATA%\OpenTunes` without requiring administrator rights.
- In-place upgrades and silent updates (`/S`) keep your SQLite library, playlists, settings, and downloaded audio intact.
- OpenTunes Desktop pairs with [OpenTunes for Android](https://github.com/radiantfalcon/OpenTunes).

## <picture><source media="(prefers-color-scheme: dark)" srcset="docs/icons/terminal-dark.svg"><img src="docs/icons/terminal-light.svg" width="38" height="38" align="absmiddle" alt=""></picture> CLI usage

You can invoke `OpenTunes.exe` directly from a terminal to search, download playlists, or inspect runtime codecs:

```powershell
OpenTunes.exe --search "The Weeknd Blinding Lights" --lrc
OpenTunes.exe "https://music.example.org/playlist/..." -f flac -c 3
OpenTunes.exe --batch urls.txt -f mp3 -q 320k -o D:\Music
OpenTunes.exe --check
```

| Flag | Short | Description |
|---|---|---|
| `URL_OR_QUERY` | | Media URL (track, album, playlist, artist) or song query |
| `--format` | `-f` | Output format: `mp3`, `flac`, `wav`, `opus`, `m4a` |
| `--quality` | `-q` | Bitrate (`320k`, `256k`, `192k`, `128k`, `best`) |
| `--output` | `-o` | Destination directory for saved audio |
| `--concurrency` | `-c` | Parallel downloads (`1` to `5`) |
| `--lrc` | | Save synced `.lrc` sidecar file next to audio |
| `--no-lyrics` | | Skip lyrics lookup and embedding |
| `--batch` | | Text file with one URL or query per line |
| `--interactive` | `-i` | Launch desktop application |
| `--check` | | Print data path, codecs, tagger, and database info |

## <picture><source media="(prefers-color-scheme: dark)" srcset="docs/icons/code-dark.svg"><img src="docs/icons/code-light.svg" width="38" height="38" align="absmiddle" alt=""></picture> Build it yourself

```bash
cargo test --workspace
cargo build --release -p opentunes-app
```

To build the Windows NSIS-free Rust setup binary (`OpenTunes-Setup.exe`), point `OPENTUNES_PAYLOAD_EXE` at the compiled release binary and build `-p opentunes-installer`. Locked application identifiers and upgrade GUID rules are documented in [IDENTITY_LOCK.md](IDENTITY_LOCK.md).

<p align="center">
  <img src="docs/wave-loop.webp" alt="" width="100%">
</p>

## <picture><source media="(prefers-color-scheme: dark)" srcset="docs/icons/handshake-dark.svg"><img src="docs/icons/handshake-light.svg" width="38" height="38" align="absmiddle" alt=""></picture> Contributing

- **Report a bug**: Open an [issue](https://github.com/radiantfalcon/OpenTunes-desktop/issues) with your Windows version, app version, and reproduction steps.
- **Write code**: Fork the repo, create a branch, ensure `cargo test --workspace` and the CI naming check pass, and open a pull request.

## <picture><source media="(prefers-color-scheme: dark)" srcset="docs/icons/gavel-dark.svg"><img src="docs/icons/gavel-light.svg" width="38" height="38" align="absmiddle" alt=""></picture> Disclaimer & Legal Notice

OpenTunes Desktop is an independent open-source project and is not affiliated with or endorsed by any commercial streaming platform.

- **No hosted catalog**: The project hosts no audio files. Playback streams and track metadata are resolved directly from public endpoints or played from your local files.
- **Your usage, your responsibility**: Using third-party links and saving audio locally must comply with applicable service terms and copyright laws in your jurisdiction.
- **Third-party availability**: External catalog resolution and lyrics matching depend on upstream endpoints that may change over time.
- **Copyleft terms**: OpenTunes Desktop is licensed under GPL-3.0-only. Distributed binaries or modified builds must remain under GPL-3.0-only with corresponding source code.

## <picture><source media="(prefers-color-scheme: dark)" srcset="docs/icons/license-dark.svg"><img src="docs/icons/license-light.svg" width="38" height="38" align="absmiddle" alt=""></picture> License

OpenTunes Desktop is licensed under the **GNU General Public License v3.0 (GPL-3.0-only)**. See [LICENSE](LICENSE) for full details.

<p align="center">
  <img src="docs/wave-loop.webp" alt="" width="100%">
</p>
