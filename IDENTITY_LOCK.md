# OpenTunes Desktop — Permanent Immutable Identity Lock

This document permanently locks the Windows installer, application bundle, and auto-updater identities for **OpenTunes Desktop** (`https://github.com/radiantfalcon/OpenTunes-desktop`) from v1.0.0 onward so every future release performs a seamless, conflict-free in-place upgrade without duplicate Start Menu/Registry entries or package-ID collisions.

## Locked Constants (DO NOT MODIFY AFTER v1.0.0)

| Property | Locked Value | Purpose |
|---|---|---|
| `productName` | `OpenTunes` | Display name, executable name (`OpenTunes.exe`), Start Menu & Programs entry |
| `identifier` | `com.opentunes.desktop` | Desktop app identity & Windows Uninstall Registry key (`HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\com.opentunes.desktop`) |
| `windows_upgrade_guid` | `8F4B9A2E-7C31-4D8E-9A5B-2C6F1E8D4B01` | Permanent Windows installer Upgrade GUID |
| `nsis.installMode` | `currentUser` | Consistent per-user installation path (`%LOCALAPPDATA%\OpenTunes`) & zero-UAC upgrade path |
| `updater.installMode` | `passive` | Frictionless silent (`/S --wait-pid <pid> --relaunch`) in-place `.exe` update preserving user SQLite DB, playlists, audio & `.lrc` files |
| `updater.createUpdaterArtifacts` | `true` | Generates SHA-256 checksums and `latest.json` updater manifests on GitHub Releases (`desktop-v*` / `v*`) |
| `schema.user_version_min` | `1` | Forward-compatible SQLite `PRAGMA user_version` migration guarantee |

## Enforcement

1. Automated unit & integration tests in `crates/opentunes-app` and `crates/opentunes-installer` assert that `Cargo.toml`, `IDENTITY_LOCK.md`, and `opentunes-model::identity` match these exact constants.
2. Any drift in `identifier`, `productName`, `installMode`, or `windows_upgrade_guid` fails `cargo test`.
3. Release updates download from `https://github.com/radiantfalcon/OpenTunes-desktop` (`desktop-v*` / `v*`), verify exact SHA-256 digests before execution (plus optional Minisign when `OPENTUNES_SIGNING_PRIVATE_KEY` / public key is configured), checkpoint SQLite WAL cleanly, and relaunch automatically. Private signing keys are NEVER committed to the repository.
