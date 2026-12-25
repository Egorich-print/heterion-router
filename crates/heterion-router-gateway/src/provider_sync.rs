//! Live measurement of the platforms: their model catalogue and their quota.
//!
//! Two things are fetched with the connection's own credential, because only
//! the credential opens the answer:
//!
//! * the **catalogue** — what the platform serves today (ADR: «перечень
//!   моделей в реестре берётся из площадки, а не из памяти»);
//! * the **quota** — how much of the budget is left, read from the headers of
//!   the answer and from the text of a refusal.
//!
//! Both are measurements: what comes back is stored as it arrived, and a
//! platform that says nothing conclusive yields `unknown`, never a guess.

use crate::catalog::{self, CatalogModel};
use crate::provider_status::{FailureClass, ProbeOutcome, ProviderHealth, ProviderReason};
use crate::quota::{self, QuotaReading};
use futures::StreamExt;
use heterion_router_db::repos;
use heterion_router_providers::ProviderRegistry;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use tokio::sync::{Mutex as AsyncMutex, Semaphore};

/// The connection id a keyless measurement is stored under.
///
/// A provider the registry declares usable without a key has no
/// `provider_connections` row, so its measurement needs an identity of its
/// own. The same word is used by `SyncCoordinator::invalidate_credential`
/// when a keyless credential changes.
pub const ANONYMOUS_CONNECTION: &str = "anonymous";

/// The anonymous local reserve must keep the same loopback URL in every pass.
pub fn local_keyless_base_url(registry: &ProviderRegistry) -> Option<String> {
    let configured = std::env::var_os("HETERION_LOCAL_BASE_URL");
    let override_url = match configured.as_ref() {
        Some(value) => Some(value.to_str()?),
        None => None,
    };
    local_keyless_base_url_from(registry, override_url)
}

fn local_keyless_base_url_from(
    registry: &ProviderRegistry,
    override_url: Option<&str>,
) -> Option<String> {
    let configured = override_url
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .or_else(|| registry.base_url("heterion-local"))?;
    let base_url = crate::placeholders::expand_placeholders(configured)?;
    is_local_keyless_url(&base_url).then_some(base_url)
}

pub(crate) fn is_local_keyless_url(base_url: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(base_url) else {
        return false;
    };
    let Some((scheme, rest)) = base_url.split_once("://") else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or_default();
    let host = url.host_str().unwrap_or_default();
    matches!(scheme, "http" | "https")
        && matches!(host, "127.0.0.1" | "localhost" | "[::1]")
        && (authority == host
            || authority
                .strip_prefix(host)
                .is_some_and(|suffix| suffix.starts_with(':')))
        && !authority.contains('@')
        && !base_url.contains(['\\', '{', '}'])
        && !base_url
            .chars()
            .any(|ch| ch.is_ascii_control() || ch == ' ')
        && url.query().is_none()
        && url.fragment().is_none()
}

/// A local proof is for the exact chat endpoint, within the same 24-hour
/// window as the provider probe panel. Invalid timestamps fail closed.
pub fn local_keyless_probe_served(conn: &rusqlite::Connection, base_url: &str) -> bool {
    let Some(probe) = repos::get_provider_probe(conn, "heterion-local") else {
        return false;
    };
    probe.url == crate::openai::resolve_chat_url(base_url)
        && probe.reason == crate::provider_status::ProviderReason::Served.as_str()
        && matches!(probe.status, Some(200..=299))
        && conn
            .query_row(
                "SELECT datetime(?1) > datetime('now', '-24 hours') AND datetime(?1) <= datetime('now')",
                [&probe.probed_at],
                |row| row.get::<_, bool>(0),
            )
            .unwrap_or(false)
}

/// Store the observation shared by startup and the manual probe.
pub fn store_provider_probe(
    db: &heterion_router_db::Db,
    provider: &str,
    base_url: &str,
    outcome: &ProbeOutcome,
) {
    let guard = db.connection();
    if provider == "heterion-local" {
        if !is_local_keyless_url(base_url)
            || outcome.url != crate::openai::resolve_chat_url(base_url)
        {
            return;
        }
        // A missing response neither revokes nor renews a fresh same-URL proof.
        if outcome.status.is_none()
            && outcome.reason == ProviderReason::Unknown
            && local_keyless_probe_served(&guard, base_url)
        {
            return;
        }
    }
    let _ = repos::upsert_provider_probe(
        &guard,
        &repos::ProviderProbeRow {
            provider: provider.to_string(),
            url: outcome.url.clone(),
            status: outcome.status.map(i64::from),
            reason: outcome.reason.as_str().to_string(),
            body_excerpt: outcome.body.clone(),
            probed_at: String::new(),
        },
    );
}

/// Never follow a local measurement off-machine through a proxy or redirect.
pub fn local_keyless_http(timeout: std::time::Duration) -> Result<reqwest::Client, reqwest::Error> {
    heterion_router_http::client::loopback_client_builder()
        .timeout(timeout)
        .build()
}

/// What one connection's measurement produced.
#[derive(Debug, Clone)]
pub struct SyncOutcome {
    /// Provider id.
    pub provider: String,
    /// The connection that was used.
    pub connection_id: String,
    /// The models the platform listed, after the `free_only` filter.
    pub catalog: Vec<CatalogModel>,
    /// The full listing, before the filter: absence is judged against it,
    /// because "not admitted to the free pool" is not "disappeared"
    /// (ADR-034).
    pub observed_catalog: Vec<CatalogModel>,
    /// Whether the registry marks this area free-only.
    pub free_only: bool,
    /// The quota reading, when the platform answered at all.
    pub quota: Option<QuotaReading>,
    /// What went wrong, when something did.
    pub error: Option<String>,
    /// When this measurement started; a late older result is ignored.
    pub measured_unix: i64,
    /// Credential generation this measurement ran under.
    pub generation: u64,
}

/// The models a platform lists, fetched with `token`.
pub async fn fetch_catalog(
    http: &reqwest::Client,
    provider: &str,
    format: Option<&str>,
    base_url: &str,
    token: &str,
) -> Result<Vec<CatalogModel>, String> {
    if format == Some("gemini") {
        return fetch_gemini_catalog(http, provider, base_url, token).await;
    }
    let Some(url) = catalog::models_url(format, base_url) else {
        return Err("the provider declares no models endpoint".to_string());
    };
    let body = catalogue_page(http, provider, format, &url, token).await?;
    if provider == "agentrouter" {
        return catalog::agentrouter_catalog(&body);
    }
    catalog::try_parse_catalog(&body)
}

async fn catalogue_page(
    http: &reqwest::Client,
    provider: &str,
    format: Option<&str>,
    url: &str,
    token: &str,
) -> Result<String, String> {
    let mut request = http.get(url);
    for (name, value) in catalog::catalog_headers(provider, format, token) {
        request = request.header(name, value);
    }
    let response = request
        .send()
        .await
        .map_err(|error| format!("catalogue request failed: {error}"))?;
    let status = response.status();
    let body = response
        .text()
        .await
        .map_err(|error| format!("catalogue answer unreadable: {error}"))?;
    if !status.is_success() {
        return Err(format!("catalogue answered HTTP {status}"));
    }
    Ok(body)
}

/// Gemini lists its models page by page (nextPageToken) and publishes
/// input_token_limit + supportedGenerationMethods instead of the generic
/// OpenAI fields. AI Studio shows the full list; a single unpaginated
/// /v1beta/models call returns only the first page, so the fetch walks all
/// pages up to a bounded number and feeds the entries into the same parser.
async fn fetch_gemini_catalog(
    http: &reqwest::Client,
    provider: &str,
    base_url: &str,
    token: &str,
) -> Result<Vec<CatalogModel>, String> {
    let Some(base) = catalog::models_url(Some("gemini"), base_url) else {
        return Err("the provider declares no models endpoint".to_string());
    };
    let mut entries: Vec<serde_json::Value> = Vec::new();
    let mut page_token: Option<String> = None;
    let mut seen_tokens: HashSet<String> = HashSet::new();
    for _ in 0..100 {
        let mut url = reqwest::Url::parse(&base)
            .map_err(|error| format!("catalogue URL invalid: {error}"))?;
        {
            let mut query = url.query_pairs_mut();
            query.append_pair("pageSize", "1000");
            if let Some(token) = page_token.as_deref() {
                query.append_pair("pageToken", token);
            }
        }
        let body = catalogue_page(http, provider, Some("gemini"), url.as_str(), token).await?;
        let value: serde_json::Value =
            serde_json::from_str(&body).map_err(|_| "catalogue: invalid JSON".to_string())?;
        let page = value
            .get("models")
            .or_else(|| value.get("data"))
            .and_then(serde_json::Value::as_array)
            .ok_or_else(|| "catalogue: missing model list".to_string())?;
        entries.extend(page.iter().cloned());
        let next = value
            .get("nextPageToken")
            .or_else(|| value.get("next_page_token"))
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|token| !token.is_empty());
        let Some(next) = next else {
            break;
        };
        if !seen_tokens.insert(next.to_string()) {
            return Err("catalogue pagination loop: repeated page token".to_string());
        }
        page_token = Some(next.to_string());
    }
    let combined = serde_json::json!({ "models": entries }).to_string();
    catalog::try_parse_catalog(&combined)
}

/// Client version the Codex catalogue request expects (measured
/// 2026-12-11): without it the answer is the current app's shape, not the
/// documented one.
const CODEX_CLIENT_VERSION: &str = "0.200.0";

/// The Codex catalogue, read through the account's own egress.
///
/// The platform answers on its own backend path
/// (/backend-api/codex/models?client_version=...) and requires the account id
/// header, decoded from the access token. Nothing here falls back to a direct
/// connection: a pinned account is measured through its proxy or not at all.
pub async fn fetch_codex_catalog(
    base_url: &str,
    token: &str,
    proxy_url: Option<&str>,
) -> Result<Vec<crate::catalog::CatalogModel>, String> {
    let account_id = crate::codex::decode_account_id(token)
        .ok_or_else(|| "the access token carries no chatgpt_account_id claim".to_string())?;
    let base = base_url.trim().trim_end_matches('/');
    let root = base.strip_suffix("/responses").unwrap_or(base);
    let url = format!("{root}/models?client_version={CODEX_CLIENT_VERSION}");
    let originator = std::env::var("HETERION_ROUTER_CODEX_ORIGINATOR")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| crate::codex::DEFAULT_ORIGINATOR.to_string());
    let http = heterion_router_http::HttpClient::with_proxy(
        heterion_router_http::HttpTimeouts::uniform(std::time::Duration::from_secs(30)),
        proxy_url,
    )
    .map_err(|error| error.to_string())?;
    let headers = [
        ("authorization", format!("Bearer {token}")),
        ("chatgpt-account-id", account_id),
        ("originator", originator),
        ("accept", "application/json".to_string()),
    ];
    let borrowed: Vec<(&str, &str)> = headers
        .iter()
        .map(|(name, value)| (*name, value.as_str()))
        .collect();
    let response = http
        .get_with_headers(&url, &borrowed)
        .await
        .map_err(|error| error.to_string())?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("catalogue answered HTTP {status}"));
    }
    let body = response
        .text()
        .await
        .map_err(|error| format!("catalogue answer unreadable: {error}"))?;
    catalog::try_parse_codex_catalog(&body)
}

/// The quota of one provider, read from a minimal request.
///
/// The request is the smallest one the platform accepts (`max_tokens: 1`):
/// it is a measurement, not work.
pub async fn fetch_quota(
    http: &reqwest::Client,
    provider: &str,
    format: Option<&str>,
    base_url: &str,
    model: Option<&str>,
    token: &str,
) -> Result<QuotaReading, String> {
    let candidates: Vec<String> = model
        .map(|model| vec![model.to_string()])
        .unwrap_or_default();
    measure_quota(http, provider, format, base_url, &candidates, token)
        .await
        .ok_or_else(|| "the platform said nothing about the quota".to_string())
}

/// The token budgets a probe may ask for, smallest first.
///
/// One token is the smallest request a platform accepts, but not every
/// platform accepts it: AI Horde's native text API refuses a limit below 16
/// (measured 17.11.2026 — «the AI Horde refuses a token limit below 16, the
/// minimum generation length of its native text API»), so a probe that may
/// only ask for one token never gets an answer there and the platform is
/// reported as `unknown`. The ladder is climbed only when the platform
/// complains about the budget itself.
const PROBE_BUDGETS: [u32; 3] = [1, 16, 64];

/// How many models of the platform's own catalogue a probe may try.
///
/// The catalogue is alphabetical, and its first rows are often not chat models
/// at all (sealion opens with `BAAI/bge-m3` and `BAAI/bge-reranker-v2-m3`,
/// api-airforce with `BAAI/bge-reranker-v2-m3`), so the probe needs room to
/// reach a model the area actually serves.
const CATALOG_CANDIDATES: usize = 8;

/// One probe answer.
struct ProbeAnswer {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

/// Send one probe request.
async fn probe_once(
    http: &reqwest::Client,
    provider: &str,
    format: Option<&str>,
    base_url: &str,
    model: &str,
    token: &str,
    budget: u32,
) -> Result<ProbeAnswer, String> {
    let Some(url) = crate::provider_status::probe_url(format, base_url, Some(model)) else {
        return Err("the provider has no probeable endpoint".to_string());
    };
    let body = crate::provider_status::probe_body_with_budget(format, Some(model), budget);
    let mut request = http.post(&url).body(body);
    for (name, value) in catalog::catalog_headers(provider, format, token) {
        request = request.header(name, value);
    }
    request = request.header("content-type", "application/json");
    let response = request
        .send()
        .await
        .map_err(|error| format!("quota request failed: {error}"))?;
    let status = response.status().as_u16();
    let headers: Vec<(String, String)> = response
        .headers()
        .iter()
        .map(|(name, value)| {
            (
                name.as_str().to_string(),
                value.to_str().unwrap_or_default().to_string(),
            )
        })
        .collect();
    let body = response
        .text()
        .await
        .map_err(|error| format!("quota answer unreadable: {error}"))?;
    Ok(ProbeAnswer {
        status,
        headers,
        body,
    })
}

/// Whether the platform refused because of the token budget, not the quota.
///
/// Measured on AI Horde (17.11.2026): a `400` about `max_tokens`. A `429` is
/// never one of these — that is the quota itself speaking.
fn refuses_the_budget(status: u16, body: &str) -> bool {
    if status != 400 && status != 422 {
        return false;
    }
    let lowered = body.to_ascii_lowercase();
    lowered.contains("max_tokens")
        || lowered.contains("max_output_tokens")
        || lowered.contains("token limit")
        || lowered.contains("minimum generation length")
}

/// Whether the platform says the model itself is not there.
///
/// Measured on four platforms (17.11.2026):
///
/// * llm7 — «Model 'gpt-4o-mini-2024-07-18' is currently unavailable», code
///   `model_unavailable`;
/// * nvidia — a bare «404 page not found» in plain text, without naming the
///   model at all;
/// * sealion — «The requested model '…' is not available for this API key, or
///   the model name is invalid», code `key_model_access_denied`;
/// * AI Horde — «No worker is currently serving the model '…'. Retry later.»,
///   code `no_eligible_worker`;
/// * sealion (their litellm gateway) — «Unmapped LLM provider for this
///   endpoint», which is what an embedding model answers on a chat endpoint
///   (`BAAI/bge-m3`, `BAAI/bge-reranker-v2-m3`).
///
/// The registry still names models the area retired; the platform's own
/// catalogue is the newer word.
fn refuses_the_model(status: u16, body: &str) -> bool {
    // A chat endpoint answers 404 for a model it does not have, and nvidia
    // answers it in plain text, without naming anything.
    if status == 404 {
        return true;
    }
    let lowered = body.to_ascii_lowercase();
    lowered.contains("model_unavailable")
        || lowered.contains("model_not_found")
        || lowered.contains("not_found_error")
        || lowered.contains("currently unavailable")
        || lowered.contains("no longer available")
        || lowered.contains("end of life")
        || lowered.contains("does not exist")
        || lowered.contains("no such model")
        || lowered.contains("is not available for this api key")
        || lowered.contains("key_model_access_denied")
        || lowered.contains("model name is invalid")
        || lowered.contains("no_eligible_worker")
        || lowered.contains("no worker is currently serving")
        || lowered.contains("unmapped llm provider")
}

/// Measure the quota, trying the models the platform still serves.
///
/// The candidates come in order: the model the registry names first, then the
/// platform's own catalogue. A candidate is dropped only when the platform
/// says the *model* is not there — a refusal about anything else (budget,
/// quota, credential) is the answer. When every candidate is refused that way,
/// the last refusal is returned as the reading: the platform did answer, and
/// what it said is the evidence.
async fn measure_quota(
    http: &reqwest::Client,
    provider: &str,
    format: Option<&str>,
    base_url: &str,
    candidates: &[String],
    token: &str,
) -> Option<QuotaReading> {
    let mut refusal: Option<QuotaReading> = None;
    for candidate in candidates {
        for (index, budget) in PROBE_BUDGETS.iter().enumerate() {
            let Ok(answer) =
                probe_once(http, provider, format, base_url, candidate, token, *budget).await
            else {
                continue;
            };
            if refuses_the_budget(answer.status, &answer.body) && index + 1 < PROBE_BUDGETS.len() {
                continue;
            }
            let reading =
                quota::reading_from_response(answer.status, &answer.headers, &answer.body);
            if refuses_the_model(answer.status, &answer.body) {
                refusal = Some(reading);
                break;
            }
            return Some(reading);
        }
    }
    refusal
}

/// Keep only the models the platform prices at zero.
///
/// A model whose price the platform did not publish is dropped as well: it is
/// not known to be free, and an unknown price must not be offered as one.
fn only_free(catalog: Vec<crate::catalog::CatalogModel>) -> Vec<crate::catalog::CatalogModel> {
    catalog
        .into_iter()
        .filter(|entry| entry.is_free())
        .collect()
}

/// One connection to measure: where it goes, with what credential, and what
/// the registry says about it.
#[derive(Debug, Clone)]
pub struct SyncTarget {
    /// The provider id, as the registry spells it.
    pub provider: String,
    /// The wire format the provider speaks.
    pub format: String,
    /// The address the backend reaches — placeholders already expanded.
    pub base_url: String,
    /// The model the registry names, when it names one.
    pub model: Option<String>,
    /// The connection this measurement belongs to.
    pub connection_id: String,
    /// The credential the measurement goes out with.
    pub token: String,
    /// The account's pinned egress, already decrypted. The measurement must
    /// use it: a probe over a direct connection would contradict the pool's
    /// fail-closed contract (and reach the platform from the wrong IP).
    pub proxy_url: Option<String>,
    /// Whether only the platform's zero-priced models are usable.
    pub free_only: bool,
}

/// Base interval of the periodic measurement for a platform on the internet.
pub const EXTERNAL_PROBE_INTERVAL_SECS: u64 = 30 * 60;
/// Local backends are cheaper to check and come back faster.
pub const LOCAL_PROBE_INTERVAL_SECS: u64 = 15 * 60;
/// Retry delays after consecutive failures: 2, 5, 10, then 30 minutes.
const FAILURE_BACKOFF_SECS: [u64; 4] = [120, 300, 600, 1800];

/// Seconds since the unix epoch.
pub fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

/// Whether this provider is the machine's own model server.
///
/// The local reserve is measured by listing only: a chat probe would load the
/// model (or generate with it), and the reserve must stay unloaded until a
/// real request arrives (plan 2026-12, A7).
fn is_local_provider(provider: &str) -> bool {
    provider == "heterion-local" || provider.starts_with("heterion-qwen4")
}

/// `HETERION_ROUTER_PERIODIC_PROBE`: on unless it is explicitly switched off.
pub fn periodic_probe_enabled_from(value: Option<&str>) -> bool {
    match value {
        Some(value) => !matches!(value.trim(), "0" | "false" | "no" | "off"),
        None => true,
    }
}

/// Whether the background probe loop should run.
pub fn periodic_probe_enabled() -> bool {
    periodic_probe_enabled_from(
        std::env::var("HETERION_ROUTER_PERIODIC_PROBE")
            .ok()
            .as_deref(),
    )
}

/// Default interval of the model-list-only auto-fetch (15 minutes).
pub const DEFAULT_CATALOG_FETCH_SECS: u64 = 15 * 60;
/// Floor for the operator's override so a misconfiguration cannot hammer `/models`.
pub const MIN_CATALOG_FETCH_SECS: u64 = 60;

/// `HETERION_ROUTER_CATALOG_AUTO_FETCH`: on by default, independent of
/// `HETERION_ROUTER_PERIODIC_PROBE`. Listing `/models` costs no generation
/// quota, so an operator who disables quota probes still gets fresh model lists.
pub fn catalog_auto_fetch_enabled_from(value: Option<&str>) -> bool {
    match value {
        Some(value) => !matches!(value.trim(), "0" | "false" | "no" | "off"),
        None => true,
    }
}

/// Whether the background model-list auto-fetch loop runs.
pub fn catalog_auto_fetch_enabled() -> bool {
    catalog_auto_fetch_enabled_from(
        std::env::var("HETERION_ROUTER_CATALOG_AUTO_FETCH")
            .ok()
            .as_deref(),
    )
}

/// Interval of the model-list auto-fetch: `HETERION_ROUTER_CATALOG_FETCH_SECS`,
/// default 15 min, clamped to at least 60 s.
pub fn catalog_fetch_interval_secs_from(value: Option<&str>) -> u64 {
    value
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_CATALOG_FETCH_SECS)
        .max(MIN_CATALOG_FETCH_SECS)
}

/// Whether the background model-list auto-fetch loop uses this interval.
pub fn catalog_fetch_interval_secs() -> u64 {
    catalog_fetch_interval_secs_from(
        std::env::var("HETERION_ROUTER_CATALOG_FETCH_SECS")
            .ok()
            .as_deref(),
    )
}

/// `HETERION_ROUTER_CATALOG_EVICTION`: on unless explicitly disabled.
///
/// Switching hygiene off does not switch the no-charge gate off: they are
/// different decisions (ADR-034).
pub fn catalog_eviction_enabled_from(value: Option<&str>) -> bool {
    match value {
        Some(value) => !matches!(value.trim(), "0" | "false" | "no" | "off"),
        None => true,
    }
}

/// Whether the seven-day tail eviction runs.
pub fn catalog_eviction_enabled() -> bool {
    catalog_eviction_enabled_from(
        std::env::var("HETERION_ROUTER_CATALOG_EVICTION")
            .ok()
            .as_deref(),
    )
}

/// `HETERION_ROUTER_PROBE_INTERVAL`: external base interval, seconds.
pub fn probe_interval_override() -> Option<u64> {
    std::env::var("HETERION_ROUTER_PROBE_INTERVAL")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|seconds| *seconds > 0)
}

impl SyncTarget {
    /// The identity of one measurement: `(provider, connection)`.
    ///
    /// Deduplication and single-flight are keyed on this, not on the URL: two
    /// registry aliases pointing at the same connection must not list the
    /// platform twice.
    pub fn key(&self) -> String {
        format!("{}|{}", self.provider, self.connection_id)
    }

    /// Base interval of this target, before jitter and backoff.
    pub fn base_interval_secs(&self) -> u64 {
        if is_local_provider(&self.provider) {
            LOCAL_PROBE_INTERVAL_SECS
        } else {
            probe_interval_override().unwrap_or(EXTERNAL_PROBE_INTERVAL_SECS)
        }
    }
}

/// When one `(provider, connection)` is measured next, and how fresh its
/// result is.
///
/// The clock is injected on every call, so the schedule is testable without
/// sleeping. A successful measurement waits the base interval with ±20%
/// jitter (deterministic per key, so two runs agree); each consecutive
/// failure shortens the next attempt to 2, 5, 10, then 30 minutes.
#[derive(Debug, Clone)]
pub struct ProbeSchedule {
    base_interval_secs: u64,
    last_measured_unix: u64,
    consecutive_failures: u32,
}

impl ProbeSchedule {
    /// A schedule that has never measured: due immediately.
    pub fn new(base_interval_secs: u64) -> Self {
        Self {
            base_interval_secs,
            last_measured_unix: 0,
            consecutive_failures: 0,
        }
    }

    /// How long a successful measurement stays authoritative: 2× the base.
    pub fn freshness_ttl_secs(&self) -> u64 {
        self.base_interval_secs.saturating_mul(2)
    }

    /// Retry delay after the current run of failures.
    pub fn backoff_secs(&self) -> u64 {
        if self.consecutive_failures == 0 {
            0
        } else {
            FAILURE_BACKOFF_SECS[(self.consecutive_failures as usize - 1).min(3)]
        }
    }

    /// The interval until the next measurement, jitter included.
    pub fn interval_secs(&self, key: &str) -> u64 {
        if self.consecutive_failures > 0 {
            return self.backoff_secs();
        }
        ((self.base_interval_secs as f64) * jitter_factor(key)).round() as u64
    }

    /// When this target is due, given the last attempt.
    pub fn next_due_unix(&self, key: &str) -> u64 {
        self.last_measured_unix
            .saturating_add(self.interval_secs(key))
    }

    /// Whether the last measurement is still inside its TTL.
    pub fn is_fresh(&self, now_unix: u64) -> bool {
        now_unix.saturating_sub(self.last_measured_unix) < self.freshness_ttl_secs()
    }

    /// Record a successful measurement: the base interval is restored.
    pub fn record_success(&mut self, now_unix: u64) {
        self.last_measured_unix = now_unix;
        self.consecutive_failures = 0;
    }

    /// Record a failed measurement: the next attempt backs off.
    pub fn record_failure(&mut self, now_unix: u64) {
        self.last_measured_unix = now_unix;
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
    }
}

/// A deterministic ±20% factor for one key, so jitter is reproducible.
fn jitter_factor(key: &str) -> f64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in key.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let bucket = (hash % 1000) as f64 / 999.0;
    0.8 + bucket * 0.4
}

#[derive(Default)]
struct KeyState {
    stored: bool,
    // The dedup window is valid only for the credential that was measured.
    last: Option<(u64, u64, Arc<SyncOutcome>)>,
}

/// The single entry point for every measurement: startup, manual sync,
/// background probes and the credential trigger (ADR-034).
///
/// Concurrent callers for the same `(provider, connection)` share one
/// measurement (single-flight); a burst within the dedup window reuses its
/// result; one shared limit bounds how many listings are in flight at once.
/// Every await on the network happens outside the database lock.
pub struct SyncCoordinator {
    limit: usize,
    permits: Arc<Semaphore>,
    /// Dedicated semaphore for model-list auto-fetch: sharing the quota-probe
    /// FIFO semaphore starved listing refreshes behind slow/blackholed quota
    /// probes (e.g. geo-blocked accounts with VPN off).
    catalog_permits: Arc<Semaphore>,
    keys: Mutex<HashMap<String, Arc<AsyncMutex<KeyState>>>>,
    schedules: Mutex<HashMap<String, ProbeSchedule>>,
    dedup_secs: u64,
    health: Arc<ProviderHealth>,
    /// Credential generation per `(provider, connection)`: a measurement that
    /// started under an older generation must not revive the route.
    generations: Mutex<HashMap<String, u64>>,
}

impl SyncCoordinator {
    /// A coordinator with a shared in-flight limit.
    pub fn new(limit: usize) -> Self {
        let limit = limit.max(1);
        Self {
            limit,
            permits: Arc::new(Semaphore::new(limit)),
            catalog_permits: Arc::new(Semaphore::new(limit)),
            keys: Mutex::new(HashMap::new()),
            schedules: Mutex::new(HashMap::new()),
            dedup_secs: 30,
            health: Arc::new(ProviderHealth::default()),
            generations: Mutex::new(HashMap::new()),
        }
    }

    /// How long a burst may reuse one measurement instead of re-listing.
    pub fn with_dedup_window(mut self, secs: u64) -> Self {
        self.dedup_secs = secs;
        self
    }

    /// Shared in-flight limit.
    pub fn limit(&self) -> usize {
        self.limit
    }

    fn key_state(&self, key: &str) -> Arc<AsyncMutex<KeyState>> {
        let mut keys = match self.keys.lock() {
            Ok(keys) => keys,
            Err(poisoned) => poisoned.into_inner(),
        };
        keys.entry(key.to_string())
            .or_insert_with(|| Arc::new(AsyncMutex::new(KeyState::default())))
            .clone()
    }

    /// The current credential generation of one key.
    fn generation(&self, key: &str) -> u64 {
        let generations = match self.generations.lock() {
            Ok(generations) => generations,
            Err(poisoned) => poisoned.into_inner(),
        };
        generations.get(key).copied().unwrap_or(0)
    }

    /// Invalidate every measurement of this credential that is already in
    /// flight, including its schedule, health, catalogue and quota effects.
    pub fn invalidate_credential(&self, provider: &str, connection: Option<&str>) {
        let key = match connection {
            Some(connection) => format!("{provider}|{connection}"),
            None => format!("{provider}|{ANONYMOUS_CONNECTION}"),
        };
        let mut generations = match self.generations.lock() {
            Ok(generations) => generations,
            Err(poisoned) => poisoned.into_inner(),
        };
        let generation = generations.entry(key.clone()).or_insert(0);
        *generation = generation.saturating_add(1);
        self.schedules
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&key);
    }

    fn record(&self, key: &str, base_interval_secs: u64, success: bool) {
        let mut schedules = match self.schedules.lock() {
            Ok(schedules) => schedules,
            Err(poisoned) => poisoned.into_inner(),
        };
        let schedule = schedules
            .entry(key.to_string())
            .or_insert_with(|| ProbeSchedule::new(base_interval_secs));
        let now = unix_now();
        if success {
            schedule.record_success(now);
        } else {
            schedule.record_failure(now);
        }
    }

    /// Measure one target, coalescing concurrent callers.
    pub async fn measure(&self, http: &reqwest::Client, target: SyncTarget) -> Arc<SyncOutcome> {
        let generation = self.generation(&target.key());
        self.probe(http, target, generation).await
    }

    /// Capture before loading credentials, never after waiting in a queue.
    pub fn generation_snapshot(&self) -> HashMap<String, u64> {
        self.generations
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    async fn probe(
        &self,
        http: &reqwest::Client,
        target: SyncTarget,
        generation: u64,
    ) -> Arc<SyncOutcome> {
        let key = target.key();
        let state = self.key_state(&key);
        let mut guard = state.lock().await;
        let now = unix_now();

        if let Some((at, measured_generation, outcome)) = guard.last.as_ref()
            && *measured_generation == generation
            && now.saturating_sub(*at) < self.dedup_secs
        {
            return outcome.clone();
        }
        let permit = self
            .permits
            .clone()
            .acquire_owned()
            .await
            .expect("the coordinator semaphore is never closed");
        if self.generation(&key) != generation {
            return Arc::new(SyncOutcome {
                provider: target.provider,
                connection_id: target.connection_id,
                catalog: vec![],
                observed_catalog: vec![],
                free_only: target.free_only,
                quota: None,
                error: Some("credential changed".into()),
                measured_unix: now as i64,
                generation,
            });
        }
        let mut outcome = sync_connection(http, &target).await;
        outcome.generation = generation;
        let outcome = Arc::new(outcome);
        drop(permit);
        let generations = self.generations.lock().unwrap_or_else(|e| e.into_inner());
        if generations.get(&key).copied().unwrap_or_default() == generation {
            guard.last = Some((now, generation, outcome.clone()));
            guard.stored = false;
            self.record(&key, target.base_interval_secs(), outcome.error.is_none());
            match outcome_failure(&outcome) {
                Some(class) => {
                    self.health.record_failure(
                        &target.provider,
                        Some(&target.connection_id),
                        class,
                    );
                }
                None => self
                    .health
                    .record_success(&target.provider, Some(&target.connection_id)),
            }
        }
        outcome
    }

    /// The health snapshot shared with the catalogue publisher.
    pub fn health(&self) -> Arc<ProviderHealth> {
        self.health.clone()
    }

    /// Measure the given targets, store the results, return them.
    ///
    /// Targets are deduplicated by `(provider, connection)` first, so one
    /// pass never lists the same connection twice.
    pub async fn measure_targets(
        &self,
        db: &heterion_router_db::Db,
        targets: Vec<SyncTarget>,
        http: &reqwest::Client,
    ) -> Vec<Arc<SyncOutcome>> {
        self.measure_captured(db, targets, http, self.generation_snapshot())
            .await
    }

    /// Persist only the latest single-flight result once, after the entire pass.
    pub async fn measure_captured(
        &self,
        db: &heterion_router_db::Db,
        targets: Vec<SyncTarget>,
        http: &reqwest::Client,
        snapshot: HashMap<String, u64>,
    ) -> Vec<Arc<SyncOutcome>> {
        #[cfg(test)]
        let targets: Vec<_> = targets
            .into_iter()
            .filter(|target| crate::admin::normal_admin_races::retain_target(db, target))
            .collect();
        let mut seen = HashSet::new();
        let targets: Vec<SyncTarget> = targets
            .into_iter()
            .filter(|target| seen.insert(target.key()))
            .collect();
        let outcomes: Vec<Arc<SyncOutcome>> = futures::stream::iter(targets)
            .map(|target| {
                #[cfg(test)]
                let target = {
                    let mut t = target;
                    crate::admin::normal_admin_races::override_target(db, &mut t);
                    t
                };
                let generation = snapshot.get(&target.key()).copied().unwrap_or_default();
                self.probe(http, target, generation)
            })
            .buffer_unordered(self.limit)
            .collect()
            .await;
        for outcome in &outcomes {
            let key = format!("{}|{}", outcome.provider, outcome.connection_id);
            #[cfg(test)]
            crate::admin::normal_admin_races::hook(db, "before_store");
            let state = self.key_state(&key);
            let mut slot = state.lock().await;
            if slot.stored
                || !slot
                    .last
                    .as_ref()
                    .is_some_and(|(_, _, last)| Arc::ptr_eq(last, outcome))
            {
                continue;
            }
            // PATCH uses DB -> generations as well. Neither guard crosses an await.
            let guard = db.connection();
            let generations = self.generations.lock().unwrap_or_else(|e| e.into_inner());
            if outcome.generation == generations.get(&key).copied().unwrap_or_default() {
                slot.stored = store_locked(&guard, outcome);
            }
        }
        outcomes
    }

    /// Measure every connection that has a credential.
    pub async fn measure_all(
        &self,
        db: &heterion_router_db::Db,
        registry: &ProviderRegistry,
        crypto: Option<&heterion_router_crypto::FieldCrypto>,
        http: &reqwest::Client,
    ) -> Vec<Arc<SyncOutcome>> {
        let snapshot = self.generation_snapshot();
        self.measure_captured(db, sync_targets(db, registry, crypto), http, snapshot)
            .await
    }

    /// The subset of `targets` whose schedule says they are due.
    pub fn due_targets(&self, targets: Vec<SyncTarget>, now_unix: u64) -> Vec<SyncTarget> {
        let schedules = match self.schedules.lock() {
            Ok(schedules) => schedules,
            Err(poisoned) => poisoned.into_inner(),
        };
        targets
            .into_iter()
            .filter(|target| {
                let key = target.key();
                match schedules.get(&key) {
                    Some(schedule) => now_unix >= schedule.next_due_unix(&key),
                    None => true,
                }
            })
            .collect()
    }

    /// Model-list auto-fetch: fetches only `/models` listings (no quota chat
    /// probe), stores them under the same generation guard as full probes, and
    /// leaves the quota probe schedule untouched. A failed listing never
    /// writes `provider_catalog` (ADR-034).
    pub async fn measure_catalog_only(
        &self,
        db: &heterion_router_db::Db,
        targets: Vec<SyncTarget>,
        http: &reqwest::Client,
    ) -> Vec<Arc<SyncOutcome>> {
        let snapshot = self.generation_snapshot();
        let mut seen = HashSet::new();
        let targets: Vec<SyncTarget> = targets
            .into_iter()
            .filter(|target| seen.insert(target.key()))
            .collect();
        futures::stream::iter(targets)
            .map(|target| {
                let generation = snapshot.get(&target.key()).copied().unwrap_or_default();
                self.run_catalog_fetch(db, target, generation, http)
            })
            .buffer_unordered(self.limit)
            .collect()
            .await
    }

    async fn run_catalog_fetch(
        &self,
        db: &heterion_router_db::Db,
        target: SyncTarget,
        generation: u64,
        http: &reqwest::Client,
    ) -> Arc<SyncOutcome> {
        // Do NOT take the quota probe's per-key mutex or quota permits here:
        // probe() holds both across slow generation/quota HTTP calls. Catalog
        // fetches deduplicate their targets, run sequentially per background
        // loop, and serialize SQLite writes under `db.connection()`.
        let permit = self
            .catalog_permits
            .clone()
            .acquire_owned()
            .await
            .expect("the catalog semaphore is never closed");
        let mut outcome = sync_catalog_only(http, &target).await;
        drop(permit);
        let key = target.key();
        outcome.generation = generation;
        let outcome = Arc::new(outcome);
        {
            let generations = self.generations.lock().unwrap_or_else(|e| e.into_inner());
            if generations.get(&key).copied().unwrap_or_default() != generation {
                return outcome;
            }
        }
        {
            let conn = db.connection();
            store_locked(&conn, &outcome);
        }
        match outcome_failure(&outcome) {
            Some(class) => {
                self.health
                    .record_failure(&target.provider, Some(&target.connection_id), class);
            }
            None => self
                .health
                .record_success(&target.provider, Some(&target.connection_id)),
        };
        outcome
    }
}

/// Fetch the platform's model list over HTTP (no chat generation) and build
/// the free-filtered view while keeping the full observed listing.
/// Returns `(admitted_view, full_listing, catalog_error)`.
async fn fetch_target_catalog(
    http: &reqwest::Client,
    target: &SyncTarget,
) -> (Vec<CatalogModel>, Vec<CatalogModel>, Option<String>) {
    let SyncTarget {
        provider,
        format,
        base_url,
        connection_id,
        token,
        proxy_url,
        free_only,
        ..
    } = target;
    // Codex publishes its catalogue on its own backend path, and the account
    // is pinned to an egress; the generic /models probe would do neither.
    let catalog = if provider == "codex" {
        fetch_codex_catalog(base_url, token, proxy_url.as_deref()).await
    } else if provider == "heterion-local" && connection_id == ANONYMOUS_CONNECTION {
        if !token.is_empty() || !is_local_keyless_url(base_url) {
            Err("invalid anonymous local catalogue target".to_string())
        } else {
            match local_keyless_http(std::time::Duration::from_secs(20)) {
                Ok(local_http) => {
                    fetch_catalog(&local_http, provider, Some(format), base_url, "").await
                }
                Err(error) => Err(format!("local catalogue client failed: {error}")),
            }
        }
    } else {
        fetch_catalog(http, provider, Some(format.as_str()), base_url, token).await
    };
    let (observed_catalog, error) = match catalog {
        Ok(catalog) => (catalog, None),
        Err(error) => (Vec::new(), Some(error)),
    };
    // Applied to a copy: the stored measurement keeps the full listing
    // (ADR-034).
    let admitted = if *free_only {
        only_free(observed_catalog.clone())
    } else {
        observed_catalog.clone()
    };
    (admitted, observed_catalog, error)
}

/// Auto-fetch ONLY the model list of one target: no quota chat request and no
/// quota error mixed into `error`, so a failed quota probe can never mark a
/// freshly listed model catalogue as failed.
pub async fn sync_catalog_only(http: &reqwest::Client, target: &SyncTarget) -> SyncOutcome {
    let measured_unix = unix_now() as i64;
    let (catalog, observed_catalog, error) = fetch_target_catalog(http, target).await;
    SyncOutcome {
        provider: target.provider.clone(),
        connection_id: target.connection_id.clone(),
        catalog,
        observed_catalog,
        free_only: target.free_only,
        quota: None,
        error,
        measured_unix,
        generation: 0,
    }
}

/// Measure one connection: its catalogue and its quota.
pub async fn sync_connection(http: &reqwest::Client, target: &SyncTarget) -> SyncOutcome {
    let measured_unix = unix_now() as i64;
    let SyncTarget {
        provider,
        format,
        base_url,
        model,
        connection_id,
        token,
        free_only,
        ..
    } = target;
    let (catalog, observed_catalog, catalog_error) = fetch_target_catalog(http, target).await;

    // The model the registry names comes first; the platform's own catalogue
    // follows it, because the registry still lists models the platform retired
    // (llm7, nvidia — measured 17.11.2026).
    let mut candidates: Vec<String> = Vec::new();
    if let Some(model) = model.as_ref()
        && (provider != "agentrouter" || catalog.iter().any(|m| m.id == *model))
    {
        candidates.push(model.clone());
    }
    // A non-chat model must not be probed even when it sits first in the
    // listing: the chat endpoint refuses it and the refusal says nothing
    // about the platform (measured: sealion answers BAAI/bge-m3 with
    // «Unmapped LLM provider for this endpoint»).
    for entry in catalog
        .iter()
        .filter(|entry| catalog::classify_support(entry).is_supported())
        .take(CATALOG_CANDIDATES)
    {
        if !candidates.contains(&entry.id) {
            candidates.push(entry.id.clone());
        }
    }

    let local = is_local_provider(provider);
    // Listing-only targets: a local server must not be asked to generate, and
    // a Codex quota probe would spend the very quota the pool rotates on.
    let listing_only = local || provider == "codex";
    let quota = if listing_only {
        None
    } else {
        measure_quota(
            http,
            provider,
            Some(format.as_str()),
            base_url,
            &candidates,
            token,
        )
        .await
    };
    let error = match (catalog_error, &quota) {
        (Some(error), _) => Some(error),
        // A listing-only target is not expected to report a quota at all.
        (None, None) if listing_only => None,
        (None, None) => Some("the platform said nothing about the quota".to_string()),
        (None, Some(_)) => None,
    };
    SyncOutcome {
        provider: provider.clone(),
        connection_id: connection_id.clone(),
        catalog,
        observed_catalog,
        free_only: *free_only,
        quota,
        error,
        measured_unix,
        generation: 0,
    }
}

/// Store a measurement: the catalogue in `provider_catalog`, the quota in
/// `quota_snapshots` (the history table).
pub fn store_outcome(db: &heterion_router_db::Db, outcome: &SyncOutcome) {
    store_locked(&db.connection(), outcome);
}

fn store_locked(guard: &rusqlite::Connection, outcome: &SyncOutcome) -> bool {
    // Only a non-empty authoritative listing is evidence. A failed, empty or
    // unreadable answer changes nothing: absence needs two consecutive fresh
    // misses, and a failure is not one of them (ADR-034).
    if !outcome.observed_catalog.is_empty() {
        let models: Vec<(String, Option<i64>, bool)> = outcome
            .observed_catalog
            .iter()
            .map(|model| {
                // Admission is the free-only filter **and** support: a
                // non-chat model is recorded (it proves the platform still
                // lists it, and the UI shows it as unsupported) but never
                // enters the catalogue Auto plans against, and never becomes
                // a roster candidate (plan §6.1).
                let offered = (!outcome.free_only || model.is_free())
                    && catalog::classify_support(model).is_supported();
                (model.id.clone(), model.context_length, offered)
            })
            .collect();
        let observation = repos::CatalogObservation {
            provider: &outcome.provider,
            connection_id: &outcome.connection_id,
            observed_unix: outcome.measured_unix,
            models: &models,
        };
        if let Err(error) = repos::record_catalog_observation(guard, &observation) {
            tracing::warn!(
                provider = %outcome.provider,
                connection_id = %outcome.connection_id,
                "catalogue write failed: {error}"
            );
            return false;
        }
    }
    if let Some(reading) = &outcome.quota {
        // The payload is written as JSON, not as text: an answer with a line
        // break in it (a pretty-printed body) would otherwise break the JSON
        // around it, and the state of the reading would be lost with it.
        let payload = serde_json::json!({
            "state": reading.state.as_str(),
            "detail": reading.detail,
        })
        .to_string();
        let row = repos::QuotaSnapshotRow {
            provider: outcome.provider.clone(),
            connection_id: outcome.connection_id.clone(),
            window_key: reading.window_key.clone(),
            remaining_percentage: reading.remaining_percentage,
            is_exhausted: reading.state == quota::QuotaState::Exhausted,
            next_reset_at: reading.next_reset_at.clone(),
            window_duration_ms: reading.window_duration_ms,
            raw_data: Some(payload),
            created_at: String::new(),
        };
        if let Err(error) = repos::insert_quota_snapshot(guard, &row) {
            tracing::warn!(
                provider = %outcome.provider,
                connection_id = %outcome.connection_id,
                "quota reading write failed: {error}"
            );
            return false;
        }
    }
    true
}

/// What a measurement proved about the route, if it failed.
///
/// A quota state is the first word: `credits_required` and `needs_key` are
/// unambiguous. A listing status follows; everything else (a timeout, a
/// `429`, a `5xx`, a generic `403`) is transient and does not count toward
/// "dead" (ADR-034).
fn outcome_failure(outcome: &SyncOutcome) -> Option<FailureClass> {
    if let Some(quota) = outcome.quota.as_ref() {
        match quota.state {
            quota::QuotaState::CreditsRequired => return Some(FailureClass::Credits),
            quota::QuotaState::NeedsKey => return Some(FailureClass::Credential),
            _ => {}
        }
    }
    let error = outcome.error.as_deref()?;
    let status = error
        .split("HTTP ")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|digits| digits.parse::<u16>().ok());
    Some(
        status
            .map(FailureClass::classify_status)
            .unwrap_or(FailureClass::Transient),
    )
}

/// The snapshot the catalogue publishes, with dead providers removed.
///
/// Health lives in memory and needs no restart: a positive probe revives the
/// route, and the next publish puts it back (ADR-034).
pub fn live_catalog(
    db: &heterion_router_db::Db,
    health: &ProviderHealth,
) -> HashMap<String, Vec<String>> {
    live_catalog_with(db, health, catalog_eviction_enabled())
}

/// The same snapshot with the eviction decision injected (tests, rollback).
///
/// A model leaves when both its first observation and its last real upstream
/// success are older than seven days. A listing never refreshes that date;
/// only a real call does (ADR-034).
pub fn live_catalog_with(
    db: &heterion_router_db::Db,
    health: &ProviderHealth,
    evict: bool,
) -> HashMap<String, Vec<String>> {
    let models = {
        let guard = db.connection();
        repos::catalog_snapshot_evicted(&guard, evict, unix_now() as i64)
    };
    models
        .into_iter()
        .filter(|(provider, _)| !health.provider_is_dead(provider))
        .collect()
}

/// The measurement pass covers: every active connection, plus every servable
/// keyless provider of the registry (plan §6.1).
///
/// A provider with an `auth_type` that needs a key is measured only through an
/// active connection: the credential is the only thing that opens its listing,
/// and an inactive row is the operator's decision to stop using it. A keyless
/// provider is fetched without a credential, under [`ANONYMOUS_CONNECTION`].
/// Providers whose executor has no models endpoint are left out — see
/// [`catalog::measurability`]; that is not an error.
///
/// The database is read under its lock and the guard is dropped before any
/// network work starts: a slow platform never blocks SQLite.
pub fn sync_targets(
    db: &heterion_router_db::Db,
    registry: &ProviderRegistry,
    crypto: Option<&heterion_router_crypto::FieldCrypto>,
) -> Vec<SyncTarget> {
    let connections = {
        let guard = db.connection();
        repos::list_connections(&guard).unwrap_or_default()
    };

    let local_connected = connections
        .iter()
        .any(|row| row.provider == "heterion-local");
    let mut targets: Vec<SyncTarget> = Vec::new();
    // load_credentials returns every active credential for the provider.
    // Expanding it per connection would schedule N² targets for N accounts.
    let mut expanded = HashSet::new();
    for connection in connections {
        if !connection.is_active || !expanded.insert(connection.provider.clone()) {
            continue;
        }
        let Some(entry) = registry.get(&connection.provider) else {
            continue;
        };
        // The measurement must reach the same address the backend reaches: a
        // registry URL may carry an `{env:NAME}` placeholder (Cloudflare wants
        // the account id in the path), and a probe that went out with the
        // placeholder unresolved measured nothing (measured 17.11.2026).
        let Some(base_url) = entry
            .base_url
            .as_ref()
            .and_then(|url| crate::placeholders::expand_placeholders(url))
        else {
            continue;
        };
        // A credential alone does not give a CLI, web or proprietary
        // executor an HTTP listing. Keep the dedicated Codex path.
        if catalog::measurability(
            entry.format.as_deref(),
            entry.executor.as_deref(),
            Some(&base_url),
        ) == catalog::Measurability::NotMeasurable
        {
            continue;
        }
        let model = entry.models.first().map(|model| model.id.clone());
        let free_only = entry.free_only.unwrap_or(false);
        let credentials = {
            let guard = db.connection();
            crate::credentials::load_credentials(&guard, &connection.provider, crypto)
                .unwrap_or_default()
        };
        // Fail closed for the Codex pool: with a required proxy, an account
        // without one is not served, so it must not be measured over a direct
        // connection either.
        let require_proxy = std::env::var("HETERION_ROUTER_CODEX_REQUIRE_PROXY")
            .is_ok_and(|value| matches!(value.trim(), "1" | "true" | "yes"));
        for credential in credentials {
            if connection.provider == "codex" && require_proxy && credential.proxy_url.is_none() {
                tracing::warn!(
                    connection = %credential.connection_id,
                    "codex: measurement skipped: HETERION_ROUTER_CODEX_REQUIRE_PROXY is set and no proxy is configured"
                );
                continue;
            }
            targets.push(SyncTarget {
                provider: connection.provider.clone(),
                format: entry.format.clone().unwrap_or_default(),
                base_url: base_url.clone(),
                model: model.clone(),
                connection_id: credential.connection_id.clone(),
                token: credential.token.clone(),
                proxy_url: credential.proxy_url.clone(),
                free_only,
            });
        }
    }

    // Every servable provider of the registry is measured, not only the ones
    // with a connection row (plan §6.1). A keyless provider (auth_type
    // none/optional) is fetched without a credential; an apikey one is
    // measured only through an active connection, because without one there is
    // nothing to send — and nothing the gateway could serve.
    //
    // A provider whose executor has no models endpoint (a web page, a CLI over
    // stdio, a proprietary protocol) is not measured: that is not an error but
    // the absence of a measurement (ADR-025), and it stays visible through
    // `catalog::measurability` instead of being reported as failing.
    let covered: HashSet<String> = targets
        .iter()
        .map(|target| target.provider.clone())
        .collect();
    // A keyless provider is servable only once its keyless probe proved that
    // it answers without a key (ADR-025/026 — the same gate select_backend
    // uses). Measuring before that would fill the catalogue with models
    // nobody can be served, and would put live traffic into a fresh database
    // that asked for none; so the verdict is read here too.
    let served: HashSet<String> = {
        let guard = db.connection();
        repos::list_provider_probes(&guard)
            .into_iter()
            .filter(|probe| probe.reason == crate::provider_status::ProviderReason::Served.as_str())
            .map(|probe| probe.provider)
            .collect()
    };
    for entry in registry.iter() {
        if covered.contains(&entry.id) {
            continue;
        }
        if !crate::provider_status::is_keyless(entry.auth_type.as_deref()) {
            continue;
        }
        if !served.contains(&entry.id) {
            continue;
        }
        let base_url = if entry.id == "heterion-local" {
            local_keyless_base_url(registry).filter(|base_url| {
                crate::provider_status::keyless_candidate(
                    entry.format.as_deref(),
                    entry.auth_type.as_deref(),
                    Some(base_url),
                    entry.executor.as_deref(),
                    local_connected,
                ) && local_keyless_probe_served(&db.connection(), base_url)
            })
        } else {
            entry
                .base_url
                .as_deref()
                .and_then(crate::placeholders::expand_placeholders)
        };
        let Some(base_url) = base_url else {
            continue;
        };
        if catalog::measurability(
            entry.format.as_deref(),
            entry.executor.as_deref(),
            Some(&base_url),
        ) != catalog::Measurability::Http
        {
            continue;
        }
        targets.push(SyncTarget {
            provider: entry.id.clone(),
            format: entry.format.clone().unwrap_or_default(),
            base_url,
            model: entry.models.first().map(|model| model.id.clone()),
            connection_id: ANONYMOUS_CONNECTION.to_string(),
            // Keyless: no Authorization header is sent at all.
            token: String::new(),
            proxy_url: None,
            free_only: entry.free_only.unwrap_or(false),
        });
    }

    targets
}

/// Measure every provider that has a credential (one compatibility pass).
///
/// The running gateway shares one SyncCoordinator between startup, the manual
/// sync and the background loop, so overlapping passes coalesce. This helper
/// builds a throwaway coordinator for callers that just need one pass.
pub async fn sync_all(
    db: &heterion_router_db::Db,
    registry: &ProviderRegistry,
    crypto: Option<&heterion_router_crypto::FieldCrypto>,
    http: &reqwest::Client,
) -> Vec<SyncOutcome> {
    let coordinator = SyncCoordinator::new(8).with_dedup_window(0);
    coordinator
        .measure_all(db, registry, crypto, http)
        .await
        .into_iter()
        .map(|outcome| (*outcome).clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use heterion_router_db::{Db, repos};

    fn model(id: &str, kind: Option<&str>) -> CatalogModel {
        CatalogModel {
            id: id.to_string(),
            context_length: None,
            cost_input: None,
            kind: kind.map(str::to_string),
        }
    }

    fn connection_row(
        id: &str,
        provider: &str,
        active: bool,
        api_key: Option<&str>,
    ) -> repos::ConnectionRow {
        repos::ConnectionRow {
            id: id.to_string(),
            provider: provider.to_string(),
            auth_type: Some("apikey".to_string()),
            name: None,
            email: None,
            priority: 0,
            is_active: active,
            access_token: None,
            refresh_token: None,
            expires_at: None,
            api_key: api_key.map(str::to_string),
            proxy_url: None,
            proxy_enabled: true,
            provider_specific_data: None,
        }
    }

    fn empty_db() -> Db {
        let db = Db::open_in_memory().unwrap();
        db.migrate().unwrap();
        db
    }

    /// Plan §6.1: the pass covers every servable provider of the registry, not
    /// only the ones with a connection row. A keyless provider is servable only
    /// once its keyless probe said `served`; then it is fetched without a
    /// credential, under ANONYMOUS_CONNECTION.
    #[test]
    fn every_servable_keyless_provider_gets_a_target_without_a_credential() {
        let db = empty_db();
        let registry = ProviderRegistry::load();
        let candidates: Vec<&heterion_router_providers::ProviderEntry> = registry
            .iter()
            .filter(|entry| {
                crate::provider_status::is_keyless(entry.auth_type.as_deref())
                    && catalog::measurability(
                        entry.format.as_deref(),
                        entry.executor.as_deref(),
                        entry.base_url.as_deref(),
                    ) == catalog::Measurability::Http
            })
            .collect();
        assert!(
            candidates.len() >= 5,
            "the registry ships servable keyless providers, found {}",
            candidates.len()
        );
        {
            let guard = db.connection();
            for entry in &candidates {
                repos::upsert_provider_probe(
                    &guard,
                    &repos::ProviderProbeRow {
                        provider: entry.id.clone(),
                        url: if entry.id == "heterion-local" {
                            crate::openai::resolve_chat_url(entry.base_url.as_deref().unwrap())
                        } else {
                            "https://probe.test/v1/chat/completions".to_string()
                        },
                        status: Some(200),
                        reason: crate::provider_status::ProviderReason::Served
                            .as_str()
                            .to_string(),
                        body_excerpt: String::new(),
                        probed_at: "2026-12-11 00:00:00".to_string(),
                    },
                )
                .unwrap();
            }
        }

        let targets = sync_targets(&db, &registry, None);
        for entry in &candidates {
            let target = targets
                .iter()
                .find(|target| target.provider == entry.id)
                .unwrap_or_else(|| {
                    panic!(
                        "{} passed its keyless probe, but the pass does not measure it",
                        entry.id
                    )
                });
            assert_eq!(target.connection_id, ANONYMOUS_CONNECTION);
            assert!(
                target.token.is_empty(),
                "{} is keyless: the listing must carry no credential",
                entry.id
            );
        }
        assert!(
            targets
                .iter()
                .any(|target| target.provider == "heterion-local"),
            "the local reserve is listed without any connection row"
        );
    }

    #[test]
    fn startup_local_override_is_limited_to_loopback_http() {
        let registry = ProviderRegistry::load();
        for url in [
            "http://127.0.0.1:49152/v1",
            "https://[::1]:49152/v1",
            "http://localhost/v1",
        ] {
            assert_eq!(
                local_keyless_base_url_from(&registry, Some(url)).as_deref(),
                Some(url)
            );
        }
        for url in [
            "http://127.0.0.2/v1",
            "http://example.test/v1",
            "http://localhost:80@example.test/v1",
            "http://user@localhost/v1",
            "http://127.1/v1",
            "ftp://localhost/v1",
            "http://localhost/v1?query",
            "http://localhost/v1#fragment",
        ] {
            assert_eq!(
                local_keyless_base_url_from(&registry, Some(url)),
                None,
                "{url}"
            );
        }
        assert_eq!(
            local_keyless_base_url_from(&registry, Some("  ")).as_deref(),
            registry.base_url("heterion-local"),
        );
    }

    #[test]
    fn startup_local_sync_requires_evidence_for_the_effective_url() {
        let db = empty_db();
        let registry = ProviderRegistry::load();
        let mut probe = repos::ProviderProbeRow {
            provider: "heterion-local".to_string(),
            url: "http://127.0.0.1:49152/v1/chat/completions".to_string(),
            status: Some(200),
            reason: "served".to_string(),
            body_excerpt: String::new(),
            probed_at: String::new(),
        };
        repos::upsert_provider_probe(&db.connection(), &probe).unwrap();
        assert!(sync_targets(&db, &registry, None).is_empty());

        let base = registry.base_url("heterion-local").unwrap();
        probe.url = crate::openai::resolve_chat_url(base);
        repos::upsert_provider_probe(&db.connection(), &probe).unwrap();
        let targets = sync_targets(&db, &registry, None);
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].base_url, base);
        assert!(targets[0].token.is_empty());
        db.connection()
            .execute_batch("UPDATE provider_probes SET probed_at = datetime('now', '-25 hours')")
            .unwrap();
        assert!(sync_targets(&db, &registry, None).is_empty());
    }

    /// A keyless provider that failed its probe is not servable: the platform
    /// does not answer without a key, so there is nothing to list.
    #[test]
    fn a_keyless_provider_that_failed_its_probe_is_not_measured() {
        let db = empty_db();
        let registry = ProviderRegistry::load();
        let candidate = registry
            .iter()
            .find(|entry| {
                crate::provider_status::is_keyless(entry.auth_type.as_deref())
                    && catalog::measurability(
                        entry.format.as_deref(),
                        entry.executor.as_deref(),
                        entry.base_url.as_deref(),
                    ) == catalog::Measurability::Http
            })
            .expect("a keyless provider exists");
        {
            let guard = db.connection();
            repos::upsert_provider_probe(
                &guard,
                &repos::ProviderProbeRow {
                    provider: candidate.id.clone(),
                    url: "https://probe.test/v1/chat/completions".to_string(),
                    status: Some(401),
                    reason: crate::provider_status::ProviderReason::NeedsKey
                        .as_str()
                        .to_string(),
                    body_excerpt: String::new(),
                    probed_at: "2026-12-11 00:00:00".to_string(),
                },
            )
            .unwrap();
        }
        let targets = sync_targets(&db, &registry, None);
        assert!(
            !targets.iter().any(|target| target.provider == candidate.id),
            "a provider that wants a key is not served anonymously: {} measured",
            candidate.id
        );
    }
    /// Plan §6.1: a web page or a CLI has no models endpoint. Leaving it out
    /// is not an error — there is simply nothing to measure.
    #[test]
    fn a_web_or_cli_provider_is_not_measured_and_not_an_error() {
        let db = empty_db();
        let registry = ProviderRegistry::load();
        let targets = sync_targets(&db, &registry, None);

        for provider in ["duckduckgo-web", "zcode", "auggie"] {
            let entry = registry
                .get(provider)
                .unwrap_or_else(|| panic!("{provider} is in the registry"));
            assert_eq!(
                catalog::measurability(
                    entry.format.as_deref(),
                    entry.executor.as_deref(),
                    entry.base_url.as_deref(),
                ),
                catalog::Measurability::NotMeasurable,
                "{provider} has no models listing"
            );
            assert!(
                !targets.iter().any(|target| target.provider == provider),
                "{provider} must not be probed: a web answer measures nothing"
            );
        }
        // Codex keeps its own path: measured through an account, never
        // anonymously (ADR-037).
        assert!(!targets.iter().any(|target| target.provider == "codex"));
    }

    /// Plan §6.1: an apikey provider is measured only through an active
    /// connection — the credential is what opens its listing, and an inactive
    /// row is the operator deciding not to use it.
    #[test]
    fn an_apikey_provider_is_measured_only_with_an_active_connection() {
        let db = empty_db();
        let registry = ProviderRegistry::load();
        let candidates: Vec<_> = registry
            .iter()
            .filter(|entry| {
                entry.auth_type.as_deref() == Some("apikey")
                    && entry.executor.as_deref() == Some("default")
                    && entry
                        .base_url
                        .as_deref()
                        .is_some_and(|url| !url.contains('{'))
            })
            .take(2)
            .collect();
        assert_eq!(candidates.len(), 2, "the registry ships apikey providers");
        let (active, inactive) = (candidates[0], candidates[1]);
        {
            let guard = db.connection();
            repos::upsert_connection(
                &guard,
                &connection_row("conn-live", &active.id, true, Some("sk-live")),
            )
            .unwrap();
            repos::upsert_connection(
                &guard,
                &connection_row("conn-off", &inactive.id, false, Some("sk-off")),
            )
            .unwrap();
        }

        let targets = sync_targets(&db, &registry, None);
        let live: Vec<&SyncTarget> = targets
            .iter()
            .filter(|target| target.provider == active.id)
            .collect();
        assert_eq!(live.len(), 1, "one active connection, one measurement");
        assert_eq!(live[0].token, "sk-live");
        assert_eq!(live[0].connection_id, "conn-live");
        assert!(
            !targets.iter().any(|target| target.provider == inactive.id),
            "an inactive connection is measured by nobody: {} was measured",
            inactive.id
        );
    }

    /// AGENTS.md: a keyless backend sends no Authorization header. The
    /// catalogue request obeys it too.
    #[tokio::test]
    async fn a_keyless_listing_is_sent_without_a_bearer() {
        use wiremock::{
            Mock, MockServer, ResponseTemplate,
            matchers::{header_exists, method, path},
        };

        let upstream = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .and(header_exists("authorization"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(&upstream)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(
                ResponseTemplate::new(200).set_body_string(r#"{"data":[{"id":"openai-fast"}]}"#),
            )
            .mount(&upstream)
            .await;

        let http = reqwest::Client::new();
        let catalog = fetch_catalog(
            &http,
            "pollinations",
            Some("openai"),
            &format!("{}/v1", upstream.uri()),
            "",
        )
        .await
        .expect("an anonymous listing must be served");
        assert_eq!(catalog.len(), 1);
        upstream.verify().await;
    }

    #[test]
    fn failed_catalogue_write_remains_retryable() {
        let db = empty_db();
        let guard = db.connection();
        let outcome = SyncOutcome {
            provider: "example".into(),
            connection_id: "fixture".into(),
            catalog: Vec::new(),
            observed_catalog: vec![model("example-chat", None)],
            free_only: false,
            quota: None,
            error: None,
            measured_unix: unix_now() as i64,
            generation: 0,
        };
        guard.execute_batch("PRAGMA query_only=ON").unwrap();
        assert!(!store_locked(&guard, &outcome));
        guard.execute_batch("PRAGMA query_only=OFF").unwrap();
        assert!(repos::list_provider_catalog(&guard).is_empty());
        assert!(store_locked(&guard, &outcome));
        assert_eq!(repos::list_provider_catalog(&guard).len(), 1);
    }

    /// Plan §6.1: an unsupported model is recorded (the platform still lists
    /// it, and the UI shows it) but never admitted to the catalogue Auto
    /// plans against.
    #[test]
    fn an_unsupported_model_is_listed_but_never_admitted() {
        let db = empty_db();
        let outcome = SyncOutcome {
            provider: "sealion".to_string(),
            connection_id: "conn-1".to_string(),
            catalog: Vec::new(),
            observed_catalog: vec![model("GLM-5.3", None), model("BAAI/bge-m3", None)],
            free_only: false,
            quota: None,
            error: None,
            measured_unix: unix_now() as i64,
            generation: 0,
        };
        store_outcome(&db, &outcome);

        let guard = db.connection();
        let rows = repos::list_provider_catalog(&guard);
        assert_eq!(rows.len(), 2, "both models are recorded: {:?}", rows);
        let snapshot = repos::catalog_snapshot_evicted(&guard, false, 0);
        assert_eq!(
            snapshot.get("sealion").cloned().unwrap_or_default(),
            vec!["GLM-5.3".to_string()],
            "an embedding is visible but never offered"
        );
    }

    /// Plan §6.1 (R2a): a fresh listing publishes a new snapshot the router
    /// reads without a restart.
    #[test]
    fn a_newly_listed_model_is_published_without_a_restart() {
        let db = empty_db();
        let outcome = SyncOutcome {
            provider: "sambanova".to_string(),
            connection_id: "conn-1".to_string(),
            catalog: Vec::new(),
            observed_catalog: vec![model("GLM-5.3", None), model("glm-6-preview", None)],
            free_only: false,
            quota: None,
            error: None,
            measured_unix: unix_now() as i64,
            generation: 0,
        };
        store_outcome(&db, &outcome);

        let health = ProviderHealth::default();
        let models = live_catalog(&db, &health);
        let state = catalog::CatalogState::new();
        let generation = state.publish(models);
        assert_eq!(generation, 1);
        let snapshot = state.snapshot();
        let published = snapshot
            .models
            .get("sambanova")
            .cloned()
            .unwrap_or_default();
        assert!(
            published.contains(&"glm-6-preview".to_string()),
            "a model listed now is offered now: {published:?}"
        );
    }

    #[test]
    fn catalog_auto_fetch_config_defaults_and_bounds() {
        assert!(catalog_auto_fetch_enabled_from(None));
        assert!(catalog_auto_fetch_enabled_from(Some("yes")));
        assert!(!catalog_auto_fetch_enabled_from(Some("off")));
        assert!(!catalog_auto_fetch_enabled_from(Some(" 0 ")));
        assert_eq!(
            catalog_fetch_interval_secs_from(None),
            DEFAULT_CATALOG_FETCH_SECS
        );
        assert_eq!(catalog_fetch_interval_secs_from(Some("5")), 60);
        assert_eq!(catalog_fetch_interval_secs_from(Some("abc")), 900);
        assert_eq!(catalog_fetch_interval_secs_from(Some("120")), 120);
    }

    #[tokio::test]
    async fn catalog_only_pass_never_calls_chat_or_quota() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{"id": "listed-new-1"}, {"id": "listed-new-2"}]
            })))
            .expect(1)
            .mount(&server)
            .await;
        // Any generation attempt during a model-list auto-fetch is a bug.
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(&server)
            .await;

        let db = empty_db();
        let coordinator = SyncCoordinator::new(4);
        let target = SyncTarget {
            provider: "sambanova".to_string(),
            format: "openai".to_string(),
            base_url: server.uri(),
            model: Some("listed-new-1".to_string()),
            connection_id: "conn-live".to_string(),
            token: "test-token".to_string(),
            proxy_url: None,
            free_only: false,
        };
        let outcomes = coordinator
            .measure_catalog_only(&db, vec![target], &reqwest::Client::new())
            .await;
        assert_eq!(outcomes.len(), 1);
        assert!(
            outcomes[0].error.is_none(),
            "listing succeeded: {:?}",
            outcomes[0].error
        );
        assert!(outcomes[0].quota.is_none());
        server.verify().await;

        let snapshot = live_catalog(&db, &coordinator.health());
        let listed = snapshot.get("sambanova").cloned().unwrap_or_default();
        assert!(
            listed.contains(&"listed-new-1".to_string()),
            "published: {listed:?}"
        );
        assert!(listed.contains(&"listed-new-2".to_string()));
        let guard = db.connection();
        let quota_rows: i64 = guard
            .query_row(
                "SELECT count(*) FROM quota_snapshots WHERE provider = 'sambanova'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(quota_rows, 0, "catalog-only pass writes no quota snapshots");
    }

    #[tokio::test]
    async fn catalog_only_network_failure_keeps_previous_models() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{"id": "still-good"}]
            })))
            .mount(&server)
            .await;
        let db = empty_db();
        let coordinator = SyncCoordinator::new(2);
        let target = SyncTarget {
            provider: "sambanova".to_string(),
            format: "openai".to_string(),
            base_url: server.uri(),
            model: None,
            connection_id: "conn-1".to_string(),
            token: "test-token".to_string(),
            proxy_url: None,
            free_only: false,
        };
        let http = reqwest::Client::new();
        coordinator
            .measure_catalog_only(&db, vec![target.clone()], &http)
            .await;
        assert!(
            live_catalog(&db, &coordinator.health())
                .get("sambanova")
                .is_some_and(|m| m.contains(&"still-good".to_string()))
        );

        // Simulate VPN-off / unreachable upstream: fresh listing fails.
        server.reset().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(503).set_body_string("offline"))
            .mount(&server)
            .await;
        let failed = coordinator
            .measure_catalog_only(&db, vec![target], &http)
            .await;
        assert!(failed[0].error.is_some());
        assert!(failed[0].observed_catalog.is_empty());
        assert!(
            live_catalog(&db, &coordinator.health())
                .get("sambanova")
                .is_some_and(|m| m.contains(&"still-good".to_string())),
            "failed fetch must not evict the last committed model list"
        );
    }

    #[tokio::test]
    async fn catalog_auto_fetch_is_not_blocked_by_busy_quota_probes() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{"id": "fresh-despite-quota-probes"}]
            })))
            .expect(1)
            .mount(&server)
            .await;
        let db = empty_db();
        let coordinator = SyncCoordinator::new(2);
        let target = SyncTarget {
            provider: "sambanova".to_string(),
            format: "openai".to_string(),
            base_url: server.uri(),
            model: None,
            connection_id: "conn-busy".to_string(),
            token: "test-token".to_string(),
            proxy_url: None,
            free_only: false,
        };
        // Simulate a startup quota-probe wave holding every quota permit and
        // the per-key quota state mutex while its network call hangs.
        let _held_permits = coordinator
            .permits
            .clone()
            .acquire_many_owned(coordinator.limit() as u32)
            .await
            .unwrap();
        let key_state = coordinator.key_state(&target.key());
        let _held_key_lock = key_state.lock().await;
        let outcomes = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            coordinator.measure_catalog_only(&db, vec![target], &reqwest::Client::new()),
        )
        .await
        .expect("catalog auto-fetch must not wait for quota permits or key mutexes")
        .into_iter();
        for o in outcomes {
            assert!(o.error.is_none(), "listing error: {:?}", o.error);
        }
        server.verify().await;
    }
}
