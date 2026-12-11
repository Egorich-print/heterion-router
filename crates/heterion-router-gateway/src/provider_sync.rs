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
use crate::provider_status::{FailureClass, ProviderHealth};
use crate::quota::{self, QuotaReading};
use futures::StreamExt;
use heterion_router_db::repos;
use heterion_router_providers::ProviderRegistry;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use tokio::sync::{Mutex as AsyncMutex, Semaphore};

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
}

/// The models a platform lists, fetched with `token`.
pub async fn fetch_catalog(
    http: &reqwest::Client,
    provider: &str,
    format: Option<&str>,
    base_url: &str,
    token: &str,
) -> Result<Vec<CatalogModel>, String> {
    let Some(url) = catalog::models_url(format, base_url) else {
        return Err("the provider declares no models endpoint".to_string());
    };
    let mut request = http.get(&url);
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
    Ok(catalog::parse_catalog(&body))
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
    let body = response
        .text()
        .await
        .map_err(|error| format!("catalogue answer unreadable: {error}"))?;
    Ok(crate::catalog::parse_codex_catalog(&body))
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
    last: Option<(u64, Arc<SyncOutcome>)>,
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
    /// flight: its late result may update the catalogue history (guarded by
    /// the observation time) but must not reopen the route's health.
    pub fn invalidate_credential(&self, provider: &str, connection: Option<&str>) {
        let key = match connection {
            Some(connection) => format!("{provider}|{connection}"),
            None => format!("{provider}|anonymous"),
        };
        let mut generations = match self.generations.lock() {
            Ok(generations) => generations,
            Err(poisoned) => poisoned.into_inner(),
        };
        let generation = generations.entry(key).or_insert(0);
        *generation = generation.saturating_add(1);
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
        let key = target.key();
        let state = self.key_state(&key);
        let mut guard = state.lock().await;
        let now = unix_now();
        if let Some((at, outcome)) = guard.last.as_ref()
            && now.saturating_sub(*at) < self.dedup_secs
        {
            return outcome.clone();
        }
        let generation = self.generation(&key);
        let permit = self
            .permits
            .clone()
            .acquire_owned()
            .await
            .expect("the coordinator semaphore is never closed");
        let outcome = Arc::new(sync_connection(http, &target).await);
        drop(permit);
        guard.last = Some((now, outcome.clone()));
        self.record(&key, target.base_interval_secs(), outcome.error.is_none());
        // A credential change during the measurement revokes its verdict: the
        // late result of the old generation must not reopen the route.
        if self.generation(&key) == generation {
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
        let mut seen = HashSet::new();
        let targets: Vec<SyncTarget> = targets
            .into_iter()
            .filter(|target| seen.insert(target.key()))
            .collect();
        let outcomes: Vec<Arc<SyncOutcome>> = futures::stream::iter(targets)
            .map(|target| async move { self.measure(http, target).await })
            .buffer_unordered(self.limit)
            .collect()
            .await;
        for outcome in &outcomes {
            store_outcome(db, outcome);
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
        self.measure_targets(db, sync_targets(db, registry, crypto), http)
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
}

/// Measure one connection: its catalogue and its quota.
pub async fn sync_connection(http: &reqwest::Client, target: &SyncTarget) -> SyncOutcome {
    let SyncTarget {
        provider,
        format,
        base_url,
        model,
        connection_id,
        token,
        proxy_url,
        free_only,
    } = target;
    // Codex publishes its catalogue on its own backend path, and the account
    // is pinned to an egress; the generic /models probe would do neither.
    let catalog = if provider == "codex" {
        fetch_codex_catalog(base_url, token, proxy_url.as_deref()).await
    } else {
        fetch_catalog(http, provider, Some(format.as_str()), base_url, token).await
    };
    let (observed_catalog, error) = match catalog {
        Ok(catalog) => (catalog, None),
        Err(error) => (Vec::new(), Some(error)),
    };
    // An anonymous area serves the models it prices at zero and refuses the
    // rest with `401 Missing API key` (OpenCode Zen, probed live 2026-11-20).
    // Keeping the priced models out of the catalogue keeps them out of the
    // ladder too: a model that cannot answer must not be offered.
    //
    // The filter is applied to a copy: the stored measurement keeps the full
    // listing, so a paid model that leaves the free slice is not mistaken for
    // a model that disappeared (ADR-034).
    let catalog = if *free_only {
        only_free(observed_catalog.clone())
    } else {
        observed_catalog.clone()
    };

    // The model the registry names comes first; the platform's own catalogue
    // follows it, because the registry still lists models the platform retired
    // (llm7, nvidia — measured 17.11.2026).
    let mut candidates: Vec<String> = Vec::new();
    if let Some(model) = model.as_ref() {
        candidates.push(model.clone());
    }
    for entry in catalog.iter().take(CATALOG_CANDIDATES) {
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
    let error = match (error, &quota) {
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
    }
}

/// Store a measurement: the catalogue in `provider_catalog`, the quota in
/// `quota_snapshots` (the history table).
pub fn store_outcome(db: &heterion_router_db::Db, outcome: &SyncOutcome) {
    let guard = db.connection();
    // Only a non-empty authoritative listing is evidence. A failed, empty or
    // unreadable answer changes nothing: absence needs two consecutive fresh
    // misses, and a failure is not one of them (ADR-034).
    if !outcome.observed_catalog.is_empty() {
        let models: Vec<(String, Option<i64>, bool)> = outcome
            .observed_catalog
            .iter()
            .map(|model| {
                (
                    model.id.clone(),
                    model.context_length,
                    !outcome.free_only || model.is_free(),
                )
            })
            .collect();
        let observed_unix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs() as i64)
            .unwrap_or(0);
        let observation = repos::CatalogObservation {
            provider: &outcome.provider,
            connection_id: &outcome.connection_id,
            observed_unix,
            models: &models,
        };
        if let Err(error) = repos::record_catalog_observation(&guard, &observation) {
            tracing::warn!(
                provider = %outcome.provider,
                connection_id = %outcome.connection_id,
                "catalogue write failed: {error}"
            );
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
        if let Err(error) = repos::insert_quota_snapshot(&guard, &row) {
            tracing::warn!(
                provider = %outcome.provider,
                connection_id = %outcome.connection_id,
                "quota reading write failed: {error}"
            );
        }
    }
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

/// The connections one measurement pass covers.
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

    let mut targets: Vec<SyncTarget> = Vec::new();
    for connection in connections {
        if !connection.is_active {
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
