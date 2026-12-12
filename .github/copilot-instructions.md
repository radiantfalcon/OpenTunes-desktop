# GitHub Copilot & Agent Repository Instructions

- Read `IDENTITY_LOCK.md` and `HANDOFF.md` before editing crate configs, database migrations, updater, or installer code.
- Never alter `com.opentunes.desktop`, `OpenTunes`, or `WINDOWS_UPGRADE_GUID = 8F4B9A2E-7C31-4D8E-9A5B-2C6F1E8D4B01`.
- Maintain strict clean-room naming (0 third-party streaming brand or external downloader CLI mentions in source, comments, filenames, or workflows).
- Keep Slint CPU software rendering (`renderer-software`) and `< 100 MB` Windows binary/installer size budget intact.
- Never commit private keys, keystores, `.env`, or credentials.
