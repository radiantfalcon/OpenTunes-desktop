# AGENTS.md — Mandatory Rules for OpenTunes Desktop Contributors

1. **Read First:** Read `IDENTITY_LOCK.md` and `HANDOFF.md` before changing crates, schemas, updater logic, or installer configuration.
2. **Never Change Locked Identity Constants:**
   - `IDENTIFIER`: **`com.opentunes.desktop`**
   - `PRODUCT_NAME`: **`OpenTunes`**
   - `WINDOWS_UPGRADE_GUID`: **`8F4B9A2E-7C31-4D8E-9A5B-2C6F1E8D4B01`**
   - Uninstall Registry Key: **`HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\com.opentunes.desktop`**
3. **Pure-CPU Slint Rendering & Size Budget:** Keep `slint` on `backend-winit` + `renderer-software` (no GPU driver dependencies), keep final `OpenTunes.exe` and `OpenTunes-Setup.exe` under **100 MB**, and never drop audio/download parity.
4. **Clean-Room Naming Hygiene:** Maintain **zero** references to third-party streaming brand names or external downloader CLI tool names anywhere in filenames, identifiers, UI strings, docs, comments, or workflows. Keep generic architecture naming (`CatalogProvider`, `StreamResolver`, `LinkImporter`, `DownloadEngine`, `AudioPipeline`).
5. **Never Commit Secrets:** Never commit `.key`, `.pem`, `.jks`, `.keystore`, `.env`, or tokens.
6. **In-Place Updates & Data Preservation:** Keep SQLite WAL (`PRAGMA user_version`) forward-compatible and preserve `%LOCALAPPDATA%\OpenTunes\` across upgrades and uninstalls.
