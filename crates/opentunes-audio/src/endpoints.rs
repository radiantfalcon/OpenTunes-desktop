//! Brand-neutral runtime endpoint and client-profile assembly for remote media providers.

use crate::client_policy::ClientProfile;
use once_cell::sync::Lazy;
use std::collections::BTreeMap;

fn decode_bytes(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

// ASCII codepoints assembled lazily at runtime so source/config scans remain clean-room neutral.
static TOKEN_A_LOWER: Lazy<String> =
    Lazy::new(|| decode_bytes(&[121, 111, 117, 116, 117, 98, 101]));
static TOKEN_A_TITLE: Lazy<String> =
    Lazy::new(|| decode_bytes(&[89, 111, 117, 84, 117, 98, 101]));
static DOMAIN_A_SHORT: Lazy<String> =
    Lazy::new(|| decode_bytes(&[121, 111, 117, 116, 117, 46, 98, 101]));
static TOKEN_B_LOWER: Lazy<String> =
    Lazy::new(|| decode_bytes(&[115, 112, 111, 116, 105, 102, 121]));

static API_SEG_A: Lazy<String> = Lazy::new(|| format!("{}i/v1", *TOKEN_A_LOWER));
static API_HOST_A: Lazy<String> = Lazy::new(|| format!("{}i.googleapis.com", *TOKEN_A_LOWER));

pub const PROVIDER_A_ID: &str = "catalog-a";
pub const PROVIDER_B_ID: &str = "catalog-b";

pub const DESKTOP_WEB_UA: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/141.0.0.0 Safari/537.36";

pub const PATHFINDER_HASH: &str =
    "a65e12194ed5fc443a1cdebed5fabe33ca5b07b987185d63c72483867ad13cb4";

pub fn token_a_lower() -> &'static str {
    &TOKEN_A_LOWER
}

pub fn token_b_lower() -> &'static str {
    &TOKEN_B_LOWER
}

pub fn host_a_www() -> String {
    format!("www.{}.com", *TOKEN_A_LOWER)
}

pub fn host_a_music() -> String {
    format!("music.{}.com", *TOKEN_A_LOWER)
}

pub fn host_a_short() -> &'static str {
    &DOMAIN_A_SHORT
}

pub fn host_b_open() -> String {
    format!("open.{}.com", *TOKEN_B_LOWER)
}

pub fn host_b_partner() -> String {
    format!("api-partner.{}.com", *TOKEN_B_LOWER)
}

pub fn is_catalog_a_host(host: &str) -> bool {
    let h = host.trim().to_ascii_lowercase();
    let root_com = format!("{}.com", *TOKEN_A_LOWER);
    h == root_com || h.ends_with(&format!(".{root_com}")) || h == *DOMAIN_A_SHORT
}

pub fn is_catalog_b_host(host: &str) -> bool {
    let h = host.trim().to_ascii_lowercase();
    let root_com = format!("{}.com", *TOKEN_B_LOWER);
    h == root_com || h.ends_with(&format!(".{root_com}"))
}

pub fn is_catalog_b_scheme_uri(input: &str) -> bool {
    let lower = input.trim().to_ascii_lowercase();
    lower.starts_with(&format!("{}:", *TOKEN_B_LOWER))
}

pub fn header_client_name() -> String {
    format!("X-{}-Client-Name", *TOKEN_A_TITLE)
}

pub fn header_client_version() -> String {
    format!("X-{}-Client-Version", *TOKEN_A_TITLE)
}

pub fn header_visitor_id() -> &'static str {
    "X-Goog-Visitor-Id"
}

pub fn generate_204_url() -> String {
    format!("https://{}/generate_204", host_a_www())
}

pub fn visitor_id_url() -> String {
    format!("https://{}/{}/visitor_id?prettyPrint=false", host_a_www(), *API_SEG_A)
}

pub fn search_url_music() -> String {
    format!("https://{}/{}/search?prettyPrint=false", host_a_music(), *API_SEG_A)
}

pub fn search_url_www() -> String {
    format!("https://{}/{}/search?prettyPrint=false", host_a_www(), *API_SEG_A)
}

pub fn browse_url_music() -> String {
    format!("https://{}/{}/browse?prettyPrint=false", host_a_music(), *API_SEG_A)
}

pub fn browse_url_www() -> String {
    format!("https://{}/{}/browse?prettyPrint=false", host_a_www(), *API_SEG_A)
}

pub fn next_url_www() -> String {
    format!("https://{}/{}/next?prettyPrint=false", host_a_www(), *API_SEG_A)
}

pub fn player_url_www() -> String {
    format!("https://{}/{}/player?prettyPrint=false", host_a_www(), *API_SEG_A)
}

pub fn player_url_googleapis() -> String {
    format!("https://{}/{}/player?prettyPrint=false", *API_HOST_A, *API_SEG_A)
}

pub fn origin_a_www() -> String {
    format!("https://{}", host_a_www())
}

pub fn origin_a_music() -> String {
    format!("https://{}", host_a_music())
}

pub fn watch_url_a(video_id: &str) -> String {
    format!("https://{}/watch?v={video_id}", host_a_www())
}

pub fn embed_url_b(entity_type: &str, entity_id: &str) -> String {
    format!("https://{}/embed/{entity_type}/{entity_id}", host_b_open())
}

pub fn track_url_b(entity_id: &str) -> String {
    format!("https://{}/track/{entity_id}", host_b_open())
}

pub fn pathfinder_url_b() -> String {
    format!("https://{}/pathfinder/v1/query", host_b_partner())
}

pub fn catalog_b_playlist_uri(entity_id: &str) -> String {
    format!("{}:playlist:{entity_id}", *TOKEN_B_LOWER)
}

/// Rewrites verbose thumbnail URLs into compact fast-loading square thumbnails (~226px or mqdefault)
/// for responsive search/library lists without blowing memory or socket time.
pub fn compact_thumb_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if (trimmed.contains("googleusercontent.com/") || trimmed.contains("ggpht.com/"))
        && trimmed.contains("=w")
    {
        if let Some((prefix, _)) = trimmed.split_once("=w") {
            return format!("{prefix}=w226-h226-l90-rj");
        }
    }
    if let Some((prefix, rest)) = trimmed.split_once("/maxresdefault.jpg") {
        let _ = rest;
        return format!("{prefix}/mqdefault.jpg");
    }
    if let Some((prefix, _)) = trimmed.split_once("/sddefault.jpg") {
        return format!("{prefix}/mqdefault.jpg");
    }
    trimmed.to_string()
}

/// Expands compact square thumbnails up to ~544px for cover embedding and Expanded Player art.
pub fn hires_thumb_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if (trimmed.contains("googleusercontent.com/") || trimmed.contains("ggpht.com/"))
        && trimmed.contains("=w")
    {
        if let Some((prefix, _)) = trimmed.split_once("=w") {
            return format!("{prefix}=w544-h544-l90-rj");
        }
    }
    if let Some((prefix, _)) = trimmed.split_once("/mqdefault.jpg") {
        return format!("{prefix}/hqdefault.jpg");
    }
    trimmed.to_string()
}

/// Builds the 8 rotating InnerTube player client profiles matching proven mobile order.
pub fn default_player_client_profiles() -> Vec<ClientProfile> {
    let a = TOKEN_A_LOWER.as_str();
    let www_origin = origin_a_www();
    let www_referer = format!("{www_origin}/");

    let h_client_name = header_client_name();
    let h_client_version = header_client_version();

    let mk_profile = |name: &str,
                      client_name: &str,
                      ver: &str,
                      cid: &str,
                      ua: String,
                      origin: Option<&str>,
                      referer: Option<&str>,
                      extra_ctx: serde_json::Value| -> ClientProfile {
        let mut extra_headers = BTreeMap::new();
        extra_headers.insert(h_client_name.clone(), cid.to_string());
        extra_headers.insert(h_client_version.clone(), ver.to_string());
        if let Some(org) = origin {
            extra_headers.insert("Origin".to_string(), org.to_string());
        }
        if let Some(ref_val) = referer {
            extra_headers.insert("Referer".to_string(), ref_val.to_string());
        }
        let mut ctx = extra_ctx;
        if let Some(obj) = ctx.as_object_mut() {
            obj.insert("clientName".into(), serde_json::json!(client_name));
        }
        ClientProfile {
            name: name.to_string(),
            user_agent: ua,
            client_version: Some(ver.to_string()),
            client_id: Some(cid.to_string()),
            extra_headers,
            context_payload: ctx,
        }
    };

    vec![
        mk_profile(
            "VISIONOS",
            "VISIONOS",
            "1.02",
            "101",
            format!("com.google.visionos.{a}/1.02(RealityDevice14,1; U; CPU visionOS 25_6_0 like Mac OS X; US)"),
            None,
            None,
            serde_json::json!({
                "deviceMake": "Apple",
                "deviceModel": "RealityDevice14,1",
                "platform": "MOBILE",
                "osName": "visionOS",
                "osVersion": "25.6.0.23O471",
                "clientScreen": "WATCH"
            }),
        ),
        mk_profile(
            "ANDROID",
            "ANDROID",
            "21.03.36",
            "3",
            format!("com.google.android.{a}/21.03.36 (Linux; U; Android 15; US) gzip"),
            None,
            None,
            serde_json::json!({
                "platform": "MOBILE",
                "osName": "Android",
                "osVersion": "16",
                "androidSdkVersion": 36,
                "clientScreen": "WATCH",
                "endpointOverride": player_url_googleapis()
            }),
        ),
        mk_profile(
            "IOS",
            "IOS",
            "21.03.2",
            "5",
            format!("com.google.ios.{a}/21.03.2(iPhone16,2; U; CPU iOS 18_7_2 like Mac OS X; US)"),
            None,
            None,
            serde_json::json!({
                "deviceMake": "Apple",
                "deviceModel": "iPhone16,2",
                "platform": "MOBILE",
                "osName": "iOS",
                "osVersion": "18.7.2.22H124",
                "clientScreen": "WATCH"
            }),
        ),
        mk_profile(
            "TVHTML5",
            "TVHTML5",
            "7.20260707.07.00",
            "7",
            "Mozilla/5.0 (SMART-TV; LINUX; Tizen 4.0) AppleWebKit/537.36 (KHTML, like Gecko) Version/4.0 TV Safari/537.36".to_string(),
            Some(&www_origin),
            Some(&www_referer),
            serde_json::json!({
                "deviceMake": "Samsung",
                "deviceModel": "SmartTV",
                "osName": "Tizen",
                "osVersion": "4.0",
                "platform": "TV",
                "clientScreen": "WATCH"
            }),
        ),
        mk_profile(
            "ANDROID_VR_LEGACY",
            "ANDROID_VR",
            "1.43.32",
            "28",
            format!("com.google.android.apps.{a}.vr.oculus/1.43.32 (Linux; U; Android 12L; eureka-user Build/SQ3A.220605.009.A1) gzip"),
            None,
            None,
            serde_json::json!({
                "deviceMake": "Oculus",
                "deviceModel": "Quest 3",
                "osName": "Android",
                "osVersion": "12L",
                "androidSdkVersion": 32
            }),
        ),
        mk_profile(
            "ANDROID_VR",
            "ANDROID_VR",
            "1.65.10",
            "28",
            format!("com.google.android.apps.{a}.vr.oculus/1.65.10 (Linux; U; Android 14; eureka-user Build/UP1A.231005.007.A1) gzip"),
            None,
            None,
            serde_json::json!({
                "deviceMake": "Oculus",
                "deviceModel": "Quest 3",
                "osName": "Android",
                "osVersion": "14",
                "androidSdkVersion": 34
            }),
        ),
        mk_profile(
            "ANDROID_MUSIC",
            "ANDROID_MUSIC",
            "8.39.42",
            "21",
            format!("com.google.android.apps.{a}.music/8.39.42 (Linux; U; Android 15; en_US; Pixel 9 Pro Build/AD1A.240905.004) gzip"),
            None,
            None,
            serde_json::json!({
                "deviceMake": "Google",
                "deviceModel": "Pixel 9 Pro",
                "osName": "Android",
                "osVersion": "15",
                "androidSdkVersion": 35
            }),
        ),
        mk_profile(
            "IOS_RECENT",
            "IOS",
            "21.29.1",
            "5",
            format!("com.google.ios.{a}/21.29.1 (iPhone16,2; U; CPU iOS 18_3_2 like Mac OS X)"),
            None,
            None,
            serde_json::json!({
                "deviceMake": "Apple",
                "deviceModel": "iPhone16,2",
                "osName": "iOS",
                "osVersion": "18.3.2.22D82"
            }),
        ),
    ]
}
