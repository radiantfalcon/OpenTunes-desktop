//! Command-line argument parsing and legacy CLI flag parity for OpenTunes Desktop.

use clap::Parser;
use opentunes_model::{AppError, AppResult, AudioFormat, DownloadOptions};
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

/// CLI arguments providing 1:1 parity with legacy OpenTunes CLI flags.
#[derive(Debug, Clone, Default, Parser, PartialEq, Eq)]
#[command(
    name = "opentunes",
    disable_version_flag = true,
    about = "OpenTunes - Pure-Rust cross-platform music streamer, downloader, and offline library player"
)]
pub struct CliArgs {
    /// Media URL (track, playlist, album, artist) or song search query
    #[arg(value_name = "URL_OR_QUERY")]
    pub url_or_query: Option<String>,

    /// Target audio format (mp3, flac, wav, opus, m4a)
    #[arg(short = 'f', long = "format")]
    pub format: Option<String>,

    /// Audio quality / bitrate (e.g. 320k, 256k, 192k, 128k, best)
    #[arg(short = 'q', long = "quality", visible_alias = "bitrate")]
    pub quality: Option<String>,

    /// Destination directory for downloaded music
    #[arg(short = 'o', long = "output")]
    pub output: Option<PathBuf>,

    /// Number of concurrent downloads (1-5)
    #[arg(
        short = 'c',
        long = "concurrency",
        visible_alias = "multi",
        value_parser = clap::value_parser!(u8).range(1..=5)
    )]
    pub concurrency: Option<u8>,

    /// Disable lyrics fetching and embedding
    #[arg(long = "no-lyrics")]
    pub no_lyrics: bool,

    /// Save synced lyrics as external .lrc file
    #[arg(long = "lrc")]
    pub lrc: bool,

    /// Path to text file with one URL/query per line
    #[arg(long = "batch")]
    pub batch: Option<PathBuf>,

    /// Search for a song and download the best match
    #[arg(long = "search")]
    pub search: Option<String>,

    /// Force overwrite existing downloaded files
    #[arg(long = "overwrite")]
    pub overwrite: bool,

    /// Launch desktop interactive application
    #[arg(short = 'i', long = "interactive", visible_alias = "tui")]
    pub interactive: bool,

    /// Run system and audio runtime diagnostics
    #[arg(long = "check", visible_alias = "diagnostics")]
    pub check: bool,

    /// Print version information
    #[arg(short = 'v', long = "version")]
    pub version: bool,

    /// Captured help text when `--help` / `-h` was requested
    #[arg(skip)]
    pub help_text: Option<String>,
}

/// Outcome of parsing CLI arguments, separating clean help/version exits from runnable args.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliParseOutcome {
    Args(CliArgs),
    ShowHelp(String),
    ShowVersion(String),
}

/// Resolved execution plan produced from [`CliArgs`].
#[derive(Debug, Clone, PartialEq)]
pub enum CliAction {
    LaunchGui,
    ShowHelp(String),
    ShowVersion(String),
    RunDiagnostics,
    SearchAndDownload {
        query: String,
        options: DownloadOptions,
    },
    DownloadBatch {
        batch_path: PathBuf,
        targets: Vec<String>,
        options: DownloadOptions,
    },
    DownloadTarget {
        target: String,
        options: DownloadOptions,
    },
}

/// Parses a format string strictly against the supported OpenTunes audio formats.
pub fn parse_audio_format(raw: &str) -> AppResult<AudioFormat> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "mp3" => Ok(AudioFormat::Mp3),
        "flac" => Ok(AudioFormat::Flac),
        "opus" => Ok(AudioFormat::Opus),
        "wav" => Ok(AudioFormat::Wav),
        "m4a" => Ok(AudioFormat::M4a),
        other => Err(AppError::Validation(format!(
            "Unsupported audio format '{other}'. Expected one of: mp3, flac, opus, wav, m4a"
        ))),
    }
}

/// Normalizes user-provided audio quality strings (e.g. `320` -> `320k`, `lossless` -> `best`).
pub fn normalize_quality(raw: &str) -> String {
    let trimmed = raw.trim();
    match trimmed.to_ascii_lowercase().as_str() {
        "320" | "320k" => "320k".to_string(),
        "256" | "256k" => "256k".to_string(),
        "192" | "192k" => "192k".to_string(),
        "128" | "128k" => "128k".to_string(),
        "best" | "lossless" | "max" => "best".to_string(),
        _ => trimmed.to_string(),
    }
}

/// Parses batch text content into trimmed targets, skipping blank lines and `#` comments.
pub fn parse_batch_targets(content: &str) -> Vec<String> {
    content
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(ToString::to_string)
        .collect()
}

/// Reads and parses a batch file from disk.
pub fn parse_batch_file(path: &Path) -> AppResult<Vec<String>> {
    if !path.exists() {
        return Err(AppError::NotFound(format!(
            "Batch file not found: {}",
            path.display()
        )));
    }
    let content = fs::read_to_string(path)?;
    Ok(parse_batch_targets(&content))
}

impl CliArgs {
    /// Returns the formatted version banner string.
    pub fn version_banner() -> String {
        format!("OpenTunes {}", env!("CARGO_PKG_VERSION"))
    }

    /// Parses CLI arguments into [`CliParseOutcome`], cleanly handling `--help` and `--version`
    /// without converting them into validation errors.
    pub fn parse_outcome_from_args<I, T>(iter: I) -> AppResult<CliParseOutcome>
    where
        I: IntoIterator<Item = T>,
        T: Into<OsString> + Clone,
    {
        match Self::try_parse_from(iter) {
            Ok(args) => {
                if args.version {
                    Ok(CliParseOutcome::ShowVersion(Self::version_banner()))
                } else {
                    Ok(CliParseOutcome::Args(args))
                }
            }
            Err(err) => match err.kind() {
                clap::error::ErrorKind::DisplayHelp => {
                    Ok(CliParseOutcome::ShowHelp(err.to_string()))
                }
                clap::error::ErrorKind::DisplayVersion => {
                    Ok(CliParseOutcome::ShowVersion(Self::version_banner()))
                }
                _ => Err(AppError::Validation(err.to_string())),
            },
        }
    }

    /// Parses CLI arguments from an arbitrary iterator (suitable for both `std::env::args_os` and tests).
    pub fn parse_from_args<I, T>(iter: I) -> AppResult<Self>
    where
        I: IntoIterator<Item = T>,
        T: Into<OsString> + Clone,
    {
        match Self::parse_outcome_from_args(iter)? {
            CliParseOutcome::Args(args) => Ok(args),
            CliParseOutcome::ShowHelp(help) => Ok(Self {
                help_text: Some(help),
                ..Default::default()
            }),
            CliParseOutcome::ShowVersion(_) => Ok(Self {
                version: true,
                ..Default::default()
            }),
        }
    }

    /// Merges CLI overrides onto `base_options`.
    pub fn apply_to_options(&self, mut options: DownloadOptions) -> AppResult<DownloadOptions> {
        if let Some(raw_fmt) = self.format.as_deref() {
            options.format = parse_audio_format(raw_fmt)?;
        }
        if let Some(raw_quality) = self.quality.as_deref() {
            let normalized = normalize_quality(raw_quality);
            if !normalized.is_empty() {
                options.bitrate = normalized;
            }
        }
        if let Some(output_dir) = self.output.as_ref() {
            options.output_dir = output_dir.to_string_lossy().to_string();
        }
        if let Some(concurrency) = self.concurrency {
            if !(1..=5).contains(&concurrency) {
                return Err(AppError::Validation(format!(
                    "Concurrency must be between 1 and 5, got {concurrency}"
                )));
            }
            options.concurrent_downloads = concurrency;
        }
        if self.no_lyrics {
            options.fetch_lyrics = false;
        }
        if self.lrc {
            options.save_lrc = true;
        }
        if self.overwrite {
            options.overwrite = true;
        }
        options.concurrent_downloads = options.clamped_concurrency() as u8;
        Ok(options)
    }

    /// Resolves CLI flags and overrides into a concrete [`CliAction`].
    pub fn into_action(&self, base_options: DownloadOptions) -> AppResult<CliAction> {
        if let Some(help) = self.help_text.as_ref() {
            return Ok(CliAction::ShowHelp(help.clone()));
        }

        if self.version {
            return Ok(CliAction::ShowVersion(Self::version_banner()));
        }

        if self.check {
            return Ok(CliAction::RunDiagnostics);
        }

        if self.interactive
            && self.url_or_query.is_none()
            && self.search.is_none()
            && self.batch.is_none()
        {
            return Ok(CliAction::LaunchGui);
        }

        let options = self.apply_to_options(base_options)?;

        if let Some(query) = self
            .search
            .as_deref()
            .map(str::trim)
            .filter(|q| !q.is_empty())
        {
            return Ok(CliAction::SearchAndDownload {
                query: query.to_string(),
                options,
            });
        }

        if let Some(batch_path) = self.batch.as_ref() {
            let targets = parse_batch_file(batch_path)?;
            return Ok(CliAction::DownloadBatch {
                batch_path: batch_path.clone(),
                targets,
                options,
            });
        }

        if let Some(target) = self
            .url_or_query
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
        {
            return Ok(CliAction::DownloadTarget {
                target: target.to_string(),
                options,
            });
        }

        Ok(CliAction::LaunchGui)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentunes_model::AudioFormat;
    use std::fs;
    use uuid::Uuid;

    #[test]
    fn empty_args_launch_gui() {
        let args = CliArgs::parse_from_args(["opentunes"]).expect("parse empty");
        let action = args.into_action(DownloadOptions::default()).expect("action");
        assert_eq!(action, CliAction::LaunchGui);
    }

    #[test]
    fn version_and_check_flags_map_to_expected_actions() {
        let v_args = CliArgs::parse_from_args(["opentunes", "--version"]).expect("parse --version");
        match v_args.into_action(DownloadOptions::default()).expect("action") {
            CliAction::ShowVersion(v) => assert!(v.contains("OpenTunes")),
            other => panic!("expected ShowVersion, got {other:?}"),
        }

        let short_v = CliArgs::parse_from_args(["opentunes", "-v"]).expect("parse -v");
        assert!(matches!(
            short_v
                .into_action(DownloadOptions::default())
                .expect("action"),
            CliAction::ShowVersion(_)
        ));

        let check = CliArgs::parse_from_args(["opentunes", "--check"]).expect("parse --check");
        assert_eq!(
            check
                .into_action(DownloadOptions::default())
                .expect("action"),
            CliAction::RunDiagnostics
        );
    }

    #[test]
    fn parses_format_quality_output_concurrency_lyrics_and_overwrite_overrides() {
        let args = CliArgs::parse_from_args([
            "opentunes",
            "--search",
            "Midnight City M83",
            "-f",
            "flac",
            "-q",
            "lossless",
            "-o",
            "/tmp/music",
            "-c",
            "5",
            "--no-lyrics",
            "--lrc",
            "--overwrite",
        ])
        .expect("parse flags");

        let mut base = DownloadOptions::default();
        base.save_lrc = false;

        let action = args.into_action(base).expect("into action");
        match action {
            CliAction::SearchAndDownload { query, options } => {
                assert_eq!(query, "Midnight City M83");
                assert_eq!(options.format, AudioFormat::Flac);
                assert_eq!(options.bitrate, "best");
                assert_eq!(options.output_dir, "/tmp/music");
                assert_eq!(options.concurrent_downloads, 5);
                assert!(!options.fetch_lyrics);
                assert!(options.save_lrc);
                assert!(options.overwrite);
            }
            other => panic!("expected SearchAndDownload, got {other:?}"),
        }
    }

    #[test]
    fn parses_positional_url_and_normalizes_numeric_quality() {
        let args = CliArgs::parse_from_args([
            "opentunes",
            "https://catalog.example.org/album/99",
            "--quality",
            "320",
        ])
        .expect("parse positional");

        let action = args.into_action(DownloadOptions::default()).expect("action");
        match action {
            CliAction::DownloadTarget { target, options } => {
                assert_eq!(target, "https://catalog.example.org/album/99");
                assert_eq!(options.bitrate, "320k");
                assert!(options.save_lrc);
                assert!(options.fetch_lyrics);
            }
            other => panic!("expected DownloadTarget, got {other:?}"),
        }
    }

    #[test]
    fn rejects_invalid_format_or_out_of_range_concurrency() {
        let bad_fmt = CliArgs::parse_from_args(["opentunes", "song", "-f", "wma"])
            .and_then(|a| a.into_action(DownloadOptions::default()));
        assert!(matches!(bad_fmt, Err(AppError::Validation(_))));

        let bad_concurrency = CliArgs::parse_from_args(["opentunes", "song", "-c", "9"])
            .and_then(|a| a.into_action(DownloadOptions::default()));
        assert!(matches!(bad_concurrency, Err(AppError::Validation(_))));
    }

    #[test]
    fn parses_batch_file_skipping_blank_lines_and_comments() {
        let dir = std::env::temp_dir().join(format!("opentunes-cli-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).expect("create dir");
        let batch_path = dir.join("urls.txt");
        fs::write(
            &batch_path,
            "# Batch import\n\nhttps://catalog.example.org/track/1\n  # inline comment\n  Midnight City - M83  \n",
        )
        .expect("write batch file");

        let args = CliArgs::parse_from_args([
            "opentunes",
            "--batch",
            batch_path.to_str().expect("utf8 path"),
        ])
        .expect("parse batch");

        let action = args.into_action(DownloadOptions::default()).expect("action");
        match action {
            CliAction::DownloadBatch {
                batch_path: p,
                targets,
                ..
            } => {
                assert_eq!(p, batch_path);
                assert_eq!(
                    targets,
                    vec![
                        "https://catalog.example.org/track/1".to_string(),
                        "Midnight City - M83".to_string()
                    ]
                );
            }
            other => panic!("expected DownloadBatch, got {other:?}"),
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_batch_file_returns_not_found_error() {
        let args = CliArgs::parse_from_args([
            "opentunes",
            "--batch",
            "/nonexistent/opentunes_missing_batch.txt",
        ])
        .expect("parse missing batch");
        let err = args
            .into_action(DownloadOptions::default())
            .expect_err("missing batch should error");
        assert!(matches!(err, AppError::NotFound(_)));
    }

    #[test]
    fn help_flag_returns_clean_help_without_validation_error() {
        let help_args = CliArgs::parse_from_args(["opentunes", "--help"])
            .expect("--help should not return validation error");
        let help_action = help_args
            .into_action(DownloadOptions::default())
            .expect("into_action should succeed for --help");
        assert!(matches!(help_action, CliAction::ShowHelp(ref msg) if msg.contains("--search")));

        let short_outcome = CliArgs::parse_outcome_from_args(["opentunes", "-h"])
            .expect("-h should produce CliParseOutcome::ShowHelp");
        assert!(matches!(short_outcome, CliParseOutcome::ShowHelp(ref msg) if msg.contains("--format")));

        let version_outcome = CliArgs::parse_outcome_from_args(["opentunes", "--version"])
            .expect("--version should produce CliParseOutcome::ShowVersion");
        assert!(matches!(version_outcome, CliParseOutcome::ShowVersion(ref v) if v.contains("OpenTunes")));

        let unknown_flag = CliArgs::parse_outcome_from_args(["opentunes", "--unknown-flag"]);
        assert!(matches!(unknown_flag, Err(AppError::Validation(_))));
    }
}
