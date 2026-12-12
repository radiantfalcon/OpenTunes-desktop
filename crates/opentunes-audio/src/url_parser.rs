//! Declarative external media URL parser supporting both major catalog platforms,
//! open catalog URLs, and configured URL rules.

use crate::endpoints;
use opentunes_model::{ExternalUrlParser, ParsedExternalUrl};
use regex::Regex;
use serde::{Deserialize, Serialize};
use url::Url;

/// Entity type matched by a declarative URL rule.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum UrlEntityKind {
    Track,
    Playlist,
    Album,
    Artist,
}

/// Declarative rule matching an external media URL host and path regex.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UrlPatternRule {
    pub provider_id: String,
    pub entity_kind: UrlEntityKind,
    pub host_suffixes: Vec<String>,
    pub path_regex: String,
}

#[derive(Debug, Clone)]
struct CompiledRule {
    provider_id: String,
    entity_kind: UrlEntityKind,
    host_suffixes: Vec<String>,
    regex: Regex,
}

/// Default clean-room `ExternalUrlParser` recognizing Provider A, Provider B, open catalog URLs,
/// and declarative rules.
#[derive(Debug, Clone)]
pub struct DefaultExternalUrlParser {
    rules: Vec<CompiledRule>,
}

impl Default for DefaultExternalUrlParser {
    fn default() -> Self {
        Self::new(Vec::new())
    }
}

impl DefaultExternalUrlParser {
    pub fn new(custom_rules: Vec<UrlPatternRule>) -> Self {
        let mut parser = Self { rules: Vec::new() };
        parser.add_rules(custom_rules);
        parser
    }

    pub fn add_rules(&mut self, rules: Vec<UrlPatternRule>) {
        for rule in rules {
            if let Ok(regex) = Regex::new(&rule.path_regex) {
                self.rules.push(CompiledRule {
                    provider_id: rule.provider_id,
                    entity_kind: rule.entity_kind,
                    host_suffixes: rule
                        .host_suffixes
                        .into_iter()
                        .map(|h| h.trim().to_ascii_lowercase())
                        .filter(|h| !h.is_empty())
                        .collect(),
                    regex,
                });
            }
        }
    }

    /// Extracts canonical video ID from Provider A track/watch/short/embed URLs.
    pub fn parse_catalog_a_track_id(input: &str) -> Option<String> {
        let trimmed = input.trim();
        let parsed = Url::parse(trimmed).ok()?;
        let host = parsed.host_str()?.to_ascii_lowercase();
        if !endpoints::is_catalog_a_host(&host) {
            return None;
        }

        let segments: Vec<&str> = parsed.path_segments()?.filter(|s| !s.is_empty()).collect();
        if host == endpoints::host_a_short() {
            if let Some(first) = segments.first() {
                let id = first.split('?').next().unwrap_or(first);
                if is_valid_id_11(id) {
                    return Some(id.to_string());
                }
            }
        }

        if segments.len() >= 2
            && matches!(segments[0], "shorts" | "embed" | "live")
            && is_valid_id_11(segments[1])
        {
            return Some(segments[1].to_string());
        }

        for (k, v) in parsed.query_pairs() {
            if k == "v" && is_valid_id_11(&v) {
                return Some(v.into_owned());
            }
        }

        None
    }

    /// Extracts playlist/album/browse ID from Provider A playlist or album links.
    pub fn parse_catalog_a_list_id(input: &str) -> Option<(UrlEntityKind, String)> {
        let trimmed = input.trim();
        let parsed = Url::parse(trimmed).ok()?;
        let host = parsed.host_str()?.to_ascii_lowercase();
        if !endpoints::is_catalog_a_host(&host) {
            return None;
        }

        for (k, v) in parsed.query_pairs() {
            if k == "list" && !v.trim().is_empty() {
                let list_id = v.trim().to_string();
                let kind = if list_id.starts_with("OLAK5uy_") || list_id.starts_with("MPREb_") {
                    UrlEntityKind::Album
                } else {
                    UrlEntityKind::Playlist
                };
                return Some((kind, list_id));
            }
        }

        let segments: Vec<&str> = parsed.path_segments()?.filter(|s| !s.is_empty()).collect();
        if segments.len() >= 2 && segments[0] == "browse" {
            let browse_id = segments[1].trim().to_string();
            if !browse_id.is_empty() {
                let kind = if browse_id.starts_with("MPREb_") {
                    UrlEntityKind::Album
                } else {
                    UrlEntityKind::Playlist
                };
                return Some((kind, browse_id));
            }
        }

        None
    }

    /// Extracts `(kind, entity_id)` for Provider B web URLs and compact URI syntax.
    pub fn parse_catalog_b_entity(input: &str) -> Option<(UrlEntityKind, String)> {
        let trimmed = input.trim();
        if endpoints::is_catalog_b_scheme_uri(trimmed) {
            let parts: Vec<&str> = trimmed.split(':').collect();
            if parts.len() >= 3 {
                let kind = match parts[1].to_ascii_lowercase().as_str() {
                    "track" => UrlEntityKind::Track,
                    "playlist" => UrlEntityKind::Playlist,
                    "album" => UrlEntityKind::Album,
                    "artist" => UrlEntityKind::Artist,
                    _ => return None,
                };
                let id = parts[2].trim();
                if !id.is_empty() {
                    return Some((kind, id.to_string()));
                }
            }
            return None;
        }

        let parsed = Url::parse(trimmed).ok()?;
        let host = parsed.host_str()?.to_ascii_lowercase();
        if !endpoints::is_catalog_b_host(&host) {
            return None;
        }

        let mut segments: Vec<&str> = parsed.path_segments()?.filter(|s| !s.is_empty()).collect();
        if segments
            .first()
            .is_some_and(|s| s.starts_with("intl-"))
        {
            segments.remove(0);
        }

        if segments.first().copied() == Some("embed") {
            segments.remove(0);
        }

        if segments.len() >= 2 {
            let kind = match segments[0].to_ascii_lowercase().as_str() {
                "track" => UrlEntityKind::Track,
                "playlist" => UrlEntityKind::Playlist,
                "album" => UrlEntityKind::Album,
                "artist" => UrlEntityKind::Artist,
                _ => return None,
            };
            let id = segments[1].split('?').next().unwrap_or(segments[1]).trim();
            if !id.is_empty() {
                return Some((kind, id.to_string()));
            }
        }

        None
    }
}

fn is_valid_id_11(id: &str) -> bool {
    id.len() == 11
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn host_matches(host: &str, suffix: &str) -> bool {
    let host_l = host.to_ascii_lowercase();
    let suffix_l = suffix.trim_start_matches('.').to_ascii_lowercase();
    host_l == suffix_l || host_l.ends_with(&format!(".{suffix_l}"))
}

fn build_parsed(
    kind: UrlEntityKind,
    provider_id: String,
    entity_id: String,
    original_url: String,
) -> ParsedExternalUrl {
    match kind {
        UrlEntityKind::Track => ParsedExternalUrl::Track {
            provider_id,
            entity_id,
            original_url,
        },
        UrlEntityKind::Playlist => ParsedExternalUrl::Playlist {
            provider_id,
            entity_id,
            original_url,
        },
        UrlEntityKind::Album => ParsedExternalUrl::Album {
            provider_id,
            entity_id,
            original_url,
        },
        UrlEntityKind::Artist => ParsedExternalUrl::Artist {
            provider_id,
            entity_id,
            original_url,
        },
    }
}

fn parse_catalog_a_url(original: &str) -> Option<ParsedExternalUrl> {
    if let Some((kind, list_id)) = DefaultExternalUrlParser::parse_catalog_a_list_id(original) {
        return Some(build_parsed(
            kind,
            endpoints::PROVIDER_A_ID.to_string(),
            list_id,
            original.to_string(),
        ));
    }
    if let Some(track_id) = DefaultExternalUrlParser::parse_catalog_a_track_id(original) {
        return Some(build_parsed(
            UrlEntityKind::Track,
            endpoints::PROVIDER_A_ID.to_string(),
            track_id,
            original.to_string(),
        ));
    }
    None
}

fn parse_catalog_b_url(original: &str) -> Option<ParsedExternalUrl> {
    let (kind, entity_id) = DefaultExternalUrlParser::parse_catalog_b_entity(original)?;
    Some(build_parsed(
        kind,
        endpoints::PROVIDER_B_ID.to_string(),
        entity_id,
        original.to_string(),
    ))
}

fn parse_open_catalog_url(parsed: &Url, original: &str) -> Option<ParsedExternalUrl> {
    let host = parsed.host_str()?.to_ascii_lowercase();
    if !host_matches(&host, "audius.co") {
        return None;
    }

    let segments: Vec<&str> = parsed
        .path_segments()?
        .filter(|s| !s.is_empty())
        .collect();
    if segments.is_empty() {
        return None;
    }

    if host.starts_with("api.") || segments[0] == "v1" {
        let rest = if segments[0] == "v1" {
            &segments[1..]
        } else {
            &segments[..]
        };
        if rest.len() >= 2 {
            let entity_id = rest[1].to_string();
            return match rest[0] {
                "tracks" => Some(ParsedExternalUrl::Track {
                    provider_id: "open-catalog".into(),
                    entity_id,
                    original_url: original.to_string(),
                }),
                "playlists" => Some(ParsedExternalUrl::Playlist {
                    provider_id: "open-catalog".into(),
                    entity_id,
                    original_url: original.to_string(),
                }),
                "users" => Some(ParsedExternalUrl::Artist {
                    provider_id: "open-catalog".into(),
                    entity_id,
                    original_url: original.to_string(),
                }),
                _ => None,
            };
        }
        return None;
    }

    if segments.len() >= 3 {
        let kind_seg = segments[1].to_ascii_lowercase();
        if kind_seg == "playlist" {
            return Some(ParsedExternalUrl::Playlist {
                provider_id: "open-catalog".into(),
                entity_id: format!("{}/playlist/{}", segments[0], segments[2]),
                original_url: original.to_string(),
            });
        }
        if kind_seg == "album" {
            return Some(ParsedExternalUrl::Album {
                provider_id: "open-catalog".into(),
                entity_id: format!("{}/album/{}", segments[0], segments[2]),
                original_url: original.to_string(),
            });
        }
    }

    if segments.len() == 2 {
        let reserved = [
            "tracks",
            "playlists",
            "albums",
            "reposts",
            "followers",
            "following",
        ];
        if !reserved.contains(&segments[1].to_ascii_lowercase().as_str()) {
            return Some(ParsedExternalUrl::Track {
                provider_id: "open-catalog".into(),
                entity_id: format!("{}/{}", segments[0], segments[1]),
                original_url: original.to_string(),
            });
        }
    }

    if segments.len() == 1 {
        return Some(ParsedExternalUrl::Artist {
            provider_id: "open-catalog".into(),
            entity_id: segments[0].to_string(),
            original_url: original.to_string(),
        });
    }

    None
}

impl ExternalUrlParser for DefaultExternalUrlParser {
    fn parse_url(&self, input: &str) -> Option<ParsedExternalUrl> {
        let trimmed = input.trim();

        if let Some(parsed_b) = parse_catalog_b_url(trimmed) {
            return Some(parsed_b);
        }

        let parsed = Url::parse(trimmed).ok()?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return None;
        }

        let host = parsed.host_str()?;
        let path = parsed.path();

        for rule in &self.rules {
            if !rule.host_suffixes.iter().any(|s| host_matches(host, s)) {
                continue;
            }
            if let Some(caps) = rule.regex.captures(path) {
                let entity_id = caps
                    .name("id")
                    .or_else(|| caps.get(1))
                    .or_else(|| caps.get(0))
                    .map(|m| m.as_str().to_string())?;
                return Some(build_parsed(
                    rule.entity_kind,
                    rule.provider_id.clone(),
                    entity_id,
                    trimmed.to_string(),
                ));
            }
        }

        if let Some(parsed_a) = parse_catalog_a_url(trimmed) {
            return Some(parsed_a);
        }

        parse_open_catalog_url(&parsed, trimmed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_open_catalog_track_and_playlist_urls() {
        let parser = DefaultExternalUrlParser::default();

        assert_eq!(
            parser.parse_url("https://audius.co/artistname/playlist/chill-vibes"),
            Some(ParsedExternalUrl::Playlist {
                provider_id: "open-catalog".into(),
                entity_id: "artistname/playlist/chill-vibes".into(),
                original_url: "https://audius.co/artistname/playlist/chill-vibes".into(),
            })
        );

        assert_eq!(
            parser.parse_url("https://audius.co/artistname/album/night-drive"),
            Some(ParsedExternalUrl::Album {
                provider_id: "open-catalog".into(),
                entity_id: "artistname/album/night-drive".into(),
                original_url: "https://audius.co/artistname/album/night-drive".into(),
            })
        );

        assert_eq!(
            parser.parse_url("https://api.audius.co/v1/tracks/abc123"),
            Some(ParsedExternalUrl::Track {
                provider_id: "open-catalog".into(),
                entity_id: "abc123".into(),
                original_url: "https://api.audius.co/v1/tracks/abc123".into(),
            })
        );

        assert_eq!(
            parser.parse_url("https://audius.co/artistname/midnight-track"),
            Some(ParsedExternalUrl::Track {
                provider_id: "open-catalog".into(),
                entity_id: "artistname/midnight-track".into(),
                original_url: "https://audius.co/artistname/midnight-track".into(),
            })
        );
    }

    #[test]
    fn parses_catalog_a_and_b_links_in_clean_room_fashion() {
        let parser = DefaultExternalUrlParser::default();

        let pl_url = format!(
            "https://{}/playlist?list=PL1234567890ABC",
            endpoints::host_a_music()
        );
        assert_eq!(
            parser.parse_url(&pl_url),
            Some(ParsedExternalUrl::Playlist {
                provider_id: endpoints::PROVIDER_A_ID.into(),
                entity_id: "PL1234567890ABC".into(),
                original_url: pl_url,
            })
        );

        let short_url = format!("https://{}/dQw4w9WgXcQ", endpoints::host_a_short());
        assert_eq!(
            parser.parse_url(&short_url),
            Some(ParsedExternalUrl::Track {
                provider_id: endpoints::PROVIDER_A_ID.into(),
                entity_id: "dQw4w9WgXcQ".into(),
                original_url: short_url,
            })
        );

        let b_pl = format!(
            "https://{}/playlist/37i9dQZF1DXcBWIGoYBM5M?si=test",
            endpoints::host_b_open()
        );
        assert_eq!(
            parser.parse_url(&b_pl),
            Some(ParsedExternalUrl::Playlist {
                provider_id: endpoints::PROVIDER_B_ID.into(),
                entity_id: "37i9dQZF1DXcBWIGoYBM5M".into(),
                original_url: b_pl,
            })
        );

        let b_uri = format!("{}:track:4uLU6hMCjMI75M1A2tKUQC", endpoints::token_b_lower());
        assert_eq!(
            parser.parse_url(&b_uri),
            Some(ParsedExternalUrl::Track {
                provider_id: endpoints::PROVIDER_B_ID.into(),
                entity_id: "4uLU6hMCjMI75M1A2tKUQC".into(),
                original_url: b_uri,
            })
        );
    }

    #[test]
    fn parses_declarative_custom_provider_rules() {
        let parser = DefaultExternalUrlParser::new(vec![
            UrlPatternRule {
                provider_id: "custom-http".into(),
                entity_kind: UrlEntityKind::Playlist,
                host_suffixes: vec!["media.example.org".into()],
                path_regex: r"^/lists/([A-Za-z0-9_-]+)".into(),
            },
            UrlPatternRule {
                provider_id: "custom-http".into(),
                entity_kind: UrlEntityKind::Track,
                host_suffixes: vec!["media.example.org".into()],
                path_regex: r"^/tracks/([A-Za-z0-9_-]+)".into(),
            },
        ]);

        assert_eq!(
            parser.parse_url("https://sub.media.example.org/lists/pl-99?ref=share"),
            Some(ParsedExternalUrl::Playlist {
                provider_id: "custom-http".into(),
                entity_id: "pl-99".into(),
                original_url: "https://sub.media.example.org/lists/pl-99?ref=share".into(),
            })
        );
        assert!(parser.is_media_url("https://media.example.org/tracks/tr-42"));
        assert!(!parser.is_media_url("https://unrelated.example.com/watch"));
    }
}
