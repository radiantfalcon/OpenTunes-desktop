//! Cross-platform filename sanitization, sequence padding, and safe path utilities.

use std::path::{Path, PathBuf};

const WINDOWS_RESERVED_NAMES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Pads `index` with leading zeros using at least `min_digits` or `total`'s digit width.
pub fn pad_sequence_number(index: u32, total: u32, min_digits: usize) -> String {
    let total_digits = total.max(1).to_string().len();
    let width = min_digits.max(total_digits);
    format!("{:0width$}", index, width = width)
}

/// Sanitizes a file or directory stem while preserving Windows reserved-device safety.
pub fn sanitize_filename(raw: &str, max_length: usize) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "unnamed_track".to_string();
    }

    let mut out = String::with_capacity(trimmed.len());
    for ch in trimmed.chars() {
        let invalid = matches!(ch, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
            || ch.is_control();
        if invalid {
            out.push('_');
        } else if ch == '\t' {
            out.push(' ');
        } else {
            out.push(ch);
        }
    }

    // Collapse repeated spaces and underscores cleanly.
    let collapsed_ws = out.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut collapsed = String::with_capacity(collapsed_ws.len());
    let mut prev_underscore = false;
    for ch in collapsed_ws.chars() {
        if ch == '_' {
            if !prev_underscore {
                collapsed.push('_');
            }
            prev_underscore = true;
        } else {
            prev_underscore = false;
            collapsed.push(ch);
        }
    }

    let mut cleaned = collapsed.trim().trim_end_matches(['.', ' ']).to_string();
    if cleaned.is_empty() {
        return "unnamed_track".to_string();
    }

    let upper = cleaned.to_ascii_uppercase();
    let stem_upper = upper.split('.').next().unwrap_or(&upper);
    if WINDOWS_RESERVED_NAMES.contains(&stem_upper) {
        cleaned.push_str("_track");
    }

    if cleaned.chars().count() > max_length {
        cleaned = cleaned
            .chars()
            .take(max_length)
            .collect::<String>()
            .trim_end_matches(['.', ' '])
            .to_string();
    }

    if cleaned.is_empty() {
        "unnamed_track".to_string()
    } else {
        cleaned
    }
}

/// Builds a sanitized audio filename while guaranteeing the `.ext` suffix is never truncated off.
pub fn build_track_filename(
    index: u32,
    total_tracks: u32,
    sequential_naming: bool,
    title: &str,
    primary_artist: &str,
    ext: &str,
) -> String {
    let clean_ext = ext.trim().trim_start_matches('.').to_ascii_lowercase();
    let clean_title = sanitize_filename(title, 96);
    let clean_artist = sanitize_filename(primary_artist, 64);

    let stem = if sequential_naming {
        let prefix = pad_sequence_number(index, total_tracks, 3);
        format!("{prefix} - {clean_title} - {clean_artist}")
    } else {
        format!("{clean_title} - {clean_artist}")
    };

    let max_stem = 180usize.saturating_sub(clean_ext.len() + 1);
    let safe_stem = sanitize_filename(&stem, max_stem);
    format!("{safe_stem}.{clean_ext}")
}

/// Resolves a non-colliding file path inside `dir` (e.g. `Name (1).mp3`).
pub fn resolve_non_colliding_path(dir: &Path, filename: &str) -> PathBuf {
    let initial = dir.join(filename);
    if !initial.exists() {
        return initial;
    }

    let path = Path::new(filename);
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("track");
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");

    for counter in 1..=9999 {
        let candidate_name = if ext.is_empty() {
            format!("{stem} ({counter})")
        } else {
            format!("{stem} ({counter}).{ext}")
        };
        let candidate = dir.join(candidate_name);
        if !candidate.exists() {
            return candidate;
        }
    }
    initial
}

/// Formats seconds into `m:ss` or `h:mm:ss` for telemetry displays.
pub fn format_duration(seconds: f64) -> String {
    let total = seconds.max(0.0).round() as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserved_windows_names_are_guarded() {
        assert_eq!(sanitize_filename("CON", 180), "CON_track");
        assert_eq!(sanitize_filename("nul.txt", 180), "nul.txt_track");
        assert_eq!(sanitize_filename("a/b:c*d?e\"f<g>h|i", 180), "a_b_c_d_e_f_g_h_i");
    }

    #[test]
    fn long_track_filenames_preserve_extension() {
        let long_title = "Very Long Track Title ".repeat(15);
        let name = build_track_filename(1, 1000, true, &long_title, "Artist", "mp3");
        assert!(name.starts_with("0001 - "));
        assert!(name.ends_with(".mp3"));
        assert!(name.chars().count() <= 180);
    }

    #[test]
    fn formats_durations_cleanly() {
        assert_eq!(format_duration(200.0), "3:20");
        assert_eq!(format_duration(3665.0), "1:01:05");
    }
}
