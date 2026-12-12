//! Pure-Rust fuzzy track candidate scorer and ranker (`0.0..=100.0`).

use once_cell::sync::Lazy;
use opentunes_model::TrackMetadata;
use regex::Regex;
use std::collections::{BTreeSet, HashSet};

static NOISE_PARENS_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)[\(\[](official\s*(audio|video|music\s*video|lyric\s*video|hd|4k)?|lyrics|audio)[\)\]]")
        .expect("valid regex")
});

const SEVERE_PENALTIES: &[&str] = &["cover", "karaoke", "reaction", "1 hour", "10 hours"];
const MODERATE_PENALTIES: &[&str] = &[
    "live",
    "concert",
    "slowed",
    "reverb",
    "8d audio",
    "extended mix",
    "tribute",
    "instrumental",
];

/// Candidate item evaluated against a target `TrackMetadata`.
#[derive(Debug, Clone, PartialEq)]
pub struct MatchCandidate {
    pub track: TrackMetadata,
    pub channel_name: String,
}

impl MatchCandidate {
    pub fn from_track(track: TrackMetadata) -> Self {
        let channel_name = track.primary_artist().to_string();
        Self {
            track,
            channel_name,
        }
    }
}

fn tokenize(raw: &str) -> BTreeSet<String> {
    raw.to_ascii_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|tok| !tok.is_empty())
        .map(str::to_string)
        .collect()
}

fn levenshtein_distance(a: &[char], b: &[char]) -> usize {
    if a.is_empty() {
        return b.len();
    }
    if b.is_empty() {
        return a.len();
    }

    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut curr = vec![0usize; b.len() + 1];

    for (i, &ca) in a.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            curr[j + 1] = (curr[j] + 1).min(prev[j + 1] + 1).min(prev[j] + cost);
        }
        prev.copy_from_slice(&curr);
    }

    prev[b.len()]
}

fn string_ratio(a: &str, b: &str) -> f64 {
    if a.is_empty() && b.is_empty() {
        return 100.0;
    }
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let ac: Vec<char> = a.chars().collect();
    let bc: Vec<char> = b.chars().collect();
    let dist = levenshtein_distance(&ac, &bc);
    let max_len = ac.len().max(bc.len()) as f64;
    ((1.0 - (dist as f64 / max_len)) * 100.0).clamp(0.0, 100.0)
}

fn token_set_ratio(a: &str, b: &str) -> f64 {
    let set_a = tokenize(a);
    let set_b = tokenize(b);
    if set_a.is_empty() || set_b.is_empty() {
        return 0.0;
    }

    let inter: Vec<&str> = set_a.intersection(&set_b).map(String::as_str).collect();
    let diff_a: Vec<&str> = set_a.difference(&set_b).map(String::as_str).collect();
    let diff_b: Vec<&str> = set_b.difference(&set_a).map(String::as_str).collect();

    let inter_s = inter.join(" ");
    let a_s = [inter.as_slice(), diff_a.as_slice()].concat().join(" ");
    let b_s = [inter.as_slice(), diff_b.as_slice()].concat().join(" ");

    if inter.is_empty() {
        return string_ratio(&a_s, &b_s);
    }

    string_ratio(&inter_s, &a_s)
        .max(string_ratio(&inter_s, &b_s))
        .max(string_ratio(&a_s, &b_s))
}

fn partial_ratio(needle: &str, haystack: &str) -> f64 {
    let a = needle.trim().to_ascii_lowercase();
    let b = haystack.trim().to_ascii_lowercase();
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let (shorter, longer) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    if longer.contains(&shorter) {
        return 100.0;
    }

    let short_chars: Vec<char> = shorter.chars().collect();
    let long_chars: Vec<char> = longer.chars().collect();
    let win = short_chars.len();
    if win == 0 || long_chars.len() < win {
        return string_ratio(&shorter, &longer);
    }

    let mut best = 0.0_f64;
    for start in 0..=long_chars.len() - win {
        let slice = &long_chars[start..start + win];
        let dist = levenshtein_distance(&short_chars, slice);
        let ratio = (1.0 - (dist as f64 / win as f64)) * 100.0;
        if ratio > best {
            best = ratio;
        }
    }
    best.clamp(0.0, 100.0)
}

fn contains_phrase(haystack: &str, phrase: &str) -> bool {
    let bytes = haystack.as_bytes();
    let p_bytes = phrase.as_bytes();
    if p_bytes.is_empty() || p_bytes.len() > bytes.len() {
        return false;
    }

    let mut offset = 0;
    while let Some(found) = haystack[offset..].find(phrase) {
        let start = offset + found;
        let end = start + phrase.len();
        let left_ok = start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
        let right_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
        offset = start + 1;
    }
    false
}

/// Filters multi-hour mixes/compilations from Quick Picks & single-track suggestions.
pub fn is_mix_or_compilation_track(track: &TrackMetadata) -> bool {
    if track.duration_seconds > 720.0 {
        return true;
    }
    let lower = track.title.to_ascii_lowercase();
    const MIX_MARKERS: &[&str] = &[
        "megamix",
        "nonstop",
        "non-stop",
        "dj mix",
        "2hr",
        "1hr",
        "1 hour",
        "2 hour",
        "jukebox",
        "juke-box",
        "medley",
        "top hits 202",
        "top 100",
        "best selling chart",
        "album complet",
        "full mix",
    ];
    MIX_MARKERS.iter().any(|m| lower.contains(m))
}

fn normalize_censored_tokens(s: &str) -> String {
    s.replace("f*ck", "fuck")
        .replace("f**k", "fuck")
        .replace("f***", "fuck")
        .replace("sh*t", "shit")
        .replace("s**t", "shit")
        .replace("b*tch", "bitch")
        .replace("b**ch", "bitch")
        .replace("a**", "ass")
        .replace("n***a", "nigga")
        .replace("fck", "fuck")
}

/// Builds prioritized multi-tier search queries matching Android `AudioMatcher` behavior.
pub fn build_search_queries(track: &TrackMetadata) -> Vec<String> {
    let clean_title = NOISE_PARENS_RE
        .replace_all(track.title.trim(), "")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let clean_title = if clean_title.is_empty() {
        track.title.trim().to_string()
    } else {
        clean_title
    };
    let primary = track.primary_artist().trim();
    let artist_query = if primary.eq_ignore_ascii_case(&clean_title) && track.artists.len() > 1 {
        format!("{} {}", primary, track.artists[1].trim())
    } else {
        primary.to_string()
    };

    let raw_queries = if artist_query.is_empty()
        || artist_query.eq_ignore_ascii_case("Unknown Artist")
    {
        vec![
            format!("{clean_title} Official Audio"),
            clean_title.clone(),
            track.title.trim().to_string(),
        ]
    } else if artist_query.eq_ignore_ascii_case(&clean_title) {
        vec![
            format!("{clean_title} Official Audio"),
            format!("{clean_title} audio"),
            clean_title.clone(),
        ]
    } else {
        vec![
            format!("{artist_query} - {clean_title} Official Audio"),
            format!("{artist_query} {clean_title} audio"),
            format!("{clean_title} {artist_query}"),
            format!("{} {}", track.title.trim(), artist_query),
            format!("{artist_query} - {}", track.title.trim()),
            clean_title.clone(),
        ]
    };

    let mut out = Vec::with_capacity(raw_queries.len());
    let mut seen = HashSet::new();
    for q in raw_queries {
        let norm = q.split_whitespace().collect::<Vec<_>>().join(" ");
        if !norm.is_empty() && seen.insert(norm.to_ascii_lowercase()) {
            out.push(norm);
        }
    }
    out
}

/// Scores and ranks audio candidates without external fuzzy-matching dependencies.
pub struct AudioMatcher;

impl AudioMatcher {
    /// Scores a candidate against `target` on a normalized `0.0..=100.0` scale.
    pub fn score_candidate(target: &TrackMetadata, candidate: &MatchCandidate) -> f64 {
        let cand_title = normalize_censored_tokens(&candidate.track.title.to_ascii_lowercase());
        let cand_channel = normalize_censored_tokens(&candidate.channel_name.to_ascii_lowercase());
        let cand_duration = candidate.track.duration_seconds;

        let target_title = normalize_censored_tokens(&target.title.to_ascii_lowercase());
        let target_artist = normalize_censored_tokens(&target.primary_artist().to_ascii_lowercase());
        let target_duration = target.duration_seconds;

        let mut score = 0.0_f64;

        let cleaned_cand_title = NOISE_PARENS_RE.replace_all(&cand_title, "").trim().to_string();
        let title_ratio = token_set_ratio(&target_title, &cleaned_cand_title);
        score += (title_ratio / 100.0) * 45.0;

        let artist_in_channel = partial_ratio(&target_artist, &cand_channel) >= 70.0
            || partial_ratio(&target_artist, &candidate.track.primary_artist().to_ascii_lowercase())
                >= 70.0;
        let artist_in_title = partial_ratio(&target_artist, &cand_title) >= 70.0;
        if artist_in_channel || artist_in_title {
            score += 25.0;
        } else {
            for extra in target.artists.iter().skip(1) {
                let extra_l = normalize_censored_tokens(&extra.to_ascii_lowercase());
                if partial_ratio(&extra_l, &cand_title) >= 70.0
                    || partial_ratio(&extra_l, &cand_channel) >= 70.0
                {
                    score += 15.0;
                    break;
                }
            }
        }

        if target_duration > 0.0 && cand_duration > 0.0 {
            let diff = (target_duration - cand_duration).abs();
            if diff <= 4.0 {
                score += 20.0;
            } else if diff <= 8.0 {
                score += 15.0;
            } else if diff <= 15.0 {
                score += 5.0;
            } else if diff <= 30.0 {
                score -= 15.0;
            } else {
                score -= 40.0;
            }
        } else {
            score += 10.0;
        }

        if cand_channel.ends_with("- topic") {
            score += 10.0;
        } else if cand_title.contains("official audio")
            || cand_title.contains("official lyric video")
            || cand_title.contains("official music video")
        {
            score += 6.0;
        }

        for kw in SEVERE_PENALTIES {
            let in_cand = contains_phrase(&cand_title, kw) || contains_phrase(&cand_channel, kw);
            if in_cand && !contains_phrase(&target_title, kw) {
                score -= 40.0;
            }
        }
        for kw in MODERATE_PENALTIES {
            let in_cand = contains_phrase(&cand_title, kw) || contains_phrase(&cand_channel, kw);
            if in_cand && !contains_phrase(&target_title, kw) {
                score -= 20.0;
            }
        }

        score.clamp(0.0, 100.0)
    }

    /// Ranks candidates descending by score, filtering out any `exclude_ids`.
    pub fn rank_candidates(
        target: &TrackMetadata,
        candidates: Vec<MatchCandidate>,
        exclude_ids: &HashSet<String>,
    ) -> Vec<(MatchCandidate, f64)> {
        let mut ranked: Vec<(MatchCandidate, f64)> = candidates
            .into_iter()
            .filter(|c| !exclude_ids.contains(&c.track.id))
            .map(|c| {
                let score = Self::score_candidate(target, &c);
                (c, score)
            })
            .collect();

        ranked.sort_by(|a, b| b.1.total_cmp(&a.1));
        ranked
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(id: &str, title: &str, artists: &[&str], duration_seconds: f64) -> TrackMetadata {
        TrackMetadata {
            id: id.into(),
            title: title.into(),
            artists: artists.iter().map(|s| (*s).to_string()).collect(),
            album: "Unknown Album".into(),
            album_artist: String::new(),
            duration_seconds,
            track_number: 1,
            total_tracks: 1,
            disc_number: 1,
            release_year: None,
            isrc: None,
            genre: None,
            cover_url: None,
            lyrics: None,
            source_url: None,
            source_id: Some(id.into()),
            source_provider: "open-catalog".into(),
            stream_id: Some(id.into()),
            local_path: None,
            lrc_path: None,
        }
    }

    #[test]
    fn favors_official_topic_exact_match_over_cover_and_duration_mismatch() {
        let target = track("target", "Midnight City", &["M83"], 243.0);

        let official = MatchCandidate {
            track: track("1", "Midnight City (Official Audio)", &["M83"], 244.0),
            channel_name: "M83 - Topic".into(),
        };
        let cover = MatchCandidate {
            track: track("2", "Midnight City (Acoustic Cover)", &["Random Guy"], 240.0),
            channel_name: "Random Guy Covers".into(),
        };
        let slowed = MatchCandidate {
            track: track("3", "Midnight City (Slowed + Reverb)", &["M83"], 295.0),
            channel_name: "Edit Channel".into(),
        };

        let s_official = AudioMatcher::score_candidate(&target, &official);
        let s_cover = AudioMatcher::score_candidate(&target, &cover);
        let s_slowed = AudioMatcher::score_candidate(&target, &slowed);

        assert!(s_official >= 90.0, "expected official >= 90, got {s_official}");
        assert!(s_official <= 100.0);
        assert!(s_cover < 45.0, "expected cover < 45, got {s_cover}");
        assert!(s_slowed < 40.0, "expected slowed+mismatch < 40, got {s_slowed}");

        let excluded: HashSet<String> = ["2".to_string()].into_iter().collect();
        let ranked =
            AudioMatcher::rank_candidates(&target, vec![slowed, cover, official], &excluded);
        assert_eq!(ranked.len(), 2);
        assert_eq!(ranked[0].0.track.id, "1");
    }

    #[test]
    fn preserves_keyword_when_target_title_contains_it() {
        let target = track("t", "Alive (Live at Wembley)", &["Band"], 200.0);
        let live_match = MatchCandidate {
            track: track("1", "Alive (Live at Wembley)", &["Band"], 201.0),
            channel_name: "Band - Topic".into(),
        };
        let score = AudioMatcher::score_candidate(&target, &live_match);
        assert!(
            score >= 90.0,
            "expected >= 90 when live is in target title, got {score}"
        );
    }
}
