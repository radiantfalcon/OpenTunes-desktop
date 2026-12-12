//! LRC and Enhanced LRC parser with syllable/punctuation-weighted word timing interpolation.

use once_cell::sync::Lazy;
use opentunes_model::{LyricsDocument, LyricsLine, LyricsWordSpan};
use regex::Regex;
use std::path::{Path, PathBuf};

/// Minimum duration guaranteed per interpolated word span in milliseconds.
pub const MIN_WORD_DURATION_MS: u64 = 40;

static OFFSET_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)^\[\s*offset\s*:\s*([+-]?[0-9]+)\s*\]$").expect("valid regex"));

static LINE_TS_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\[([0-9]+:[0-9]{1,2}(?:[.:][0-9]{1,3})?)\]").expect("valid regex"));

static WORD_TS_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"<([0-9]+:[0-9]{1,2}(?:[.:][0-9]{1,3})?)>").expect("valid regex"));

/// Parser for standard LRC and Enhanced LRC (`<mm:ss.xx>`) lyrics.
pub struct LrcParser;

impl LrcParser {
    /// Returns `true` if `raw` contains inline Enhanced LRC word timestamps like `<00:12.34>`.
    pub fn has_native_word_sync(raw: &str) -> bool {
        let cleaned = raw.trim_start_matches('\u{FEFF}');
        WORD_TS_RE.is_match(cleaned)
    }

    /// Parses a timestamp token such as `01:23.45`, `01:23.456`, or `01:23` into milliseconds.
    pub fn parse_timestamp_ms(token: &str) -> Option<u64> {
        let trimmed = token.trim();
        let (min_str, rest) = trimmed.split_once(':')?;
        if min_str.is_empty() || !min_str.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        let minutes: u64 = min_str.parse().ok()?;

        let (sec_str, frac_ms) = if let Some((s, frac)) = rest.split_once(['.', ':']) {
            if !frac.chars().all(|c| c.is_ascii_digit()) {
                return None;
            }
            let frac_prefix: String = frac.chars().take(3).collect();
            let ms = match frac_prefix.chars().count() {
                0 => 0,
                1 => frac_prefix.parse::<u64>().ok()? * 100,
                2 => frac_prefix.parse::<u64>().ok()? * 10,
                _ => frac_prefix.parse::<u64>().ok()?,
            };
            (s, ms)
        } else {
            (rest, 0)
        };

        if sec_str.is_empty() || !sec_str.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        let seconds: u64 = sec_str.parse().ok()?;
        Some(minutes * 60_000 + seconds * 1_000 + frac_ms)
    }

    /// Parses raw LRC text into chronologically sorted [`LyricsLine`] entries.
    pub fn parse(raw: &str, track_duration_ms: Option<u64>) -> Vec<LyricsLine> {
        let cleaned = raw.trim_start_matches('\u{FEFF}');
        let mut offset_ms: i64 = 0;

        #[derive(Debug)]
        struct RawEntry {
            start_ms: u64,
            raw_anchor_ms: u64,
            raw_occ_ms: u64,
            body: String,
        }

        let mut entries: Vec<RawEntry> = Vec::new();

        for raw_line in cleaned.lines() {
            let line = raw_line.trim();
            if line.is_empty() {
                continue;
            }

            if let Some(caps) = OFFSET_RE.captures(line) {
                if let Some(val) = caps.get(1).and_then(|m| m.as_str().parse::<i64>().ok()) {
                    offset_ms = val;
                }
                continue;
            }

            let mut timestamps: Vec<u64> = Vec::new();
            let mut cursor = 0;
            while let Some(mat) = LINE_TS_RE.find_at(line, cursor) {
                if !line[cursor..mat.start()].trim().is_empty() {
                    break;
                }
                if let Some(caps) = LINE_TS_RE.captures(&line[mat.start()..mat.end()]) {
                    if let Some(ts) = caps.get(1).and_then(|m| Self::parse_timestamp_ms(m.as_str()))
                    {
                        timestamps.push(ts);
                    }
                }
                cursor = mat.end();
            }

            if timestamps.is_empty() {
                continue;
            }

            let anchor_ms = timestamps[0];
            let body = line[cursor..].trim().to_string();
            for &occ_ms in &timestamps {
                entries.push(RawEntry {
                    start_ms: apply_offset(occ_ms, offset_ms),
                    raw_anchor_ms: anchor_ms,
                    raw_occ_ms: occ_ms,
                    body: body.clone(),
                });
            }
        }

        if entries.is_empty() {
            return Vec::new();
        }

        // Preserve relative order on identical timestamps, putting non-empty lines after blanks only if same ms.
        entries.sort_by_key(|e| (e.start_ms, e.body.is_empty()));

        let mut parsed: Vec<LyricsLine> = Vec::new();

        for i in 0..entries.len() {
            let entry = &entries[i];
            if entry.body.is_empty() {
                continue;
            }

            let next_ts = entries.get(i + 1).map(|next| next.start_ms);
            let rebase_delta = entry.raw_occ_ms as i64 - entry.raw_anchor_ms as i64;

            if WORD_TS_RE.is_match(&entry.body) {
                let (text, mut words, trailing_end_ms) =
                    parse_enhanced_body(&entry.body, entry.start_ms, rebase_delta, offset_ms);

                if text.is_empty() {
                    continue;
                }

                let default_end = compute_line_end_ms(entry.start_ms, next_ts, track_duration_ms);
                let line_end_ms = match trailing_end_ms {
                    Some(explicit_end) => {
                        let clamped = explicit_end.max(entry.start_ms);
                        next_ts.map_or(clamped, |next| clamped.min(next).max(entry.start_ms))
                    }
                    None => default_end,
                };

                if let Some(last) = words.last_mut() {
                    if trailing_end_ms.is_none() || last.end_ms < last.start_ms {
                        last.end_ms = line_end_ms.max(last.start_ms);
                    } else {
                        last.end_ms = last.end_ms.min(line_end_ms).max(last.start_ms);
                    }
                }

                parsed.push(LyricsLine {
                    start_ms: entry.start_ms,
                    end_ms: line_end_ms,
                    text,
                    words,
                    is_word_synced: true,
                });
            } else {
                let clean_text = normalize_inline_whitespace(&entry.body);
                if clean_text.is_empty() {
                    continue;
                }

                let line_end_ms = compute_line_end_ms(entry.start_ms, next_ts, track_duration_ms);
                let words = generate_weighted_word_timings(&clean_text, entry.start_ms, line_end_ms);

                parsed.push(LyricsLine {
                    start_ms: entry.start_ms,
                    end_ms: line_end_ms,
                    text: clean_text,
                    words,
                    is_word_synced: false,
                });
            }
        }

        parsed
    }

    /// Parses raw LRC text into a complete [`LyricsDocument`].
    pub fn parse_document(
        track_id: &str,
        raw: &str,
        source: &str,
        track_duration_ms: Option<u64>,
    ) -> LyricsDocument {
        let lines = Self::parse(raw, track_duration_ms);
        let has_native_word_sync = lines.iter().any(|l| l.is_word_synced);
        let plain_lyrics = if lines.is_empty() {
            None
        } else {
            Some(
                lines
                    .iter()
                    .map(|l| l.text.as_str())
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
        };
        LyricsDocument {
            track_id: track_id.to_string(),
            plain_lyrics,
            synced_lrc: Some(raw.to_string()),
            lines,
            source: source.to_string(),
            has_native_word_sync,
        }
    }
}

fn apply_offset(raw_ms: u64, offset_ms: i64) -> u64 {
    (raw_ms as i64 - offset_ms).max(0) as u64
}

fn compute_line_end_ms(
    start_ms: u64,
    next_ts: Option<u64>,
    track_duration_ms: Option<u64>,
) -> u64 {
    match next_ts {
        Some(next) => next.max(start_ms),
        None => track_duration_ms
            .unwrap_or_else(|| start_ms.saturating_add(4_000))
            .max(start_ms.saturating_add(500)),
    }
}

fn normalize_inline_whitespace(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn parse_enhanced_body(
    body: &str,
    line_start_ms: u64,
    rebase_delta: i64,
    offset_ms: i64,
) -> (String, Vec<LyricsWordSpan>, Option<u64>) {
    let mut segments: Vec<(u64, String)> = Vec::new();
    let mut current_ts = line_start_ms;
    let mut cursor = 0;
    let mut trailing_end_ms: Option<u64> = None;

    for caps in WORD_TS_RE.captures_iter(body) {
        let Some(full) = caps.get(0) else {
            continue;
        };
        let chunk = body[cursor..full.start()].trim();
        if !chunk.is_empty() {
            segments.push((current_ts, chunk.to_string()));
        }

        if let Some(ts_raw) = caps
            .get(1)
            .and_then(|m| LrcParser::parse_timestamp_ms(m.as_str()))
        {
            let rebased = (ts_raw as i64 + rebase_delta).max(0) as u64;
            current_ts = apply_offset(rebased, offset_ms).max(line_start_ms);
        }
        cursor = full.end();
    }

    let tail = body[cursor..].trim();
    if !tail.is_empty() {
        segments.push((current_ts, tail.to_string()));
    } else if !segments.is_empty() {
        trailing_end_ms = Some(current_ts);
    }

    let mut words: Vec<LyricsWordSpan> = Vec::new();
    let mut text_parts: Vec<String> = Vec::new();

    for idx in 0..segments.len() {
        let (seg_start, ref seg_text) = segments[idx];
        let seg_end = segments
            .get(idx + 1)
            .map(|(next_start, _)| (*next_start).max(seg_start))
            .or(trailing_end_ms.map(|e| e.max(seg_start)))
            .unwrap_or(seg_start);

        let tokens: Vec<&str> = seg_text.split_whitespace().collect();
        if tokens.is_empty() {
            continue;
        }

        for tok in &tokens {
            text_parts.push((*tok).to_string());
        }

        if tokens.len() == 1 {
            words.push(LyricsWordSpan {
                text: tokens[0].to_string(),
                start_ms: seg_start,
                end_ms: seg_end,
            });
        } else {
            let joined = tokens.join(" ");
            let mut spans = generate_weighted_word_timings(&joined, seg_start, seg_end);
            words.append(&mut spans);
        }
    }

    (text_parts.join(" "), words, trailing_end_ms)
}

/// Generates syllable- and punctuation-weighted word timing spans keeping `>= 40ms` per word.
pub fn generate_weighted_word_timings(
    text: &str,
    start_ms: u64,
    end_ms: u64,
) -> Vec<LyricsWordSpan> {
    let tokens: Vec<&str> = text.split_whitespace().collect();
    if tokens.is_empty() {
        return Vec::new();
    }

    let count = tokens.len();
    let weights: Vec<f64> = tokens.iter().map(|w| word_weight(w)).collect();
    let total_weight: f64 = weights.iter().sum::<f64>().max(f64::EPSILON);

    let min_total = (count as u64) * MIN_WORD_DURATION_MS;
    let total_duration = end_ms.saturating_sub(start_ms).max(min_total);
    let surplus = total_duration - min_total;

    let mut durations: Vec<u64> = Vec::with_capacity(count);
    let mut allocated: u64 = 0;

    for (idx, weight) in weights.iter().enumerate() {
        if idx + 1 == count {
            durations.push(total_duration - allocated);
        } else {
            let extra = ((surplus as f64) * (*weight / total_weight)).round() as u64;
            let capped_extra = extra.min(surplus.saturating_sub(allocated - (idx as u64) * MIN_WORD_DURATION_MS));
            let dur = MIN_WORD_DURATION_MS + capped_extra;
            allocated += dur;
            durations.push(dur);
        }
    }

    let mut spans = Vec::with_capacity(count);
    let mut cursor = start_ms;
    for (token, dur) in tokens.into_iter().zip(durations.into_iter()) {
        let next = cursor + dur;
        spans.push(LyricsWordSpan {
            text: token.to_string(),
            start_ms: cursor,
            end_ms: next,
        });
        cursor = next;
    }

    spans
}

fn word_weight(word: &str) -> f64 {
    let syllables = estimate_syllables(word) as f64;
    let alpha_len = word.chars().filter(|c| c.is_alphanumeric()).count() as f64;
    let punct_pause = match word.chars().last() {
        Some('.' | '!' | '?' | '…' | '—') => 0.9,
        Some(',' | ';' | ':') => 0.45,
        _ => 0.0,
    };

    (syllables * 1.0 + alpha_len * 0.14 + punct_pause).max(0.5)
}

fn estimate_syllables(word: &str) -> usize {
    let mut syllables = 0usize;
    let mut prev_vowel = false;
    let mut has_cjk = false;

    for ch in word.chars() {
        if is_cjk_ideograph(ch) {
            has_cjk = true;
            syllables += 1;
            prev_vowel = false;
            continue;
        }
        let lower = ch.to_ascii_lowercase();
        let is_vowel = matches!(lower, 'a' | 'e' | 'i' | 'o' | 'u' | 'y')
            || (!ch.is_ascii() && is_unicode_vowel(ch));
        if is_vowel {
            if !prev_vowel {
                syllables += 1;
            }
            prev_vowel = true;
        } else {
            prev_vowel = false;
        }
    }

    // Silent trailing 'e' heuristic for English words > 3 letters with multiple groups.
    if !has_cjk {
        let letters: String = word
            .chars()
            .filter(|c| c.is_ascii_alphabetic())
            .map(|c| c.to_ascii_lowercase())
            .collect();
        if syllables > 1 && letters.len() > 3 && letters.ends_with('e') && !letters.ends_with("le")
        {
            syllables -= 1;
        }
    }

    syllables.max(1)
}

fn is_cjk_ideograph(ch: char) -> bool {
    matches!(ch as u32, 0x4E00..=0x9FFF | 0x3040..=0x30FF | 0xAC00..=0xD7AF)
}

fn is_unicode_vowel(ch: char) -> bool {
    matches!(
        ch,
        'á' | 'à' | 'â' | 'ä' | 'ã' | 'å' | 'é' | 'è' | 'ê' | 'ë' | 'í' | 'ì' | 'î' | 'ï'
            | 'ó' | 'ò' | 'ô' | 'ö' | 'õ' | 'ú' | 'ù' | 'û' | 'ü' | 'ñ' | 'Á' | 'À' | 'Â'
            | 'Ä' | 'É' | 'È' | 'Ê' | 'Ë' | 'Í' | 'Î' | 'Ï' | 'Ó' | 'Ô' | 'Ö' | 'Ú' | 'Û'
            | 'Ü'
    )
}

/// Computes normalized `0.0..=1.0` fill progress for a word time interval at `position_ms`.
pub fn compute_word_fill_ms(start_ms: u64, end_ms: u64, position_ms: u64) -> f32 {
    if position_ms <= start_ms {
        return 0.0;
    }
    if position_ms >= end_ms || end_ms <= start_ms {
        return 1.0;
    }
    let elapsed = (position_ms - start_ms) as f32;
    let total = (end_ms - start_ms) as f32;
    (elapsed / total).clamp(0.0, 1.0)
}

/// Computes normalized `0.0..=1.0` fill progress for a word span at `position_ms`.
pub fn compute_word_fill_progress(word: &LyricsWordSpan, position_ms: u64) -> f32 {
    compute_word_fill_ms(word.start_ms, word.end_ms, position_ms)
}

/// Finds the active lyric line index for `position_ms` using binary search.
pub fn find_active_line_index(lines: &[LyricsLine], position_ms: u64) -> Option<usize> {
    if lines.is_empty() || position_ms < lines[0].start_ms {
        return None;
    }
    let idx = lines.partition_point(|line| line.start_ms <= position_ms);
    idx.checked_sub(1)
}

/// Computes the canonical sidecar `.lrc` path for an audio file path.
pub fn sidecar_lrc_path(audio_path: &Path) -> PathBuf {
    audio_path.with_extension("lrc")
}

/// Resolves an existing local `.lrc` sidecar file next to `audio_path`, if present.
pub fn resolve_local_lrc_path(audio_path: &Path) -> Option<PathBuf> {
    let lower = audio_path.with_extension("lrc");
    if lower.is_file() {
        return Some(lower);
    }
    let upper = audio_path.with_extension("LRC");
    if upper.is_file() {
        return Some(upper);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn parses_bom_offset_and_timestamp_variants() {
        let raw = "\u{FEFF}[ar:Artist]\n[offset:+500]\n[00:05.00]First\n[00:10.250]Second\n[00:15]Third\n";
        let lines = LrcParser::parse(raw, Some(20_000));
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0].text, "First");
        assert_eq!(lines[0].start_ms, 4_500);
        assert_eq!(lines[0].end_ms, 9_750);
        assert_eq!(lines[1].start_ms, 9_750);
        assert_eq!(lines[2].start_ms, 14_500);
        assert_eq!(lines[2].end_ms, 20_000);
    }

    #[test]
    fn negative_offset_delays_timestamps_and_clamps_zero() {
        let raw = "[offset:-500]\n[00:01.00]Delayed\n";
        let lines = LrcParser::parse(raw, None);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].start_ms, 1_500);

        let clamped = LrcParser::parse("[offset:+2000]\n[00:01.00]Early\n", None);
        assert_eq!(clamped[0].start_ms, 0);
    }

    #[test]
    fn expands_multi_timestamp_chorus_and_rebases_enhanced_words() {
        let raw = "[00:10.00][01:10.00]<00:10.00>We <00:10.50>shine <00:11.00>bright\n[00:20.00]Verse\n[01:20.00]Outro\n";
        let lines = LrcParser::parse(raw, Some(90_000));
        assert_eq!(lines.len(), 4);

        assert_eq!(lines[0].start_ms, 10_000);
        assert!(lines[0].is_word_synced);
        assert_eq!(lines[0].words.len(), 3);
        assert_eq!(lines[0].words[0].text, "We");
        assert_eq!(lines[0].words[0].start_ms, 10_000);
        assert_eq!(lines[0].words[1].start_ms, 10_500);
        assert_eq!(lines[0].words[2].start_ms, 11_000);
        assert_eq!(lines[0].words[2].end_ms, 20_000);

        // Rebased second occurrence at 01:10.00 (+60_000ms)
        assert_eq!(lines[2].start_ms, 70_000);
        assert!(lines[2].is_word_synced);
        assert_eq!(lines[2].words[0].start_ms, 70_000);
        assert_eq!(lines[2].words[1].start_ms, 70_500);
        assert_eq!(lines[2].words[2].start_ms, 71_000);
        assert_eq!(lines[2].words[2].end_ms, 80_000);
    }

    #[test]
    fn blank_timestamp_caps_previous_line_end_without_emitting_empty_line() {
        let raw = "[00:05.00]Sing here\n[00:10.00]\n[00:25.00]Next verse\n";
        let lines = LrcParser::parse(raw, Some(30_000));
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].start_ms, 5_000);
        assert_eq!(lines[0].end_ms, 10_000);
        assert_eq!(lines[1].start_ms, 25_000);
    }

    #[test]
    fn trailing_enhanced_timestamp_sets_end_ms() {
        let raw = "[00:05.00]<00:05.00>One <00:06.00>two <00:08.50>\n[00:20.00]Later\n";
        let lines = LrcParser::parse(raw, None);
        assert_eq!(lines[0].text, "One two");
        assert_eq!(lines[0].end_ms, 8_500);
        assert_eq!(lines[0].words[1].end_ms, 8_500);
    }

    #[test]
    fn weighted_word_timings_respect_syllables_punctuation_and_min_40ms() {
        let spans = generate_weighted_word_timings("I, extraordinary wait!", 1_000, 4_000);
        assert_eq!(spans.len(), 3);
        assert_eq!(spans[0].start_ms, 1_000);
        assert_eq!(spans[2].end_ms, 4_000);

        for span in &spans {
            assert!(
                span.end_ms - span.start_ms >= MIN_WORD_DURATION_MS,
                "word span too short: {span:?}"
            );
        }

        // "extraordinary" has far more syllables than "I,"
        let dur_ext = spans[1].end_ms - spans[1].start_ms;
        let dur_i = spans[0].end_ms - spans[0].start_ms;
        assert!(dur_ext > dur_i);

        // Punctuation pause weighting: "go!" gets more time than "go"
        let punct = generate_weighted_word_timings("go go!", 0, 1_000);
        assert!((punct[1].end_ms - punct[1].start_ms) > (punct[0].end_ms - punct[0].start_ms));

        // Tiny total line window still preserves >= 40ms per word
        let tiny = generate_weighted_word_timings("one two three", 100, 130);
        assert_eq!(tiny.len(), 3);
        for span in &tiny {
            assert!(span.end_ms - span.start_ms >= MIN_WORD_DURATION_MS);
        }
    }

    #[test]
    fn word_fill_and_active_line_lookup() {
        let word = LyricsWordSpan {
            text: "glow".to_string(),
            start_ms: 1_000,
            end_ms: 2_000,
        };
        assert_eq!(compute_word_fill_progress(&word, 500), 0.0);
        assert!((compute_word_fill_progress(&word, 1_250) - 0.25).abs() < 1e-6);
        assert_eq!(compute_word_fill_progress(&word, 2_500), 1.0);

        let lines = LrcParser::parse("[00:05.00]A\n[00:10.00]B\n[00:20.00]C\n", Some(30_000));
        assert_eq!(find_active_line_index(&lines, 4_999), None);
        assert_eq!(find_active_line_index(&lines, 5_000), Some(0));
        assert_eq!(find_active_line_index(&lines, 15_000), Some(1));
        assert_eq!(find_active_line_index(&lines, 25_000), Some(2));
    }

    #[test]
    fn resolves_local_lrc_sidecar_when_present() {
        let dir = std::env::temp_dir().join(format!("opentunes_lrc_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let audio = dir.join("001 - Song - Artist.mp3");
        std::fs::write(&audio, b"audio").unwrap();

        assert_eq!(resolve_local_lrc_path(&audio), None);

        let lrc = sidecar_lrc_path(&audio);
        std::fs::write(&lrc, "[00:01.00]Hi\n").unwrap();
        assert_eq!(resolve_local_lrc_path(&audio), Some(lrc));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unicode_digits_never_panic_and_are_rejected_cleanly() {
        assert_eq!(LrcParser::parse_timestamp_ms("01:23.１２３"), None);
        assert_eq!(LrcParser::parse_timestamp_ms("01:23.٢٣٤"), None);
        assert_eq!(LrcParser::parse_timestamp_ms("01:23.३"), None);
        assert_eq!(LrcParser::parse_timestamp_ms("01:23.1234"), Some(83_123));

        let raw = "[00:01.１２３]Ignored Unicode\n[00:02.٢٣]Ignored Arabic\n[00:03.45]<00:03.１>Ascii\n";
        let lines = LrcParser::parse(raw, Some(10_000));
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].start_ms, 3_450);
        assert!(!lines[0].is_word_synced);
        assert_eq!(lines[0].text, "<00:03.１>Ascii");
        assert!(!LrcParser::has_native_word_sync("[00:03.45]<00:03.１>Ascii"));
    }
}
