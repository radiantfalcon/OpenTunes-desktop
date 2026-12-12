//! Rotating HTTP client profile policy with 5-minute cooldowns and preferred-client pinning.

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};

/// Standard 5-minute stand-down cooldown duration in milliseconds.
pub const DEFAULT_COOLDOWN_MS: i64 = 300_000;

/// Declarative client profile used by `ConfigurableHttpProvider`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ClientProfile {
    pub name: String,
    pub user_agent: String,
    #[serde(default)]
    pub client_version: Option<String>,
    #[serde(default)]
    pub client_id: Option<String>,
    #[serde(default)]
    pub extra_headers: BTreeMap<String, String>,
    #[serde(default)]
    pub context_payload: serde_json::Value,
}

/// Classification of provider failure signals for cooldown decisions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureClassification {
    /// HTTP 400/403/410 or login/bot challenge triggering a 5-minute stand-down.
    CooldownTrigger,
    /// Per-item unavailability or age/content gate that must not penalize the client profile.
    ItemOrContentGate,
    /// Transient transport/server error without locking out the profile.
    Transient,
}

const ITEM_OR_GATE_MARKERS: &[&str] = &[
    "age-restricted",
    "age restricted",
    "age gate",
    "age_gate",
    "confirm your age",
    "inappropriate for some users",
    "unavailable in your",
    "item is unavailable",
    "track is unavailable",
    "video is unavailable",
    "this video is not available",
    "media unavailable",
    "content gate",
    "content_gate",
    "geo-blocked",
    "region blocked",
    "not available in your country",
    "private item",
    "copyright",
];

const CHALLENGE_MARKERS: &[&str] = &[
    "sign in",
    "signin",
    "login required",
    "log in",
    "confirm you are not a bot",
    "captcha",
    "challenge",
    "bot detection",
    "access denied",
    "unauthorized",
];

/// Classifies an HTTP status and error message for client rotation policy.
pub fn classify_provider_error(status: Option<u16>, message: &str) -> FailureClassification {
    let lower = message.to_ascii_lowercase();

    // Check item-level / age-gate markers first so we never lock out healthy clients
    // for per-item restrictions.
    if ITEM_OR_GATE_MARKERS.iter().any(|m| lower.contains(m)) {
        return FailureClassification::ItemOrContentGate;
    }

    if CHALLENGE_MARKERS.iter().any(|m| lower.contains(m)) {
        return FailureClassification::CooldownTrigger;
    }

    match status {
        Some(400 | 403 | 410 | 429) => FailureClassification::CooldownTrigger,
        Some(404) => FailureClassification::ItemOrContentGate,
        _ => FailureClassification::Transient,
    }
}

#[derive(Debug)]
struct PolicyState {
    profiles: Vec<ClientProfile>,
    cooldown_ms: i64,
    cooldown_until: HashMap<String, i64>,
    consecutive_failures: HashMap<String, u32>,
    preferred_client: Option<String>,
    next_cursor: usize,
}

/// Manages rotating client profiles, preferred pinning, and adaptive cooldown tracking.
#[derive(Debug)]
pub struct ClientProfilePolicy {
    state: Mutex<PolicyState>,
}

impl ClientProfilePolicy {
    pub fn new(profiles: Vec<ClientProfile>) -> Self {
        Self::with_cooldown(profiles, DEFAULT_COOLDOWN_MS)
    }

    pub fn with_cooldown(profiles: Vec<ClientProfile>, cooldown_ms: i64) -> Self {
        Self {
            state: Mutex::new(PolicyState {
                profiles,
                cooldown_ms: cooldown_ms.max(0),
                cooldown_until: HashMap::new(),
                consecutive_failures: HashMap::new(),
                preferred_client: None,
                next_cursor: 0,
            }),
        }
    }

    /// Returns active profiles ordered with preferred-client first, rotating remaining healthy profiles.
    pub fn select_ordered_profiles(&self, now_ms: i64) -> Vec<ClientProfile> {
        let mut state = self.state.lock();
        if state.profiles.is_empty() {
            return Vec::new();
        }

        let len = state.profiles.len();
        let start = state.next_cursor % len;
        state.next_cursor = (state.next_cursor + 1) % len;

        let mut rotated = Vec::with_capacity(len);
        for offset in 0..len {
            let profile = &state.profiles[(start + offset) % len];
            let in_cooldown = state
                .cooldown_until
                .get(&profile.name)
                .is_some_and(|&until| until > now_ms);
            if !in_cooldown {
                rotated.push(profile.clone());
            }
        }

        if rotated.is_empty() {
            // All profiles are cooling down; fall back to earliest expiry order.
            let mut fallback = state.profiles.clone();
            fallback.sort_by_key(|p| state.cooldown_until.get(&p.name).copied().unwrap_or(0));
            return fallback;
        }

        if let Some(preferred) = state.preferred_client.as_deref() {
            if let Some(pos) = rotated.iter().position(|p| p.name == preferred) {
                let pinned = rotated.remove(pos);
                rotated.insert(0, pinned);
            }
        }

        rotated
    }

    pub fn record_success(&self, client_name: &str) {
        let mut state = self.state.lock();
        state.cooldown_until.remove(client_name);
        state.consecutive_failures.remove(client_name);
        state.preferred_client = Some(client_name.to_string());
    }

    /// Records a failure; returns `true` if a 5-minute cooldown was applied.
    pub fn record_failure(
        &self,
        client_name: &str,
        status: Option<u16>,
        message: &str,
        now_ms: i64,
    ) -> bool {
        let classification = classify_provider_error(status, message);
        if classification != FailureClassification::CooldownTrigger {
            return false;
        }

        let mut state = self.state.lock();
        let count = {
            let entry = state
                .consecutive_failures
                .entry(client_name.to_string())
                .or_insert(0);
            *entry = entry.saturating_add(1);
            *entry
        };
        let _ = count;
        let until = now_ms.saturating_add(state.cooldown_ms);
        state
            .cooldown_until
            .insert(client_name.to_string(), until);
        if state.preferred_client.as_deref() == Some(client_name) {
            state.preferred_client = None;
        }
        true
    }

    /// Records a CDN stream probe failure without blacklisting a healthy client across
    /// an entire download batch after a single transient 403/410 glitch.
    pub fn record_probe_failure(
        &self,
        client_name: &str,
        status: u16,
        now_ms: i64,
    ) -> bool {
        if !matches!(status, 403 | 410) {
            return false;
        }
        let mut state = self.state.lock();
        let count = {
            let entry = state
                .consecutive_failures
                .entry(client_name.to_string())
                .or_insert(0);
            *entry = entry.saturating_add(1);
            *entry
        };
        let dur = if count >= 3 {
            state.cooldown_ms
        } else {
            state.cooldown_ms.min(15_000)
        };
        let until = now_ms.saturating_add(dur);
        state
            .cooldown_until
            .insert(client_name.to_string(), until);
        if state.preferred_client.as_deref() == Some(client_name) {
            state.preferred_client = None;
        }
        true
    }

    pub fn is_in_cooldown(&self, client_name: &str, now_ms: i64) -> bool {
        let state = self.state.lock();
        state
            .cooldown_until
            .get(client_name)
            .is_some_and(|&until| until > now_ms)
    }

    pub fn preferred_client(&self) -> Option<String> {
        self.state.lock().preferred_client.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(name: &str) -> ClientProfile {
        ClientProfile {
            name: name.to_string(),
            user_agent: format!("TestAgent/{name}"),
            client_version: Some("1.0".to_string()),
            client_id: None,
            extra_headers: BTreeMap::new(),
            context_payload: serde_json::json!({}),
        }
    }

    #[test]
    fn applies_5m_cooldown_on_400_403_410_and_login_challenges() {
        let policy =
            ClientProfilePolicy::new(vec![profile("alpha"), profile("beta"), profile("gamma")]);
        let now = 1_000_000_i64;

        assert!(policy.record_failure("alpha", Some(403), "Forbidden", now));
        assert!(policy.is_in_cooldown("alpha", now));
        assert!(policy.is_in_cooldown("alpha", now + 299_999));
        assert!(!policy.is_in_cooldown("alpha", now + 300_000));

        assert!(policy.record_failure(
            "beta",
            None,
            "Sign in to confirm you are not a bot",
            now
        ));
        let ordered = policy.select_ordered_profiles(now + 10);
        assert_eq!(
            ordered.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
            vec!["gamma"]
        );
    }

    #[test]
    fn ignores_age_content_gates_and_per_item_unavailability() {
        let policy = ClientProfilePolicy::new(vec![profile("alpha"), profile("beta")]);
        let now = 50_000_i64;
        policy.record_success("alpha");

        assert!(!policy.record_failure("alpha", Some(403), "Age-restricted content gate", now));
        assert!(!policy.record_failure(
            "alpha",
            Some(410),
            "This item is unavailable in your region",
            now
        ));
        assert!(!policy.is_in_cooldown("alpha", now));
        assert_eq!(policy.preferred_client().as_deref(), Some("alpha"));
    }

    #[test]
    fn pins_preferred_client_and_unpins_when_penalized() {
        let policy =
            ClientProfilePolicy::new(vec![profile("alpha"), profile("beta"), profile("gamma")]);
        let now = 10_000_i64;

        policy.record_success("beta");
        assert_eq!(policy.preferred_client().as_deref(), Some("beta"));

        let ordered = policy.select_ordered_profiles(now);
        assert_eq!(ordered[0].name, "beta");

        assert!(policy.record_failure("beta", Some(400), "Bad request", now));
        assert_eq!(policy.preferred_client(), None);
        let ordered_after = policy.select_ordered_profiles(now + 1);
        assert!(!ordered_after.iter().any(|p| p.name == "beta"));
    }
}
