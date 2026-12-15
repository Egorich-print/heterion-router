//! Why a provider is (not) served — measured, not declared.
//!
//! The registry says what a platform *looks* like; only a live answer says
//! what it *is*. A keyless provider that answers `401` wants a credential, one
//! that answers `402` wants credits, and one that answers `404` has no chat
//! route at all. The reasons here are what the admin API reports and what the
//! keyless pass gates on: a provider enters the catalogue only after a probe
//! proved that it answers, because a catalogue entry that always fails is
//! worse than an absent one (ADR-025).

use serde::{Deserialize, Serialize};

/// Why a provider is served — or why it is not.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderReason {
    /// The provider has a live backend and answers.
    Served,
    /// The platform answered `401`/`403`: it wants a credential.
    NeedsKey,
    /// The platform answered `402`: it wants credits or a paid plan.
    CreditsRequired,
    /// The endpoint is not there (an HTML `404`, a gone host).
    DeadEndpoint,
    /// The host answers, but it has no chat route (a router's `404`).
    NotAChatApi,
    /// The registry declares a format the gateway cannot speak.
    UnsupportedFormat,
    /// A web executor without an adapter in the driver.
    NoWebAdapter,
    /// Nothing is connected and nothing probes as keyless.
    NoConnectionRow,
    /// Connected, but the backend did not come up.
    NotServed,
    /// The answer says nothing conclusive (timeout, `429`, `5xx`).
    Unknown,
}

impl ProviderReason {
    /// Stable string for logs, the API and the database.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Served => "served",
            Self::NeedsKey => "needs_key",
            Self::CreditsRequired => "credits_required",
            Self::DeadEndpoint => "dead_endpoint",
            Self::NotAChatApi => "not_a_chat_api",
            Self::UnsupportedFormat => "unsupported_format",
            Self::NoWebAdapter => "no_web_adapter",
            Self::NoConnectionRow => "no_connection_row",
            Self::NotServed => "not_served",
            Self::Unknown => "unknown",
        }
    }

    /// Parse a stored reason.
    pub fn parse(value: &str) -> Self {
        match value {
            "served" => Self::Served,
            "needs_key" => Self::NeedsKey,
            "credits_required" => Self::CreditsRequired,
            "dead_endpoint" => Self::DeadEndpoint,
            "not_a_chat_api" => Self::NotAChatApi,
            "unsupported_format" => Self::UnsupportedFormat,
            "no_web_adapter" => Self::NoWebAdapter,
            "no_connection_row" => Self::NoConnectionRow,
            "not_served" => Self::NotServed,
            _ => Self::Unknown,
        }
    }

    /// Whether the provider is being served.
    pub const fn is_served(self) -> bool {
        matches!(self, Self::Served)
    }
}

/// What is known about one provider, from the registry and from the router.
#[derive(Debug, Clone, Default)]
pub struct ProviderFacts {
    /// The provider has a live backend.
    pub served: bool,
    /// The provider has a connection row (active or not).
    pub connected: bool,
    /// The format the registry declares.
    pub format: Option<String>,
    /// The executor the registry declares.
    pub executor: Option<String>,
    /// The auth type the registry declares.
    pub auth_type: Option<String>,
    /// The gateway can speak this format (or has an executor of its own).
    pub modelled: bool,
    /// The web driver has an adapter for this provider.
    pub web_adapter: bool,
    /// What the last probe measured.
    pub probe: Option<ProviderReason>,
}

/// The reason a provider is (not) served.
///
/// The order matters: the *actionable* reason comes first. A structural gap
/// (the gateway cannot speak the format, the driver has no adapter) is
/// answered before a measured one, because no key and no credit will ever fix
/// a missing implementation — while a measured reason is what tells the
/// operator what to do next.
pub fn reason_for(facts: &ProviderFacts) -> ProviderReason {
    if facts.served {
        return ProviderReason::Served;
    }
    if !facts.modelled && facts.executor.as_deref() != Some("web") {
        return ProviderReason::UnsupportedFormat;
    }
    if facts.executor.as_deref() == Some("web") && !facts.web_adapter {
        return ProviderReason::NoWebAdapter;
    }
    if let Some(probe) = facts.probe
        && probe != ProviderReason::Unknown
    {
        return probe;
    }
    if !facts.connected {
        return if is_keyless(facts.auth_type.as_deref()) {
            ProviderReason::NoConnectionRow
        } else {
            ProviderReason::NeedsKey
        };
    }
    ProviderReason::NotServed
}

/// Classify one upstream answer into a reason.
///
/// The rules are read off the answer, not off the registry:
///
/// * `2xx` — the platform talks: served.
/// * `401`/`403` — it wants a credential; a body that says the beta is *closed*
///   means the platform itself is gone.
/// * `402` — it wants credits.
/// * `404`/`410` — a JSON body means the host is alive but has no such route
///   (not a chat API); anything else means the endpoint is not there.
/// * `405` — the route exists, but it is not the chat route.
/// * everything else (`429`, `5xx`, a timeout) says nothing conclusive.
pub fn classify(status: u16, body: &str) -> ProviderReason {
    let lowered = body.to_ascii_lowercase();
    match status {
        200..=299 => ProviderReason::Served,
        401 | 403 => {
            if lowered.contains("closed") || lowered.contains("no longer") {
                ProviderReason::DeadEndpoint
            } else {
                ProviderReason::NeedsKey
            }
        }
        402 => ProviderReason::CreditsRequired,
        404 | 410 => {
            if body.trim_start().starts_with('{') {
                ProviderReason::NotAChatApi
            } else {
                ProviderReason::DeadEndpoint
            }
        }
        405 => ProviderReason::NotAChatApi,
        _ => ProviderReason::Unknown,
    }
}

/// The URL a probe hits for one provider.
///
/// The registry declares either an API root or the endpoint itself, so the
/// path is resolved the same way the backends resolve it.
pub fn probe_url(format: Option<&str>, base_url: &str, model: Option<&str>) -> Option<String> {
    let base = base_url.trim();
    if !(base.starts_with("http://") || base.starts_with("https://")) {
        return None;
    }
    let trimmed = base.trim_end_matches('/');
    match format.unwrap_or("openai") {
        "openai" => Some(crate::openai::resolve_chat_url(trimmed)),
        "openai-responses" => Some(crate::openai::resolve_responses_url(trimmed)),
        // The registry declares the full `/v1/messages` endpoint.
        "claude" => Some(trimmed.to_string()),
        // Gemini embeds the model in the path.
        "gemini" => Some(format!(
            "{trimmed}/{}:generateContent",
            model.unwrap_or("gemini-2.0-flash")
        )),
        _ => None,
    }
}

/// The smallest request body a probe sends, per format.
///
/// It is deliberately trivial: the probe asks whether the platform *talks*,
/// not whether it can write a poem.
pub fn probe_body(format: Option<&str>, model: Option<&str>) -> String {
    probe_body_with_budget(format, model, 1)
}

/// The smallest request body a probe sends, with an explicit token budget.
///
/// The budget is a separate argument because not every platform accepts the
/// smallest one: AI Horde's native text API refuses a limit below 16 (measured
/// 17.11.2026). A probe that may only ask for one token therefore has no
/// answer there — so the budget is a parameter, and the caller decides how far
/// to climb.
pub fn probe_body_with_budget(
    format: Option<&str>,
    model: Option<&str>,
    max_tokens: u32,
) -> String {
    let model = model.unwrap_or("probe");
    match format.unwrap_or("openai") {
        "openai-responses" => serde_json::json!({
            "model": model,
            "input": "ping",
            "max_output_tokens": max_tokens,
        })
        .to_string(),
        "claude" => serde_json::json!({
            "model": model,
            "max_tokens": max_tokens,
            "messages": [{"role": "user", "content": "ping"}],
        })
        .to_string(),
        "gemini" => serde_json::json!({
            "contents": [{"parts": [{"text": "ping"}]}],
            "generationConfig": {"maxOutputTokens": max_tokens},
        })
        .to_string(),
        _ => serde_json::json!({
            "model": model,
            "max_tokens": max_tokens,
            "messages": [{"role": "user", "content": "ping"}],
        })
        .to_string(),
    }
}

/// Whether a provider may be built without a credential.
///
/// A keyless provider is one the registry declares as usable without a key
/// (`auth_type: none` or `optional`). The declaration is a claim: only a probe
/// can confirm it.
pub fn is_keyless(auth_type: Option<&str>) -> bool {
    matches!(auth_type, Some("none" | "optional"))
}

/// Whether a provider may take part in the keyless pass.
///
/// It must speak the OpenAI dialect, live on HTTP(S), need no credential and
/// have no connection of its own — a connected provider is already built.
///
/// Only the OpenAI dialect qualifies: the other dialects are credential-bound
/// by construction (Gemini wants an API key in a header, the Anthropic and
/// Responses dialects want a token), so a keyless provider of those kinds
/// would be a declaration nobody can honour.
///
/// A **named executor** never qualifies — only the plain `default`
/// transport does. A named executor means the provider speaks something of
/// its own: a chat page (`duckduckgo-web`, `uc`, `chipotle`), a CLI over
/// stdio (`auggie`, `zcode`), a websocket. A chat page answers `200` to any
/// POST, so a probe there measures nothing; the answer still comes from the
/// browser driver, which needs an adapter (ADR-025). Such a provider is
/// served by its own pass or by nobody.
pub fn keyless_candidate(
    format: Option<&str>,
    auth_type: Option<&str>,
    base_url: Option<&str>,
    executor: Option<&str>,
    has_connection: bool,
) -> bool {
    if has_connection || !is_keyless(auth_type) {
        return false;
    }
    if executor != Some("default") {
        return false;
    }
    let Some(base_url) = base_url else {
        return false;
    };
    if !(base_url.starts_with("http://") || base_url.starts_with("https://")) {
        return false;
    }
    format == Some("openai")
}

/// The outcome of one probe.
#[derive(Debug, Clone)]
pub struct ProbeOutcome {
    /// The URL that was probed.
    pub url: String,
    /// The HTTP status, when the platform answered at all.
    pub status: Option<u16>,
    /// A short excerpt of the answer, for the report.
    pub body: String,
    /// What the answer means.
    pub reason: ProviderReason,
}

impl ProbeOutcome {
    /// A probe that never reached the platform.
    pub fn unreachable(url: String) -> Self {
        Self {
            url,
            status: None,
            body: String::new(),
            reason: ProviderReason::Unknown,
        }
    }
}

/// How much of the answer the report keeps.
const BODY_EXCERPT: usize = 240;

/// Probe one provider and classify the answer.
///
/// No credential is sent: the probe asks whether the platform answers without
/// one, which is exactly the question the keyless pass needs answered.
pub async fn probe(
    http: &reqwest::Client,
    format: Option<&str>,
    base_url: &str,
    model: Option<&str>,
) -> Option<ProbeOutcome> {
    let url = probe_url(format, base_url, model)?;
    let body = probe_body(format, model);
    let response = http.post(&url).body(body).send().await;
    let Ok(response) = response else {
        return Some(ProbeOutcome::unreachable(url));
    };
    let status = response.status().as_u16();
    let text = response.text().await.unwrap_or_default();
    let excerpt: String = text.chars().take(BODY_EXCERPT).collect();
    Some(ProbeOutcome {
        url,
        status: Some(status),
        reason: classify(status, &text),
        body: excerpt,
    })
}

/// One measured refusal, classified by what it proves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureClass {
    /// The credential itself is refused (`401`).
    Credential,
    /// The account has no credits (`402`, or a `403` that names the balance).
    Credits,
    /// The endpoint itself is gone (`404`/`410` on the listing).
    Endpoint,
    /// `429`, `5xx`, a timeout, or a generic `403`: no evidence about the route.
    Transient,
}

impl FailureClass {
    /// Whether this refusal is unambiguous evidence about the route.
    pub fn counts(self) -> bool {
        !matches!(self, Self::Transient)
    }

    /// Classify one status the gateway measured on an API call.
    ///
    /// A generic `403` is *not* evidence: platforms answer it for a model that
    /// is not in the plan, for a missing scope, and for a region. Only a body
    /// that names money moves it into [`Self::Credits`].
    pub fn classify_status(status: u16) -> Self {
        match status {
            401 => Self::Credential,
            402 => Self::Credits,
            404 | 410 => Self::Endpoint,
            _ => Self::Transient,
        }
    }

    /// Classify a refusal together with its body.
    pub fn classify_refusal(status: u16, body: &str) -> Self {
        if status != 403 {
            return Self::classify_status(status);
        }
        let lowered = body.to_ascii_lowercase();
        let money = ["credit", "balance", "billing", "payment", "insufficient"]
            .iter()
            .any(|needle| lowered.contains(needle));
        if money {
            Self::Credits
        } else {
            Self::Transient
        }
    }
}

#[derive(Debug, Clone)]
struct HealthEntry {
    provider: String,
    consecutive: u32,
    dead: bool,
}

/// Consecutive measured failures per `(provider, connection)`.
///
/// Three unambiguous refusals in a row mark that credential dead; one
/// measured success revives it. The rules keep one bad key or model from
/// taking a healthy sibling down: the bucket is the connection, not the
/// provider, and a transient answer (`429`, `5xx`, generic `403`) is not
/// evidence at all. A quota reset only schedules the next probe; it never
/// revives a dead route by itself (ADR-034).
#[derive(Debug, Default)]
pub struct ProviderHealth {
    entries: std::sync::Mutex<std::collections::HashMap<String, HealthEntry>>,
}

impl ProviderHealth {
    /// The number of consecutive unambiguous failures that marks a route dead.
    pub const DEAD_AFTER: u32 = 3;

    fn key(provider: &str, connection: Option<&str>) -> String {
        match connection {
            Some(connection) => format!("{provider}|{connection}"),
            None => format!("{provider}|anonymous"),
        }
    }

    fn with_entries<T>(
        &self,
        body: impl FnOnce(&mut std::collections::HashMap<String, HealthEntry>) -> T,
    ) -> T {
        let mut entries = match self.entries.lock() {
            Ok(entries) => entries,
            Err(poisoned) => poisoned.into_inner(),
        };
        body(&mut entries)
    }

    /// Record one measured refusal; returns whether the route is dead now.
    pub fn record_failure(
        &self,
        provider: &str,
        connection: Option<&str>,
        class: FailureClass,
    ) -> bool {
        if !class.counts() {
            return self.is_dead(provider, connection);
        }
        let key = Self::key(provider, connection);
        self.with_entries(|entries| {
            let entry = entries.entry(key).or_insert_with(|| HealthEntry {
                provider: provider.to_string(),
                consecutive: 0,
                dead: false,
            });
            entry.consecutive = entry.consecutive.saturating_add(1);
            entry.dead = entry.consecutive >= Self::DEAD_AFTER;
            entry.dead
        })
    }

    /// Record a measured success: the route is open again.
    ///
    /// The entry stays as an explicit healthy marker: a dead sibling must not
    /// make the provider look dead just because the healthy key was never
    /// counted as an entry.
    pub fn record_success(&self, provider: &str, connection: Option<&str>) {
        let key = Self::key(provider, connection);
        self.with_entries(|entries| {
            let entry = entries.entry(key).or_insert_with(|| HealthEntry {
                provider: provider.to_string(),
                consecutive: 0,
                dead: false,
            });
            entry.consecutive = 0;
            entry.dead = false;
        });
    }

    /// Whether this exact credential is dead.
    pub fn is_dead(&self, provider: &str, connection: Option<&str>) -> bool {
        let key = Self::key(provider, connection);
        self.with_entries(|entries| entries.get(&key).is_some_and(|entry| entry.dead))
    }

    /// Whether every measured credential of a provider is dead.
    ///
    /// A provider leaves the catalogue only when *all* of its measured keys
    /// are dead; one healthy sibling keeps it in.
    pub fn provider_is_dead(&self, provider: &str) -> bool {
        self.with_entries(|entries| {
            let mut any = false;
            for entry in entries.values() {
                if entry.provider == provider {
                    any = true;
                    if !entry.dead {
                        return false;
                    }
                }
            }
            any
        })
    }
}

#[cfg(test)]
mod health_tests {
    use super::*;

    #[test]
    fn three_unambiguous_failures_mark_a_route_dead() {
        let health = ProviderHealth::default();
        assert!(!health.record_failure("p", Some("c1"), FailureClass::Credits));
        assert!(!health.record_failure("p", Some("c1"), FailureClass::Credits));
        assert!(health.record_failure("p", Some("c1"), FailureClass::Credits));
        assert!(health.is_dead("p", Some("c1")));
        health.record_success("p", Some("c1"));
        assert!(!health.is_dead("p", Some("c1")));
    }

    #[test]
    fn a_generic_403_is_not_evidence_but_a_balance_403_is() {
        assert!(!FailureClass::classify_refusal(403, "forbidden").counts());
        assert_eq!(
            FailureClass::classify_refusal(403, "insufficient balance"),
            FailureClass::Credits
        );
        assert_eq!(
            FailureClass::classify_refusal(429, "rate limited"),
            FailureClass::Transient
        );
        assert_eq!(
            FailureClass::classify_refusal(401, ""),
            FailureClass::Credential
        );
        assert_eq!(
            FailureClass::classify_refusal(402, ""),
            FailureClass::Credits
        );
    }

    #[test]
    fn one_dead_key_does_not_take_the_sibling_down() {
        let health = ProviderHealth::default();
        health.record_success("p", Some("c2"));
        for _ in 0..3 {
            health.record_failure("p", Some("c1"), FailureClass::Credential);
        }
        assert!(health.is_dead("p", Some("c1")));
        assert!(!health.is_dead("p", Some("c2")));
        assert!(
            !health.provider_is_dead("p"),
            "a healthy sibling keeps the provider in"
        );
    }

    #[test]
    fn a_quota_window_is_not_death() {
        let health = ProviderHealth::default();
        health.record_success("p", Some("sibling"));
        for _ in 0..5 {
            health.record_failure("p", Some("c1"), FailureClass::Transient);
        }
        assert!(!health.is_dead("p", Some("c1")));
        assert!(!health.provider_is_dead("p"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_talking_platform_is_served() {
        assert_eq!(classify(200, "{}"), ProviderReason::Served);
        assert_eq!(classify(201, "{}"), ProviderReason::Served);
    }

    #[test]
    fn a_credential_demanded_platform_needs_a_key() {
        assert_eq!(
            classify(
                401,
                "{\"error\":\"Authentication credentials were not provided\"}"
            ),
            ProviderReason::NeedsKey
        );
        assert_eq!(classify(403, "forbidden"), ProviderReason::NeedsKey);
    }

    #[test]
    fn a_closed_platform_is_dead_not_a_key_problem() {
        assert_eq!(
            classify(401, "The public beta is closed for now"),
            ProviderReason::DeadEndpoint
        );
    }

    #[test]
    fn credits_are_not_a_key_problem() {
        assert_eq!(
            classify(402, "{\"error\":{\"type\":\"insufficient_credits\"}}"),
            ProviderReason::CreditsRequired
        );
    }

    #[test]
    fn a_json_not_found_means_the_host_has_no_chat_route() {
        assert_eq!(
            classify(
                404,
                "{\"message\":\"Route POST:/chat/completions not found\"}"
            ),
            ProviderReason::NotAChatApi
        );
    }

    #[test]
    fn an_html_not_found_means_the_endpoint_is_not_there() {
        assert_eq!(
            classify(
                404,
                "<html lang=\"en\"><head><title>404</title></head></html>"
            ),
            ProviderReason::DeadEndpoint
        );
    }

    #[test]
    fn a_method_rejection_means_the_route_is_not_the_chat_route() {
        assert_eq!(classify(405, ""), ProviderReason::NotAChatApi);
    }

    #[test]
    fn a_rate_limit_and_an_outage_say_nothing() {
        assert_eq!(classify(429, "slow down"), ProviderReason::Unknown);
        assert_eq!(classify(503, "maintenance"), ProviderReason::Unknown);
    }

    #[test]
    fn the_probe_url_follows_the_registry_shape() {
        assert_eq!(
            probe_url(Some("openai"), "https://api.x/v1", None).as_deref(),
            Some("https://api.x/v1/chat/completions")
        );
        assert_eq!(
            probe_url(Some("openai"), "https://api.x/v1/chat/completions", None).as_deref(),
            Some("https://api.x/v1/chat/completions")
        );
        assert_eq!(
            probe_url(Some("openai-responses"), "https://api.x/v1/responses", None).as_deref(),
            Some("https://api.x/v1/responses")
        );
        assert_eq!(
            probe_url(
                Some("claude"),
                "https://api.x/api/anthropic/v1/messages",
                None
            )
            .as_deref(),
            Some("https://api.x/api/anthropic/v1/messages")
        );
        assert_eq!(
            probe_url(Some("gemini"), "https://gen.x/v1beta/models", Some("m-1")).as_deref(),
            Some("https://gen.x/v1beta/models/m-1:generateContent")
        );
        assert!(probe_url(Some("cursor"), "https://api2.cursor.sh", None).is_none());
        assert!(probe_url(Some("openai"), "auggie://cli/stdio", None).is_none());
    }

    #[test]
    fn a_structural_gap_outranks_a_measured_one() {
        // A format the gateway cannot speak: no key would ever fix it.
        let facts = ProviderFacts {
            served: false,
            connected: true,
            format: Some("cursor".to_string()),
            executor: None,
            auth_type: Some("apikey".to_string()),
            modelled: false,
            web_adapter: false,
            probe: Some(ProviderReason::NeedsKey),
        };
        assert_eq!(reason_for(&facts), ProviderReason::UnsupportedFormat);

        // A web executor without an adapter.
        let facts = ProviderFacts {
            format: Some("openai".to_string()),
            executor: Some("web".to_string()),
            modelled: true,
            ..Default::default()
        };
        assert_eq!(reason_for(&facts), ProviderReason::NoWebAdapter);
    }

    #[test]
    fn a_measured_reason_is_used_when_the_implementation_exists() {
        let facts = ProviderFacts {
            served: false,
            connected: false,
            format: Some("openai".to_string()),
            executor: None,
            auth_type: Some("optional".to_string()),
            modelled: true,
            web_adapter: false,
            probe: Some(ProviderReason::NeedsKey),
        };
        assert_eq!(reason_for(&facts), ProviderReason::NeedsKey);
    }

    #[test]
    fn a_provider_without_a_key_and_without_a_connection_waits_for_a_key() {
        let facts = ProviderFacts {
            served: false,
            connected: false,
            format: Some("openai".to_string()),
            executor: None,
            auth_type: Some("apikey".to_string()),
            modelled: true,
            web_adapter: false,
            probe: None,
        };
        assert_eq!(reason_for(&facts), ProviderReason::NeedsKey);
    }

    #[test]
    fn a_keyless_provider_without_a_connection_has_nothing_to_connect() {
        let facts = ProviderFacts {
            served: false,
            connected: false,
            format: Some("openai".to_string()),
            executor: None,
            auth_type: Some("none".to_string()),
            modelled: true,
            web_adapter: false,
            probe: None,
        };
        assert_eq!(reason_for(&facts), ProviderReason::NoConnectionRow);
    }

    #[test]
    fn a_served_provider_is_served_whatever_else_is_true() {
        let facts = ProviderFacts {
            served: true,
            connected: false,
            format: Some("openai".to_string()),
            executor: None,
            auth_type: Some("apikey".to_string()),
            modelled: true,
            web_adapter: false,
            probe: Some(ProviderReason::NeedsKey),
        };
        assert_eq!(reason_for(&facts), ProviderReason::Served);
    }

    #[test]
    fn the_keyless_pass_takes_only_unconnected_keyless_http_providers() {
        // A keyless provider on HTTP with a modelled format qualifies.
        assert!(keyless_candidate(
            Some("openai"),
            Some("none"),
            Some("https://api.x/v1"),
            Some("default"),
            false
        ));
        // A provider that needs a key is not keyless.
        assert!(!keyless_candidate(
            Some("openai"),
            Some("apikey"),
            Some("https://api.x/v1"),
            Some("default"),
            false
        ));
        // A connected provider is already built.
        assert!(!keyless_candidate(
            Some("openai"),
            Some("none"),
            Some("https://api.x/v1"),
            None,
            true
        ));
        // A format the gateway cannot speak is out.
        assert!(!keyless_candidate(
            Some("cursor"),
            Some("none"),
            Some("https://api.x"),
            None,
            false
        ));
        // A dialect that is credential-bound by construction is out too.
        assert!(!keyless_candidate(
            Some("claude"),
            Some("none"),
            Some("https://api.x/v1/messages"),
            None,
            false
        ));
        // A local CLI is not an HTTP provider.
        assert!(!keyless_candidate(
            Some("openai"),
            Some("none"),
            Some("auggie://cli/stdio"),
            None,
            false
        ));
        // A named executor answers for something of its own: a chat page
        // answers 200 to any POST, so a probe there measures nothing.
        assert!(!keyless_candidate(
            Some("openai"),
            Some("none"),
            Some("https://duck.ai/duckchat/v1/chat"),
            Some("duckduckgo-web"),
            false
        ));
        assert!(!keyless_candidate(
            Some("openai"),
            Some("none"),
            Some("https://app.blackbox.ai/api/chat"),
            Some("web"),
            false
        ));
    }
}
