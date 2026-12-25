//! Routing backend: model-based selection with failover.
//!
//! A [`RoutingBackend`] holds named backends, asks the [`Router`] which to
//! try for a model, skips tripped breakers, and falls back on failure for
//! non-streaming requests. Streaming uses the first allowed backend (no
//! mid-stream failover yet). Because the router dispatches to backends that
//! do the real serving, it also records which one served each request, keyed
//! by the gateway's request token, so usage rows name a provider instead of
//! `routing`.

use std::borrow::Borrow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use dashmap::DashMap;
use futures::StreamExt;
use heterion_router_core::{ChatCompletionRequest, ChatCompletionResponse, GatewayError};
use heterion_router_db::Db;
use heterion_router_providers::ProviderRegistry;
use heterion_router_routing::{BreakerSet, Router};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

use crate::auto_intelligence::{self, CostClass};
use crate::backend::{
    ATTRIBUTION_TOKEN, Attribution, ChatBackend, ChunkStream, FailedAttempt, request_token,
};
use crate::capabilities::{CapabilityStore, ModelCapabilities, ladder_priority};
use crate::combos::{ComboConfig, WeightedStep, load_combos, plan_weighted_steps};
use crate::model_spec::{ModelSpec, ModelTier, ToolSupport};
use crate::resilience::{ModelQualityTracker, ProviderCooldownSet};
use crate::spread;
use crate::task_class::{self, TaskClass, TaskDemand};
use crate::trust::TrustStore;
use crate::upstream_status_or_recovered;

/// How many finished requests keep an attribution for. Bounded so a request
/// that is never booked (a `no_log` key) cannot grow the ring without limit.
const ATTRIBUTION_SLOTS: usize = 256;

/// The model ids the Switchyard router serves itself: the canonical
/// `heterion-router/auto` and its `auto` alias.
///
/// Both are virtual: the router picks a real candidate per request, so the
/// model that answered is reported in the `x-router-model-used` header and in
/// `call_logs`, while the body carries the name the client asked for.
pub fn is_auto_model(model: &str) -> bool {
    model == "heterion-router/auto"
        || model == "auto"
        || model.starts_with("auto/")
        || model.starts_with("heterion-router/auto/")
}

/// `auto/<class>` alias (e.g. `auto/review`, `auto/edit`): the client states the
/// task class explicitly instead of letting the heuristic guess. The suffix must
/// parse as a known TaskClass; anything else stays a plain (unknown) auto request.
pub fn auto_class_override(model: &str) -> Option<crate::task_class::TaskClass> {
    let rest = model
        .strip_prefix("heterion-router/auto/")
        .or_else(|| model.strip_prefix("auto/"))?;
    crate::task_class::TaskClass::parse_hint(rest)
}

/// Whether a base URL points at this machine.
///
/// The local reserve is keyless *and* loopback: a keyless web executor is
/// still a third-party area and must never be treated as the machine's own.
fn is_loopback_url(url: &str) -> bool {
    let Some((_, rest)) = url.split_once("://") else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or("");
    let host = if let Some(stripped) = authority.strip_prefix('[') {
        stripped.split(']').next().unwrap_or("")
    } else {
        authority.split(':').next().unwrap_or("")
    };
    matches!(host, "127.0.0.1" | "localhost" | "::1")
}

/// The tenant a request is scoped to (its api key id, or anonymous).
fn tenant_of(request: &ChatCompletionRequest) -> &str {
    request
        .extra
        .get(crate::sticky::STICKY_TENANT_FIELD)
        .and_then(serde_json::Value::as_str)
        .unwrap_or("anonymous")
}

/// Sort scored candidates by what they are worth right now.
fn sort_by_effective<T>(rows: &mut [Scored<T>]) {
    rows.sort_by(|a, b| {
        b.effective
            .partial_cmp(&a.effective)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
}

/// Everything one request needs before the first attempt.
#[derive(Debug, Clone)]
pub struct Plan {
    /// Retry/failover settings from the combo row, defaults otherwise.
    pub config: ComboConfig,
    /// Ordered `(backend, model)` attempts; empty means "nothing can serve it".
    pub steps: Vec<(String, String)>,
    /// Combo the request is served through, when it is served through one.
    pub combo_name: Option<String>,
    /// The conversation binding this plan was built for (ADR-033).
    ///
    /// Present only for an `auto` plan with the sticky layer attached; a
    /// direct call or an explicit combo never carries one.
    pub sticky: Option<crate::sticky::StickyTicket>,
}

/// Candidate specification for Switchyard dynamic auto-routing.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AutoCandidate {
    /// Provider identifier matching backend map keys (e.g. "gemini", "agentrouter", "mistral").
    pub provider: &'static str,
    /// Model identifier passed to upstream provider (e.g. "gemini-3-flash-preview").
    pub model: &'static str,
    /// Base priority score according to capability tier:
    /// - Tier 1: 300, 290, 280
    /// - Tier 2: 200, 190
    /// - Tier 3: 100, 90
    pub base_priority: f64,
}

/// One candidate of the `auto` plan, with the numbers that decided it.
///
/// The plan says which models are tried and in which order; this says *why*.
/// An operator who asks "why does this model never answer" gets the base
/// priority, the quality score, the availability state, the soft cooldown
/// factor and — when the candidate was dropped — the reason.
#[derive(Debug, Clone, serde::Serialize)]
pub struct PlanCandidate {
    /// Provider id, as the backend map knows it.
    pub provider: String,
    /// Model id, as the provider knows it.
    pub model: String,
    /// The intrinsic priority of the model, after the stage weight.
    pub base_priority: f64,
    /// The quality score the tracker holds for the model.
    pub quality_score: f64,
    /// 1.0 when the model can serve right now, 0.0 in cooldown or breaker.
    pub availability: f64,
    /// The rotation factor: a model that just served ranks lower for a while.
    pub soft_cooldown: f64,
    /// The resulting effective priority — what the plan sorts by.
    pub effective: f64,
    /// Why the candidate is not in the plan; empty when it is.
    ///
    /// `no_backend`, `no_vision`, `no_tools`, `pseudo_tools`, `context`,
    /// `cooldown`, `breaker`, `zero_score`.
    pub excluded: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub intelligence: Option<PlanIntelligence>,
    #[serde(skip)]
    selection_cost: Option<CostClass>,
}

/// Decision inputs, from the same snapshot used to build the plan.
#[derive(Debug, Clone, serde::Serialize)]
pub struct PlanIntelligence {
    pub task_class: TaskClass,
    pub primary_dimension: Option<String>,
    pub dimensions: Vec<PlanDimension>,
    pub band: Option<usize>,
    pub cost_class: CostClass,
    pub cost_estimate: Option<f64>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct PlanDimension {
    pub dimension: String,
    pub minimum: f64,
    pub score: Option<f64>,
    pub freshness: crate::intelligence::Freshness,
    pub source: Option<String>,
    pub source_url: Option<String>,
    pub as_of: Option<String>,
}

/// Canonical dynamic priority ladder table according to NVIDIA Switchyard specifications.
pub const DEFAULT_AUTO_CANDIDATES: &[AutoCandidate] = &[
    // Tier 1: Flagships / Deep Reasoning & High Context
    AutoCandidate {
        provider: "gemini",
        model: "gemini-3-flash-preview",
        base_priority: 300.0,
    },
    AutoCandidate {
        provider: "agentrouter",
        model: "gpt-5.6-sol",
        base_priority: 290.0,
    },
    AutoCandidate {
        provider: "agentrouter",
        model: "gpt-6.1-sol",
        base_priority: 280.0,
    },
    // Tier 2: Workhorses / Specialized Coding & 262k
    AutoCandidate {
        provider: "mistral",
        model: "codestral-latest",
        base_priority: 200.0,
    },
    AutoCandidate {
        provider: "gemini",
        model: "gemma-4-26b-a4b-it",
        base_priority: 190.0,
    },
    // Tier 3: Fast Execution / High-Quota Protectors
    AutoCandidate {
        provider: "gemini",
        model: "gemini-3.5-flash-lite",
        base_priority: 100.0,
    },
    AutoCandidate {
        provider: "gemini",
        model: "gemini-3.1-flash-lite",
        base_priority: 90.0,
    },
];

/// The combo name a Switchyard plan books its attempts under.
pub const AUTO_COMBO_NAME: &str = "heterion-router/auto";

/// Base priority of the unified pool's long tail: every live provider model
/// that is not part of the curated ladder.
///
/// The tail sits below Tier 3 (90) on purpose: the curated ladder keeps its
/// contract, and the tail is what makes the pool *unified* — a model the
/// operator connected but nobody curated is still reachable through `auto`,
/// ranked last and demoted by the quality tracker the moment it misbehaves.
pub const AUTO_TAIL_BASE_PRIORITY: f64 = 50.0;

/// How long a model keeps a reduced priority after it served a request.
///
/// The soft cooldown is the rotation: the best model answers, cools down for
/// a moment, and the next one in the ladder takes the next request. Nothing
/// about the model changes — its class, context and capabilities stay — it is
/// only temporarily pushed down, so it comes back exactly where it was.
pub const AUTO_SOFT_COOLDOWN_SECS: u64 = 45;

/// How long a model that failed keeps its demotion.
///
/// Twice the rotation window: a model whose id the provider does not serve
/// (or whose answers are broken) stays down long enough that the next
/// requests do not start with it — but it comes back, with all its
/// properties, when the window is over.
pub const AUTO_FAILURE_COOLDOWN_SECS: u64 = 120;

/// How much of its priority a failed model keeps on its first failure.
///
/// A tenth: enough to put the model below everything else in the pool — the
/// plain tail sits at 50, so a failed candidate of 300 points lands at 30.
/// The model is not thrown out of the pool: it comes back when the window is
/// over, with all its properties.
pub const AUTO_FAILURE_FACTOR: f64 = 0.1;

/// How many upstream calls one `auto` request may make.
///
/// The pool is the whole live catalogue; the budget is what keeps a request
/// from walking every dead model in it one by one. A model that fails decays
/// in the quality tracker, so the next request starts further down the tail —
/// the pool rotates instead of hammering the same head.
pub const AUTO_MAX_ATTEMPTS: usize = 24;

/// How close a candidate must stand to the head of the ladder to share the
/// traffic with it.
///
/// The peers of the head are the models of its class that are almost as good
/// as it. A candidate far below the head is a fallback, not a peer: it must
/// not take the head away from a better model just because they belong to
/// the same class.
pub const AUTO_SPREAD_PEER_RATIO: f64 = 0.8;

/// When a model served, and how often inside the cooldown window.
#[derive(Debug, Clone, Copy)]
struct ServeRecord {
    /// When it served last.
    last: Instant,
    /// How many times it served inside the current window.
    count: u32,
    /// How many times it failed inside the failure window.
    fails: u32,
    /// When it failed last.
    last_fail: Instant,
}

struct PoolSnapshot {
    catalog: Arc<crate::catalog::CatalogSnapshot>,
    candidates: Arc<Vec<PoolCandidate>>,
}

/// One entry of the unified Switchyard pool.
#[derive(Debug, Clone, PartialEq)]
struct PoolCandidate {
    curated: bool,
    /// Backend name (provider id) the candidate dispatches to.
    provider: String,
    /// Bare model id passed upstream.
    model: String,
    /// Priority before quality and availability are applied.
    base_priority: f64,
    /// Served by the web executor: a browser session that answers with page
    /// text and has no tool head at all.
    web_executor: bool,
    capabilities: Option<ModelCapabilities>,
}

struct EvaluatedCandidate<'a> {
    observations: Option<&'a crate::intelligence::Dimensions>,
    item: PlanCandidate,
    spec: ModelSpec,
    capabilities: Option<ModelCapabilities>,
}

impl Borrow<PlanCandidate> for EvaluatedCandidate<'_> {
    fn borrow(&self) -> &PlanCandidate {
        &self.item
    }
}

/// One scored candidate of the `auto` plan: the candidate plus the numbers
/// that decided its place.
///
/// The plan says which models are tried and in which order; this carries the
/// numbers the spread needs — what the candidate is worth, what it is worth
/// intrinsically, which class it belongs to and whether it just served.
#[derive(Debug, Clone)]
struct Scored<T> {
    /// The candidate itself: a step for the plan, a row for the debug view.
    item: T,
    /// What the candidate is worth right now.
    effective: f64,
    /// The intrinsic priority of the candidate.
    base_priority: f64,
    /// The class of the candidate.
    tier: ModelTier,
    /// Whether the candidate served recently.
    ///
    /// The rotation demotes such a candidate, and the traffic must not go
    /// straight back to it.
    cooling: bool,
}

impl<T> Borrow<T> for Scored<T> {
    fn borrow(&self) -> &T {
        &self.item
    }
}

/// Explicit operator override for `auto` provider admission.
///
/// Off by default, so ADR-035 free-only admission and ADR-038 cost scopes
/// keep their contract. When `HETERION_ROUTER_AUTO_ALLOW_ALL_PROVIDERS` is
/// truthy, `auto` admits every live provider except the comma-separated ids
/// in `HETERION_ROUTER_AUTO_EXCLUDE_PROVIDERS`.
#[derive(Debug, Clone, Default)]
struct AutoProviderOverride {
    allow_all: bool,
    excluded: HashSet<String>,
}

impl AutoProviderOverride {
    fn from_env() -> Self {
        let allow_all =
            std::env::var("HETERION_ROUTER_AUTO_ALLOW_ALL_PROVIDERS").is_ok_and(|value| {
                matches!(
                    value.trim().to_ascii_lowercase().as_str(),
                    "1" | "true" | "yes" | "on"
                )
            });
        let excluded = std::env::var("HETERION_ROUTER_AUTO_EXCLUDE_PROVIDERS")
            .map(|value| {
                value
                    .split(',')
                    .map(|item| item.trim().to_ascii_lowercase())
                    .filter(|item| !item.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        Self {
            allow_all,
            excluded,
        }
    }

    fn excludes(&self, provider: &str) -> bool {
        self.excluded.contains(&provider.to_ascii_lowercase())
    }
}

/// Explicit, local-stand configuration; independent of legacy intelligence routing.
#[derive(Clone, Default)]
pub enum AutoSelectionMode {
    #[default]
    Off,
    Shadow(Arc<AutoSelectionEvidence>),
    Apply(Arc<AutoSelectionEvidence>),
}

/// The stand resolves the exact dispatched variant from its frozen configuration.
/// Return None if any part is unknown. This resolver must not perform I/O.
pub type AutoVariantResolver =
    fn(&ChatCompletionRequest, &str, &str) -> Option<auto_intelligence::VariantKey<'static>>;

/// Trusted, preloaded W1 evidence, never read from a request or loaded per plan.
pub struct AutoSelectionEvidence {
    pub policies: BTreeMap<TaskClass, auto_intelligence::B1Policy<'static>>,
    pub variants: AutoVariantResolver,
    pub profiles:
        BTreeMap<auto_intelligence::ProfileKey<'static>, auto_intelligence::BinaryEvidence>,
}

/// Both orders use the same admitted rows. Ranking indices are into baseline.
#[derive(Debug)]
pub struct AutoSelectionComparison {
    pub assessment: task_class::TaskAssessment,
    pub baseline: Vec<(String, String)>,
    pub ranking: auto_intelligence::B1Ranking,
    /// A candidate that cannot satisfy B1 stays at its B0 position.
    pub insufficient: Vec<Option<&'static str>>,
}

/// Backend router with failover.
#[derive(Clone)]
pub struct RoutingBackend {
    backends: Arc<HashMap<String, Arc<dyn ChatBackend>>>,
    router: Arc<Router>,
    breakers: Arc<Mutex<BreakerSet>>,
    db: Option<Arc<Db>>,
    registry: Option<Arc<ProviderRegistry>>,
    /// What each model can do — the ladder's intrinsic input.
    capabilities: Option<Arc<CapabilityStore>>,
    /// Which models the router has actually talked to.
    ///
    /// A model the platform merely *lists* may answer `404`; the trust store
    /// keeps such an unverified model from pushing a model we know works out
    /// of the head of the ladder.
    trust: Option<Arc<TrustStore>>,
    /// Whether the rotation layer is on: a model that just served drops down
    /// softly, so the next request goes to the next rung of the ladder.
    ///
    /// The layer is orthogonal to the ladder itself: the ladder says which
    /// model is *best suited*, the rotation says who answers *now*. Contracts
    /// that pin the ladder order switch the rotation off explicitly; the
    /// running gateway always has it on.
    rotation: bool,
    /// Whether the vision relay is on: a request with images that lands on a
    /// model which cannot see them is served through a borrowed description.
    vision_relay: bool,
    /// Whether the relay may also *save* tokens: a model that can see the
    /// picture hands it to a cheaper vision model first and receives the
    /// description instead of the image.
    ///
    /// Off by default — the target then loses the picture's detail, which is
    /// a trade the operator has to opt into.
    vision_saving: bool,
    /// When each model served and how often (`provider/model` → record).
    served_at: Arc<DashMap<String, ServeRecord>>,
    /// Who served which request: `request token -> Attribution`.
    ///
    /// Keyed rather than a single "last served" slot, because concurrent
    /// requests would otherwise read each other's provider.
    attributions: Arc<Mutex<Vec<(String, Attribution)>>>,
    /// The upstream calls that failed inside a failover plan:
    /// `request token -> the attempts, in the order they failed`.
    ///
    /// The journal writes one row per failed call, so "which provider refused
    /// us and with what" is readable from `call_logs` alone. The request that
    /// eventually succeeded keeps its own row; a request that failed entirely
    /// is described by these rows instead of one summary row.
    ///
    /// Bounded like the attributions: a request that is never booked (a
    /// `no_log` key) must not grow the ring without limit.
    failed_attempts: Arc<Mutex<FailedAttempts>>,
    cooldowns: Arc<ProviderCooldownSet>,
    quality_tracker: Arc<ModelQualityTracker>,
    /// The model catalogue each platform published, as measured.
    ///
    /// The registry is the curated list; this is what the platforms said
    /// today (`provider_catalog` in the database). A model the platform lists
    /// and the registry has never heard of is reachable through `auto` — but
    /// only as an unverified tail candidate, so a model that answers `404`
    /// cannot push a model we know works out of the head of the ladder.
    catalog: Arc<crate::catalog::CatalogState>,
    pool_cache: Arc<std::sync::Mutex<Option<PoolSnapshot>>>,
    /// Operator override that opens Auto to all live providers except the
    /// configured exclusions; disabled unless set in the environment.
    auto_provider_override: AutoProviderOverride,
    /// Escalation switch: `HETERION_ROUTER_AUTO_ESCALATION` set to `0`, `false`,
    /// `no` or `off` turns the rule router off; the ladder keeps its
    /// default head. Default on.
    auto_escalation: bool,
    /// The no-charge admission for `auto` (ADR-035).
    ///
    /// `None` until the running gateway attaches it: synthetic test backends
    /// cannot bill anyone, while live traffic must never leave without the
    /// evidence check. `main` attaches it before serving.
    free_gate: Option<crate::free_routes::FreeGate>,
    /// Intelligence records; each Auto plan reads one current immutable snapshot.
    intelligence: Arc<Mutex<Arc<crate::intelligence::IntelligenceStore>>>,
    /// Captured per-router so tests can inject the opt-in without mutating process env.
    intelligence_routing: auto_intelligence::Config,
    /// Manual capability-level table overrides AA demand minimums (T07/T09).
    manual_levels: bool,
    auto_selection_mode: AutoSelectionMode,
    /// Conversation bindings (ADR-033); absent when the layer is off.
    sticky: Option<Arc<crate::sticky::StickyStore>>,
}

/// The ladder's class as a number: the lower the class, the cheaper the model.
fn class_rank(tier: ModelTier) -> u8 {
    match tier {
        ModelTier::Fallback => 0,
        ModelTier::FastExecution => 1,
        ModelTier::FrontierReasoning => 2,
    }
}

/// The smallest window a model may have and still be a model.
///
/// Below it the id is a router alias (`auto`, `auto:free`), not a model: the
/// platform picks a model per request, and for some of them an image is
/// refused outright.
const MIN_MODEL_WINDOW: u32 = 4096;

/// How many models the relay may ask to describe a picture.
///
/// One failure must not cost the relay: the next candidate gets the picture.
const VISION_RELAY_DESCRIBERS: usize = 3;

/// Utility endpoints in a platform catalogue (embeddings, speech, images,
/// moderation, batch variants) are not chat candidates for `auto`. The
/// catalogue at large is admitted: the curated ladder stays ahead through
/// its priority, and the quality/trust layers demote models that fail.
fn is_auto_catalog_utility(model: &str) -> bool {
    let lower = if model.bytes().any(|byte| byte.is_ascii_uppercase()) {
        std::borrow::Cow::Owned(model.to_ascii_lowercase())
    } else {
        std::borrow::Cow::Borrowed(model)
    };
    if lower.ends_with(":batch") || lower.ends_with(":tee") {
        return true;
    }
    const UTILITY_TOKENS: &[&str] = &[
        "embed",
        "whisper",
        "tts",
        "text-to-speech",
        "speech",
        "audio",
        "transcri",
        "rerank",
        "moderation",
        "image",
        "dall-e",
        "dalle",
        "stable-diffusion",
        "sdxl",
        "flux",
        "midjourney",
        "video",
        "sora",
        "veo",
        "kling",
        "runway",
        "ocr",
        "bge-",
        "e5-",
        "gte-",
        "clip",
        "nomic",
        "jina",
        "voyage",
        "guard",
        "shield",
        "classifier",
        "safety",
        "yolo",
        "detect",
        "segmentation",
        "upscal",
        "voice",
        "music",
        "suno",
        "parakeet",
        "canary",
        "diariz",
        "search",
    ];
    static FINDERS: std::sync::LazyLock<Vec<memchr::memmem::Finder<'static>>> =
        std::sync::LazyLock::new(|| {
            UTILITY_TOKENS
                .iter()
                .map(memchr::memmem::Finder::new)
                .collect()
        });
    FINDERS
        .iter()
        .any(|finder| finder.find(lower.as_bytes()).is_some())
}

/// Whether a failure means the backend itself is unhealthy.
///
/// A provider answering 4xx — "model not found", "no access", "bad payload" —
/// is healthy: it served the request, it just refused it. Tripping its breaker
/// over one dead model id takes every *other* model on that provider down for
/// the whole cooldown, which is how a single stale combo entry used to disable
/// a working provider.
fn is_backend_outage(error: &GatewayError) -> bool {
    match error {
        GatewayError::Upstream(message) => match upstream_status_or_recovered(message) {
            Some(status) => status >= 500,
            // No status means the call never landed (transport, DNS, TLS,
            // exhausted credentials): the backend is unreachable.
            None => true,
        },
        // Nothing-to-serve is a routing outcome, not a backend fault, and a
        // dead proxy says nothing about the provider behind it.
        GatewayError::UnknownModel(_)
        | GatewayError::InvalidRequest(_)
        | GatewayError::Egress(_) => false,
    }
}

/// Error for a plan that exists but is entirely in breaker cooldown.
fn all_candidates_tripped(model: &str) -> GatewayError {
    GatewayError::Upstream(format!(
        "{model}: every candidate backend is in breaker cooldown after recent failures; retry shortly"
    ))
}

/// Error for a model no configured backend can serve at all.
fn no_candidate(model: &str) -> GatewayError {
    GatewayError::UnknownModel(format!(
        "{model} (no backend can serve it; check the combo entries or provider credentials)"
    ))
}

fn context_request(
    request: &ChatCompletionRequest,
    native_responses: bool,
) -> ChatCompletionRequest {
    let mut candidate = request.clone();
    // Chat and its translators send messages; only native Responses sends input.
    if !native_responses {
        candidate.responses_input = None;
    }
    candidate
}

fn prepare_candidate(
    request: &ChatCompletionRequest,
    limit: u32,
    native_responses: bool,
) -> Result<(ChatCompletionRequest, Option<u32>), &'static str> {
    use crate::context_pruner::{fast_estimate_tokens, prepare_context};
    let mut candidate = context_request(request, native_responses);
    let before = fast_estimate_tokens(&candidate);
    prepare_context(&mut candidate, limit)?;
    let saved = before.saturating_sub(fast_estimate_tokens(&candidate));
    Ok((candidate, (saved > 0).then_some(saved)))
}

const CONTEXT_BUDGET_EXCEEDED: &str = "context_budget_exceeded";

fn context_preparation_error(
    provider: &str,
    model: &str,
    limit: u32,
    reason: &str,
) -> GatewayError {
    if reason == CONTEXT_BUDGET_EXCEEDED {
        too_large_error(
            provider,
            model,
            &format!("{reason} (context limit: {limit} tokens)"),
        )
    } else {
        GatewayError::InvalidRequest(reason.into())
    }
}

/// Error for a request that does not fit the platform it named.
///
/// The candidate was skipped on purpose: the refusal was certain, so the
/// router did not pay for it. Saying "unknown model" here would be a lie —
/// the model is known, the request is simply too big for it, and the client
/// has to be told which limit it hit.
fn too_large_error(provider: &str, model: &str, detail: &str) -> GatewayError {
    GatewayError::InvalidRequest(format!(
        "request too large for {provider}/{model}: {detail}"
    ))
}

/// Error for a plan whose every candidate is in rate-limit cooldown.
fn all_candidates_cooling(model: &str) -> GatewayError {
    GatewayError::Upstream(format!(
        "{model}: every candidate model is in rate-limit cooldown; retry shortly"
    ))
}

/// The upstream calls that failed inside a request, keyed by request token.
type FailedAttempts = Vec<(String, Vec<FailedAttempt>)>;

/// How one upstream call ended when it refused.
///
/// Kept apart from the call site so the facts travel together: the status,
/// the time it cost and the text it answered with describe the same event.
#[derive(Debug, Clone)]
struct Refusal {
    /// Status the client saw.
    status: u16,
    /// How long the call took, in milliseconds.
    duration_ms: u32,
    /// What the call answered with, verbatim.
    error: Option<String>,
}

/// Milliseconds since `started`, capped at `u32::MAX`.
///
/// A call that outlives the cap is a call the operator wants to see as
/// "very long", not as a wrapped number that reads like a fast one.
fn elapsed_ms(started: std::time::Instant) -> u32 {
    started.elapsed().as_millis().min(u128::from(u32::MAX)) as u32
}

/// How many characters the request body carries, the way a platform that
/// counts characters instead of tokens measures it.
///
/// The platform sums the history with the tool schemas and the response
/// format: oneminai answers `400 Messages, tools and response format exceed
/// the 100,000 character limit` (probed live 2026-11-17).
fn payload_chars(request: &ChatCompletionRequest) -> usize {
    let mut chars = 0usize;
    for message in &request.messages {
        chars += message.role.chars().count();
        match message.content.as_ref() {
            Some(serde_json::Value::String(text)) => chars += text.chars().count(),
            Some(other) => chars += other.to_string().chars().count(),
            None => {}
        }
        if let Some(calls) = &message.tool_calls {
            chars += calls.to_string().chars().count();
        }
        if let Some(id) = &message.tool_call_id {
            chars += id.chars().count();
        }
    }
    if let Some(tools) = &request.tools {
        chars += tools.to_string().chars().count();
    }
    if let Some(format) = &request.response_format {
        chars += format.to_string().chars().count();
    }
    chars
}

/// One attempt against a named backend: the request leaves without the
/// internal attribution token, which no upstream may ever see, and without
/// fields that only the OpenAI platform API defines. `store` (server-side
/// conversation retention) is the known offender: OpenCode sends it on every
/// completion and Mistral's strict validation rejects the whole request with
/// `extra_forbidden` 422, while every other provider merely ignores it.
///
/// The attempt is also where the request is brought inside what the *named
/// provider* accepts: a platform with a narrower set of levels, a smaller
/// output budget or no place for the thinking sidecar kills the whole
/// request otherwise. The provider id is part of the decision on purpose: the
/// same model id behind two providers is served by two different APIs.
fn attempt(
    request: &ChatCompletionRequest,
    provider: &str,
    model: &str,
    context_limit: Option<u32>,
) -> ChatCompletionRequest {
    const OPENAI_ONLY_FIELDS: [&str; 1] = ["store"];
    let mut attempt = request.clone();
    attempt.model = model.to_string();
    attempt.extra.remove(ATTRIBUTION_TOKEN);
    for field in OPENAI_ONLY_FIELDS {
        attempt.extra.remove(field);
    }
    // The conversation identity is the gateway's business: it must never
    // reach an upstream, and strict validators reject unknown fields.
    for field in [
        crate::sticky::STICKY_SESSION_FIELD,
        crate::task_class::TASK_CLASS_FIELD,
        crate::sticky::STICKY_TENANT_FIELD,
        "conversation_id",
    ] {
        attempt.extra.remove(field);
    }
    // Strict validators (Mistral) reject the whole request over this field.
    if crate::reasoning::rejects_reasoning_effort(model) {
        attempt.reasoning_effort = None;
    }
    // Reasoning models with fixed sampling knobs 400 on `temperature`
    // (probed live 2026-11-15) — the field cannot ride along.
    if crate::reasoning::rejects_temperature(model) {
        attempt.temperature = None;
    }
    // A provider whose set of levels is narrower than the client's: the
    // request is pulled down to the strongest level it accepts (probed live
    // 2026-11-16 on groq, which takes `low`, `medium` and `high` only).
    if let Some(allowed) = crate::provider_caps::allowed_efforts(provider, model) {
        let clamped =
            crate::provider_caps::clamp_effort(attempt.reasoning_effort.as_deref(), allowed);
        if attempt.reasoning_effort.is_some() && clamped != attempt.reasoning_effort {
            tracing::debug!(
                provider = %provider,
                model = %model,
                requested = %attempt.reasoning_effort.as_deref().unwrap_or("-"),
                sent = %clamped.as_deref().unwrap_or("-"),
                "provider caps: reasoning effort clamped to the platform's set"
            );
        }
        attempt.reasoning_effort = clamped;
    }
    // A model whose platform refuses the field outright (probed live
    // 2026-11-16 on groq's Qwen3.8 models).
    if crate::provider_caps::rejects_reasoning_effort_field(provider, model) {
        attempt.reasoning_effort = None;
    }
    // The thinking sidecar of an earlier assistant turn has no place in the
    // history of some platforms (probed live 2026-11-16 on groq and
    // oneminai). The visible text of the turn stays untouched.
    if crate::provider_caps::rejects_reasoning_content(provider) {
        for message in &mut attempt.messages {
            message.reasoning_content = None;
        }
    }
    // Cloudflare Workers AI validates the body against its own schema: a
    // content array of parts is not a string there ("Type mismatch of
    // '/messages/0/content', 'array' not in 'string'"), and a turn without
    // content is refused outright ("required properties at '/messages/5' are
    // 'role,content'" — probed live 2026-11-16, 326 refusals).
    //
    // The parts are joined into the text they carry, and a turn that has no
    // text at all (an assistant turn with tool calls only) gets an empty
    // string — the field has to be there.
    if crate::provider_caps::wants_string_content(provider) {
        for message in &mut attempt.messages {
            let as_array = message
                .content
                .as_ref()
                .is_some_and(|content| content.is_array());
            if as_array {
                let text = heterion_router_core::content_text(message.content.as_ref());
                message.content = Some(serde_json::Value::String(text));
            } else if message.content.is_none() {
                message.content = Some(serde_json::Value::String(String::new()));
            }
        }
    }
    // Some platforms validate the length of the history themselves ("List
    // should have at most 50 items after validation, not 69" — probed live
    // 2026-11-16 on typhoon). The oldest turns go first: the recent context
    // is what the model needs, and the request is served instead of refused.
    if let Some(cap) = crate::provider_caps::max_messages(provider)
        && attempt.messages.len() > cap
    {
        let cut = attempt.messages.len() - cap;
        attempt.messages.drain(0..cut);
    }
    // A platform that counts the request in characters, not tokens: oneminai
    // answers `400 Messages, tools and response format exceed the 100,000
    // character limit` (probed live 2026-11-17). The oldest **turns** go
    // first — cut at a turn boundary, so a tool call never loses the result
    // that answers it.
    if let Some(limit) = crate::provider_caps::max_payload_chars(provider) {
        while attempt.messages.len() > 1 && payload_chars(&attempt) > limit {
            let cut = attempt
                .messages
                .iter()
                .enumerate()
                .skip(1)
                .find(|(_, message)| message.role == "user")
                .map(|(index, _)| index)
                .unwrap_or(1);
            attempt.messages.drain(0..cut);
        }
    }
    // The output budget the platform publishes (probed live 2026-11-16 on
    // typhoon and oneminai).
    if let Some(cap) = crate::provider_caps::max_output_tokens(provider, model) {
        if attempt.max_tokens.is_some_and(|tokens| tokens > cap) {
            attempt.max_tokens = Some(cap);
        }
        if attempt
            .max_completion_tokens
            .is_some_and(|tokens| tokens > cap)
        {
            attempt.max_completion_tokens = Some(cap);
        }
    }
    // The output budget shares the context window with the prompt: the
    // platform counts them together ("This model's maximum context length is
    // 32000 tokens. However, you requested 32000 output tokens and your
    // prompt contains ..." — probed live 2026-11-16 on sealion's 32B model).
    // So the room left for the answer is the window minus the prompt.
    if let Some(limit) = context_limit.filter(|limit| *limit > 0) {
        let prompt = crate::context_pruner::fast_estimate_tokens(&attempt);
        let room = limit.saturating_sub(prompt);
        if room > 0 {
            if attempt.max_tokens.is_some_and(|tokens| tokens > room) {
                attempt.max_tokens = Some(room);
            }
            if attempt
                .max_completion_tokens
                .is_some_and(|tokens| tokens > room)
            {
                attempt.max_completion_tokens = Some(room);
            }
        }
    }
    attempt
}

#[cfg(test)]
mod attempt_tests {
    use super::attempt;
    use heterion_router_core::{ChatCompletionRequest, ChatMessage};

    #[test]
    fn attempt_strips_store_and_attribution_but_keeps_known_fields() {
        let mut request = ChatCompletionRequest {
            model: "combo".into(),
            messages: vec![ChatMessage::plain("user", "hi")],
            stream: true,
            ..Default::default()
        };
        request.extra.insert(
            "_heterion_router_attribution".into(),
            serde_json::json!("t"),
        );
        request
            .extra
            .insert("store".into(), serde_json::json!(false));
        request
            .extra
            .insert("logprobs".into(), serde_json::json!(true));

        let out = attempt(&request, "mistral", "codestral-latest", None);
        assert_eq!(out.model, "codestral-latest");
        assert!(!out.extra.contains_key("_heterion_router_attribution"));
        assert!(!out.extra.contains_key("store"));
        // Anything else the client sent still rides along.
        assert_eq!(out.extra.get("logprobs"), Some(&serde_json::json!(true)));
    }

    #[test]
    fn attempt_strips_internal_task_class() {
        let mut request = ChatCompletionRequest::default();
        let field = crate::task_class::TASK_CLASS_FIELD;
        request
            .extra
            .insert(field.into(), serde_json::json!("design"));
        let out = attempt(&request, "mistral", "codestral-latest", None);
        assert!(!out.extra.contains_key(field));
        assert_eq!(request.extra.get(field), Some(&serde_json::json!("design")));
    }

    #[test]
    fn attempt_drops_reasoning_effort_for_models_that_reject_it() {
        let mut request = ChatCompletionRequest {
            model: "combo".into(),
            messages: vec![ChatMessage::plain("user", "hi")],
            reasoning_effort: Some("high".into()),
            ..Default::default()
        };
        // The client's field survives dispatch to a family that accepts it.
        let glm = attempt(&request, "zai", "glm-5.3-flash", None);
        assert_eq!(glm.reasoning_effort.as_deref(), Some("high"));
        // Mistral 400s on the field, so the attempt must not carry it.
        request.reasoning_effort = Some("medium".into());
        let codestral = attempt(&request, "mistral", "codestral-latest", None);
        assert_eq!(codestral.reasoning_effort, None);
    }

    /// A reasoning model that rejects `temperature` must not see it: the
    /// platform answers 400 for the whole request (probed live 2026-11-15).
    #[test]
    fn attempt_drops_temperature_for_models_that_reject_it() {
        let request = ChatCompletionRequest {
            model: "combo".into(),
            messages: vec![ChatMessage::plain("user", "hi")],
            temperature: Some(0.2),
            ..Default::default()
        };
        let sol = attempt(&request, "agentrouter", "gpt-5.6-sol", None);
        assert_eq!(sol.temperature, None);
        // A family that accepts sampling parameters keeps the client's value.
        let codestral = attempt(&request, "mistral", "codestral-latest", None);
        assert_eq!(codestral.temperature, Some(0.2));
    }

    /// A provider with a narrower set of levels gets the strongest level it
    /// accepts (probed live 2026-11-16: groq takes `low`, `medium`, `high`).
    #[test]
    fn attempt_clamps_reasoning_effort_to_what_the_provider_accepts() {
        let request = ChatCompletionRequest {
            model: "combo".into(),
            messages: vec![ChatMessage::plain("user", "hi")],
            reasoning_effort: Some("max".into()),
            ..Default::default()
        };
        let groq = attempt(&request, "groq", "openai/gpt-oss-120b", None);
        assert_eq!(groq.reasoning_effort.as_deref(), Some("high"));
        // Another provider keeps the client's value: groq's set is groq's.
        let gemini = attempt(&request, "gemini", "gemini-3.5-flash", None);
        assert_eq!(gemini.reasoning_effort.as_deref(), Some("max"));
    }

    /// A model whose platform refuses the field outright must not see it
    /// (probed live 2026-11-16: groq's Qwen3.8 models).
    #[test]
    fn attempt_drops_reasoning_effort_for_a_model_that_refuses_the_field() {
        let request = ChatCompletionRequest {
            model: "combo".into(),
            messages: vec![ChatMessage::plain("user", "hi")],
            reasoning_effort: Some("high".into()),
            ..Default::default()
        };
        let qwen = attempt(&request, "groq", "qwen/qwen3.8-27b", None);
        assert_eq!(qwen.reasoning_effort, None);
        // The same field is fine for another model of the same provider.
        let oss = attempt(&request, "groq", "openai/gpt-oss-120b", None);
        assert_eq!(oss.reasoning_effort.as_deref(), Some("high"));
    }

    /// The thinking sidecar of an earlier assistant turn has no place in the
    /// history of some platforms (probed live 2026-11-16: groq, oneminai).
    #[test]
    fn attempt_strips_reasoning_content_where_the_platform_refuses_it() {
        let mut assistant = ChatMessage::plain("assistant", "the answer");
        assistant.reasoning_content = Some("the thinking".to_string());
        let request = ChatCompletionRequest {
            model: "combo".into(),
            messages: vec![ChatMessage::plain("user", "hi"), assistant],
            ..Default::default()
        };
        let groq = attempt(&request, "groq", "openai/gpt-oss-120b", None);
        assert_eq!(groq.messages[1].reasoning_content, None);
        // The visible text of the turn is untouched.
        assert_eq!(
            groq.messages[1].content,
            Some(serde_json::json!("the answer")),
            "{:?}",
            groq.messages[1]
        );
        // A provider that takes the sidecar keeps it.
        let gemini = attempt(&request, "gemini", "gemini-3.5-flash", None);
        assert_eq!(
            gemini.messages[1].reasoning_content.as_deref(),
            Some("the thinking")
        );
    }

    /// The output budget shares the context window with the prompt (probed
    /// live 2026-11-16 on sealion's 32B model: "This model's maximum context
    /// length is 32000 tokens. However, you requested 32000 output tokens
    /// and your prompt contains ...").
    #[test]
    fn attempt_caps_the_output_budget_to_the_room_left_in_the_window() {
        let request = ChatCompletionRequest {
            model: "combo".into(),
            messages: vec![ChatMessage::plain("user", "x".repeat(4000))],
            max_completion_tokens: Some(60_000),
            ..Default::default()
        };
        let out = attempt(
            &request,
            "sealion",
            "aisingapore/Qwen-SEA-LION-v4-32B-IT",
            Some(32_000),
        );
        let prompt = crate::context_pruner::fast_estimate_tokens(&request);
        assert!(
            prompt > 0,
            "the prompt must be measured for the room to shrink"
        );
        assert_eq!(out.max_completion_tokens, Some(32_000 - prompt));
        // Without a known window the client's budget rides along unchanged
        // (a provider with a cap of its own is clamped by that cap instead).
        let unknown = attempt(&request, "gemini", "gemini-3.5-flash", None);
        assert_eq!(unknown.max_completion_tokens, Some(60_000));
    }

    /// The output budget the platform publishes is a cap, not a policy
    /// (probed live 2026-11-16: typhoon 16384, oneminai 32768).
    #[test]
    fn attempt_caps_the_output_budget_to_what_the_provider_accepts() {
        let request = ChatCompletionRequest {
            model: "combo".into(),
            messages: vec![ChatMessage::plain("user", "hi")],
            max_tokens: Some(64_000),
            max_completion_tokens: Some(64_000),
            ..Default::default()
        };
        let typhoon = attempt(&request, "typhoon", "typhoon-v2.5-30b-a3b-instruct", None);
        assert_eq!(typhoon.max_tokens, Some(16_384));
        assert_eq!(typhoon.max_completion_tokens, Some(16_384));
        // A budget inside the cap rides along unchanged.
        let small = attempt(
            &ChatCompletionRequest {
                max_tokens: Some(1_000),
                max_completion_tokens: Some(1_000),
                ..request.clone()
            },
            "typhoon",
            "typhoon-v2.5-30b-a3b-instruct",
            None,
        );
        assert_eq!(small.max_tokens, Some(1_000));
        // A provider without a published cap keeps the client's budget.
        let gemini = attempt(&request, "gemini", "gemini-3.5-flash", None);
        assert_eq!(gemini.max_tokens, Some(64_000));
    }

    /// Cloudflare validates the body against its own schema: a content array
    /// is not a string there, and a turn without content is refused outright
    /// (probed live 2026-11-16).
    #[test]
    fn attempt_writes_cloudflare_content_as_plain_text() {
        let request = ChatCompletionRequest {
            model: "combo".into(),
            messages: vec![
                ChatMessage::plain("user", "hello"),
                ChatMessage {
                    role: "assistant".into(),
                    content: Some(serde_json::json!([
                        {"type": "text", "text": "part one"},
                        {"type": "text", "text": "part two"}
                    ])),
                    reasoning_content: None,
                    tool_calls: None,
                    tool_call_id: None,
                    name: None,
                },
                ChatMessage {
                    role: "assistant".into(),
                    content: None,
                    reasoning_content: None,
                    tool_calls: Some(serde_json::json!([{"id": "c1"}])),
                    tool_call_id: None,
                    name: None,
                },
            ],
            ..Default::default()
        };
        let out = attempt(&request, "cloudflare-ai", "@cf/openai/gpt-oss-120b", None);
        // The parts are joined into the text they carry.
        assert_eq!(
            out.messages[1].content,
            Some(serde_json::json!("part onepart two"))
        );
        // A turn without content still has the field — the schema wants it.
        assert_eq!(out.messages[2].content, Some(serde_json::json!("")));
        // Another provider keeps the parts as they were sent.
        let gemini = attempt(&request, "gemini", "gemini-3.5-flash", None);
        assert!(gemini.messages[1].content.as_ref().unwrap().is_array());
    }

    /// typhoon validates the length of the history itself ("List should have
    /// at most 50 items after validation, not 69" — probed live 2026-11-16).
    #[test]
    fn attempt_cuts_the_history_to_what_the_provider_accepts() {
        let messages: Vec<ChatMessage> = (0..69)
            .map(|index| ChatMessage::plain("user", format!("turn {index}")))
            .collect();
        let request = ChatCompletionRequest {
            model: "combo".into(),
            messages,
            ..Default::default()
        };
        let out = attempt(&request, "typhoon", "typhoon-v2.5-30b-a3b-instruct", None);
        assert_eq!(out.messages.len(), 50);
        // The oldest turns go first: the recent context stays.
        assert_eq!(out.messages[49].content, Some(serde_json::json!("turn 68")));
        // A provider without a limit keeps the whole history.
        let gemini = attempt(&request, "gemini", "gemini-3.5-flash", None);
        assert_eq!(gemini.messages.len(), 69);
    }

    /// A platform that counts the request in characters refuses the whole
    /// request when it is too big ("Messages, tools and response format exceed
    /// the 100,000 character limit" — probed live 2026-11-17). The oldest
    /// turns go first, as for the history-length rule.
    #[test]
    fn attempt_cuts_the_history_to_the_character_budget() {
        let big = "x".repeat(40_000);
        let messages = vec![
            ChatMessage::plain("user", big.clone()),
            ChatMessage::plain("assistant", big.clone()),
            ChatMessage::plain("user", big.clone()),
        ];
        let request = ChatCompletionRequest {
            model: "combo".into(),
            messages,
            ..Default::default()
        };
        let out = attempt(&request, "oneminai", "gpt-4o-mini", None);
        // Two turns of 40 000 characters are over the budget. The cut is at a
        // turn boundary, so the oldest user turn goes together with the
        // answer it produced.
        assert_eq!(out.messages.len(), 1);
        // The recent context stays: the newest turn is kept.
        assert_eq!(
            out.messages[0].content,
            Some(serde_json::json!(big)),
            "the newest turn is kept"
        );
        // Another platform keeps the whole history.
        let gemini = attempt(&request, "gemini", "gemini-3.5-flash", None);
        assert_eq!(gemini.messages.len(), 3);
    }

    /// The cut is made at a turn boundary: a tool call never loses the result
    /// that answers it (a tool message without its call is refused by every
    /// platform).
    #[test]
    fn attempt_cuts_the_history_at_a_turn_boundary() {
        let big = "x".repeat(40_000);
        let messages = vec![
            ChatMessage::plain("user", big.clone()),
            ChatMessage {
                role: "assistant".into(),
                content: None,
                reasoning_content: None,
                tool_calls: Some(serde_json::json!([{"id": "c1"}])),
                tool_call_id: None,
                name: None,
            },
            ChatMessage {
                role: "tool".into(),
                content: Some(serde_json::json!(big.clone())),
                reasoning_content: None,
                tool_calls: None,
                tool_call_id: Some("c1".into()),
                name: None,
            },
            ChatMessage::plain("user", big.clone()),
        ];
        let request = ChatCompletionRequest {
            model: "combo".into(),
            messages,
            ..Default::default()
        };
        let out = attempt(&request, "oneminai", "gpt-4o-mini", None);
        // The tool call and its result went together with the turn they
        // belong to.
        assert!(out.messages.iter().all(|message| message.role != "tool"));
        assert!(
            out.messages
                .iter()
                .all(|message| message.role != "assistant")
        );
        assert_eq!(out.messages.len(), 1);
        assert_eq!(out.messages[0].content, Some(serde_json::json!(big)));
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct AutoDecisionMeta<'a> {
    request_id: Option<&'a str>,
    shadow: Option<&'a serde_json::Value>,
}

impl RoutingBackend {
    /// Build with default breaker settings (3 failures, 60s cooldown).
    pub fn new(backends: HashMap<String, Arc<dyn ChatBackend>>, router: Router) -> Self {
        Self::with_breaker_settings(backends, router, 3, 60)
    }

    /// Build with explicit breaker settings.
    pub fn with_breaker_settings(
        backends: HashMap<String, Arc<dyn ChatBackend>>,
        router: Router,
        threshold: u32,
        cooldown_secs: u64,
    ) -> Self {
        Self {
            backends: Arc::new(backends),
            router: Arc::new(router),
            breakers: Arc::new(Mutex::new(BreakerSet::new(threshold, cooldown_secs))),
            db: None,
            registry: None,
            capabilities: None,
            trust: None,
            rotation: true,
            vision_relay: true,
            vision_saving: false,
            served_at: Arc::new(DashMap::new()),
            attributions: Arc::new(Mutex::new(Vec::new())),
            failed_attempts: Arc::new(Mutex::new(Vec::new())),
            cooldowns: Arc::new(ProviderCooldownSet::new()),
            quality_tracker: Arc::new(ModelQualityTracker::new()),
            catalog: Arc::new(crate::catalog::CatalogState::new()),
            pool_cache: Default::default(),
            auto_provider_override: AutoProviderOverride::from_env(),
            auto_escalation: crate::escalation::enabled_from_env(),
            free_gate: None,
            intelligence: Arc::new(Mutex::new(Arc::default())),
            intelligence_routing: auto_intelligence::Config::from_env(),
            manual_levels: crate::manual_levels::enabled_from_env(),
            auto_selection_mode: AutoSelectionMode::Off,
            sticky: None,
        }
    }

    /// Attach the measured catalogue cache.
    ///
    /// The cache is shared with the sync pass: it fills it while the gateway
    /// runs, and the ladder reads it on every plan.
    pub fn with_catalog_cache(
        mut self,
        cache: Arc<std::sync::RwLock<HashMap<String, Vec<String>>>>,
    ) -> Self {
        // Compatibility path for embedders and tests: the map is published
        // once as generation 1. The running gateway shares a `CatalogState`
        // instead, so a sync can publish a newer generation in place.
        let models = cache.read().map(|guard| guard.clone()).unwrap_or_default();
        self.catalog = Arc::new(crate::catalog::CatalogState::new());
        self.catalog.publish(models);
        self
    }

    /// Share the live catalogue state with the sync pass (ADR-034).
    pub fn with_catalog_state(mut self, state: Arc<crate::catalog::CatalogState>) -> Self {
        self.catalog = state;
        self
    }

    /// Share the reloadable intelligence store used by Auto plan construction.
    pub(crate) fn attach_intelligence(&self, store: Arc<crate::intelligence::IntelligenceStore>) {
        *self
            .intelligence
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = store;
    }

    #[cfg(test)]
    fn with_intelligence_routing(mut self, enabled: bool) -> Self {
        self.intelligence_routing = auto_intelligence::Config {
            enabled,
            ..Default::default()
        };
        // Tests opting into intelligence routing exercise the AA demand gates
        // unless they explicitly call `with_manual_levels(true)`.
        self.manual_levels = false;
        self
    }
    /// Override the manual levels table switch (tests / local stands).
    pub fn with_manual_levels(mut self, enabled: bool) -> Self {
        self.manual_levels = enabled;
        self
    }

    /// Enable comparison or application on a local stand. Off reuses the exact B0 path.
    pub fn with_auto_selection(mut self, mode: AutoSelectionMode) -> Self {
        self.auto_selection_mode = mode;
        self
    }

    /// Enforce the no-charge admission for `auto` (ADR-035).
    ///
    /// The evidence check covers the curated ladder, the registry tail, the
    /// measured catalogue and the vision relay alike; direct calls and
    /// explicit combos keep their own contract.
    pub fn with_free_gate(mut self, gate: crate::free_routes::FreeGate) -> Self {
        self.free_gate = Some(gate);
        self
    }

    #[cfg(test)]
    fn with_auto_provider_override(mut self, allow_all: bool, excluded: &[&str]) -> Self {
        self.auto_provider_override = AutoProviderOverride {
            allow_all,
            excluded: excluded
                .iter()
                .map(|provider| provider.to_ascii_lowercase())
                .collect(),
        };
        self
    }

    #[cfg(test)]
    fn with_auto_escalation(mut self, enabled: bool) -> Self {
        self.auto_escalation = enabled;
        self
    }

    /// Attach the conversation stickiness layer (ADR-033).
    pub fn with_sticky(mut self, store: Arc<crate::sticky::StickyStore>) -> Self {
        self.sticky = Some(store);
        self
    }

    /// Clear conversation bindings (all tenants, or one). Returns the count.
    pub fn reset_sticky(&self, tenant: Option<&str>) -> usize {
        self.sticky
            .as_ref()
            .map(|store| store.reset(tenant))
            .unwrap_or(0)
    }

    /// Whether the sticky layer is attached (diagnostics and tests).
    pub fn sticky_enabled(&self) -> bool {
        self.sticky.is_some()
    }

    /// The measured catalogue: provider → the model ids it published.
    pub fn catalog(&self) -> HashMap<String, Vec<String>> {
        self.catalog.snapshot().models.clone()
    }

    /// Attach a database + registry for combo-name expansion.
    pub fn with_combo_source(mut self, db: Arc<Db>, registry: Arc<ProviderRegistry>) -> Self {
        self.db = Some(db);
        self.registry = Some(registry);
        self.pool_cache = Default::default();
        self
    }

    /// Attach the capability table: the ladder's intrinsic priorities and the
    /// capability filters read from it.
    pub fn with_capabilities(mut self, capabilities: Arc<CapabilityStore>) -> Self {
        self.capabilities = Some(capabilities);
        self.pool_cache = Default::default();
        self
    }

    /// Attach the trust store: the evidence that a provider really serves a
    /// model.
    ///
    /// Without it the router trusts everything — the capability table then
    /// decides the ladder alone, which is what a router without a database
    /// (tests, tools) can honestly do.
    pub fn with_trust(mut self, trust: Arc<TrustStore>) -> Self {
        self.trust = Some(trust);
        self
    }

    /// Switch the rotation layer on or off.
    ///
    /// On (the default, and what the running gateway uses): a model that
    /// answered cools down softly, so the next request walks down the ladder
    /// and every available model takes part in the traffic. Off: the ladder
    /// order is stable — the best-suited model keeps the head until quality,
    /// quota or a breaker says otherwise. The ladder contracts pin the order
    /// and therefore switch the rotation off; the rotation contract
    /// (`tests/model_ladder.rs`) switches it on.
    pub fn with_rotation(mut self, enabled: bool) -> Self {
        self.rotation = enabled;
        self
    }

    /// Switch the vision relay on or off.
    ///
    /// On (the default): a request that carries images and lands on a model
    /// that cannot see them is served through a borrowed description instead
    /// of dying on the upstream's `400`. Off: such a request keeps failing
    /// the way it did before the relay existed.
    pub fn with_vision_relay(mut self, enabled: bool) -> Self {
        self.vision_relay = enabled;
        self
    }

    /// Switch the token-saving variant of the relay on or off.
    ///
    /// Off (the default): only a model that *cannot* see the picture gets a
    /// borrowed description. On: a model that can see it hands the picture to
    /// a cheaper vision model first and receives the description instead —
    /// cheaper in image tokens, but the target no longer sees the picture
    /// itself. That trade is the operator's to make.
    pub fn with_vision_saving(mut self, enabled: bool) -> Self {
        self.vision_saving = enabled;
        self
    }

    /// Access the provider cooldown set.
    pub fn cooldowns(&self) -> &Arc<ProviderCooldownSet> {
        &self.cooldowns
    }

    /// Access the model quality tracker.
    pub fn quality_tracker(&self) -> &Arc<ModelQualityTracker> {
        &self.quality_tracker
    }

    /// Access the circuit breakers.
    pub fn breakers(&self) -> &Arc<Mutex<BreakerSet>> {
        &self.breakers
    }

    fn lock_breakers(&self) -> std::sync::MutexGuard<'_, BreakerSet> {
        self.breakers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn lock_attributions(&self) -> std::sync::MutexGuard<'_, Vec<(String, Attribution)>> {
        self.attributions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn lock_failed_attempts(&self) -> std::sync::MutexGuard<'_, FailedAttempts> {
        self.failed_attempts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Remember one upstream call that failed inside the request stamped
    /// `token`.
    ///
    /// The journal writes one row per failed call, so a provider that refused
    /// the first three candidates and served the fourth is visible as three
    /// refusals — instead of one row naming only the last attempt.
    fn note_failed_attempt(
        &self,
        token: Option<&str>,
        provider: &str,
        backend: &dyn ChatBackend,
        model: &str,
        refusal: Refusal,
    ) {
        let Some(token) = token else {
            return;
        };
        let connection_id = backend
            .attribution(token)
            .connection_id
            .or_else(|| self.dispatch_head_connection_id(provider));
        let mut entries = self.lock_failed_attempts();
        if entries.len() >= ATTRIBUTION_SLOTS {
            entries.remove(0);
        }
        let attempt = FailedAttempt {
            provider: provider.to_string(),
            model: model.to_string(),
            connection_id,
            status: refusal.status,
            duration_ms: refusal.duration_ms,
            error: refusal.error,
        };
        match entries.iter_mut().find(|(key, _)| key == token) {
            Some((_, attempts)) => attempts.push(attempt),
            None => entries.push((token.to_string(), vec![attempt])),
        }
    }

    /// Remember that `backend` handled the request stamped `token`.
    ///
    /// The provider id is the key this router dispatches under, which is the
    /// canonical provider id; the connection id comes from the executor that
    /// actually ran, and only from
    /// [`Self::dispatch_head_connection_id`] when the executor cannot name
    /// one. Failures are attributed too: "which provider is rate-limiting us"
    /// is the question this data exists to answer.
    fn attribute(
        &self,
        token: Option<&str>,
        provider: &str,
        backend: &dyn ChatBackend,
        combo_name: Option<&str>,
        tokens_compressed: Option<u32>,
        target_model: Option<&str>,
    ) {
        let Some(token) = token else {
            return;
        };
        let connection_id = backend
            .attribution(token)
            .connection_id
            .or_else(|| self.dispatch_head_connection_id(provider));
        let attribution = Attribution {
            provider: Some(provider.to_string()),
            connection_id,
            combo_name: combo_name.map(str::to_string),
            tokens_compressed,
            model: target_model.map(str::to_string),
        };
        let mut entries = self.lock_attributions();
        if entries.len() >= ATTRIBUTION_SLOTS {
            entries.remove(0);
        }
        entries.retain(|(key, _)| key != token);
        entries.push((token.to_string(), attribution));
    }

    /// The `provider_connections` row to name when the executor that served
    /// the request could not name one itself.
    ///
    /// It is the head of [`heterion_router_db::repos::active_connection_ids`]
    /// — `priority DESC, id ASC` — which is the exact order
    /// [`crate::credentials::load_credentials`] builds the dispatch pool in and
    /// the exact order [`crate::backend::next_token`] rotates over, so the id
    /// recorded is always a row that was in the pool and that dispatch tries
    /// before any other: the request's first credential attempt. For a
    /// single-row provider that is the row that really served, exactly; for a
    /// rotating multi-row pool it is the row a per-request rotation cannot be
    /// asked to name, and the head is the only honest deterministic answer.
    ///
    /// Why not leave it `None`, the way this used to for any provider with two
    /// or more accounts: `None` is what made the multi-account case useless,
    /// and a multi-account provider is precisely the case an operator is
    /// asking about — "which of my four Grok accounts just spent the quota?"
    /// In the dashboard a `NULL` `connection_id` leaves every per-account
    /// rollup empty and is indistinguishable from the gateway having lost
    /// track of the provider entirely, while naming the dispatch head keeps
    /// the column joinable, keeps the number consistent with what the gateway
    /// sent, and is right whenever the pool was not mid-rotation. A recorded
    /// row that is one rotation step off is a fact about the pool; a missing
    /// row is a fact about nothing.
    ///
    /// A provider with no active row at all — a keyless one such as
    /// `heterion-local`, or one whose credentials were all disabled — returns
    /// `None`, because there is no row to name.
    fn dispatch_head_connection_id(&self, provider: &str) -> Option<String> {
        let db = self.db.as_ref()?;
        let guard = db.connection();
        heterion_router_db::repos::active_connection_ids(&guard, provider)
            .ok()?
            .into_iter()
            .next()
    }

    /// Whether the error is transient and worth retrying.
    fn is_transient(error: &GatewayError) -> bool {
        match error {
            GatewayError::Upstream(msg) => {
                if let Some(status) = upstream_status_or_recovered(msg) {
                    status == 429 || status >= 500
                } else {
                    true
                }
            }
            _ => false,
        }
    }

    /// Retry config, candidate plan and combo name for a requested model.
    ///
    /// Resolution order: `provider/model` id → combo name → prefix rule. The
    /// combo store is consulted at most once per request, and only when the
    /// request is not already a `provider/model` id. A store that cannot be
    /// read is reported as such: clients must not be sent hunting for a model
    /// typo that does not exist.
    fn resolve(&self, model: &str, request: &ChatCompletionRequest) -> Result<Plan, GatewayError> {
        if is_auto_model(model) {
            let class_hint = auto_class_override(model).map(|class| class.as_str().to_owned());
            let (rows, sticky, escalation, shadow) =
                self.auto_selection_hinted(request, Instant::now(), class_hint.as_deref());
            if let Some(row) = rows.first().filter(|row| row.excluded.is_empty()) {
                self.log_auto_decision(
                    row.intelligence
                        .as_ref()
                        .map_or("auto", |detail| detail.task_class.as_str()),
                    &row.provider,
                    &row.model,
                    escalation.step,
                    &escalation.reasons,
                    AutoDecisionMeta {
                        request_id: crate::backend::request_token(request).as_deref(),
                        shadow: shadow.as_ref(),
                    },
                );
            }
            // Selected rows come first. If none survived, confirm the
            // approximate context filter against the largest actual window.
            if rows.first().is_some_and(|row| !row.excluded.is_empty())
                && let Some((row, limit)) = rows
                    .iter()
                    .filter(|row| row.excluded == "context")
                    .map(|row| (row, self.context_limit_for(&row.provider, &row.model)))
                    .max_by_key(|&(_, limit)| limit)
                && let Err(reason @ CONTEXT_BUDGET_EXCEEDED) =
                    crate::context_pruner::prepare_context(
                        &mut context_request(
                            request,
                            self.uses_native_responses(&row.provider, &row.model),
                        ),
                        limit,
                    )
            {
                return Err(context_preparation_error(
                    &row.provider,
                    &row.model,
                    limit,
                    reason,
                ));
            }
            return Ok(Self::auto_plan_from_rows(rows, sticky));
        }

        let prefix_plan = || Plan {
            config: ComboConfig::default(),
            steps: self.prefix_plan(model),
            combo_name: None,
            sticky: None,
        };

        // `provider/model` ids map straight to a provider backend, which is
        // what `/v1/models` advertises. The prefix may be an alias (`ds/…`),
        // so it is canonicalized before the backend lookup.
        if let Some((prefix, rest)) = model.split_once('/')
            && !rest.is_empty()
        {
            let provider = self
                .registry
                .as_ref()
                .and_then(|registry| registry.canonical_id(prefix))
                .unwrap_or(prefix);
            if self.backends.contains_key(provider) {
                return Ok(Plan {
                    config: ComboConfig::default(),
                    steps: vec![(provider.to_string(), rest.to_string())],
                    combo_name: None,
                    sticky: None,
                });
            }
        }

        let (Some(db), Some(registry)) = (self.db.as_ref(), self.registry.as_ref()) else {
            return Ok(prefix_plan());
        };
        let guard = db.connection();
        let combos = load_combos(&guard).map_err(|error| {
            tracing::warn!("combo store read failed: {error}");
            GatewayError::Upstream("combo store unavailable".to_string())
        })?;
        let Some(combo) = combos.get(model) else {
            return Ok(prefix_plan());
        };
        let available: HashSet<String> = self.backends.keys().cloned().collect();
        let weighted = plan_weighted_steps(combo, registry, &available);
        let config = combo.config.clone();
        // No servable entry: fall through to prefix routing so an
        // under-provisioned combo degrades like an unknown model.
        if weighted.is_empty() {
            return Ok(Plan {
                config,
                steps: self.prefix_plan(model),
                combo_name: None,
                sticky: None,
            });
        }
        Ok(Plan {
            config,
            steps: self.spread_combo(weighted, request),
            combo_name: Some(model.to_string()),
            sticky: None,
        })
    }

    /// The order a combo's entries are tried in.
    ///
    /// The entries are spread by the weight the author gave them: the
    /// traffic of a combo is shared by the models it contains, instead of
    /// always starting at the same entry until that model runs out of
    /// quota. The set of entries never changes — only the order they are
    /// tried in — and an entry without a weight stays at the back as a
    /// fallback.
    fn spread_combo(
        &self,
        steps: Vec<WeightedStep>,
        request: &ChatCompletionRequest,
    ) -> Vec<(String, String)> {
        let weighted: Vec<spread::Weighted<(String, String)>> = steps
            .into_iter()
            .map(|step| {
                spread::Weighted::new((step.backend, step.model), step.weight.max(0) as f64)
            })
            .collect();
        spread::spread_by_weight(&weighted, spread::request_seed(request))
    }

    /// Candidates from the explicit route rules (no combos involved).
    fn prefix_plan(&self, model: &str) -> Vec<(String, String)> {
        self.router
            .route(model)
            .into_iter()
            .map(|backend| (backend, model.to_string()))
            .collect()
    }

    fn auto_task_class(
        request: &ChatCompletionRequest,
        inspection: &crate::inspector::RequestInspection,
    ) -> TaskClass {
        task_class::request_task_class(request).unwrap_or_else(|| {
            let tool_names: Vec<_> = request
                .tools
                .as_ref()
                .and_then(serde_json::Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|tool| tool.pointer("/function/name")?.as_str())
                .collect();
            let system_prompt = request
                .messages
                .iter()
                .filter(|message| matches!(message.role.as_str(), "system" | "developer"))
                .map(heterion_router_core::ChatMessage::text)
                .collect::<Vec<_>>()
                .join("\n");
            task_class::classify_task(None, None, &system_prompt, &tool_names, inspection).class
        })
    }

    fn auto_task_demand(class: TaskClass) -> Option<&'static TaskDemand> {
        static DEMANDS: std::sync::OnceLock<Option<task_class::TaskDemandsFile>> =
            std::sync::OnceLock::new();
        DEMANDS
            .get_or_init(|| {
                let result =
                    if let Some(path) = std::env::var_os("HETERION_ROUTER_TASK_DEMAND_PATH") {
                        task_class::load_task_demands(std::path::Path::new(&path))
                    } else {
                        task_class::parse_task_demands(include_str!(
                            "../../../docs/research/intelligence/tasks.json"
                        ))
                    };
                result
                    .map_err(|error| tracing::warn!(?error, "Auto task demands unavailable"))
                    .ok()
            })
            .as_ref()?
            .tasks
            .get(class.as_str())
    }

    fn rank_auto_rows(
        &self,
        rows: &mut [EvaluatedCandidate],
        class: TaskClass,
        demand: Option<&TaskDemand>,
        sticky: Option<&crate::sticky::StickyTicket>,
        now_unix: u64,
    ) -> Vec<usize> {
        if self.manual_levels
            && let Some(table) = crate::manual_levels::load_manual_levels()
            && table.classes.contains_key(class.as_str())
        {
            // Manual table policy: upstream filters (ADR-026 free/cost scope
            // verdict in evaluate_candidate, explicit operator allow_all,
            // vision, cooldown, breaker, effective>0) stay authoritative; AA score
            // minimums do not. Every row gets a known manual band.
            let mut ranked: Vec<(usize, usize)> = Vec::new();
            for (i, row) in rows.iter_mut().enumerate() {
                let item = &mut row.item;
                let band = table.band_for(class, &item.provider, &item.model);
                if let Some(debug) = item.intelligence.as_mut() {
                    debug.band = band;
                }
                if item.excluded.is_empty()
                    && item.effective > 0.0
                    && let Some(level) = band
                {
                    ranked.push((i, level));
                }
            }
            let head = |&(i, _): &(usize, usize)| {
                let item = &rows[i].item;
                let debug = item.intelligence.as_ref();
                let cost_class = debug
                    .map(|d| d.cost_class)
                    .unwrap_or(auto_intelligence::CostClass::Unknown);
                (
                    self.is_local_reserve_provider(&item.provider),
                    cost_class,
                    crate::manual_levels::cost_sort_key(debug.and_then(|d| d.cost_estimate)).0,
                    format!("{}/{}", item.provider, item.model),
                )
            };
            let cost_val = |&(i, _): &(usize, usize)| {
                crate::manual_levels::cost_sort_key(
                    rows[i]
                        .item
                        .intelligence
                        .as_ref()
                        .and_then(|d| d.cost_estimate),
                )
                .1
            };
            // Order: (reserve, band ASC, cost_class, cost present, cost ASC,
            // effective DESC, route id). Local reserve stays last.
            ranked.sort_by(|a, b| {
                let ha = head(a);
                let hb = head(b);
                (ha.0, a.1, ha.1, ha.2)
                    .cmp(&(hb.0, b.1, hb.1, hb.2))
                    .then_with(|| cost_val(a).total_cmp(&cost_val(b)))
                    .then_with(|| {
                        rows[b.0]
                            .item
                            .effective
                            .partial_cmp(&rows[a.0].item.effective)
                            .unwrap_or(std::cmp::Ordering::Equal)
                    })
                    .then_with(|| ha.3.cmp(&hb.3))
            });
            return ranked.into_iter().map(|(i, _)| i).collect();
        }
        if demand.is_none() && class != TaskClass::General {
            for row in rows.iter_mut().filter(|row| row.item.excluded.is_empty()) {
                row.item.excluded = "task_demand_unavailable".into();
            }
            return Vec::new();
        }
        let ids: Vec<_> = rows
            .iter()
            .map(|r| (r.item.provider.as_str(), r.item.model.as_str()))
            .map(|(provider, model)| format!("{provider}/{model}"))
            .collect();
        let sticky_id = sticky
            .and_then(|ticket| ticket.bound.as_ref())
            .map(|(provider, model)| format!("{provider}/{model}"));
        let ranking = auto_intelligence::Request {
            enabled: true,
            class,
            required_scores: demand
                .map(|demand| {
                    demand
                        .scores
                        .iter()
                        .map(|(name, &minimum)| (name.clone(), minimum))
                        .collect()
                })
                .unwrap_or_default(),
            primary_dimension: demand.and_then(|demand| demand.primary_dimension.as_deref()),
            band_thresholds: &[0.0, 20.0, 25.0, 30.0, 45.0, 55.0, 65.0],
            sticky_id: sticky_id.as_deref(),
        };
        let mut candidates = Vec::new();
        let mut indices = Vec::new();
        for (i, row) in rows.iter_mut().enumerate() {
            let item = &mut row.item;
            let debug = item
                .intelligence
                .as_mut()
                .expect("enabled Auto attaches diagnostics");
            let mut seconds = None;
            match demand {
                Some(demand) => {
                    debug.dimensions.reserve(demand.scores.len());
                    for (dimension, &minimum) in &demand.scores {
                        let observation = row.observations.and_then(|dims| dims.get(dimension));
                        let freshness = observation
                            .map_or(crate::intelligence::Freshness::Unknown, |o| {
                                o.freshness(now_unix)
                            });
                        if demand.primary_dimension.as_ref() == Some(dimension)
                            && freshness == crate::intelligence::Freshness::Fresh
                        {
                            seconds = observation
                                .and_then(|o| o.time_per_task_min)
                                .map(|minutes| minutes * 60.0)
                                .filter(|s| s.is_finite() && *s >= 0.0);
                        }
                        debug.dimensions.push(PlanDimension {
                            dimension: dimension.clone(),
                            minimum,
                            score: observation.and_then(|o| o.score),
                            freshness,
                            source: observation.map(|o| o.source.clone()),
                            source_url: observation.map(|o| o.source_url.clone()),
                            as_of: observation.map(|o| o.as_of.clone()),
                        });
                    }
                }
                // Without a class demand (non-General is guarded above), attach
                // all measured dimensions for diagnostics only.
                None => {
                    if let Some(dims) = row.observations {
                        debug.dimensions.reserve(dims.len());
                        for (dimension, observation) in dims {
                            debug.dimensions.push(PlanDimension {
                                dimension: dimension.clone(),
                                minimum: 0.0,
                                score: observation.score,
                                freshness: observation.freshness(now_unix),
                                source: Some(observation.source.clone()),
                                source_url: Some(observation.source_url.clone()),
                                as_of: Some(observation.as_of.clone()),
                            });
                        }
                    }
                }
            }
            let candidate = auto_intelligence::Candidate {
                id: &ids[i],
                scores: debug
                    .dimensions
                    .iter()
                    .map(|d| {
                        (
                            d.dimension.clone(),
                            (d.freshness == crate::intelligence::Freshness::Fresh)
                                .then_some(d.score)
                                .flatten(),
                        )
                    })
                    .collect(),
                stale: debug
                    .dimensions
                    .iter()
                    .any(|d| d.freshness == crate::intelligence::Freshness::Stale),
                cost_class: debug.cost_class,
                request_cost: debug.cost_estimate,
                seconds_per_task: seconds,
                priority: item.effective,
                // No route-specific mechanical qualification evidence yet (R4).
                qualified_unknown_mechanical: false,
                reserve: self.is_local_reserve_provider(&item.provider),
            };
            debug.band = candidate.band(&ranking);
            if !item.excluded.is_empty() {
                continue;
            }
            // Demanded dimensions (including General's minimum) must be fresh
            // and meet their minimum; excluded rows fall after the valid head.
            if demand.is_some()
                && let Some(reason) = candidate.exclusion(&ranking)
            {
                item.excluded = reason.into();
                continue;
            }
            candidates.push(candidate);
            indices.push(i);
        }
        auto_intelligence::rank_candidates(&candidates, ranking)
            .into_iter()
            .map(|i| indices[i])
            .collect()
    }

    /// Build a dynamic Switchyard candidate plan for `heterion-router/auto` or `auto`.
    pub fn auto_plan(&self, request: &ChatCompletionRequest) -> Plan {
        self.auto_plan_at(request, Instant::now())
    }

    /// The unified Switchyard pool: the curated ladder plus every live model
    /// of every provider that currently has a backend.
    ///
    /// The curated tier keeps its contract (seven entries, fixed order and
    /// priorities). The tail is the whole live catalogue — a model the
    /// operator connected but nobody curated is still reachable through `auto`.
    fn auto_pool(&self) -> Vec<PoolCandidate> {
        let snapshot = self.catalog.snapshot();
        // Cache only immutable metadata. Builder changes detach the cache;
        // publication replaces the Arc even when generation numbers coincide.
        let cached = self
            .pool_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .filter(|p| Arc::ptr_eq(&p.catalog, &snapshot))
            .map(|p| Arc::clone(&p.candidates));
        let candidates = cached.unwrap_or_else(|| {
            let candidates = Arc::new(self.build_pool(&snapshot));
            *self.pool_cache.lock().unwrap_or_else(|e| e.into_inner()) = Some(PoolSnapshot {
                catalog: snapshot,
                candidates: Arc::clone(&candidates),
            });
            candidates
        });
        let mut pool = (*candidates).clone();
        if self.trust.is_some() {
            for row in &mut pool {
                if !row.curated
                    && row.capabilities.is_some()
                    && !self.is_trusted(&row.provider, &row.model)
                    && self.trust_evidence_exists()
                {
                    row.base_priority *= crate::trust::UNTRUSTED_DISCOUNT;
                }
            }
        }
        pool
    }

    fn build_pool(&self, snapshot: &crate::catalog::CatalogSnapshot) -> Vec<PoolCandidate> {
        // Historical priorities are hints, not evidence that the account
        // still has a route. Standalone routers may have no registry.
        let curated: HashSet<_> = DEFAULT_AUTO_CANDIDATES
            .iter()
            .map(|candidate| (candidate.provider, candidate.model))
            .collect();
        let pool_candidate = |provider: &str, model: &str, fallback, curated, web_executor| {
            let capabilities = self.capabilities_of(provider, model);
            PoolCandidate {
                provider: provider.to_owned(),
                model: model.to_owned(),
                curated,
                base_priority: capabilities.as_ref().map_or(fallback, ladder_priority),
                web_executor,
                capabilities,
            }
        };

        let mut pool: Vec<PoolCandidate> = DEFAULT_AUTO_CANDIDATES
            .iter()
            .filter(|candidate| {
                if candidate.provider != "agentrouter" {
                    return true;
                }
                if let Some(ids) = snapshot.account_models(candidate.provider) {
                    return ids.iter().any(|id| id == candidate.model);
                }
                self.registry.as_ref().is_none_or(|registry| {
                    registry
                        .get(candidate.provider)
                        .is_some_and(|entry| entry.models.iter().any(|m| m.id == candidate.model))
                })
            })
            .map(|candidate| {
                pool_candidate(
                    candidate.provider,
                    candidate.model,
                    candidate.base_priority,
                    true,
                    self.is_web_executor(candidate.provider),
                )
            })
            .collect();

        let Some(registry) = self.registry.as_ref() else {
            return pool;
        };

        let mut tail: Vec<PoolCandidate> = Vec::new();
        // What the registry already lists: the measured catalogue must not
        // offer the same model twice.
        let mut listed = HashSet::new();
        for entry in registry.iter() {
            // Only providers with a live backend can serve anything.
            if !self.backends.contains_key(&entry.id)
                || snapshot.account_models(&entry.id).is_some()
            {
                continue;
            }
            let web_executor = entry.executor.as_deref() == Some("web");
            for model in &entry.models {
                let key = (entry.id.as_str(), model.id.as_str());
                listed.insert(key);
                // The curated ladder already carries these ids.
                if curated.contains(&key) {
                    continue;
                }
                tail.push(pool_candidate(
                    key.0,
                    key.1,
                    AUTO_TAIL_BASE_PRIORITY,
                    false,
                    web_executor,
                ));
            }
        }

        // What the platforms themselves published: a model the area lists and
        // the registry has never heard of is still reachable through `auto` —
        // as an unverified tail candidate, so a model that answers `404`
        // cannot push a model we know works out of the head of the ladder.
        // One plan reads one immutable snapshot, so a publish cannot change
        // the pool halfway through the evaluation (ADR-034).
        for (provider, models) in &snapshot.models {
            if !self.backends.contains_key(provider) {
                continue;
            }
            let web_executor = self.is_web_executor(provider);
            for model in models {
                let key = (provider.as_str(), model.as_str());
                if curated.contains(&key) || listed.contains(&key) || is_auto_catalog_utility(model)
                {
                    continue;
                }
                tail.push(pool_candidate(
                    provider,
                    model,
                    AUTO_TAIL_BASE_PRIORITY,
                    false,
                    web_executor,
                ));
            }
        }
        // Deterministic order: provider id, then model id. The quality
        // tracker moves a candidate up or down from there.
        tail.sort_by(|a, b| {
            a.provider
                .cmp(&b.provider)
                .then_with(|| a.model.cmp(&b.model))
        });
        // Volunteer compute (aihorde) never joins the auto pool: code from
        // private repositories would reach unknown third-party machines.
        const AUTO_POOL_EXCLUDED_PROVIDERS: &[&str] = &["aihorde"];
        pool.retain(|c| !AUTO_POOL_EXCLUDED_PROVIDERS.contains(&c.provider.as_str()));
        tail.retain(|c| !AUTO_POOL_EXCLUDED_PROVIDERS.contains(&c.provider.as_str()));
        pool.extend(tail);
        pool
    }

    /// Whether the router has any trust evidence at all.
    ///
    /// Without a single proven model there is nothing to be distrustful
    /// *relative to*: the capabilities decide alone.
    fn trust_evidence_exists(&self) -> bool {
        self.trust.as_ref().is_some_and(|trust| !trust.is_empty())
    }

    /// Whether the router has evidence that this provider serves this model.
    fn is_trusted(&self, provider: &str, model: &str) -> bool {
        self.trust
            .as_ref()
            .is_some_and(|trust| trust.is_trusted(provider, model))
    }

    /// Capabilities of one model, if the capability table knows it.
    fn capabilities_of(&self, provider: &str, model: &str) -> Option<ModelCapabilities> {
        self.capabilities
            .as_ref()
            .and_then(|store| store.get(provider, model))
    }

    /// The spec the capability filters use: the capability table when it
    /// knows the model, the static catalogue otherwise.
    fn spec_for(&self, provider: &str, model: &str) -> ModelSpec {
        Self::spec_with_capabilities(provider, model, self.capabilities_of(provider, model))
    }

    fn spec_with_capabilities(
        provider: &str,
        model: &str,
        capabilities: Option<ModelCapabilities>,
    ) -> ModelSpec {
        match capabilities {
            Some(capabilities) => ModelSpec {
                context_window: if capabilities.context_window > 0 {
                    capabilities.context_window
                } else {
                    crate::model_spec::model_spec_for(provider, model).context_window
                },
                supports_vision: capabilities.supports_vision,
                tool_support: capabilities.tool_support,
                tier: capabilities.tier,
            },
            None => crate::model_spec::model_spec_for(provider, model),
        }
    }

    /// The models that can look at a picture, cheapest first.
    ///
    /// "Cheapest" is the ladder's own currency: the lower class first, the
    /// lower priority inside the class. A model the router has never talked
    /// to comes after every proven one — a description from a model that
    /// answers `404` is no description at all.
    ///
    /// A candidate must look like a model: a window of a few thousand tokens
    /// at least. The virtual aliases (`auto`, `auto:free`) are routers that
    /// pick a model per request, and the platform refuses an image for some
    /// of them — they are not describers.
    fn vision_describers(
        &self,
        exclude: Option<(&str, &str)>,
        admission: Option<&crate::free_routes::FreeAdmission>,
    ) -> Vec<(String, String)> {
        let mut proven: Vec<((String, String), (u8, f64))> = Vec::new();
        let mut unproven: Vec<((String, String), (u8, f64))> = Vec::new();
        for candidate in self.auto_pool() {
            if !self.backends.contains_key(&candidate.provider) {
                continue;
            }
            if let Some((provider, model)) = exclude
                && candidate.provider == provider
                && candidate.model == model
            {
                continue;
            }
            // The relay is a child upstream of Auto: a describer without a
            // no-charge proof must not be borrowed either (ADR-035).
            if let Some(gate) = self.free_gate.as_ref() {
                let connections = admission
                    .map(|admission| admission.connections(&candidate.provider))
                    .unwrap_or(&[]);
                if gate
                    .verdict(
                        &candidate.provider,
                        &candidate.model,
                        self.registry.as_deref(),
                        connections,
                    )
                    .is_err()
                {
                    continue;
                }
            }
            let spec = Self::spec_with_capabilities(
                &candidate.provider,
                &candidate.model,
                candidate.capabilities,
            );
            if !spec.supports_vision || spec.context_window < MIN_MODEL_WINDOW {
                continue;
            }
            if !self
                .cooldowns
                .is_available(&candidate.provider, Some(&candidate.model))
            {
                continue;
            }
            let rank = (class_rank(spec.tier), candidate.base_priority);
            let trusted = self.is_trusted(&candidate.provider, &candidate.model);
            let entry = ((candidate.provider, candidate.model), rank);
            if trusted {
                proven.push(entry);
            } else {
                unproven.push(entry);
            }
        }
        proven.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
        unproven.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
        tracing::debug!(
            proven = proven.len(),
            unproven = unproven.len(),
            "vision relay: models in the pool that can look at a picture"
        );
        proven
            .into_iter()
            .chain(unproven)
            .map(|((provider, model), _)| (provider, model))
            .collect()
    }

    /// Borrow eyes for a target that cannot see the picture.
    ///
    /// Returns the request the target should actually receive: the same
    /// request with the images replaced by a description another model wrote.
    /// `None` means "send the original request" — the relay never makes a
    /// failing request worse.
    async fn relay_vision(
        &self,
        request: &ChatCompletionRequest,
        plan: &[(String, String)],
    ) -> Option<ChatCompletionRequest> {
        let (target_provider, target_model) = plan.first()?;
        if !crate::inspector::inspect_request(request).has_images {
            return None;
        }
        let target_spec = self.spec_for(target_provider, target_model);
        // A target that cannot see the picture gets a borrowed description —
        // otherwise the upstream refuses the image. A target that *can* see
        // it only does so when the operator asked for the token-saving
        // variant.
        let blind = !target_spec.supports_vision;
        if !blind && !self.vision_saving {
            return None;
        }
        let admission = self.free_admission();
        let describers = self.vision_describers(
            Some((target_provider.as_str(), target_model.as_str())),
            admission.as_ref(),
        );
        if describers.is_empty() {
            tracing::debug!(
                target = %target_model,
                "vision relay: no model in the pool can look at the picture"
            );
            return None;
        }
        for (provider, model) in describers.into_iter().take(VISION_RELAY_DESCRIBERS) {
            if !blind {
                // The borrowed description must not cost more than the picture
                // it replaces: only a strictly cheaper class may do the
                // looking.
                let describer_spec = self.spec_for(&provider, &model);
                if class_rank(describer_spec.tier) >= class_rank(target_spec.tier) {
                    continue;
                }
            }
            let describer_request = crate::vision_relay::describer_request(request, &model)?;
            let Some(backend) = self.backends.get(&provider) else {
                continue;
            };
            let response = match backend
                .complete(attempt(&describer_request, &provider, &model, None))
                .await
            {
                Ok(response) => response,
                Err(error) => {
                    tracing::warn!(
                        provider = %provider,
                        model = %model,
                        error = %error,
                        "vision relay: the describer failed, trying the next one"
                    );
                    continue;
                }
            };
            let description = response
                .choices
                .first()
                .map(|choice| choice.message.text())
                .unwrap_or_default();
            if description.trim().is_empty() {
                tracing::warn!(
                    provider = %provider,
                    model = %model,
                    "vision relay: the describer answered with nothing, trying the next one"
                );
                continue;
            }
            // The describer answered — the platform really serves that model.
            self.note_trusted(&provider, &model);
            self.note_served(&provider, &model);
            tracing::info!(
                provider = %provider,
                model = %model,
                target = %target_model,
                "vision relay: the picture was described by a borrowed model"
            );
            return Some(crate::vision_relay::with_description(
                request,
                &description,
                &format!("{provider}/{model}"),
            ));
        }
        tracing::warn!(
            target = %target_model,
            "vision relay: nobody could describe the picture, the request goes out unchanged"
        );
        None
    }

    fn uses_native_responses(&self, provider: &str, model: &str) -> bool {
        match self.backends.get(provider).map(|backend| backend.name()) {
            Some("codex" | "grok-cli" | "responses") => true,
            // ProviderOpenAiBackend delegates only the catalogued Responses models.
            Some("provider") => {
                self.registry
                    .as_ref()
                    .and_then(|registry| registry.model_target_format(provider, model))
                    == Some("openai-responses")
            }
            _ => false,
        }
    }

    /// Context window of a model: the measured one when the table knows it.
    fn context_limit_for(&self, provider: &str, model: &str) -> u32 {
        Self::context_limit_with_capabilities(
            provider,
            model,
            self.capabilities_of(provider, model),
        )
    }

    fn context_limit_with_capabilities(
        provider: &str,
        model: &str,
        capabilities: Option<ModelCapabilities>,
    ) -> u32 {
        match capabilities {
            Some(capabilities) if capabilities.context_window > 0 => capabilities.context_window,
            _ => crate::context_pruner::model_context_limit_for(provider, model),
        }
    }

    /// Remember that a model answered us: it is trusted from now on.
    ///
    /// Trust grows with use: the first successful answer is the evidence that
    /// this provider really serves this model, and from that moment the
    /// model competes on its capabilities alone.
    fn note_trusted(&self, provider: &str, model: &str) {
        if let Some(trust) = self.trust.as_ref() {
            trust.mark_trusted(provider, model);
        }
    }

    /// Remember that a model served a request: it cools down softly.
    ///
    /// With the rotation layer off the ladder order is pinned, so there is
    /// nothing to record: the served model keeps the head until quality,
    /// quota or a breaker moves it.
    fn note_served(&self, provider: &str, model: &str) {
        if !self.rotation {
            return;
        }
        let key = format!("{provider}/{model}");
        let now = Instant::now();
        self.served_at
            .entry(key)
            .and_modify(|record| {
                if now.saturating_duration_since(record.last)
                    < Duration::from_secs(AUTO_SOFT_COOLDOWN_SECS)
                {
                    record.count += 1;
                } else {
                    // The window is over: the model starts a fresh count.
                    record.count = 1;
                }
                record.last = now;
            })
            .or_insert(ServeRecord {
                last: now,
                count: 1,
                fails: 0,
                last_fail: now,
            });
    }

    /// Remember that a model failed: it goes down for a while.
    ///
    /// This is the owner's "unstable model goes down the ladder temporarily,
    /// keeping its intelligence and its properties": the model stays in the
    /// pool with all its capabilities, it is only pushed below its neighbours
    /// until the failure window is over.
    ///
    /// It is deliberately *not* the quality tracker's penalty: a 4xx must not
    /// put a model into the 15-minute probation (contract I-12) — it must not
    /// take the model out of the ladder at all.
    fn note_failed(&self, provider: &str, model: &str) {
        if !self.rotation {
            return;
        }
        let key = format!("{provider}/{model}");
        let now = Instant::now();
        self.served_at
            .entry(key)
            .and_modify(|record| {
                if now.saturating_duration_since(record.last_fail)
                    < Duration::from_secs(AUTO_FAILURE_COOLDOWN_SECS)
                {
                    record.fails += 1;
                } else {
                    record.fails = 1;
                }
                record.last_fail = now;
            })
            .or_insert(ServeRecord {
                last: now,
                count: 0,
                fails: 1,
                last_fail: now,
            });
    }

    /// The soft-cooldown factor of a model.
    ///
    /// 1.0 while the model has not served inside the cooldown window; the
    /// more it served inside it, the lower it ranks — one serving halves its
    /// priority, two servings cut it to a third. The ladder therefore walks
    /// down one rung per request and comes back to the head once the window
    /// is over: a rotation, not a ban.
    ///
    /// A model that *failed* sinks further and for longer: the failure window
    /// is twice the rotation window, and the factor is a quarter of the
    /// remaining priority on the first failure. A model whose id the provider
    /// does not serve must not be the first candidate of every request.
    ///
    /// With the rotation layer off the factor is always 1.0: the ladder order
    /// is then decided by the capabilities alone.
    fn soft_cooldown_factor(&self, provider: &str, model: &str, now: Instant) -> f64 {
        if !self.rotation {
            return 1.0;
        }
        let key = format!("{provider}/{model}");
        let Some(record) = self.served_at.get(&key) else {
            return 1.0;
        };
        let mut factor = 1.0;
        if now.saturating_duration_since(record.last) < Duration::from_secs(AUTO_SOFT_COOLDOWN_SECS)
        {
            factor *= 1.0 / (1.0 + record.count as f64);
        }
        if record.fails > 0
            && now.saturating_duration_since(record.last_fail)
                < Duration::from_secs(AUTO_FAILURE_COOLDOWN_SECS)
        {
            factor *= AUTO_FAILURE_FACTOR / (1.0 + record.fails.saturating_sub(1) as f64);
        }
        factor
    }

    /// Whether a provider is served by the web executor (a browser session
    /// instead of an API): such a backend answers with plain text and never
    /// emits tool calls.
    fn is_web_executor(&self, provider: &str) -> bool {
        self.registry
            .as_ref()
            .and_then(|registry| registry.get(provider))
            .and_then(|entry| entry.executor.as_deref())
            .is_some_and(|executor| executor == "web")
    }

    /// Whether this provider is the machine's own model server: keyless and
    /// bound to a loopback address.
    ///
    /// The local reserve cannot bill anyone, so `auto` keeps it out of the
    /// cloud ladder: it is the last group of the plan, and one of the 24
    /// attempts is held for it when it can answer (plan 2026-12, R0).
    fn is_local_reserve_provider(&self, provider: &str) -> bool {
        let Some(registry) = self.registry.as_ref() else {
            return false;
        };
        let Some(entry) = registry.get(provider) else {
            return false;
        };
        entry.auth_type.as_deref() == Some("none")
            && entry.base_url.as_deref().is_some_and(is_loopback_url)
    }

    /// The admission snapshot `auto` judges against, taken once per plan or
    /// relay so one request does not query the connection table per candidate.
    fn free_admission(&self) -> Option<crate::free_routes::FreeAdmission> {
        self.free_gate
            .as_ref()
            .map(|_| crate::free_routes::FreeAdmission::snapshot(self.db.as_deref()))
    }

    /// Split the scored pool into the cloud ladder and the local reserve.
    fn split_off_reserve<'a, T>(
        &self,
        scored: Vec<Scored<T>>,
        provider_of: impl Fn(&T) -> &'a str,
    ) -> (Vec<Scored<T>>, Vec<Scored<T>>) {
        scored
            .into_iter()
            .partition(|row| !self.is_local_reserve_provider(provider_of(&row.item)))
    }

    /// Build a dynamic Switchyard candidate plan with deterministic time injection.
    pub fn auto_plan_at(&self, request: &ChatCompletionRequest, now: Instant) -> Plan {
        let (rows, sticky) = self.auto_selection(request, now);
        Self::auto_plan_from_rows(rows, sticky)
    }

    fn auto_plan_from_rows(
        rows: Vec<PlanCandidate>,
        sticky: Option<crate::sticky::StickyTicket>,
    ) -> Plan {
        Plan {
            config: ComboConfig::default(),
            steps: rows
                .into_iter()
                .take_while(|row| row.excluded.is_empty())
                .map(|row| (row.provider, row.model))
                .collect(),
            combo_name: Some(AUTO_COMBO_NAME.to_string()),
            sticky,
        }
    }

    /// Promote the first eligible candidate with a known, strictly higher band.
    /// Unknown bands cannot establish an upgrade. Preserve all fallback rows.
    fn escalate_rows(mut rows: Vec<PlanCandidate>, step: u32) -> Vec<PlanCandidate> {
        if step == 0 {
            return rows;
        }
        let band = |row: &PlanCandidate| row.intelligence.as_ref().and_then(|i| i.band);
        let Some(current) = rows
            .first()
            .filter(|row| row.excluded.is_empty())
            .and_then(band)
        else {
            return rows;
        };
        if let Some(index) = rows.iter().position(|row| {
            row.excluded.is_empty() && band(row).is_some_and(|level| level > current)
        }) {
            let selected = rows.remove(index);
            rows.insert(0, selected);
        }
        rows
    }

    fn auto_selection(
        &self,
        request: &ChatCompletionRequest,
        now: Instant,
    ) -> (Vec<PlanCandidate>, Option<crate::sticky::StickyTicket>) {
        let (rows, sticky, _, _) = self.auto_selection_hinted(request, now, None);
        (rows, sticky)
    }

    /// Like [`Self::auto_selection`], but with an explicit task-class hint from the
    /// `auto/<class>` alias. The client header stays authoritative for classification.
    fn auto_selection_hinted(
        &self,
        request: &ChatCompletionRequest,
        now: Instant,
        class_hint: Option<&str>,
    ) -> (
        Vec<PlanCandidate>,
        Option<crate::sticky::StickyTicket>,
        crate::escalation::Escalation,
        Option<serde_json::Value>,
    ) {
        let (rows, sticky, comparison) =
            self.auto_selection_with_hints_at(request, None, class_hint, now);
        let mut shadow_json = None;
        if let Some(comparison) = comparison {
            tracing::debug!(?comparison, "Auto B0/B1 comparison");
            let b1_head = comparison
                .ranking
                .order
                .first()
                .and_then(|&i| comparison.baseline.get(i));
            shadow_json = Some(serde_json::json!({
                "baseline_head": comparison.baseline.first(),
                "b1_head": b1_head,
                "b1_order": comparison.ranking.order,
                "comparable_candidates": comparison.ranking.comparable_candidates,
            }));
        }
        let escalation = if self.auto_escalation {
            crate::escalation::detect(&request.messages)
        } else {
            crate::escalation::Escalation::default()
        };
        let rows = Self::escalate_rows(rows, escalation.step);
        (rows, sticky, escalation, shadow_json)
    }

    /// W3 decision log: class, chosen provider/model, escalation step and
    /// reasons. `request_id` is the attribution token stamped on the request; the
    /// same token lands on the `call_logs.request_id` rows of the attempts, so a
    /// decision joins the calls it produced on one id instead of on timestamps.
    /// Outcome (success/latency/tokens) stays in `call_logs`.
    fn log_auto_decision(
        &self,
        class: &str,
        provider: &str,
        model: &str,
        escalation: u32,
        reasons: &[&'static str],
        meta: AutoDecisionMeta<'_>,
    ) {
        let request_id = meta.request_id;
        let Some(db) = self.db.as_ref() else {
            return;
        };
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let id = format!(
            "auto-{nanos}-{}",
            COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        );
        let manual_band = self
            .manual_levels
            .then(|| {
                crate::manual_levels::load_manual_levels().and_then(|t| {
                    TaskClass::parse_hint(class).and_then(|c| t.band_for(c, provider, model))
                })
            })
            .flatten();
        let mut factors = serde_json::json!({
            "escalation": escalation,
            "reasons": reasons,
            "policy": if self.manual_levels && manual_band.is_some() { "manual_levels" } else { "intelligence_demand" },
            "band": manual_band,
        });
        if let Some(shadow) = meta.shadow
            && let Some(obj) = factors.as_object_mut()
        {
            obj.insert("shadow_b1".into(), shadow.clone());
        }
        let guard = db.connection();
        let insert = |id: Option<&str>| {
            guard.execute(
            "INSERT INTO routing_decisions(id, request_id, task_type, combo_id, provider_selected, model_selected, score, factors_json, fallbacks_triggered, success, latency_ms, cost, source, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, ?7, ?8, NULL, NULL, NULL, 'auto', strftime('%Y-%m-%dT%H:%M:%fZ','now'))",
            rusqlite::params![id, request_id, class, AUTO_COMBO_NAME, provider, model, factors.to_string(), escalation as i64],
        )
        };
        let result = match insert(Some(&id)) {
            // Legacy INTEGER PRIMARY KEY requires SQLite to assign its own ID.
            Err(rusqlite::Error::SqliteFailure(error, _))
                if error.code == rusqlite::ErrorCode::TypeMismatch =>
            {
                insert(None)
            }
            result => result,
        };
        if let Err(error) = result {
            tracing::warn!("routing decision log failed: {error}");
        }
    }

    /// Local stand entry point; pass the original header (including malformed
    /// values as Some("")) before ingress normalizes it, and unmodified metadata.
    /// Like the normal planner, this obtains one ticket; do not call both for
    /// the same dispatch simply to get diagnostics.
    pub fn auto_selection_with_hint_at(
        &self,
        request: &ChatCompletionRequest,
        header: Option<&str>,
        now: Instant,
    ) -> (
        Vec<PlanCandidate>,
        Option<crate::sticky::StickyTicket>,
        Option<AutoSelectionComparison>,
    ) {
        self.auto_selection_with_hints_at(request, header, None, now)
    }

    fn auto_selection_with_hints_at(
        &self,
        request: &ChatCompletionRequest,
        header: Option<&str>,
        class_hint: Option<&str>,
        now: Instant,
    ) -> (
        Vec<PlanCandidate>,
        Option<crate::sticky::StickyTicket>,
        Option<AutoSelectionComparison>,
    ) {
        let inspection = crate::inspector::inspect_request(request);
        let now_unix = crate::sticky::unix_now();
        let class_hint =
            class_hint.or_else(|| auto_class_override(&request.model).map(TaskClass::as_str));
        let class = self.intelligence_routing.enabled.then(|| {
            header
                .map(|h| TaskClass::parse_hint(h).unwrap_or(TaskClass::General))
                .or_else(|| task_class::request_task_class(request))
                .or_else(|| {
                    request.metadata.as_ref()?.get("task_class").map(|hint| {
                        hint.as_str()
                            .and_then(TaskClass::parse_hint)
                            .unwrap_or(TaskClass::General)
                    })
                })
                .or_else(|| class_hint.and_then(TaskClass::parse_hint))
                .unwrap_or_else(|| Self::auto_task_class(request, &inspection))
        });
        let general_demand = TaskDemand {
            primary_dimension: Some("general".into()),
            scores: [("general".into(), 25.0)].into(),
            reasoning: false,
            tools: false,
            vision: false,
        };
        let demand = class.and_then(|class| {
            if class == TaskClass::General {
                Some(&general_demand)
            } else {
                Self::auto_task_demand(class)
            }
        });
        let admission = self.free_admission();
        let sticky = self
            .sticky
            .as_ref()
            .filter(|_| self.rotation)
            .and_then(|store| store.ticket(request, tenant_of(request), now_unix));
        // In legacy mode a fresh general rating acts as a priority floor;
        // the opt-in intelligence mode reads dimensions through rank_auto_rows.
        let evidence = match &self.auto_selection_mode {
            AutoSelectionMode::Off => None,
            AutoSelectionMode::Shadow(evidence) | AutoSelectionMode::Apply(evidence) => {
                Some(evidence.as_ref())
            }
        };
        // Legacy mode uses the rating floor; intelligence routing qualifies
        // each candidate against the requested dimensions.
        let ratings = Some(
            self.intelligence
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .snapshot(),
        );
        let (availability, hidden_providers): (
            HashMap<(String, String), heterion_router_db::repos::ModelAvailabilityRow>,
            HashSet<String>,
        ) = self
            .db
            .as_ref()
            .map(|db| {
                let guard = db.connection();
                (
                    heterion_router_db::repos::model_availability(&guard).unwrap_or_default(),
                    heterion_router_db::repos::unavailable_providers(&guard).unwrap_or_default(),
                )
            })
            .unwrap_or_default();
        let availability: HashMap<_, _> = availability
            .values()
            .map(|row| ((row.provider.as_str(), row.model_id.as_str()), row))
            .collect();
        let legacy_ratings = ratings.as_deref().filter(|_| class.is_none());
        let apply = matches!(self.auto_selection_mode, AutoSelectionMode::Apply(_));
        let report_selection_cost = class.is_some() || evidence.is_some();
        let pool = self.auto_pool();
        let mut rows = Vec::with_capacity(pool.len());
        rows.extend(pool.into_iter().filter_map(|mut candidate| {
            if hidden_providers.contains(&candidate.provider) {
                return None;
            }
            let availability_row = availability
                .get(&(candidate.provider.as_str(), candidate.model.as_str()))
                .copied();
            if availability_row.is_some_and(|row| !row.available) {
                return None;
            }
            let benchmarked =
                if let Some(score) = availability_row.and_then(|row| row.benchmark_score) {
                    // The measured balanced suite is the primary priority band;
                    // capability/rating priority only breaks ties inside it.
                    let band = (score / 6.0 * 300.0).clamp(0.0, 300.0);
                    let tie = candidate.base_priority.clamp(0.0, 300.0) * 0.001;
                    candidate.base_priority = band + tie;
                    true
                } else {
                    false
                };
            let capabilities = candidate.capabilities;
            let spec =
                Self::spec_with_capabilities(&candidate.provider, &candidate.model, capabilities);
            // Manual table replaces AA profile's soft reasoning/tools gates;
            // client-supplied tools/images and the vision flag are still enforced.
            let manual_demand;
            let effective_demand = if self.manual_levels {
                manual_demand = demand.map(|d| TaskDemand {
                    primary_dimension: d.primary_dimension.clone(),
                    scores: d.scores.clone(),
                    reasoning: false,
                    tools: false,
                    vision: d.vision,
                });
                manual_demand.as_ref()
            } else {
                demand
            };
            let item = self.evaluate_candidate(
                candidate,
                &spec,
                request,
                &inspection,
                now,
                admission.as_ref(),
                class,
                effective_demand,
                legacy_ratings,
                benchmarked,
                report_selection_cost,
            );
            Some(EvaluatedCandidate {
                observations: ratings
                    .as_deref()
                    .filter(|_| class.is_some() || evidence.is_some())
                    .and_then(|s| s.dimensions(&item.provider, &item.model)),
                item,
                spec,
                capabilities,
            })
        }));
        self.cooldowns.apply_cooldowns(
            rows.iter_mut()
                .map(|r| &mut r.item)
                .filter(|r| r.excluded.is_empty())
                .map(|r| (r.provider.as_str(), r.model.as_str(), &mut r.availability)),
            now,
        );
        // Take one short lock for the ordered breaker checks, but still call
        // allow for every eligible row, including cooled rows: an expired
        // breaker gives exactly one candidate its half-open probe.
        let mut breaker_open: Vec<_> = rows.iter().map(|r| r.item.excluded.is_empty()).collect();
        {
            let mut breakers = self.lock_breakers();
            let mut start = 0;
            for group in rows.chunk_by(|a, b| a.item.provider == b.item.provider) {
                let end = start + group.len();
                breakers.mark_refusals(&group[0].item.provider, now, &mut breaker_open[start..end]);
                start = end;
            }
        }
        for (row, breaker_open) in rows.iter_mut().zip(breaker_open) {
            let row = &mut row.item;
            if !row.excluded.is_empty() {
                continue;
            }
            let in_cooldown = row.availability == 0.0;
            if breaker_open {
                row.availability = 0.0;
            }
            row.effective =
                row.base_priority * row.quality_score * row.availability * row.soft_cooldown;
            if row.effective <= 0.0 {
                row.excluded = if in_cooldown {
                    "cooldown"
                } else if breaker_open {
                    "breaker"
                } else {
                    "zero_score"
                }
                .into();
            }
        }
        let mut order = if let Some(class) = class {
            self.rank_auto_rows(&mut rows, class, demand, sticky.as_ref(), now_unix)
        } else {
            let valid = rows
                .iter()
                .enumerate()
                .filter(|(_, row)| row.item.excluded.is_empty() && row.item.effective > 0.0)
                .map(|(i, row)| Scored {
                    item: i,
                    effective: row.item.effective,
                    base_priority: row.item.base_priority,
                    tier: row.spec.tier,
                    cooling: row.item.soft_cooldown < 1.0,
                })
                .collect();
            let (mut main, mut reserve) =
                self.split_off_reserve(valid, |i| rows[*i].item.provider.as_str());
            sort_by_effective(&mut main);
            sort_by_effective(&mut reserve);
            let cost = |i: usize| {
                rows[i]
                    .item
                    .intelligence
                    .as_ref()
                    .map_or(CostClass::Unknown, |d| d.cost_class)
            };
            // General has no intelligence band. Preserve effective order within cost.
            main.sort_by_key(|row| cost(row.item));
            let mut order: Vec<_> = self
                .spread_head(main, request, &rows, cost)
                .into_iter()
                .chain(reserve)
                .map(|row| row.item)
                .collect();
            if let (Some(store), Some(ticket)) = (&self.sticky, &sticky) {
                let mut steps = order
                    .iter()
                    .map(|&i| (rows[i].item.provider.clone(), rows[i].item.model.clone()))
                    .collect();
                if store.reorder(ticket, &mut steps, |provider| {
                    self.is_local_reserve_provider(provider)
                }) && let Some(i) = order.iter().position(|&i| {
                    rows[i].item.provider == steps[0].0 && rows[i].item.model == steps[0].1
                }) && cost(order[i]) == cost(order[0])
                {
                    order[..=i].rotate_right(1);
                }
            }
            order
        };
        let comparison = evidence
            .filter(|_| is_auto_model(&request.model))
            .map(|evidence| {
                let b1_hint = header.or_else(|| {
                    (!request.extra.contains_key(task_class::TASK_CLASS_FIELD)
                        && request
                            .metadata
                            .as_ref()
                            .and_then(|m| m.get("task_class"))
                            .is_none())
                    .then_some(class_hint)
                    .flatten()
                });
                let comparison = self.compare_auto_orders(
                    request,
                    b1_hint,
                    &inspection,
                    &rows,
                    &order,
                    sticky.as_ref(),
                    evidence,
                    now_unix,
                );
                if apply && comparison.ranking.order.iter().copied().ne(0..order.len()) {
                    order = comparison.ranking.order.iter().map(|&i| order[i]).collect();
                }
                comparison
            });
        let mut pending: Vec<_> = rows.into_iter().map(|row| Some(row.item)).collect();
        let mut ordered = Vec::with_capacity(pending.len());
        ordered.extend(
            order
                .into_iter()
                .map(|i| pending[i].take().expect("selected row once")),
        );
        ordered.extend(pending.into_iter().flatten().map(|mut row| {
            if row.excluded.is_empty() {
                row.excluded = "zero_score".into();
            }
            row.effective = 0.0;
            row
        }));
        (ordered, sticky, comparison)
    }

    #[allow(clippy::too_many_arguments)]
    fn compare_auto_orders(
        &self,
        request: &ChatCompletionRequest,
        header: Option<&str>,
        inspection: &crate::inspector::RequestInspection,
        rows: &[EvaluatedCandidate],
        order: &[usize],
        sticky: Option<&crate::sticky::StickyTicket>,
        evidence: &AutoSelectionEvidence,
        now_unix: u64,
    ) -> AutoSelectionComparison {
        use crate::intelligence::Freshness;
        use auto_intelligence::{AdmittedCandidate, B1Ranking};

        let active_user = request
            .messages
            .iter()
            .rev()
            .find(|m| !matches!(m.role.as_str(), "system" | "developer"))
            .filter(|m| m.role == "user")
            .map(heterion_router_core::ChatMessage::text);
        // Ingress normalizes either hint into the same marker. It cannot
        // distinguish explicit General from a malformed hint; both keep B0.
        let hint = header.or_else(|| {
            request
                .extra
                .contains_key(task_class::TASK_CLASS_FIELD)
                .then(|| {
                    task_class::request_task_class(request)
                        .filter(|&class| class != TaskClass::General)
                        .map_or("", TaskClass::as_str)
                })
        });
        let assessment = task_class::classify_routing_task(
            hint,
            request.metadata.as_ref(),
            active_user.as_deref(),
            inspection,
        );
        let mut comparison = AutoSelectionComparison {
            assessment,
            baseline: order
                .iter()
                .map(|&i| (rows[i].item.provider.clone(), rows[i].item.model.clone()))
                .collect(),
            ranking: B1Ranking {
                order: (0..order.len()).collect(),
                reasons: vec![auto_intelligence::B1Reason::Baseline; order.len()],
                comparable_candidates: 0,
            },
            insufficient: vec![None; order.len()],
        };
        let Some(class) = assessment
            .class_for_routing()
            .filter(|_| active_user.is_some() && request.reasoning_effort.is_none())
        else {
            return comparison;
        };
        let (Some(demand), Some(policy)) =
            (Self::auto_task_demand(class), evidence.policies.get(&class))
        else {
            return comparison;
        };
        // The current General demand has no measured skills. It is an assessed
        // General request, not the disabled mode, but there is nothing to rank.
        if demand.scores.is_empty() {
            return comparison;
        }
        let ranking = auto_intelligence::Request {
            enabled: true,
            class,
            required_scores: demand
                .scores
                .iter()
                .map(|(name, &minimum)| (name.clone(), minimum))
                .collect(),
            primary_dimension: demand.primary_dimension.as_deref(),
            band_thresholds: &[0.0, 20.0, 25.0, 30.0, 45.0, 55.0, 65.0],
            sticky_id: None,
        };
        let bound = sticky.and_then(|ticket| ticket.bound.as_ref());
        let needs_vision = demand.vision || assessment.required.vision;
        let needs_reasoning = demand.reasoning || assessment.required.reasoning;
        let needs_tools = demand.tools || assessment.required.tools;
        let mut scores: Vec<_> = demand
            .scores
            .keys()
            .map(|skill| (skill.clone(), None))
            .collect();
        let mut context_fits = HashMap::new();
        let mut candidates = Vec::with_capacity(order.len());
        for (pos, &index) in order.iter().enumerate() {
            let row = &rows[index];
            let item = &row.item;
            let (provider, model) = (item.provider.as_str(), item.model.as_str());
            let sticky = bound == comparison.baseline.get(pos);
            let debug = item.intelligence.as_ref();
            let observe = |skill: &str| row.observations.and_then(|dims| dims.get(skill));
            let fresh =
                |skill| observe(skill).filter(|o| o.freshness(now_unix) == Freshness::Fresh);
            let seconds_per_task = debug
                .and_then(|d| d.primary_dimension.as_deref())
                .or(ranking.primary_dimension)
                .and_then(fresh)
                .and_then(|o| o.time_per_task_min)
                .map(|minutes| minutes * 60.0)
                .filter(|s| s.is_finite() && *s >= 0.0);
            let mut stale = false;
            for (skill, score) in &mut scores {
                *score = observe(skill.as_str()).and_then(|observation| {
                    match observation.freshness(now_unix) {
                        Freshness::Fresh => observation.score,
                        freshness => {
                            stale |= freshness == Freshness::Stale;
                            None
                        }
                    }
                });
            }
            let candidate = auto_intelligence::Candidate {
                id: model,
                scores: std::mem::take(&mut scores),
                stale,
                cost_class: item.selection_cost.unwrap_or(CostClass::Unknown),
                request_cost: debug.and_then(|d| d.cost_estimate),
                seconds_per_task,
                priority: item.effective,
                qualified_unknown_mechanical: false,
                reserve: self.is_local_reserve_provider(provider),
            };
            let spec = &row.spec;
            let reason = if item.soft_cooldown < 1.0 {
                Some("soft_cooldown")
            } else if needs_vision && !spec.supports_vision {
                Some("no_vision")
            } else if needs_reasoning
                && !row
                    .capabilities
                    .map_or(spec.tier == ModelTier::FrontierReasoning, |caps| {
                        caps.reasoning
                    })
            {
                Some("no_reasoning")
            } else if needs_tools && spec.tool_support != ToolSupport::Native {
                Some("no_native_tools")
            } else {
                let limit =
                    Self::context_limit_with_capabilities(provider, model, row.capabilities);
                let native = request.responses_input.is_some()
                    && self.uses_native_responses(provider, model);
                if !*context_fits.entry((limit, native)).or_insert_with(|| {
                    crate::context_pruner::prepare_context(
                        &mut context_request(request, native),
                        limit,
                    )
                    .is_ok()
                }) {
                    Some("context")
                } else {
                    candidate.exclusion(&ranking)
                }
            };
            comparison.insufficient[pos] = reason;
            let variant = (!sticky && reason.is_none())
                .then(|| (evidence.variants)(request, provider, model))
                .flatten()
                .filter(|v| v.provider == provider && v.model == model);
            candidates.push(AdmittedCandidate {
                variant,
                reserve: candidate.reserve,
                band: debug
                    .and_then(|d| d.band)
                    .or_else(|| candidate.band(&ranking)),
                cost_class: candidate.cost_class,
                request_cost: candidate.request_cost,
                seconds_per_task: candidate.seconds_per_task,
                sticky,
            });
            scores = candidate.scores;
        }
        comparison.ranking = auto_intelligence::rank_candidates_b1(
            &candidates,
            demand,
            Some(policy),
            &evidence.profiles,
        );
        comparison
    }

    /// Draw the head of the ladder among the models of its own class.
    ///
    /// The ladder says which model is *best suited*; the head says who
    /// answers *now*. Without the spread the same model takes every request
    /// until its quota is gone, while the models of its class stand idle.
    /// The spread lets the weight of the class decide who takes the head.
    ///
    /// Three rules keep the contracts:
    ///
    /// - only the head's own class takes part, and only the models that
    ///   stand right next to it: a model of another class between them
    ///   keeps its place, so the order of the classes never changes;
    /// - a candidate that just served is no peer: the rotation has already
    ///   demoted it, and the traffic must not go straight back to it;
    /// - a peer stands next to the head: a candidate far below the head is a
    ///   fallback, not a peer, and must not take the head from a better
    ///   model.
    ///
    /// With the rotation layer off the ladder order is pinned, so the spread
    /// is off as well.
    fn spread_head(
        &self,
        mut scored: Vec<Scored<usize>>,
        request: &ChatCompletionRequest,
        rows: &[impl Borrow<PlanCandidate>],
        cost: impl Fn(usize) -> CostClass,
    ) -> Vec<Scored<usize>> {
        if !self.rotation || scored.len() < 2 {
            return scored;
        }
        let head = &scored[0];
        let floor = head.effective * AUTO_SPREAD_PEER_RATIO;
        // The peers of the head: the run of models that stand next to it and
        // belong to its class.
        let head_cost = cost(head.item);
        let peers = scored
            .iter()
            .take_while(|candidate| {
                !(cost(candidate.item) != head_cost
                    || candidate.tier != head.tier
                    || candidate.effective < floor
                    || candidate.cooling)
            })
            .count();
        if peers < 2 {
            return scored;
        }
        // Equal peers share a provider's weight instead of multiplying it by catalogue size.
        let provider = |i: usize| rows[scored[i].item].borrow().provider.as_str();
        let mut peer_counts = std::collections::HashMap::new();
        for i in 0..peers {
            *peer_counts.entry(provider(i)).or_insert(0_u32) += 1;
        }
        let weighted: Vec<spread::Weighted<usize>> = (0..peers)
            .map(|index| {
                spread::Weighted::new(
                    index,
                    scored[index].base_priority.max(0.0) / f64::from(peer_counts[provider(index)]),
                )
            })
            .collect();
        let order = spread::weighted_shuffle(&weighted, spread::request_seed(request));
        let chosen = order[0];
        scored[..=chosen].rotate_right(1);
        scored
    }

    /// The `auto` plan with the numbers that decided every candidate.
    ///
    /// The plan itself only says which models are tried and in which order —
    /// it never says why a model that the registry lists is *not* in it. This
    /// method answers that: for every candidate of the pool it reports the
    /// base priority, the quality score, the availability state, the soft
    /// cooldown factor, the resulting effective priority and, when the
    /// candidate was dropped, the reason (`no_backend`, `no_vision`,
    /// `no_tools`, `context`, `cooldown`, `breaker`, `zero_score`).
    pub fn auto_plan_debug(&self, request: &ChatCompletionRequest) -> Vec<PlanCandidate> {
        self.auto_selection(request, Instant::now()).0
    }

    /// Score one candidate of the pool — or say why it cannot be scored.
    ///
    /// The plan and the debug view must never disagree, so both read the
    /// numbers from here.
    #[allow(clippy::too_many_arguments)]
    fn evaluate_candidate(
        &self,
        candidate: PoolCandidate,
        spec: &ModelSpec,
        request: &ChatCompletionRequest,
        inspection: &crate::inspector::RequestInspection,
        now: Instant,
        admission: Option<&crate::free_routes::FreeAdmission>,
        class: Option<TaskClass>,
        demand: Option<&TaskDemand>,
        ratings: Option<&crate::intelligence::Snapshot>,
        benchmarked: bool,
        report_selection_cost: bool,
    ) -> PlanCandidate {
        let mut row = PlanCandidate {
            provider: candidate.provider,
            model: candidate.model,
            base_priority: candidate.base_priority,
            quality_score: 0.0,
            availability: 0.0,
            soft_cooldown: 0.0,
            effective: 0.0,
            excluded: String::new(),
            selection_cost: None,
            intelligence: class.map(|task_class| PlanIntelligence {
                task_class,
                primary_dimension: demand.and_then(|d| d.primary_dimension.clone()),
                dimensions: Vec::new(),
                band: None,
                cost_class: CostClass::Unknown,
                cost_estimate: None,
            }),
        };

        // 1. Check if backend exists
        if !self.backends.contains_key(&row.provider) {
            row.excluded = "no_backend".to_string();
            return row;
        }

        // A registered Codex executor is already credential-checked at startup.
        // Classify only its route, never inspect accounts or live quota.
        let subscription = class.is_some()
            && row.provider == "codex"
            && self
                .backends
                .get("codex")
                .is_some_and(|backend| backend.name() == "codex")
            && self
                .registry
                .as_ref()
                .and_then(|registry| registry.get("codex"))
                .and_then(|entry| entry.executor.as_deref())
                == Some("codex");
        if self.auto_provider_override.allow_all {
            if self.auto_provider_override.excludes(&row.provider) {
                row.excluded = "excluded_by_auto_policy".into();
                return row;
            }
            // The operator explicitly opened Auto to all providers except
            // the configured exclusions: admit without a surcharge verdict,
            // still recording whether the route is provably free.
            if report_selection_cost {
                let connections = admission
                    .map(|a| a.connections(&row.provider))
                    .unwrap_or(&[]);
                let free = self.free_gate.as_ref().is_some_and(|gate| {
                    gate.verdict(
                        &row.provider,
                        &row.model,
                        self.registry.as_deref(),
                        connections,
                    )
                    .is_ok()
                });
                let cost = if free {
                    CostClass::Free
                } else {
                    CostClass::Metered
                };
                row.selection_cost = Some(cost);
                if let Some(debug) = row.intelligence.as_mut() {
                    debug.cost_class = cost;
                    debug.cost_estimate = free.then_some(0.0);
                }
            }
        } else if subscription {
            row.selection_cost = Some(CostClass::Subscription);
            if let Some(debug) = row.intelligence.as_mut() {
                debug.cost_class = CostClass::Subscription;
            }
            if !self.intelligence_routing.allows_subscription() {
                row.excluded = "outside_auto_cost_scope".into();
                return row;
            }
        } else if let Some(gate) = &self.free_gate {
            let connections = admission
                .map(|a| a.connections(&row.provider))
                .unwrap_or(&[]);
            if let Err(refusal) = gate.verdict(
                &row.provider,
                &row.model,
                self.registry.as_deref(),
                connections,
            ) {
                row.excluded = refusal.reason().into();
                return row;
            }
            row.selection_cost = Some(CostClass::Free);
            if let Some(debug) = row.intelligence.as_mut() {
                debug.cost_class = CostClass::Free;
                debug.cost_estimate = Some(0.0);
            }
        } else if class.is_some() {
            // No evidence, or a potentially metered route: fail closed until M3b.
            row.excluded = "no_free_evidence".into();
            return row;
        }

        // 3. Vision constraint
        if (inspection.has_images || demand.is_some_and(|d| d.vision)) && !spec.supports_vision {
            row.excluded = "no_vision".to_string();
            return row;
        }

        if demand.is_some_and(|d| d.reasoning)
            && !candidate
                .capabilities
                .map_or(spec.tier == ModelTier::FrontierReasoning, |caps| {
                    caps.reasoning
                })
        {
            row.excluded = "no_reasoning".into();
            return row;
        }

        // 4. Tool constraint & pseudo-tool check
        let needs_native_tools = demand.is_some_and(|d| d.tools);
        if inspection.has_tools || needs_native_tools {
            if spec.tool_support == ToolSupport::None {
                row.excluded = "no_tools".to_string();
                return row;
            }
            if candidate.web_executor {
                // The web executor has no tool head at all: its adapter
                // answers with page text and the backend hardcodes
                // `tool_calls: None`.
                row.excluded = "no_tools".to_string();
                return row;
            }
            if (needs_native_tools && spec.tool_support != ToolSupport::Native)
                || crate::model_spec::is_pseudo_tool_model(&row.provider, &row.model)
            {
                // Exclude pseudo-tool models when tools are requested
                row.excluded = "pseudo_tools".to_string();
                return row;
            }
        }

        // 5. Context filter vs JIT pruning feasibility
        if inspection.estimated_tokens > spec.context_window {
            let fits = if request.responses_input.is_some() {
                let native = self.uses_native_responses(&row.provider, &row.model);
                crate::context_pruner::prepare_context(
                    &mut context_request(request, native),
                    spec.context_window,
                )
                .is_ok()
            } else {
                crate::context_pruner::can_prune_to_fit(request, spec.context_window)
            };
            if !fits {
                row.excluded = "context".to_string();
                return row;
            }
        }

        // 6. Factor in inspection.stage weighting if applicable
        let stage_weight = match (inspection.stage, spec.tier) {
            (
                crate::inspector::AgentStage::Planning,
                crate::model_spec::ModelTier::FrontierReasoning,
            ) => 1.05,
            (
                crate::inspector::AgentStage::ErrorRecovery,
                crate::model_spec::ModelTier::FrontierReasoning,
            ) => 1.05,
            (
                crate::inspector::AgentStage::MechanicalToolLoop,
                crate::model_spec::ModelTier::FastExecution,
            ) => 1.05,
            _ => 1.0,
        };
        let rating_floor = if benchmarked {
            None
        } else {
            ratings
                .and_then(|snapshot| {
                    snapshot
                        .get(&row.provider, &row.model, "general")
                        .filter(|o| {
                            o.freshness(crate::sticky::unix_now())
                                == crate::intelligence::Freshness::Fresh
                        })
                })
                .and_then(|observation| observation.score)
                .filter(|score| score.is_finite() && *score > 0.0)
                .map(|score| score * 5.0)
        };
        let rated_base = rating_floor.map_or(candidate.base_priority, |floor| {
            candidate.base_priority.max(floor)
        });
        let adjusted_base = rated_base * stage_weight;

        // 7. Dynamic Priority Formula:
        // Effective Priority = Base Priority * Quality Score * Availability State
        let quality_score = self.quality_tracker.effective_score_at(&row.model, now);

        row.base_priority = adjusted_base;
        row.quality_score = quality_score;
        row.availability = 1.0;
        row.soft_cooldown = self.soft_cooldown_factor(&row.provider, &row.model, now);
        row
    }
}

#[async_trait]
impl ChatBackend for RoutingBackend {
    fn name(&self) -> &'static str {
        "routing"
    }

    fn failed_attempts(&self, token: &str) -> Vec<FailedAttempt> {
        self.lock_failed_attempts()
            .iter()
            .find(|(key, _)| key == token)
            .map(|(_, attempts)| attempts.clone())
            .unwrap_or_default()
    }

    fn attribution(&self, token: &str) -> Attribution {
        self.lock_attributions()
            .iter()
            .find(|(key, _)| key == token)
            .map(|(_, attribution)| attribution.clone())
            // Nothing was dispatched for this token — the request never
            // reached a provider (unknown model, every combo step failed), so
            // there is no provider to name.
            .unwrap_or_else(|| Attribution {
                provider: None,
                connection_id: None,
                combo_name: None,
                tokens_compressed: None,
                model: None,
            })
    }

    async fn complete(
        &self,
        request: ChatCompletionRequest,
    ) -> Result<ChatCompletionResponse, GatewayError> {
        let model = request.model.clone();
        let token = request_token(&request);
        let Plan {
            config,
            steps: plan,
            combo_name,
            sticky: plan_sticky,
        } = self.resolve(&model, &request)?;
        // A model that cannot see the picture is served through a borrowed
        // description of it. The relay borrows one backend directly, so it
        // cannot recurse into the ladder, and a relay that fails leaves the
        // request exactly as it was.
        let relayed = if self.vision_relay {
            self.relay_vision(&request, &plan).await
        } else {
            None
        };
        let request = relayed.unwrap_or(request);
        let mut last_error: Option<GatewayError> = None;
        let mut tripped = false;
        // Why a candidate was never asked. The request itself does not fit the
        // platform, so the refusal was certain; the client still has to learn
        // that, instead of "unknown model".
        let mut skipped_too_large: Option<GatewayError> = None;

        let is_failover_plan = combo_name.is_some() || plan.len() > 1;
        let mut cooled = false;
        // The unified pool holds the whole live catalogue; the budget keeps a
        // request from walking every dead model in it one by one.
        //
        // The local reserve is not a rung of that pool: when one can answer,
        // the pool keeps AUTO_MAX_ATTEMPTS - 1 attempts and the reserve keeps
        // the last one, so a long dead tail cannot crowd the machine's own
        // model out of the budget (plan 2026-12, R0).
        let is_auto = combo_name.as_deref() == Some(AUTO_COMBO_NAME);
        let reserve_in_plan = is_auto
            && plan
                .iter()
                .any(|(name, _)| self.is_local_reserve_provider(name));
        let main_budget = if is_auto {
            if reserve_in_plan {
                AUTO_MAX_ATTEMPTS - 1
            } else {
                AUTO_MAX_ATTEMPTS
            }
        } else {
            usize::MAX
        };
        let mut main_attempts = 0usize;
        let mut reserve_attempts = 0usize;
        let mut skip_opencode = false;
        let mut skip_codex = false;

        'candidates: for (name, target_model) in &plan {
            if (skip_codex && name == "codex") || (skip_opencode && name == "opencode-free") {
                continue;
            }
            // A spent pool does not keep walking its dead tail: the remaining
            // attempt belongs to the local reserve, which stands last.
            let is_reserve = is_auto && self.is_local_reserve_provider(name);
            if is_reserve {
                if reserve_attempts >= 1 {
                    continue;
                }
            } else if main_attempts >= main_budget {
                continue;
            }
            // The cooldown and the probation steer the *ladder*: they decide
            // which candidate to try next. The direct `provider/model` path is
            // left alone on purpose — a client that asked for one model by id
            // gets that model asked for, and a provider 4xx must not disable
            // the provider (frozen contract, AGENTS.md).
            if is_failover_plan {
                if !self.cooldowns.is_available(name, Some(target_model)) {
                    tracing::debug!(
                        provider = name,
                        model = target_model,
                        "skipping candidate: candidate is in active cooldown"
                    );
                    cooled = true;
                    continue;
                }
                // The probation is a quality signal, not a quota signal, so it
                // only demotes a candidate inside a failover plan.
                if self.quality_tracker.is_in_probation(target_model) {
                    tracing::debug!(
                        model = target_model,
                        "skipping candidate: model is in 15-minute probation"
                    );
                    continue;
                }
            }

            let target_limit = self.context_limit_for(name, target_model);
            let native = self.uses_native_responses(name, target_model);
            let (candidate_req, tokens_compressed) =
                match prepare_candidate(&request, target_limit, native) {
                    Ok(prepared) => prepared,
                    Err(reason) => {
                        skipped_too_large = Some(context_preparation_error(
                            name,
                            target_model,
                            target_limit,
                            reason,
                        ));
                        continue;
                    }
                };

            // A provider whose account budget is smaller than the prompt can
            // never serve it — the refusal is certain, so the ladder moves on
            // instead of paying for it (measured live 2026-11-16: groq's
            // per-minute budget is 8000 tokens, the agent prompts are tens of
            // thousands).
            if let Some(ceiling) = crate::provider_caps::max_prompt_tokens(name)
                && crate::context_pruner::fast_estimate_tokens(&candidate_req) > ceiling
            {
                tracing::debug!(
                    provider = %name,
                    model = %target_model,
                    ceiling = ceiling,
                    "skipping candidate: the prompt is bigger than the provider's budget"
                );
                skipped_too_large = Some(too_large_error(
                    name,
                    target_model,
                    &format!(
                        "the prompt is about {} tokens, the platform's per-minute budget is {ceiling} tokens",
                        crate::context_pruner::fast_estimate_tokens(&candidate_req)
                    ),
                ));
                continue;
            }

            // The request as this provider will see it: the rules of
            // `attempt()` have already brought it inside the platform's
            // limits.
            let attempt_request = attempt(&candidate_req, name, target_model, Some(target_limit));
            // A platform that counts the request in characters refuses the
            // whole request when it is too big, and cutting the history is not
            // always enough — one huge turn or the tool schemas alone are
            // already over the budget. The refusal is certain, so the ladder
            // moves on instead of paying for it.
            if let Some(limit) = crate::provider_caps::max_payload_chars(name)
                && payload_chars(&attempt_request) > limit
            {
                tracing::debug!(
                    provider = %name,
                    model = %target_model,
                    limit,
                    "skipping candidate: the request is bigger than the platform's character budget"
                );
                skipped_too_large = Some(too_large_error(
                    name,
                    target_model,
                    &format!(
                        "the request is {} characters, the platform's limit is {limit} characters",
                        payload_chars(&attempt_request)
                    ),
                ));
                continue;
            }

            let mut retry_count = 0;
            loop {
                if !self.lock_breakers().allow(name, Instant::now()) {
                    tripped = true;
                    break;
                }
                let Some(backend) = self.backends.get(name) else {
                    break;
                };
                if is_reserve {
                    reserve_attempts += 1;
                } else {
                    main_attempts += 1;
                }
                let attempt_started = std::time::Instant::now();
                match backend.complete(attempt_request.clone()).await {
                    Ok(response) => {
                        self.lock_breakers().record_success(name);
                        // Post-flight tool validation.
                        if let Err(e) = crate::resilience::verify_tool_response(&request, &response)
                        {
                            tracing::warn!(
                                model = target_model,
                                provider = name,
                                error = %e,
                                "auto: post-flight tool validation failed, penalising and failing over"
                            );
                            self.quality_tracker.record_failure(target_model);
                            // The upstream call happened and the answer was
                            // rejected: it is a failed candidate, so it gets
                            // its own journal row like any other refusal.
                            let validation_error = GatewayError::Upstream(format!(
                                "upstream status 200: tool validation failed ({e})"
                            ));
                            self.note_failed_attempt(
                                token.as_deref(),
                                name,
                                backend.as_ref(),
                                target_model,
                                Refusal {
                                    status: crate::error_status(&validation_error).as_u16(),
                                    duration_ms: elapsed_ms(attempt_started),
                                    error: Some(validation_error.to_string()),
                                },
                            );
                            // Don't attribute — we're failing over.
                            last_error = Some(validation_error);
                            if is_reserve {
                                // The reserve had its one attempt; nothing
                                // stands after it.
                                break 'candidates;
                            }
                            if main_attempts >= main_budget {
                                if reserve_in_plan && reserve_attempts == 0 {
                                    // The reserve keeps the last slot: leave
                                    // the retry loop and walk to it.
                                    break;
                                }
                                break 'candidates;
                            }
                            break;
                        }
                        self.quality_tracker.record_success(target_model);
                        self.note_trusted(name, target_model);
                        self.note_served(name, target_model);
                        self.attribute(
                            token.as_deref(),
                            name,
                            backend.as_ref(),
                            combo_name.as_deref(),
                            tokens_compressed,
                            Some(target_model),
                        );
                        // The upstream answered: bind the conversation to the
                        // candidate that actually served it (ADR-033).
                        if let Some(ticket) = plan_sticky.as_ref()
                            && let Some(store) = self.sticky.as_ref()
                        {
                            store.rebind(ticket, name, target_model, crate::sticky::unix_now());
                        }
                        return Ok(response);
                    }
                    Err(error) => {
                        if crate::codex::is_terminal_error(&error) {
                            return Err(error);
                        }
                        if is_backend_outage(&error) {
                            self.lock_breakers().record_failure(name, Instant::now());
                        }
                        // Update cooldowns/quality for dynamic routing decisions.
                        if let GatewayError::Upstream(ref msg) = error {
                            match upstream_status_or_recovered(msg) {
                                Some(429) => {
                                    let retry_after =
                                        crate::resilience::extract_retry_after_from_error_message(
                                            msg,
                                        );
                                    // Scoped to the model, not the provider: a rate
                                    // limit on one model must not disable its
                                    // siblings — least of all the Tier-3 high-quota
                                    // protector that exists to absorb exactly this.
                                    self.cooldowns.record_429(
                                        name,
                                        Some(target_model),
                                        retry_after,
                                    );
                                    // A rate limit is a quota event, not a
                                    // defective response: the quality penalty
                                    // (and with it the 15-minute probation) is
                                    // reserved for defective answers. Charging
                                    // it here would keep the model out of the
                                    // ladder 7.5x longer than its own cooldown
                                    // (30s -> 60s -> 120s).
                                }
                                Some(402) | Some(403) => {
                                    self.cooldowns.record_quota_error(name);
                                    self.quality_tracker.record_failure(target_model);
                                }
                                Some(s) if s >= 500 => {
                                    self.quality_tracker.record_failure(target_model);
                                    self.note_failed(name, target_model);
                                }
                                Some(400) | Some(401) | Some(404) | Some(422) => {
                                    // The candidate itself is the problem: this
                                    // id is not served, or the platform refuses
                                    // it. The model goes down for a while — the
                                    // owner's "an unstable model sinks
                                    // temporarily, keeping its intelligence and
                                    // its properties". Deliberately *not* the
                                    // quality tracker's penalty: a 4xx must not
                                    // put the model into the 15-minute
                                    // probation (contract I-12), and it must
                                    // not take the model out of the ladder.
                                    self.note_failed(name, target_model);
                                }
                                _ => {}
                            }
                        }
                        self.attribute(
                            token.as_deref(),
                            name,
                            backend.as_ref(),
                            combo_name.as_deref(),
                            tokens_compressed,
                            Some(target_model),
                        );
                        // One failed upstream call, one journal row. The
                        // request-outcome row names only the last attempt, so
                        // without this the earlier refusals are invisible.
                        self.note_failed_attempt(
                            token.as_deref(),
                            name,
                            backend.as_ref(),
                            target_model,
                            Refusal {
                                status: crate::error_status(&error).as_u16(),
                                duration_ms: elapsed_ms(attempt_started),
                                error: Some(error.to_string()),
                            },
                        );
                        if is_auto && exhausted_codex_pool(name, &error) {
                            skip_codex = true;
                            last_error = Some(error);
                            continue 'candidates;
                        }
                        if is_auto && unavailable_opencode_pool(name, &error) {
                            skip_opencode = true;
                            last_error = Some(error);
                            continue 'candidates;
                        }
                        let transient = Self::is_transient(&error);
                        last_error = Some(error);
                        if is_reserve {
                            // The reserve had its one attempt; nothing stands
                            // after it.
                            break 'candidates;
                        }
                        if main_attempts >= main_budget {
                            if reserve_in_plan && reserve_attempts == 0 {
                                // The reserve keeps the last slot: leave the
                                // retry loop and walk to it.
                                break;
                            }
                            break 'candidates;
                        }
                        if retry_count < config.max_retries && transient {
                            retry_count += 1;
                            if config.failover_before_retry {
                                break;
                            }
                            if config.retry_delay_ms > 0 {
                                tokio::time::sleep(std::time::Duration::from_millis(
                                    config.retry_delay_ms,
                                ))
                                .await;
                            }
                            continue;
                        }
                        break;
                    }
                }
            }
        }

        Err(last_error.unwrap_or_else(|| {
            if tripped {
                all_candidates_tripped(&model)
            } else if cooled {
                all_candidates_cooling(&model)
            } else if let Some(error) = skipped_too_large {
                error
            } else {
                no_candidate(&model)
            }
        }))
    }

    fn stream(&self, request: ChatCompletionRequest) -> ChunkStream {
        let this = self.clone();
        let model = request.model.clone();
        let token = request_token(&request);
        let (tx, rx) = mpsc::channel(64);

        tokio::spawn(async move {
            let Plan {
                config,
                steps: plan,
                combo_name,
                sticky: plan_sticky,
            } = match this.resolve(&model, &request) {
                Ok(resolved) => resolved,
                // Say the combo store is unavailable instead of streaming a
                // fabricated "unknown model".
                Err(error) => {
                    let _ = tx.send(Err(error)).await;
                    return;
                }
            };
            let mut last_error: Option<GatewayError> = None;
            let mut tripped = false;
            // Same reason as in `complete`: the request does not fit the
            // platform, so the client is told the limit it hit.
            let mut skipped_too_large: Option<GatewayError> = None;
            let is_failover_plan = combo_name.is_some() || plan.len() > 1;
            let mut cooled = false;
            // Same budget as in `complete`: the pool is the whole catalogue,
            // the request may not walk all of it, and the local reserve keeps
            // the last attempt when one can answer.
            let is_auto = combo_name.as_deref() == Some(AUTO_COMBO_NAME);
            let reserve_in_plan = is_auto
                && plan
                    .iter()
                    .any(|(name, _)| this.is_local_reserve_provider(name));
            let main_budget = if is_auto {
                if reserve_in_plan {
                    AUTO_MAX_ATTEMPTS - 1
                } else {
                    AUTO_MAX_ATTEMPTS
                }
            } else {
                usize::MAX
            };
            let mut main_attempts = 0usize;
            let mut reserve_attempts = 0usize;
            let mut skip_opencode = false;
            let mut skip_codex = false;

            'candidates: for (name, target_model) in &plan {
                if (skip_codex && name == "codex") || (skip_opencode && name == "opencode-free") {
                    continue;
                }
                // A spent pool does not keep walking its dead tail.
                let is_reserve = is_auto && this.is_local_reserve_provider(name);
                if is_reserve {
                    if reserve_attempts >= 1 {
                        continue;
                    }
                } else if main_attempts >= main_budget {
                    continue;
                }
                // Same rule as in `complete`: the cooldown and the probation
                // steer the ladder, not the direct `provider/model` path.
                if is_failover_plan {
                    if !this.cooldowns.is_available(name, Some(target_model)) {
                        tracing::debug!(
                            provider = name,
                            model = target_model,
                            "skipping candidate: candidate is in active cooldown"
                        );
                        cooled = true;
                        continue;
                    }
                    if this.quality_tracker.is_in_probation(target_model) {
                        tracing::debug!(
                            model = target_model,
                            "skipping candidate: model is in 15-minute probation"
                        );
                        continue;
                    }
                }

                let target_limit = this.context_limit_for(name, target_model);
                let native = this.uses_native_responses(name, target_model);
                let (candidate_req, tokens_compressed) =
                    match prepare_candidate(&request, target_limit, native) {
                        Ok(prepared) => prepared,
                        Err(reason) => {
                            skipped_too_large = Some(context_preparation_error(
                                name,
                                target_model,
                                target_limit,
                                reason,
                            ));
                            continue;
                        }
                    };

                // The same rule as in the non-streaming path: a prompt bigger
                // than the provider's account budget can never be served.
                if let Some(ceiling) = crate::provider_caps::max_prompt_tokens(name)
                    && crate::context_pruner::fast_estimate_tokens(&candidate_req) > ceiling
                {
                    tracing::debug!(
                        provider = %name,
                        model = %target_model,
                        ceiling = ceiling,
                        "skipping candidate: the prompt is bigger than the provider's budget"
                    );
                    skipped_too_large = Some(too_large_error(
                        name,
                        target_model,
                        &format!(
                            "the prompt is about {} tokens, the platform's per-minute budget is {ceiling} tokens",
                            crate::context_pruner::fast_estimate_tokens(&candidate_req)
                        ),
                    ));
                    continue;
                }

                // The request as this provider will see it, and the same
                // character budget as in the non-streaming path.
                let attempt_request =
                    attempt(&candidate_req, name, target_model, Some(target_limit));
                if let Some(limit) = crate::provider_caps::max_payload_chars(name)
                    && payload_chars(&attempt_request) > limit
                {
                    tracing::debug!(
                        provider = %name,
                        model = %target_model,
                        limit,
                        "skipping candidate: the request is bigger than the platform's character budget"
                    );
                    skipped_too_large = Some(too_large_error(
                        name,
                        target_model,
                        &format!(
                            "the request is {} characters, the platform's limit is {limit} characters",
                            payload_chars(&attempt_request)
                        ),
                    ));
                    continue;
                }

                let mut retry_count = 0;
                loop {
                    if !this.lock_breakers().allow(name, Instant::now()) {
                        tripped = true;
                        break;
                    }
                    let Some(backend) = this.backends.get(name).cloned() else {
                        break;
                    };
                    if is_reserve {
                        reserve_attempts += 1;
                    } else {
                        main_attempts += 1;
                    }
                    let attempt_started = std::time::Instant::now();
                    let mut stream = backend.stream(attempt_request.clone());

                    match stream.next().await {
                        Some(Ok(first)) => {
                            this.attribute(
                                token.as_deref(),
                                name,
                                backend.as_ref(),
                                combo_name.as_deref(),
                                tokens_compressed,
                                Some(target_model),
                            );
                            if tx.send(Ok(first)).await.is_err() {
                                return;
                            }
                            while let Some(item) = stream.next().await {
                                let failed = item.is_err();
                                if tx.send(item).await.is_err() || failed {
                                    return;
                                }
                            }
                            this.lock_breakers().record_success(name);
                            this.quality_tracker.record_success(target_model);
                            this.note_trusted(name, target_model);
                            this.note_served(name, target_model);
                            // A terminal SSE frame: the conversation keeps
                            // the candidate that streamed it (ADR-033).
                            if let Some(ticket) = plan_sticky.as_ref()
                                && let Some(store) = this.sticky.as_ref()
                            {
                                store.rebind(ticket, name, target_model, crate::sticky::unix_now());
                            }
                            return;
                        }
                        Some(Err(error)) => {
                            if crate::codex::is_terminal_error(&error) {
                                let _ = tx.send(Err(error)).await;
                                return;
                            }
                            if is_backend_outage(&error) {
                                this.lock_breakers().record_failure(name, Instant::now());
                            }
                            // Update cooldowns/quality for dynamic routing decisions.
                            if let GatewayError::Upstream(ref msg) = error {
                                match upstream_status_or_recovered(msg) {
                                    Some(429) => {
                                        let retry_after =
                                            crate::resilience::extract_retry_after_from_error_message(msg);
                                        // Model-scoped, as in the non-streaming path:
                                        // one rate-limited model must not take its
                                        // provider siblings down with it. A rate limit
                                        // is a quota event, not a model defect, so the
                                        // quality penalty stays out of it.
                                        this.cooldowns.record_429(
                                            name,
                                            Some(target_model),
                                            retry_after,
                                        );
                                    }
                                    Some(402) | Some(403) => {
                                        this.cooldowns.record_quota_error(name);
                                        this.quality_tracker.record_failure(target_model);
                                    }
                                    Some(s) if s >= 500 => {
                                        this.quality_tracker.record_failure(target_model);
                                        this.note_failed(name, target_model);
                                    }
                                    Some(400) | Some(401) | Some(404) | Some(422) => {
                                        // Model-scoped demotion, as in the
                                        // non-streaming path: the id is not
                                        // served or the platform refuses it, so
                                        // the model goes down for a while —
                                        // without the quality penalty that
                                        // would put it into the 15-minute
                                        // probation (contract I-12).
                                        this.note_failed(name, target_model);
                                    }
                                    _ => {}
                                }
                            }
                            this.attribute(
                                token.as_deref(),
                                name,
                                backend.as_ref(),
                                combo_name.as_deref(),
                                tokens_compressed,
                                Some(target_model),
                            );
                            // One failed upstream call, one journal row — the
                            // same rule as the non-streaming path.
                            this.note_failed_attempt(
                                token.as_deref(),
                                name,
                                backend.as_ref(),
                                target_model,
                                Refusal {
                                    status: crate::error_status(&error).as_u16(),
                                    duration_ms: elapsed_ms(attempt_started),
                                    error: Some(error.to_string()),
                                },
                            );
                            if is_auto && exhausted_codex_pool(name, &error) {
                                skip_codex = true;
                                last_error = Some(error);
                                continue 'candidates;
                            }
                            if is_auto && unavailable_opencode_pool(name, &error) {
                                skip_opencode = true;
                                last_error = Some(error);
                                continue 'candidates;
                            }
                            let transient = Self::is_transient(&error);
                            last_error = Some(error);
                            if is_reserve {
                                // The reserve had its one attempt; nothing
                                // stands after it.
                                break 'candidates;
                            }
                            if main_attempts >= main_budget {
                                if reserve_in_plan && reserve_attempts == 0 {
                                    // The reserve keeps the last slot: leave
                                    // the retry loop and walk to it.
                                    break;
                                }
                                break 'candidates;
                            }
                            if retry_count < config.max_retries && transient {
                                retry_count += 1;
                                if config.failover_before_retry {
                                    break;
                                }
                                if config.retry_delay_ms > 0 {
                                    tokio::time::sleep(std::time::Duration::from_millis(
                                        config.retry_delay_ms,
                                    ))
                                    .await;
                                }
                                continue;
                            }
                            break;
                        }
                        None => {
                            this.lock_breakers().record_success(name);
                            this.quality_tracker.record_success(target_model);
                            this.note_trusted(name, target_model);
                            this.note_served(name, target_model);
                            this.attribute(
                                token.as_deref(),
                                name,
                                backend.as_ref(),
                                combo_name.as_deref(),
                                tokens_compressed,
                                Some(target_model),
                            );
                            return;
                        }
                    }
                }
            }

            let error = last_error.unwrap_or_else(|| {
                if tripped {
                    all_candidates_tripped(&model)
                } else if cooled {
                    all_candidates_cooling(&model)
                } else if let Some(error) = skipped_too_large {
                    error
                } else {
                    no_candidate(&model)
                }
            });
            let _ = tx.send(Err(error)).await;
        });

        Box::pin(ReceiverStream::new(rx))
    }
}

// ADR-037: Codex returns 429 only after exhausting its internal account pool.
// This affects this Auto traversal only, not cooldowns or direct calls.
fn exhausted_codex_pool(provider: &str, error: &GatewayError) -> bool {
    provider == "codex"
        && match error {
            GatewayError::Upstream(message) => {
                upstream_status_or_recovered(message) == Some(429)
                    || message
                        .starts_with("codex: every account is cooling down or needs a re-login")
            }
            GatewayError::Egress(message) => {
                message.starts_with("codex: all accounts have unavailable egress")
            }
            _ => false,
        }
}

// This specific refusal affected the entire anonymous pool. Skip its siblings
// only for the current auto plan, without tripping the provider breaker.
fn unavailable_opencode_pool(provider: &str, error: &GatewayError) -> bool {
    provider == "opencode-free"
        && matches!(error, GatewayError::Upstream(message)
            if upstream_status_or_recovered(message) == Some(400)
                && message.contains("Model is unavailable"))
}

#[cfg(test)]
#[path = "normal_auto_mix.rs"]
mod normal_auto_mix;

#[cfg(test)]
mod latency;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::EchoBackend;

    fn plan_candidate(model: &str, excluded: &str) -> PlanCandidate {
        PlanCandidate {
            provider: "fixture".into(),
            model: model.into(),
            base_priority: 100.0,
            quality_score: 1.0,
            availability: 1.0,
            soft_cooldown: 1.0,
            effective: 100.0,
            excluded: excluded.into(),
            intelligence: None,
            selection_cost: None,
        }
    }

    #[test]
    fn escalation_skips_same_and_lower_bands() {
        let with_band = |name: &str, band| {
            let mut row = plan_candidate(name, "");
            row.intelligence = Some(PlanIntelligence {
                task_class: TaskClass::General,
                primary_dimension: None,
                dimensions: vec![],
                band: Some(band),
                cost_class: CostClass::Free,
                cost_estimate: None,
            });
            row
        };
        let rows = vec![
            with_band("current", 2),
            with_band("same", 2),
            with_band("lower", 1),
            with_band("higher", 3),
        ];
        let rows = RoutingBackend::escalate_rows(rows, 1);
        assert_eq!(rows[0].model, "higher");
        assert!(rows.iter().any(|row| row.model == "current"));
    }

    #[test]
    fn escalation_does_not_promote_excluded_or_unknown_levels() {
        let with_band = |name: &str, band, excluded: &str| {
            let mut row = plan_candidate(name, excluded);
            row.intelligence = Some(PlanIntelligence {
                task_class: TaskClass::General,
                primary_dimension: None,
                dimensions: vec![],
                band,
                cost_class: CostClass::Free,
                cost_estimate: None,
            });
            row
        };
        let rows = vec![
            with_band("current", Some(2), ""),
            with_band("unknown", None, ""),
            with_band("same", Some(2), ""),
            with_band("higher_cooled", Some(3), "cooldown"),
        ];
        let order: Vec<_> = RoutingBackend::escalate_rows(rows, 1)
            .into_iter()
            .map(|row| row.model)
            .collect();
        assert_eq!(order, ["current", "unknown", "same", "higher_cooled"]);
    }

    #[test]
    fn escalation_with_unknown_bands_stays_on_current_model() {
        let rows = vec![
            plan_candidate("1", ""),
            plan_candidate("2", ""),
            plan_candidate("3", "cooldown"),
        ];
        let order: Vec<_> = RoutingBackend::escalate_rows(rows, 1)
            .into_iter()
            .map(|r| r.model)
            .collect();
        assert_eq!(order, ["1", "2", "3"]);
    }

    #[test]
    fn escalation_never_empties_a_single_eligible_plan() {
        // One eligible candidate and an excluded tail: nowhere higher to go,
        // the plan stays and never empties.
        let rows = vec![
            plan_candidate("1", ""),
            plan_candidate("2", "cooldown"),
            plan_candidate("3", "breaker"),
        ];
        let stepped = RoutingBackend::escalate_rows(rows, 2);
        assert_eq!(stepped.len(), 3);
        assert_eq!(stepped[0].model, "1");
    }

    #[test]
    fn escalation_step_past_the_last_eligible_stays() {
        let rows = vec![
            plan_candidate("1", ""),
            plan_candidate("2", ""),
            plan_candidate("3", "cooldown"),
        ];
        let stepped = RoutingBackend::escalate_rows(rows, 3);
        let order: Vec<_> = stepped.iter().map(|r| r.model.as_str()).collect();
        assert_eq!(order, ["1", "2", "3"]);
    }

    #[test]
    fn escalation_flag_gates_the_ladder_rotation() {
        let build = |escalation: bool| {
            let db = memory_db();
            db.connection().execute_batch("INSERT INTO model_intelligence (provider,model_id,dimension,score,as_of,source,source_url) VALUES
                ('agentrouter','m1','general',10,date('now'),'fixture','https://example.test/1'),
                ('agentrouter','m2','general',30,date('now'),'fixture','https://example.test/2'),
                ('agentrouter','m3','general',60,date('now'),'fixture','https://example.test/3')").unwrap();
            let state = Arc::new(crate::catalog::CatalogState::new());
            let router = routing_with_db(&db, &["agentrouter"])
                .with_catalog_state(state.clone())
                .with_auto_provider_override(true, &[])
                .with_intelligence_routing(true)
                .with_rotation(false)
                .with_auto_escalation(escalation);
            router.attach_intelligence(Arc::new(crate::intelligence::IntelligenceStore::load(&db)));
            state.publish(HashMap::from([(
                "agentrouter".into(),
                vec!["m1".into(), "m2".into(), "m3".into()],
            )]));
            router
        };
        let head = |router: &RoutingBackend, messages: Vec<ChatMessage>| {
            let mut request = request("auto");
            request.messages = messages;
            request
                .extra
                .insert(task_class::TASK_CLASS_FIELD.into(), json!("mechanical"));
            router
                .resolve("auto", &request)
                .unwrap()
                .steps
                .first()
                .cloned()
        };
        let call = || ChatMessage {
            role: "assistant".into(),
            content: None,
            reasoning_content: None,
            tool_calls: Some(serde_json::json!([
                {"function": {"name": "bash", "arguments": "{\"cmd\":\"ls\"}"}}
            ])),
            tool_call_id: None,
            name: None,
        };
        let result = || ChatMessage {
            role: "tool".into(),
            content: Some(json!({"exit_code": 1})),
            reasoning_content: None,
            tool_calls: None,
            tool_call_id: Some("c1".into()),
            name: None,
        };
        let clean = vec![ChatMessage::plain("user".to_string(), "hello".to_string())];
        let failing = vec![
            ChatMessage::plain("user".to_string(), "fix".to_string()),
            call(),
            result(),
            call(),
            result(),
        ];
        for enabled in [false, true] {
            let router = build(enabled);
            let mut req = request("auto/mechanical");
            req.messages = failing.clone();
            let resolved = router.resolve(&req.model, &req).unwrap().steps;
            let planned = router.auto_plan(&req).steps;
            let debug: Vec<_> = router
                .auto_plan_debug(&req)
                .into_iter()
                .filter(|row| row.excluded.is_empty())
                .map(|row| (row.provider, row.model))
                .collect();
            assert_eq!(planned, resolved, "flag={enabled}");
            assert_eq!(debug, resolved, "flag={enabled}");
            assert!(resolved.len() >= 2);
        }
        let plain_head = head(&build(false), clean);
        assert!(plain_head.is_some(), "the fixture must build a plan");
        assert_eq!(
            head(&build(false), failing.clone()),
            plain_head,
            "flag off: the ladder keeps its head"
        );
        assert_ne!(
            head(&build(true), failing),
            plain_head,
            "flag on: the rule router promotes an eligible higher level"
        );
    }
    use futures::StreamExt;
    use heterion_router_core::ChatMessage;
    use heterion_router_providers::ProviderRegistry;
    use heterion_router_routing::RouteRule;
    use serde_json::json;

    #[derive(Debug, Clone)]
    struct FailBackend;
    #[async_trait]
    impl ChatBackend for FailBackend {
        fn name(&self) -> &'static str {
            "fail"
        }
        async fn complete(
            &self,
            _request: ChatCompletionRequest,
        ) -> Result<ChatCompletionResponse, GatewayError> {
            Err(GatewayError::Upstream("boom".to_string()))
        }
        fn stream(&self, _request: ChatCompletionRequest) -> ChunkStream {
            Box::pin(futures::stream::once(async {
                Err(GatewayError::Upstream("boom".to_string()))
            }))
        }
    }

    /// A backend that always answers with one upstream status.
    #[derive(Debug, Clone)]
    struct StatusBackend {
        status: u16,
        name: &'static str,
    }

    #[async_trait]
    impl ChatBackend for StatusBackend {
        fn name(&self) -> &'static str {
            self.name
        }
        async fn complete(
            &self,
            _request: ChatCompletionRequest,
        ) -> Result<ChatCompletionResponse, GatewayError> {
            Err(GatewayError::Upstream(format!(
                "upstream status {}: nope",
                self.status
            )))
        }
        fn stream(&self, _request: ChatCompletionRequest) -> ChunkStream {
            let error = GatewayError::Upstream(format!("upstream status {}: nope", self.status));
            Box::pin(futures::stream::once(async move { Err(error) }))
        }
    }

    fn request(model: &str) -> ChatCompletionRequest {
        ChatCompletionRequest {
            model: model.to_string(),
            messages: vec![ChatMessage::plain("user".to_string(), "hi".to_string())],
            stream: false,
            max_tokens: None,
            temperature: None,
            top_p: None,
            tools: None,
            tool_choice: None,
            ..Default::default()
        }
    }

    fn routing() -> RoutingBackend {
        let mut backends: HashMap<String, std::sync::Arc<dyn ChatBackend>> = HashMap::new();
        backends.insert("fail".to_string(), std::sync::Arc::new(FailBackend));
        backends.insert("echo".to_string(), std::sync::Arc::new(EchoBackend));
        let router = Router::new(
            vec![RouteRule {
                model_prefix: "x-".to_string(),
                backends: vec!["fail".to_string(), "echo".to_string()],
            }],
            vec!["echo".to_string()],
        );
        RoutingBackend::with_breaker_settings(backends, router, 1, 3600)
    }

    #[tokio::test]
    async fn codex_context_refusal_stops_auto_without_recording_a_failure_or_success() {
        use crate::codex::{CONTEXT_LENGTH_EXCEEDED, is_context_length_error};
        use crate::sticky::{STICKY_SESSION_FIELD, StickyStore};
        use heterion_router_core::StreamChunk;
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct RefusesContext(Arc<AtomicUsize>, bool);

        #[async_trait]
        impl ChatBackend for RefusesContext {
            fn name(&self) -> &'static str {
                "context-fixture"
            }

            async fn complete(
                &self,
                _: ChatCompletionRequest,
            ) -> Result<ChatCompletionResponse, GatewayError> {
                self.0.fetch_add(1, Ordering::Relaxed);
                Err(GatewayError::InvalidRequest(CONTEXT_LENGTH_EXCEEDED.into()))
            }

            fn stream(&self, _: ChatCompletionRequest) -> ChunkStream {
                self.0.fetch_add(1, Ordering::Relaxed);
                let chunks = self.1.then(|| Ok(StreamChunk::content("partial")));
                Box::pin(futures::stream::iter(chunks.into_iter().chain([Err(
                    GatewayError::InvalidRequest(CONTEXT_LENGTH_EXCEEDED.into()),
                )])))
            }
        }

        for (streaming, partial) in [(false, false), (true, false), (true, true)] {
            let calls = Arc::new(AtomicUsize::new(0));
            let backend: Arc<dyn ChatBackend> = Arc::new(RefusesContext(calls.clone(), partial));
            let sticky = Arc::new(StickyStore::new(vec![1], 10, 3600));
            let mut router = RoutingBackend::with_breaker_settings(
                HashMap::from([
                    ("codex".into(), backend.clone()),
                    ("heterion-local".into(), backend),
                ]),
                Router::new(vec![], vec![]),
                1,
                3600,
            )
            .with_intelligence_routing(false)
            .with_auto_provider_override(true, &[])
            .with_sticky(sticky.clone());
            router.registry = Some(Arc::new(ProviderRegistry::load()));
            let token = "context-fixture";
            let mut req = stamped("auto", token);
            req.seed = Some(1218);
            req.extra.insert(STICKY_SESSION_FIELD.into(), json!(token));
            let plan = router.auto_plan(&req);
            let (provider, model) = &plan.steps[0];
            assert_eq!(provider, "codex");
            assert_eq!(plan.steps.last().unwrap().0, "heterion-local");
            let before = router.quality_tracker.effective_score(model);

            let error = if streaming {
                let mut stream = router.stream(req.clone());
                if partial {
                    assert!(stream.next().await.unwrap().is_ok());
                }
                let error = stream.next().await.unwrap().unwrap_err();
                assert!(stream.next().await.is_none());
                error
            } else {
                router.complete(req.clone()).await.unwrap_err()
            };
            assert!(is_context_length_error(&error));
            assert_eq!(calls.load(Ordering::Relaxed), 1, "no retry or fallback");
            assert!(router.failed_attempts(token).is_empty());
            assert_eq!(
                router.attribution(token).provider.as_deref(),
                partial.then_some("codex")
            );
            assert_eq!(router.quality_tracker.effective_score(model), before);
            assert!(router.cooldowns.is_available(provider, Some(model)));
            assert!(router.lock_breakers().allow(provider, Instant::now()));
            assert!(router.served_at.is_empty());
            let ticket = sticky
                .ticket(&req, "anonymous", crate::sticky::unix_now())
                .unwrap();
            assert!(ticket.bound.is_none());
        }
    }

    #[tokio::test]
    async fn context_budget_error_keeps_candidate_and_limit_for_complete_and_stream() {
        let db = memory_db();
        let router = routing_with_db(&db, &["fixture"]);
        let mut req = request("fixture/model");
        let limit = router.context_limit_for("fixture", "model");
        req.max_completion_tokens = Some(limit);
        let complete = router.complete(req.clone()).await.unwrap_err();
        let mut stream = router.stream(req);
        let streaming = stream.next().await.unwrap().unwrap_err();
        for error in [complete, streaming] {
            let GatewayError::InvalidRequest(detail) = error else {
                panic!("expected a local context refusal, got {error:?}");
            };
            assert_eq!(
                detail,
                format!(
                    "request too large for fixture/model: context_budget_exceeded (context limit: {limit} tokens)"
                )
            );
        }
        assert!(stream.next().await.is_none());
    }

    #[test]
    fn b1_shadow_apply_rollback_and_sticky_from_one_ladder() {
        use crate::sticky::{STICKY_SESSION_FIELD, StickyStore};
        use auto_intelligence::{
            B1Policy, B1Reason, BinaryEvidence, ProfileKey, SkillWeight, VariantKey,
        };

        let db = memory_db();
        db.connection()
            .execute_batch(
                "INSERT INTO model_intelligence
             (provider,model_id,dimension,score,as_of,source,source_url) VALUES
             ('fixture','a','general',56,date('now'),'fixture','https://fixture.test'),
             ('fixture','b','general',56,date('now'),'fixture','https://fixture.test'),
             ('fixture','weak','general',23,date('now'),'fixture','https://fixture.test'),
             ('heterion-local','default','general',56,date('now'),'fixture','https://fixture.test')",
            )
            .unwrap();
        let caps: Vec<_> = ["a", "b", "weak"]
            .into_iter()
            .map(|model| heterion_router_db::repos::ModelCapabilityRow {
                provider: "fixture".into(),
                model_id: model.into(),
                tool_call: Some(true),
                reasoning: Some(true),
                attachment: Some(false),
                limit_context: Some(128_000),
                limit_output: None,
                family: None,
                real_context: None,
                tier: None,
            })
            .collect();
        let catalog = Arc::new(crate::catalog::CatalogState::new());
        catalog.publish(HashMap::from([
            (
                "fixture".into(),
                vec!["a".into(), "b".into(), "weak".into()],
            ),
            ("fixture-denied".into(), vec!["denied".into()]),
            ("heterion-local".into(), vec!["default".into()]),
        ]));
        let router = routing_with_db(&db, &["fixture", "fixture-denied", "heterion-local"])
            .with_catalog_state(catalog)
            .with_capabilities(Arc::new(CapabilityStore::from_rows(&caps)))
            .with_auto_provider_override(true, &["fixture-denied"])
            .with_intelligence_routing(true)
            .with_rotation(false);
        router.attach_intelligence(Arc::new(crate::intelligence::IntelligenceStore::load(&db)));
        let variants = ["a", "b", "weak"].map(|model| VariantKey {
            provider: "fixture",
            model,
            version: "fixture-1",
            effort: "fixture-default",
            context_band: "fixture-short",
            protocol: "fixture-chat",
        });
        let policy = |suite| B1Policy {
            weights: [(
                "general",
                SkillWeight {
                    weight: 1.0,
                    suite,
                    source: "synthetic",
                },
            )]
            .into(),
            min_distinct_tasks: 2,
        };
        let mut evidence = AutoSelectionEvidence {
            policies: [
                (TaskClass::Io, policy("lookup")),
                (TaskClass::Design, policy("design")),
            ]
            .into(),
            variants: |_, provider, model| {
                (["a", "b", "weak"].contains(&model) && provider == "fixture").then_some(
                    VariantKey {
                        provider: "fixture",
                        model: match model {
                            "a" => "a",
                            "b" => "b",
                            _ => "weak",
                        },
                        version: "fixture-1",
                        effort: "fixture-default",
                        context_band: "fixture-short",
                        protocol: "fixture-chat",
                    },
                )
            },
            profiles: Default::default(),
        };
        for (suite, counts) in [("lookup", [10, 0, 0]), ("design", [0, 9, 10])] {
            for (variant, successes) in variants.into_iter().zip(counts) {
                evidence.profiles.insert(
                    ProfileKey {
                        variant,
                        category: "general",
                        suite,
                        source: "synthetic",
                    },
                    BinaryEvidence {
                        successes,
                        valid: 10,
                        distinct_tasks: 10,
                        stale: false,
                    },
                );
            }
        }
        let evidence = Arc::new(evidence);
        let shadow = router
            .clone()
            .with_auto_selection(AutoSelectionMode::Shadow(Arc::clone(&evidence)));
        let apply = router
            .clone()
            .with_auto_selection(AutoSelectionMode::Apply(evidence));
        let rolled_back = apply.clone().with_auto_selection(AutoSelectionMode::Off);
        let now = Instant::now();
        let selected = |router: &RoutingBackend, req: &ChatCompletionRequest| {
            router.auto_plan_at(req, now).steps
        };
        let mut req = request("auto");
        req.seed = Some(1218);
        req.tools = Some(json!([{"type":"function","function":{"name":"fixture"}}]));
        let check = |req: &ChatCompletionRequest, class, expected| {
            let (rows, _, comparison) = shadow.auto_selection_with_hint_at(req, None, now);
            let baseline = serde_json::to_value(router.auto_selection(req, now).0).unwrap();
            assert_eq!(serde_json::to_value(rows).unwrap(), baseline);
            assert_eq!(
                serde_json::to_value(rolled_back.auto_selection(req, now).0).unwrap(),
                baseline
            );
            let comparison = comparison.unwrap();
            assert_eq!(comparison.assessment.class, class);
            assert_eq!(comparison.ranking.comparable_candidates, 2);
            let b0 = selected(&router, req);
            let b1 = selected(&apply, req);
            assert_eq!(b0, selected(&shadow, req));
            assert_eq!(b0, selected(&rolled_back, req));
            assert_eq!(b1[0].1, expected);
            assert_eq!(b1.last().unwrap().0, "heterion-local");
            assert!(b1.iter().all(|(provider, _)| provider != "fixture-denied"));
            assert_eq!(b1.len(), b0.len());
            assert_eq!(b1[0], comparison.baseline[comparison.ranking.order[0]]);
        };
        req.messages = vec![ChatMessage::plain("user", "Find the symbol Widget")];
        check(&req, TaskClass::Io, "a");
        req.messages = vec![ChatMessage::plain(
            "user",
            "Design the concurrent architecture",
        )];
        check(&req, TaskClass::Design, "b");
        assert_eq!(selected(&router, &req)[0].1, "a");
        let legacy_apply = apply.clone().with_intelligence_routing(false);
        assert_eq!(selected(&legacy_apply, &req)[0].1, "b");
        let stamp = |hint| {
            let mut stamped = req.clone();
            stamped.metadata = Some(json!({"task_class": hint}));
            task_class::stamp_task_class(&mut stamped, &Default::default());
            assert!(stamped.metadata.is_none());
            stamped
        };
        let stamped_design = stamp("design");
        assert_eq!(selected(&legacy_apply, &stamped_design)[0].1, "b");
        for hint in ["general", "typo"] {
            let stamped = stamp(hint);
            let (_, _, comparison) = apply.auto_selection_with_hint_at(&stamped, None, now);
            assert!(
                comparison
                    .unwrap()
                    .ranking
                    .reasons
                    .iter()
                    .all(|r| *r == B1Reason::Baseline)
            );
        }
        let (_, _, rejected) =
            apply.auto_selection_with_hint_at(&stamped_design, Some("typo"), now);
        assert!(
            rejected
                .unwrap()
                .ranking
                .reasons
                .iter()
                .all(|r| *r == B1Reason::Baseline)
        );
        let (_, _, bad_hint) = apply.auto_selection_with_hint_at(&req, Some("typo"), now);
        assert!(
            bad_hint
                .unwrap()
                .ranking
                .reasons
                .iter()
                .all(|r| *r == B1Reason::Baseline)
        );
        let (_, _, general) = apply.auto_selection_with_hint_at(&req, Some("general"), now);
        assert_eq!(
            general.unwrap().assessment.class_for_routing(),
            Some(TaskClass::General)
        );
        let (_, _, ambiguous) = apply.auto_selection_with_hint_at(
            &{
                let mut r = req.clone();
                r.messages[0] =
                    ChatMessage::plain("user", "Find the symbol and design the architecture");
                r
            },
            None,
            now,
        );
        assert_eq!(ambiguous.unwrap().assessment.class_for_routing(), None);
        // A stamped client General beats the design alias in both B0 and B1;
        // B1 must not reorder using its otherwise active design policy.
        let mut alias = req.clone();
        alias.model = "auto/design".into();
        alias.metadata = Some(json!({"task_class": "general"}));
        task_class::stamp_task_class(&mut alias, &Default::default());
        assert_eq!(
            apply.resolve(&alias.model, &alias).unwrap().steps,
            router.resolve(&alias.model, &alias).unwrap().steps
        );
        let (_, _, comparison) =
            apply.auto_selection_with_hints_at(&alias, None, Some("design"), now);
        assert!(
            comparison
                .unwrap()
                .ranking
                .reasons
                .iter()
                .all(|r| *r == B1Reason::Baseline)
        );
        req.reasoning_effort = Some("high".into());
        assert_eq!(selected(&apply, &req), selected(&router, &req));
        assert_eq!(
            attempt(&req, "fixture", "a", None).reasoning_effort,
            req.reasoning_effort
        );
        assert_eq!(
            apply.resolve("fixture/a", &req).unwrap().steps,
            [("fixture".into(), "a".into())]
        );
        req.reasoning_effort = None;

        let sticky = Arc::new(StickyStore::new(vec![1], 10, 3600));
        sticky.bind("anonymous", "w3-selection", "fixture", "a");
        req.extra
            .insert(STICKY_SESSION_FIELD.into(), json!("w3-selection"));
        let apply = apply.with_rotation(true).with_sticky(sticky);
        req.extra
            .insert(task_class::TASK_CLASS_FIELD.into(), json!("design"));
        // B0 excludes the weak candidate and pins the binding inside its band.
        let (rows, ticket, comparison) =
            apply.auto_selection_with_hint_at(&req, Some("design"), now);
        assert_eq!(ticket.unwrap().bound, Some(("fixture".into(), "a".into())));
        assert_eq!(rows[0].model, "a");
        assert_eq!(comparison.unwrap().ranking.reasons[0], B1Reason::Sticky);
        req.messages
            .push(ChatMessage::plain("tool", "search for something else"));
        let (rows, _, comparison) = apply.auto_selection_with_hint_at(&req, Some("design"), now);
        assert_eq!(rows[0].model, "a");
        assert!(
            comparison
                .unwrap()
                .ranking
                .reasons
                .iter()
                .all(|r| *r == B1Reason::Baseline)
        );
    }

    #[test]
    fn auto_intelligence_reload_keeps_debug_and_plan_in_sync() {
        let db = memory_db();
        let store = Arc::new(crate::intelligence::IntelligenceStore::load(&db));
        let caps: Vec<_> = ["big-pickle", "beam-free", "iceman-free"]
            .into_iter()
            .map(|model| heterion_router_db::repos::ModelCapabilityRow {
                provider: "opencode-free".into(),
                model_id: model.into(),
                tool_call: Some(true),
                reasoning: Some(true),
                attachment: Some(false),
                limit_context: Some(128_000),
                limit_output: None,
                family: None,
                real_context: None,
                tier: None,
            })
            .collect();
        let router = routing_with_db(&db, &["opencode-free"])
            .with_capabilities(Arc::new(CapabilityStore::from_rows(&caps)))
            .with_free_gate(crate::free_routes::FreeGate::configured().at(1_790_000_000))
            .with_intelligence_routing(true);
        router.attach_intelligence(Arc::clone(&store));
        let mut req = request("heterion-router/auto");
        req.messages
            .insert(0, ChatMessage::plain("system", "design"));
        assert!(router.auto_plan(&req).steps.is_empty());
        db.connection()
            .execute_batch(
                "INSERT INTO model_intelligence
            (provider,model_id,dimension,score,as_of,source,source_url) VALUES
            ('opencode-free','big-pickle','general',80,date('now'),'aa','https://example.test/a'),
            ('opencode-free','beam-free','general',56,date('now'),'aa','https://example.test/b'),
            ('opencode-free','iceman-free','general',54,date('now'),'aa','https://example.test/c')",
            )
            .unwrap();
        store.reload(&db).unwrap();
        let steps = router.auto_plan(&req).steps;
        assert_eq!(
            steps.iter().map(|s| s.1.as_str()).collect::<Vec<_>>(),
            ["beam-free", "big-pickle"]
        );
        let debug = router.auto_plan_debug(&req);
        assert!(
            debug
                .iter()
                .any(|r| r.model == "iceman-free" && r.excluded == "below_intelligence_minimum")
        );
        assert_eq!(
            debug
                .into_iter()
                .filter(|r| r.excluded.is_empty())
                .map(|r| (r.provider, r.model))
                .collect::<Vec<_>>(),
            steps
        );
    }

    #[tokio::test]
    async fn auto_skips_unavailable_opencode_for_this_request_only() {
        for (provider, message) in [
            ("codex", "upstream status 400: Model is unavailable."),
            ("opencode-free", "upstream status 400: bad payload"),
            (
                "opencode-free",
                "upstream status 429: Model is unavailable.",
            ),
        ] {
            assert!(!unavailable_opencode_pool(
                provider,
                &GatewayError::Upstream(message.into())
            ));
        }
        #[derive(Debug)]
        struct Pool(&'static str);
        #[async_trait]
        impl ChatBackend for Pool {
            fn name(&self) -> &'static str {
                self.0
            }
            async fn complete(
                &self,
                req: ChatCompletionRequest,
            ) -> Result<ChatCompletionResponse, GatewayError> {
                if self.0 == "codex" {
                    return EchoBackend.complete(req).await;
                }
                Err(GatewayError::Upstream(
                    "upstream status 400: Model is unavailable.".into(),
                ))
            }
            fn stream(&self, req: ChatCompletionRequest) -> ChunkStream {
                if self.0 == "codex" {
                    return EchoBackend.stream(req);
                }
                Box::pin(futures::stream::once(async {
                    Err(GatewayError::Upstream(
                        "upstream status 400: Model is unavailable.".into(),
                    ))
                }))
            }
        }
        let db = memory_db();
        let mut router = routing_with_db(&db, &["opencode-free", "codex"])
            .with_free_gate(crate::free_routes::FreeGate::configured().at(1_790_000_000))
            .with_intelligence_routing(true)
            .with_rotation(false);
        for provider in ["opencode-free", "codex"] {
            Arc::get_mut(&mut router.backends)
                .unwrap()
                .insert(provider.into(), Arc::new(Pool(provider)));
        }
        db.connection().execute_batch(
            "INSERT INTO model_intelligence(provider,model_id,dimension,score,as_of,source,source_url) VALUES
             ('opencode-free','big-pickle','general',10,date('now'),'fixture','https://example.test/a'),
             ('opencode-free','beam-free','general',10,date('now'),'fixture','https://example.test/b'),
             ('codex','gpt-6.3-astra','general',10,date('now'),'fixture','https://example.test/c')",
        ).unwrap();
        router.attach_intelligence(Arc::new(crate::intelligence::IntelligenceStore::load(&db)));
        let auto = |token| {
            let mut req = stamped("auto", token);
            req.extra
                .insert(task_class::TASK_CLASS_FIELD.into(), json!("mechanical"));
            req
        };
        let steps = router.auto_plan(&auto("plan")).steps;
        assert_eq!(
            steps.iter().map(|(p, _)| p.as_str()).collect::<Vec<_>>(),
            ["opencode-free", "opencode-free", "codex"]
        );
        assert_eq!(
            router.complete(auto("plain")).await.unwrap().model,
            "gpt-6.3-astra"
        );
        let mut req = auto("sse");
        req.stream = true;
        router.stream(req).next().await.unwrap().unwrap();
        assert_eq!(router.failed_attempts("plain").len(), 1);
        assert_eq!(router.failed_attempts("sse").len(), 1);
    }

    #[test]
    fn auto_intelligence_scope_requires_a_ready_codex_and_never_admits_metered() {
        use auto_intelligence::CostScope;
        let db = memory_db();
        db.connection().execute_batch("INSERT INTO model_intelligence (provider,model_id,dimension,score,as_of,source,source_url) VALUES ('opencode-free','beam-free','general',30,date('now'),'fixture','https://example.test/free'), ('codex','gpt-6.3-astra','general',30,date('now'),'fixture','https://example.test/codex')").unwrap();
        let mut router = routing_with_db(&db, &["opencode-free", "codex", "agentrouter"])
            .with_free_gate(crate::free_routes::FreeGate::configured().at(1_790_000_000))
            .with_intelligence_routing(true);
        router.attach_intelligence(Arc::new(crate::intelligence::IntelligenceStore::load(&db)));
        let req = request("auto");
        let has = |router: &RoutingBackend, provider: &str| {
            router
                .auto_plan(&req)
                .steps
                .iter()
                .any(|(p, _)| p == provider)
        };
        assert!(!has(&router, "codex"), "wrong executor must not qualify");
        Arc::get_mut(&mut router.backends).unwrap().insert(
            "codex".into(),
            Arc::new(StatusBackend {
                name: "codex",
                status: 429,
            }),
        );
        assert!(has(&router, "codex"), "default scope with no quota record");
        let debug = router.auto_plan_debug(&req);
        let codex = debug
            .iter()
            .find(|row| row.provider == "codex" && row.excluded.is_empty())
            .unwrap();
        let detail = codex.intelligence.as_ref().unwrap();
        assert_eq!(detail.cost_class, CostClass::Subscription);
        assert_eq!(detail.cost_estimate, None);
        router.intelligence_routing.cost_scope = CostScope::Free;
        assert!(has(&router, "opencode-free"));
        assert!(!has(&router, "codex"));
        router.intelligence_routing.cost_scope = CostScope::All;
        assert!(has(&router, "codex"));
        assert!(!has(&router, "agentrouter"));
        router.intelligence_routing.enabled = false;
        assert!(!has(&router, "codex"));
        assert!(has(&router, "opencode-free"));
        assert_eq!(
            router
                .resolve("agentrouter/gpt-5.6-sol", &req)
                .unwrap()
                .steps,
            [("agentrouter".to_owned(), "gpt-5.6-sol".to_owned())]
        );
    }

    #[test]
    fn legacy_auto_uses_fresh_general_rating_as_priority_floor() {
        let db = memory_db();
        let today: String = db
            .connection()
            .query_row("SELECT date('now')", [], |row| row.get(0))
            .unwrap();
        db.connection()
            .execute(
                "INSERT INTO model_intelligence
                    (provider, model_id, dimension, score, as_of, source, source_url)
                 VALUES ('agentrouter', 'gpt-5.6-sol', 'general', 60, ?1, 'aa', 'https://example.test/rating')",
                [&today],
            )
            .unwrap();
        let store = Arc::new(crate::intelligence::IntelligenceStore::load(&db));
        let snapshot = store.snapshot();
        assert_eq!(
            snapshot.observations().count(),
            1,
            "today={today} now={}",
            crate::sticky::unix_now()
        );
        let observation = snapshot
            .get("agentrouter", "gpt-5.6-sol", "general")
            .expect("fresh rating must be visible");
        assert_eq!(
            observation.freshness(crate::sticky::unix_now()),
            crate::intelligence::Freshness::Fresh,
            "today={today} as_of={}",
            observation.as_of
        );
        let router = routing_with_db(&db, &["opencode-free", "agentrouter"])
            .with_free_gate(crate::free_routes::FreeGate::configured().at(1_790_000_000))
            .with_auto_provider_override(true, &["codex", "deepseek"]);
        // This fixture rates two historical ids published by its own account.
        router.catalog.publish(HashMap::from([(
            "agentrouter".into(),
            vec!["gpt-5.6-sol".into(), "gpt-6.1-sol".into()],
        )]));
        router.attach_intelligence(store);
        let debug = router.auto_plan_debug(&request("auto"));
        let rated = debug
            .iter()
            .find(|row| row.provider == "agentrouter" && row.model == "gpt-5.6-sol")
            .unwrap();
        assert!(
            (rated.base_priority - 300.0).abs() < 1e-9,
            "{}",
            rated.base_priority
        );
        let unrated = debug
            .iter()
            .find(|row| row.provider == "agentrouter" && row.model == "gpt-6.1-sol")
            .unwrap();
        assert!(
            (unrated.base_priority - 294.0).abs() < 1e-9,
            "{}",
            unrated.base_priority
        );
    }

    #[test]
    fn agentrouter_uses_only_the_current_account_catalogue() {
        let state = Arc::new(crate::catalog::CatalogState::new());
        let router =
            routing_with_db(&memory_db(), &["agentrouter"]).with_catalog_state(state.clone());
        let models = || {
            router
                .auto_pool()
                .into_iter()
                .filter(|row| row.provider == "agentrouter")
                .map(|row| row.model)
                .collect::<Vec<_>>()
        };
        state.publish(HashMap::new());
        assert!(models().is_empty(), "unverified models: {:?}", models());
        for id in ["deepseek-v4.1-flash", "fixture-next"] {
            state.publish(HashMap::from([("agentrouter".into(), vec![id.into()])]));
            assert_eq!(models(), [id]);
        }
    }

    #[test]
    fn auto_catalog_filter_skips_utility_endpoints() {
        for model in [
            "text-embedding-3-large",
            "gemini-3-pro-image-preview",
            "openai/gpt-4o:batch",
            "whisper-large-v3",
            "exa/exa-search",
            "rerank-v3",
        ] {
            assert!(is_auto_catalog_utility(model), "{model} must be filtered");
        }
        for model in [
            "anthropic/claude-opus-5",
            "gemini-3-flash-preview",
            "openai/gpt-5.2-codex",
            "qwen/qwen3.8-27b",
        ] {
            assert!(!is_auto_catalog_utility(model), "{model} must stay");
        }
    }

    #[derive(Debug)]
    struct RecordingBackend {
        name: &'static str,
        seen: Arc<Mutex<Vec<ChatCompletionRequest>>>,
    }

    #[async_trait]
    impl ChatBackend for RecordingBackend {
        fn name(&self) -> &'static str {
            self.name
        }
        async fn complete(
            &self,
            request: ChatCompletionRequest,
        ) -> Result<ChatCompletionResponse, GatewayError> {
            self.seen.lock().unwrap().push(request.clone());
            EchoBackend.complete(request).await
        }
        fn stream(&self, request: ChatCompletionRequest) -> ChunkStream {
            self.seen.lock().unwrap().push(request.clone());
            EchoBackend.stream(request)
        }
    }

    #[tokio::test]
    async fn auto_fallback_prunes_context_for_smaller_window_model() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let mut backends: HashMap<String, Arc<dyn ChatBackend>> = HashMap::new();
        backends.insert(
            "gemini".into(),
            Arc::new(StatusBackend {
                status: 500,
                name: "gemini",
            }),
        );
        backends.insert(
            "mistral".into(),
            Arc::new(RecordingBackend {
                name: "mistral",
                seen: seen.clone(),
            }),
        );
        let router = RoutingBackend::new(backends, Router::new(vec![], vec![]))
            .with_auto_provider_override(true, &["codex", "deepseek"])
            .with_rotation(false);

        let big = "x".repeat(100_000);
        let mut messages = vec![
            ChatMessage::plain("system".to_string(), "Ты аккуратный агент.".to_string()),
            ChatMessage::plain(
                "user".to_string(),
                "Исправь баг и ответь итогом.".to_string(),
            ),
        ];
        for i in 0..12 {
            let call_id = format!("call_{i}");
            messages.push(ChatMessage {
                role: "assistant".into(),
                content: None,
                reasoning_content: None,
                tool_calls: Some(json!([{
                    "id": call_id,
                    "type": "function",
                    "function": {"name": "read_file", "arguments": "{}"}
                }])),
                tool_call_id: None,
                name: None,
            });
            messages.push(ChatMessage {
                role: "tool".into(),
                content: Some(json!(format!("output {i}: {big}"))),
                reasoning_content: None,
                tool_calls: None,
                tool_call_id: Some(call_id),
                name: None,
            });
        }
        messages.push(ChatMessage::plain(
            "assistant".to_string(),
            "Готово, итог.".to_string(),
        ));
        messages.push(ChatMessage::plain(
            "user".to_string(),
            "Теперь дай финальный ответ.".to_string(),
        ));
        let request = ChatCompletionRequest {
            model: "heterion-router/auto".into(),
            messages,
            ..Default::default()
        };
        let before = crate::context_pruner::fast_estimate_tokens(&request);
        assert!(before > 290_000 && before < 900_000, "before={before}");
        let response = router
            .complete(request)
            .await
            .expect("smaller-window model must serve the pruned request");
        assert_eq!(response.model, "codestral-latest");
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1, "gemini failed, then mistral served once");
        let after = crate::context_pruner::fast_estimate_tokens(&seen[0]);
        assert!(after <= 256_000, "after={after}");
        assert!(after < before, "must be pruned: {after} < {before}");
        assert!(
            seen[0].messages[2..12]
                .iter()
                .any(|m| m.role == "tool" && m.text().starts_with("[Tool Output Digest:")),
            "old tool outputs must be folded into digests"
        );
        assert!(
            seen[0]
                .messages
                .iter()
                .any(|m| m.role == "tool" && m.text().starts_with("output 11:")),
            "recent tail must stay verbatim"
        );
    }

    #[test]
    fn auto_provider_override_admits_everything_except_excluded_providers() {
        let db = memory_db();
        let router = routing_with_db(&db, &["opencode-free", "agentrouter", "codex", "deepseek"])
            .with_free_gate(crate::free_routes::FreeGate::configured().at(1_790_000_000))
            .with_auto_provider_override(true, &["codex", "deepseek"]);
        let req = request("auto");
        let debug = router.auto_plan_debug(&req);
        assert!(
            debug
                .iter()
                .any(|row| row.provider == "agentrouter" && row.excluded.is_empty())
        );
        assert!(
            debug
                .iter()
                .any(|row| row.provider == "opencode-free" && row.excluded.is_empty())
        );
        for provider in ["codex", "deepseek"] {
            let rows: Vec<_> = debug
                .iter()
                .filter(|row| row.provider == provider)
                .collect();
            assert!(!rows.is_empty(), "{provider} must be in the pool");
            assert!(
                rows.iter()
                    .all(|row| row.excluded == "excluded_by_auto_policy"),
                "{provider}: {:?}",
                rows.iter().map(|row| &row.excluded).collect::<Vec<_>>()
            );
        }
        let steps = router.auto_plan(&req).steps;
        assert!(steps.iter().any(|(provider, _)| provider == "agentrouter"));
        assert!(
            steps
                .iter()
                .all(|(provider, _)| provider != "codex" && provider != "deepseek")
        );
        // Without the override the legacy free-only admission is unchanged.
        let legacy = routing_with_db(&db, &["opencode-free", "agentrouter"])
            .with_free_gate(crate::free_routes::FreeGate::configured().at(1_790_000_000));
        assert!(
            legacy
                .auto_plan(&req)
                .steps
                .iter()
                .all(|(provider, _)| provider == "opencode-free")
        );
    }

    #[tokio::test]
    async fn auto_intelligence_keeps_sticky_and_the_reserved_attempt() {
        let db = memory_db();
        let mut router = routing_with_db(&db, &["codex", "heterion-local"])
            .with_free_gate(crate::free_routes::FreeGate::configured())
            .with_intelligence_routing(true);
        let backends = Arc::get_mut(&mut router.backends).unwrap();
        backends.insert(
            "codex".into(),
            Arc::new(StatusBackend {
                name: "codex",
                status: 404,
            }),
        );
        backends.insert("heterion-local".into(), Arc::new(EchoBackend));
        let registry = router.registry.clone().unwrap();
        let models = &registry.get("codex").unwrap().models;
        assert!(models.len() >= AUTO_MAX_ATTEMPTS);
        let bound = &models.last().unwrap().id;
        {
            let conn = db.connection();
            let mut insert = conn
                .prepare(
                    "INSERT INTO model_intelligence
                (provider,model_id,dimension,score,as_of,source,source_url)
                VALUES (?1,?2,'general',10,date('now'),'fixture','https://example.test/score')",
                )
                .unwrap();
            for model in models {
                insert.execute(["codex", model.id.as_str()]).unwrap();
            }
            insert.execute(["heterion-local", "default"]).unwrap();
        }
        router.attach_intelligence(Arc::new(crate::intelligence::IntelligenceStore::load(&db)));
        let sticky = Arc::new(crate::sticky::StickyStore::new(vec![1], 10, 3600));
        sticky.bind("anonymous", "session", "codex", bound);
        let mut req = stamped("auto", "test-attempts");
        req.extra
            .insert(crate::sticky::STICKY_SESSION_FIELD.into(), json!("session"));
        req.extra
            .insert(task_class::TASK_CLASS_FIELD.into(), json!("mechanical"));
        let router = router.with_sticky(sticky);
        let plan = router.auto_plan(&req);
        assert_eq!(plan.steps.first().unwrap().1, *bound);
        assert_eq!(plan.steps.last().unwrap().0, "heterion-local");
        let debug = router.auto_plan_debug(&req);
        assert_eq!(debug[0].model, *bound);
        assert_eq!(router.complete(req).await.unwrap().model, "default");
        assert_eq!(
            router.failed_attempts("test-attempts").len(),
            AUTO_MAX_ATTEMPTS - 1
        );
    }

    #[test]
    fn decision_log_supports_integer_and_text_primary_keys() {
        for schema in [
            "INTEGER PRIMARY KEY AUTOINCREMENT",
            "TEXT PRIMARY KEY NOT NULL",
        ] {
            let db = Arc::new(heterion_router_db::Db::open_in_memory().unwrap());
            {
                let guard = db.connection();
                guard
                    .execute_batch(&format!(
                        "CREATE TABLE routing_decisions (
                    id {schema}, request_id TEXT, task_type TEXT, combo_id TEXT,
                    provider_selected TEXT, model_selected TEXT, score REAL, factors_json TEXT,
                    fallbacks_triggered INTEGER, success INTEGER, latency_ms INTEGER, cost REAL,
                    source TEXT, created_at TEXT
                );"
                    ))
                    .unwrap();
                if schema.starts_with("INTEGER") {
                    guard.execute("INSERT INTO routing_decisions (id, request_id) VALUES (42, 'old-request')", []).unwrap();
                } else {
                    guard.execute("INSERT INTO routing_decisions (id, request_id) VALUES ('old-id', 'old-request')", []).unwrap();
                }
            }
            db.migrate().unwrap();
            db.migrate().unwrap();
            let router = routing_with_db(&db, &[]);
            router.log_auto_decision(
                "edit",
                "provider",
                "model",
                0,
                &[],
                AutoDecisionMeta {
                    request_id: Some("new-request"),
                    shadow: None,
                },
            );
            let guard = db.connection();
            let count: i64 = guard
                .query_row("SELECT count(*) FROM routing_decisions", [], |r| r.get(0))
                .unwrap();
            assert_eq!(count, 2, "schema {schema}");
            let old: String = guard.query_row("SELECT CAST(id AS TEXT) FROM routing_decisions WHERE request_id = 'old-request'", [], |r| r.get(0)).unwrap();
            assert_eq!(
                old,
                if schema.starts_with("INTEGER") {
                    "42"
                } else {
                    "old-id"
                }
            );
            let new: String = guard.query_row("SELECT CAST(id AS TEXT) FROM routing_decisions WHERE request_id = 'new-request'", [], |r| r.get(0)).unwrap();
            if schema.starts_with("INTEGER") {
                assert_eq!(new, "43");
            } else {
                assert!(new.starts_with("auto-"));
            }
        }
    }

    #[test]
    fn decision_log_respects_existing_constraints() {
        let db = memory_db();
        db.connection().execute_batch("DROP TABLE routing_decisions; CREATE TABLE routing_decisions (id INTEGER PRIMARY KEY AUTOINCREMENT, task_type TEXT CHECK (task_type = 'allowed'), request_id TEXT);").unwrap();
        db.migrate().unwrap();
        let router = routing_with_db(&db, &[]);
        router.log_auto_decision(
            "rejected",
            "provider",
            "model",
            0,
            &[],
            AutoDecisionMeta {
                request_id: Some("request"),
                shadow: None,
            },
        );
        let count: i64 = db
            .connection()
            .query_row("SELECT count(*) FROM routing_decisions", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 0);
        router.log_auto_decision(
            "allowed",
            "provider",
            "model",
            0,
            &[],
            AutoDecisionMeta {
                request_id: Some("request"),
                shadow: None,
            },
        );
        let request: String = db
            .connection()
            .query_row("SELECT request_id FROM routing_decisions", [], |r| r.get(0))
            .unwrap();
        assert_eq!(request, "request");
    }

    #[test]
    fn decision_log_records_selected_class_not_alias() {
        let db = memory_db();
        db.connection().execute_batch("INSERT INTO model_intelligence (provider,model_id,dimension,score,as_of,source,source_url) VALUES ('opencode-free','beam-free','general',30,date('now'),'fixture','https://example.test/1'),('opencode-free','beam-free','coding',30,date('now'),'fixture','https://example.test/2')").unwrap();
        let router = routing_with_db(&db, &["opencode-free"])
            .with_free_gate(crate::free_routes::FreeGate::configured().at(1_790_000_000))
            .with_intelligence_routing(true)
            .with_rotation(false);
        router.attach_intelligence(Arc::new(crate::intelligence::IntelligenceStore::load(&db)));
        let mut req = stamped("auto/general", "decision-request-id");
        req.metadata = Some(json!({"task_class": "general"}));
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(task_class::TASK_CLASS_HEADER, "edit".parse().unwrap());
        task_class::stamp_task_class(&mut req, &headers);
        let _ = router.auto_plan(&req);
        let _ = router.auto_plan_debug(&req);
        assert_eq!(
            db.connection()
                .query_row("SELECT count(*) FROM routing_decisions", [], |r| r
                    .get::<_, i64>(0))
                .unwrap(),
            0
        );
        let plan = router.resolve(&req.model, &req).unwrap();
        assert_eq!(plan.steps[0].1, "beam-free");
        let (count, class): (i64, String) = db
            .connection()
            .query_row(
                "SELECT count(*), task_type FROM routing_decisions",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(count, 1);
        assert_eq!(class, "edit");
        let request_id: String = db
            .connection()
            .query_row("SELECT request_id FROM routing_decisions", [], |r| r.get(0))
            .unwrap();
        assert_eq!(request_id, "decision-request-id");
        let legacy = router.clone().with_intelligence_routing(false);
        legacy.resolve(&req.model, &req).unwrap();
        let class: String = db.connection().query_row("SELECT task_type FROM routing_decisions WHERE rowid = (SELECT max(rowid) FROM routing_decisions)", [], |r| r.get(0)).unwrap();
        assert_eq!(class, "auto");
    }

    #[test]
    fn auto_alias_resolve_plan_and_debug_agree_on_class_and_client_hints() {
        let db = memory_db();
        db.connection().execute_batch("INSERT INTO model_intelligence (provider,model_id,dimension,score,as_of,source,source_url) VALUES ('opencode-free','beam-free','general',25,date('now'),'fixture','https://example.test/1'),('opencode-free','beam-free','coding',24,date('now'),'fixture','https://example.test/2'),('opencode-free','big-pickle','general',24,date('now'),'fixture','https://example.test/3'),('opencode-free','big-pickle','coding',25,date('now'),'fixture','https://example.test/4')").unwrap();
        let router = routing_with_db(&db, &["opencode-free"])
            .with_free_gate(crate::free_routes::FreeGate::configured().at(1_790_000_000))
            .with_intelligence_routing(true)
            .with_rotation(false)
            .with_auto_escalation(false);
        router.attach_intelligence(Arc::new(crate::intelligence::IntelligenceStore::load(&db)));
        let check = |req: &ChatCompletionRequest, expected: &str| {
            let resolved = router.resolve(&req.model, req).unwrap().steps;
            let planned = router.auto_plan(req).steps;
            let debug: Vec<_> = router
                .auto_plan_debug(req)
                .into_iter()
                .filter(|row| row.excluded.is_empty())
                .map(|row| (row.provider, row.model))
                .collect();
            assert_eq!(resolved, [("opencode-free".into(), expected.into())]);
            assert_eq!(planned, resolved, "plan: {}", req.model);
            assert_eq!(debug, resolved, "debug: {}", req.model);
        };
        let mut req = request("auto/general");
        check(&req, "beam-free");
        req.model = "auto/edit".into();
        check(&req, "big-pickle");
        req.metadata = Some(json!({"task_class": "general"}));
        task_class::stamp_task_class(&mut req, &Default::default());
        check(&req, "beam-free");
        req.model = "auto/general".into();
        req.metadata = Some(json!({"task_class": "general"}));
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(task_class::TASK_CLASS_HEADER, "edit".parse().unwrap());
        task_class::stamp_task_class(&mut req, &headers);
        check(&req, "big-pickle");
        req.model = "heterion-router/auto/edit".into();
        req.extra.remove(task_class::TASK_CLASS_FIELD);
        check(&req, "big-pickle");
    }

    #[test]
    fn auto_intelligence_explicit_general_wins_over_the_heuristic() {
        let db = memory_db();
        db.connection().execute_batch("INSERT INTO model_intelligence (provider,model_id,dimension,score,as_of,source,source_url) VALUES ('opencode-free','beam-free','general',30,date('now'),'fixture','https://example.test/general')").unwrap();
        let router = routing_with_db(&db, &["opencode-free"])
            .with_free_gate(crate::free_routes::FreeGate::configured().at(1_790_000_000))
            .with_intelligence_routing(true);
        router.attach_intelligence(Arc::new(crate::intelligence::IntelligenceStore::load(&db)));
        let mut req = request("auto");
        req.messages
            .insert(0, ChatMessage::plain("system", "design"));
        assert!(router.auto_plan(&req).steps.is_empty());
        req.extra
            .insert(task_class::TASK_CLASS_FIELD.into(), json!("general"));
        assert!(!router.auto_plan(&req).steps.is_empty());
    }

    #[test]
    fn the_debug_plan_explains_every_candidate() {
        // A candidate that is not in the plan must say why: an operator who
        // asks "why is this model not answering" gets an answer, not a guess.
        let mut backends: HashMap<String, std::sync::Arc<dyn ChatBackend>> = HashMap::new();
        backends.insert("gemini".to_string(), std::sync::Arc::new(EchoBackend));
        let routing = RoutingBackend::new(backends, Router::new(vec![], vec![]));

        let plan = routing.auto_plan_debug(&request("heterion-router/auto"));

        assert!(!plan.is_empty(), "the plan must list candidates");
        assert_eq!(plan[0].provider, "gemini", "the curated head comes first");
        assert!(plan[0].effective > 0.0, "the head must be selectable");

        for row in &plan {
            if row.effective <= 0.0 {
                assert!(
                    !row.excluded.is_empty(),
                    "excluded candidate without a reason: {}/{}",
                    row.provider,
                    row.model
                );
            }
        }
    }

    #[test]
    fn only_provider_outages_are_breaker_failures() {
        // 4xx: the provider answered, it just refused this one request.
        assert!(!is_backend_outage(&GatewayError::Upstream(
            "upstream status 404: {\"error\":\"model not found\"}".to_string()
        )));
        assert!(!is_backend_outage(&GatewayError::Upstream(
            "upstream status 410: gone".to_string()
        )));
        assert!(!is_backend_outage(&GatewayError::Upstream(
            "upstream status 400: bad payload".to_string()
        )));
        assert!(!is_backend_outage(&GatewayError::Upstream(
            "upstream status 429: slow down".to_string()
        )));
        // 5xx and transport failures: the backend is unhealthy.
        assert!(is_backend_outage(&GatewayError::Upstream(
            "upstream status 503: overloaded".to_string()
        )));
        assert!(is_backend_outage(&GatewayError::Upstream(
            "upstream status 500: boom".to_string()
        )));
        assert!(is_backend_outage(&GatewayError::Upstream(
            "grok-cli: all credentials failed".to_string()
        )));
        // Routing outcomes are never backend faults.
        assert!(!is_backend_outage(&GatewayError::UnknownModel(
            "nope".to_string()
        )));
        assert!(!is_backend_outage(&GatewayError::InvalidRequest(
            "messages is empty".to_string()
        )));
        // A dead proxy says nothing about the provider behind it.
        assert!(!is_backend_outage(&GatewayError::Egress(
            "proxy refused the CONNECT".to_string()
        )));
    }

    #[test]
    fn upstream_status_is_parsed_from_the_client_message() {
        assert_eq!(
            upstream_status_or_recovered("upstream status 404: nope"),
            Some(404)
        );
        assert_eq!(
            upstream_status_or_recovered("upstream status 503: busy"),
            Some(503)
        );
        assert_eq!(
            upstream_status_or_recovered("upstream status : weird"),
            None
        );
        assert_eq!(upstream_status_or_recovered("transport error"), None);
    }

    #[tokio::test]
    async fn dead_model_does_not_trip_the_whole_backend() {
        // `fail` answers like a provider that does not serve the model; a
        // second model on the same backend must still be served.
        let mut backends: HashMap<String, std::sync::Arc<dyn ChatBackend>> = HashMap::new();
        backends.insert(
            "gone".to_string(),
            std::sync::Arc::new(StatusBackend {
                status: 404,
                name: "gone",
            }),
        );
        backends.insert("echo".to_string(), std::sync::Arc::new(EchoBackend));
        let router = Router::new(
            vec![RouteRule {
                model_prefix: "x-".to_string(),
                backends: vec!["gone".to_string(), "echo".to_string()],
            }],
            vec!["echo".to_string()],
        );
        // Threshold 1: a single counted failure would trip the backend.
        let routing = RoutingBackend::with_breaker_settings(backends, router, 1, 3600);

        for _ in 0..3 {
            let response = routing.complete(request("x-model")).await.unwrap();
            assert_eq!(response.choices[0].message.text(), "echo: hi");
        }
    }

    #[tokio::test]
    async fn tripped_candidates_report_cooldown_not_an_unknown_model() {
        let mut backends: HashMap<String, std::sync::Arc<dyn ChatBackend>> = HashMap::new();
        backends.insert(
            "down".to_string(),
            std::sync::Arc::new(StatusBackend {
                status: 503,
                name: "down",
            }),
        );
        let router = Router::new(
            vec![RouteRule {
                model_prefix: "x-".to_string(),
                backends: vec!["down".to_string()],
            }],
            vec![],
        );
        let routing = RoutingBackend::with_breaker_settings(backends, router, 1, 3600);

        // First call trips the breaker on the 503.
        let first = routing.complete(request("x-model")).await.unwrap_err();
        assert!(matches!(first, GatewayError::Upstream(_)), "{first:?}");

        // The next call has no allowed candidate: say so instead of pretending
        // the model is unknown.
        let second = routing.complete(request("x-model")).await.unwrap_err();
        let message = second.to_string();
        assert!(message.contains("breaker cooldown"), "{message}");
    }

    #[tokio::test]
    async fn falls_back_on_primary_failure() {
        let routing = routing();
        let response = routing.complete(request("x-model")).await.unwrap();
        assert_eq!(response.choices[0].message.text(), "echo: hi");
    }

    #[tokio::test]
    async fn breaker_skips_tripped_primary() {
        let routing = routing();
        // First call trips "fail" (threshold 1) then serves via echo.
        routing.complete(request("x-model")).await.unwrap();
        // Second call must not touch "fail" at all (breaker open, long cooldown).
        let response = routing.complete(request("x-model")).await.unwrap();
        assert_eq!(response.choices[0].message.text(), "echo: hi");
    }

    #[tokio::test]
    async fn unknown_model_without_route_errors() {
        let mut backends: HashMap<String, std::sync::Arc<dyn ChatBackend>> = HashMap::new();
        backends.insert("echo".to_string(), std::sync::Arc::new(EchoBackend));
        let routing = RoutingBackend::new(backends, Router::new(vec![], vec![]));
        let error = routing.complete(request("x-model")).await.unwrap_err();
        assert!(matches!(error, GatewayError::UnknownModel(_)));
    }

    #[tokio::test]
    async fn stream_uses_first_allowed_backend() {
        let routing = routing();
        let chunks: Vec<_> = routing
            .stream(request("other"))
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(Result::unwrap)
            .collect();
        let text: String = chunks.iter().filter_map(|c| c.content.clone()).collect();
        assert_eq!(text, "echo: hi");
    }

    #[tokio::test]
    async fn w1_incomplete_group_never_reaches_backend() {
        let mut backends: HashMap<String, Arc<dyn ChatBackend>> = HashMap::new();
        backends.insert("codex".to_owned(), Arc::new(EchoBackend));
        let backend = RoutingBackend::new(backends, Router::new(vec![], vec![]));
        let mut req = request("codex/gpt-6-astra");
        let mut msg = heterion_router_core::ChatMessage::assistant_text(String::new());
        msg.tool_calls = Some(
            serde_json::json!([{"id":"a","type":"function","function":{"name":"mock","arguments":"{}"}}]),
        );
        req.messages.push(msg);
        assert!(matches!(
            backend.complete(req.clone()).await,
            Err(GatewayError::InvalidRequest(_))
        ));
        assert!(matches!(
            backend.stream(req).next().await,
            Some(Err(GatewayError::InvalidRequest(_)))
        ));
    }

    #[tokio::test]
    async fn provider_model_id_routes_to_provider_backend() {
        let mut backends: HashMap<String, Arc<dyn ChatBackend>> = HashMap::new();
        backends.insert("openrouter".to_string(), Arc::new(EchoBackend));
        let routing = RoutingBackend::new(backends, Router::new(vec![], vec![]));

        // `provider/model` ids are what /v1/models advertises; they must route
        // to the provider backend with the prefix stripped.
        let response = routing
            .complete(request("openrouter/anthropic/claude-3-haiku"))
            .await
            .unwrap();
        assert_eq!(response.model, "anthropic/claude-3-haiku");
    }

    #[tokio::test]
    async fn unservable_model_errors_instead_of_fabricating() {
        let mut backends: HashMap<String, Arc<dyn ChatBackend>> = HashMap::new();
        backends.insert("openrouter".to_string(), Arc::new(EchoBackend));
        let routing = RoutingBackend::new(backends, Router::new(vec![], vec![]));
        let error = routing
            .complete(request("gemini/gemini-3.8-flash"))
            .await
            .unwrap_err();
        assert!(matches!(error, GatewayError::UnknownModel(_)));
        assert!(error.to_string().contains("no backend can serve"));
    }

    #[tokio::test]
    async fn stream_fails_over_when_first_backend_errors() {
        let routing = routing();
        // The `x-` rule tries "fail" first; streaming must now hop to echo
        // instead of surfacing the error, which is what free tiers need.
        let chunks: Vec<_> = routing.stream(request("x-model")).collect::<Vec<_>>().await;
        let text: String = chunks
            .iter()
            .map(|item| item.as_ref().expect("no error after failover"))
            .filter_map(|chunk| chunk.content.clone())
            .collect();
        assert_eq!(text, "echo: hi");
    }

    #[tokio::test]
    async fn alias_prefixed_model_reaches_the_canonical_backend() {
        use heterion_router_db::Db;
        use heterion_router_providers::ProviderRegistry;

        let db = std::sync::Arc::new(Db::open_in_memory().unwrap());
        db.migrate().unwrap();

        let mut backends: HashMap<String, std::sync::Arc<dyn ChatBackend>> = HashMap::new();
        // `kg` is the alias of `kilo-gateway`; the backend is keyed by id.
        backends.insert("kilo-gateway".to_string(), std::sync::Arc::new(EchoBackend));
        backends.insert("echo".to_string(), std::sync::Arc::new(EchoBackend));
        let routing = RoutingBackend::new(backends, Router::new(vec![], vec![]))
            .with_combo_source(db, std::sync::Arc::new(ProviderRegistry::load()));

        let response = routing
            .complete(request("kg/kilo-auto/balanced"))
            .await
            .unwrap();
        assert_eq!(response.model, "kilo-auto/balanced");
        assert_eq!(response.choices[0].message.text(), "echo: hi");
    }

    /// A backend that names its own provider and connection, the way the
    /// registry-driven executors do.
    #[derive(Clone)]
    struct AttributedBackend {
        provider: &'static str,
        connection: &'static str,
    }

    #[async_trait]
    impl ChatBackend for AttributedBackend {
        fn name(&self) -> &'static str {
            "provider"
        }

        fn attribution(&self, _token: &str) -> Attribution {
            Attribution {
                provider: Some(self.provider.to_string()),
                connection_id: Some(self.connection.to_string()),
                combo_name: None,
                tokens_compressed: None,
                model: None,
            }
        }

        async fn complete(
            &self,
            request: ChatCompletionRequest,
        ) -> Result<ChatCompletionResponse, GatewayError> {
            Ok(ChatCompletionResponse {
                id: "chatcmpl-attributed".to_string(),
                object: "chat.completion",
                created: 0,
                model: request.model,
                choices: vec![heterion_router_core::ChatChoice {
                    index: 0,
                    message: ChatMessage::plain("assistant".to_string(), "ok".to_string()),
                    finish_reason: "stop".to_string(),
                }],
                usage: heterion_router_core::Usage::default(),
                raw: None,
            })
        }

        fn stream(&self, _request: ChatCompletionRequest) -> ChunkStream {
            Box::pin(futures::stream::once(async {
                Ok(heterion_router_core::StreamChunk::done("stop"))
            }))
        }
    }

    #[tokio::test]
    async fn attribution_is_keyed_per_request_not_per_backend() {
        // Two providers, two requests in flight: a shared "last served" slot
        // would hand one request the other's provider.
        let mut backends: HashMap<String, Arc<dyn ChatBackend>> = HashMap::new();
        for (provider, connection) in [("openrouter", "conn-a"), ("pollinations", "conn-b")] {
            backends.insert(
                provider.to_string(),
                Arc::new(AttributedBackend {
                    provider,
                    connection,
                }),
            );
        }
        let routing = RoutingBackend::new(backends, Router::new(vec![], vec![]));

        let mut first = request("openrouter/model");
        first
            .extra
            .insert(ATTRIBUTION_TOKEN.to_string(), json!("t1"));
        let mut second = request("pollinations/model");
        second
            .extra
            .insert(ATTRIBUTION_TOKEN.to_string(), json!("t2"));

        let (a, b) = tokio::join!(routing.complete(first), routing.complete(second));
        a.unwrap();
        b.unwrap();

        let one = routing.attribution("t1");
        assert_eq!(one.provider.as_deref(), Some("openrouter"));
        assert_eq!(one.connection_id.as_deref(), Some("conn-a"));
        let two = routing.attribution("t2");
        assert_eq!(two.provider.as_deref(), Some("pollinations"));
        assert_eq!(two.connection_id.as_deref(), Some("conn-b"));
        // An unknown token names no provider at all — never a stale one, and
        // never the router, which is not a provider and would otherwise land
        // in `usage_history.provider` as if it were.
        assert_eq!(routing.attribution("t3").provider, None);
    }

    /// An active `provider_connections` row for `provider`. No secrets: the
    /// routing fallback only ever reads ids.
    fn connection(db: &heterion_router_db::Db, id: &str, provider: &str, priority: i64) {
        use heterion_router_db::repos;
        let guard = db.connection();
        repos::upsert_connection(
            &guard,
            &repos::ConnectionRow {
                id: id.to_string(),
                provider: provider.to_string(),
                auth_type: Some("apikey".to_string()),
                name: None,
                email: None,
                priority,
                is_active: true,
                access_token: None,
                refresh_token: None,
                expires_at: None,
                api_key: Some(format!("secret-for-{id}")),
                proxy_url: None,
                proxy_enabled: true,
                provider_specific_data: None,
            },
        )
        .unwrap();
    }

    /// An in-memory database plus a routing backend whose per-provider
    /// executors name nothing, which is how the real pool-less executors
    /// behave — the DB fallback is the only source of a connection id.
    fn routing_with_db(db: &Arc<heterion_router_db::Db>, providers: &[&str]) -> RoutingBackend {
        let mut backends: HashMap<String, Arc<dyn ChatBackend>> = HashMap::new();
        for provider in providers {
            backends.insert((*provider).to_string(), Arc::new(AnonymousBackend));
        }
        RoutingBackend::new(backends, Router::new(vec![], vec![]))
            .with_combo_source(Arc::clone(db), Arc::new(ProviderRegistry::load()))
    }

    fn memory_db() -> Arc<heterion_router_db::Db> {
        let db = Arc::new(heterion_router_db::Db::open_in_memory().unwrap());
        db.migrate().unwrap();
        db
    }

    fn stamped(model: &str, token: &str) -> ChatCompletionRequest {
        let mut request = request(model);
        request
            .extra
            .insert(ATTRIBUTION_TOKEN.to_string(), json!(token));
        request
    }

    /// An executor that uses the default attribution: it names its provider
    /// and no connection, so the routing fallback decides.
    #[derive(Debug, Clone)]
    struct AnonymousBackend;

    #[async_trait]
    impl ChatBackend for AnonymousBackend {
        fn name(&self) -> &'static str {
            "provider"
        }

        async fn complete(
            &self,
            request: ChatCompletionRequest,
        ) -> Result<ChatCompletionResponse, GatewayError> {
            Ok(ChatCompletionResponse {
                id: "chatcmpl-anonymous".to_string(),
                object: "chat.completion",
                created: 0,
                model: request.model,
                choices: vec![heterion_router_core::ChatChoice {
                    index: 0,
                    message: ChatMessage::plain("assistant".to_string(), "ok".to_string()),
                    finish_reason: "stop".to_string(),
                }],
                usage: heterion_router_core::Usage::default(),
                raw: None,
            })
        }

        fn stream(&self, _request: ChatCompletionRequest) -> ChunkStream {
            Box::pin(futures::stream::once(async {
                Ok(heterion_router_core::StreamChunk::done("stop"))
            }))
        }
    }

    /// One active row: the id is that row, exactly.
    #[tokio::test]
    async fn sole_active_connection_is_the_attributed_row() {
        let db = memory_db();
        connection(&db, "conn-solo", "openrouter", 5);
        let routing = routing_with_db(&db, &["openrouter"]);

        routing
            .complete(stamped("openrouter/model", "t1"))
            .await
            .unwrap();

        let attributed = routing.attribution("t1");
        assert_eq!(attributed.provider.as_deref(), Some("openrouter"));
        assert_eq!(attributed.connection_id.as_deref(), Some("conn-solo"));
    }

    /// Several active rows: the recorded id is the head of dispatch order
    /// (`priority DESC, id ASC`) — the row the credential pool puts at index
    /// zero — so the dashboard names the account this request would be
    /// charged to, not a blank and not an arbitrary row.
    #[tokio::test]
    async fn multi_connection_provider_names_the_dispatch_head() {
        let db = memory_db();
        connection(&db, "conn-low", "grok-cli", 1);
        connection(&db, "conn-top", "grok-cli", 90);
        connection(&db, "conn-mid", "grok-cli", 50);
        let routing = routing_with_db(&db, &["grok-cli"]);

        routing
            .complete(stamped("grok-cli/grok-4.6", "t1"))
            .await
            .unwrap();

        assert_eq!(
            routing.attribution("t1").connection_id.as_deref(),
            Some("conn-top"),
            "highest priority wins, and the id is a row the request could use"
        );
    }

    /// A priority tie is broken by id, so the head is stable across calls.
    #[tokio::test]
    async fn tied_priorities_break_the_tie_by_id() {
        let db = memory_db();
        connection(&db, "conn-b", "grok-cli", 7);
        connection(&db, "conn-a", "grok-cli", 7);
        let routing = routing_with_db(&db, &["grok-cli"]);

        for token in ["t1", "t2", "t3"] {
            routing
                .complete(stamped("grok-cli/grok-4.6", token))
                .await
                .unwrap();
            assert_eq!(
                routing.attribution(token).connection_id.as_deref(),
                Some("conn-a"),
                "id ASC is the second key, so the head does not drift"
            );
        }
    }

    /// An inactive row is not in the pool, so it can never be named; no
    /// active row means no row at all rather than a dangling id.
    #[tokio::test]
    async fn a_provider_without_active_connections_names_no_row() {
        use heterion_router_db::repos;

        let db = memory_db();
        connection(&db, "conn-off", "pollinations", 100);
        {
            let guard = db.connection();
            let mut row = repos::get_connection(&guard, "conn-off").unwrap().unwrap();
            row.is_active = false;
            repos::upsert_connection(&guard, &row).unwrap();
        }
        let routing = routing_with_db(&db, &["pollinations"]);

        routing
            .complete(stamped("pollinations/model", "t1"))
            .await
            .unwrap();

        let attributed = routing.attribution("t1");
        assert_eq!(attributed.provider.as_deref(), Some("pollinations"));
        assert_eq!(attributed.connection_id, None);
    }

    /// An alias-keyed id (`grok-cli::acct-9f2a`) belongs to its own provider
    /// and must never be handed to a provider whose name merely starts with
    /// the same characters, in either direction.
    #[tokio::test]
    async fn alias_keyed_connections_stay_scoped_to_their_provider() {
        let db = memory_db();
        connection(&db, "grok-cli::acct-9f2a", "grok-cli", 3);
        connection(&db, "grok-cli-acct-9f2a", "grok", 3);
        let routing = routing_with_db(&db, &["grok-cli", "grok"]);

        routing
            .complete(stamped("grok-cli/grok-4.6", "t1"))
            .await
            .unwrap();
        routing
            .complete(stamped("grok/grok-4.6", "t2"))
            .await
            .unwrap();

        assert_eq!(
            routing.attribution("t1").connection_id.as_deref(),
            Some("grok-cli::acct-9f2a"),
            "the alias id comes back verbatim for its own provider"
        );
        assert_eq!(
            routing.attribution("t2").connection_id.as_deref(),
            Some("grok-cli-acct-9f2a"),
            "and the other provider never sees the `::` row"
        );
    }

    /// The row an executor reports is the one that really served; the
    /// database is only consulted when the executor declines to say.
    #[tokio::test]
    async fn a_reported_connection_beats_the_database_head() {
        let db = memory_db();
        connection(&db, "conn-top", "openrouter", 90);
        connection(&db, "conn-served", "openrouter", 1);
        let mut backends: HashMap<String, Arc<dyn ChatBackend>> = HashMap::new();
        backends.insert(
            "openrouter".to_string(),
            Arc::new(AttributedBackend {
                provider: "openrouter",
                connection: "conn-served",
            }),
        );
        let routing = RoutingBackend::new(backends, Router::new(vec![], vec![]))
            .with_combo_source(Arc::clone(&db), Arc::new(ProviderRegistry::load()));

        routing
            .complete(stamped("openrouter/model", "t1"))
            .await
            .unwrap();

        assert_eq!(
            routing.attribution("t1").connection_id.as_deref(),
            Some("conn-served"),
            "the lower-priority row that really served wins over the head"
        );
    }

    /// Regression guard for the fallback path itself: two providers, two
    /// rows each, two requests in flight. A shared slot would hand one
    /// request the other's provider *and* the other's account.
    #[tokio::test]
    async fn concurrent_requests_keep_their_own_connection() {
        let db = memory_db();
        connection(&db, "conn-a1", "openrouter", 90);
        connection(&db, "conn-a2", "openrouter", 1);
        connection(&db, "conn-b1", "pollinations", 90);
        connection(&db, "conn-b2", "pollinations", 1);
        let routing = routing_with_db(&db, &["openrouter", "pollinations"]);

        let (a, b) = tokio::join!(
            routing.complete(stamped("openrouter/model", "t1")),
            routing.complete(stamped("pollinations/model", "t2"))
        );
        a.unwrap();
        b.unwrap();

        let one = routing.attribution("t1");
        assert_eq!(one.provider.as_deref(), Some("openrouter"));
        assert_eq!(one.connection_id.as_deref(), Some("conn-a1"));
        let two = routing.attribution("t2");
        assert_eq!(two.provider.as_deref(), Some("pollinations"));
        assert_eq!(two.connection_id.as_deref(), Some("conn-b1"));
    }

    /// A keyless provider has no `provider_connections` row and no credential
    /// at all, so it serves normally and records no row.
    #[tokio::test]
    async fn keyless_provider_serves_and_names_no_connection() {
        let db = memory_db();
        let routing = routing_with_db(&db, &["heterion-local"]);

        let response = routing
            .complete(stamped("heterion-local/grok-4.6", "t1"))
            .await
            .unwrap();
        assert_eq!(response.choices[0].message.text(), "ok");

        let attributed = routing.attribution("t1");
        assert_eq!(attributed.provider.as_deref(), Some("heterion-local"));
        assert_eq!(attributed.connection_id, None);
    }

    #[tokio::test]
    async fn combo_name_expands_and_rewrites_model() {
        use heterion_router_db::{Db, repos};
        use heterion_router_providers::ProviderRegistry;

        let db = std::sync::Arc::new(Db::open_in_memory().unwrap());
        db.migrate().unwrap();
        {
            let guard = db.connection();
            repos::upsert_combo(
                &guard,
                 &repos::ComboRow {
                     id: "c1".to_string(),
                     name: "test-combo".to_string(),
                     data: serde_json::json!({
                         "strategy": "priority",
                         "models": [
                             {"kind": "model", "model": "grok-cli/grok-4.6", "providerId": "grok-cli"},
                         ],
                     })
                     .to_string(),
                     sort_order: 0,
                     active: true,
                 },
            )
            .unwrap();
        }

        let mut backends: HashMap<String, std::sync::Arc<dyn ChatBackend>> = HashMap::new();
        // Named like the real backend so the plan selects it; echo lets us
        // observe the rewritten model id in the response.
        backends.insert("grok-cli".to_string(), std::sync::Arc::new(EchoBackend));
        backends.insert("echo".to_string(), std::sync::Arc::new(EchoBackend));
        let routing = RoutingBackend::new(backends, Router::new(vec![], vec![]))
            .with_combo_source(db, std::sync::Arc::new(ProviderRegistry::load()));

        let response = routing.complete(request("test-combo")).await.unwrap();
        assert_eq!(response.model, "grok-4.6");
        assert_eq!(response.choices[0].message.text(), "echo: hi");
    }
    #[test]
    fn manual_levels_serve_all_classes_without_aa_scores_and_log_policy() {
        let db = memory_db();
        let router = routing_with_db(&db, &["opencode-free"])
            .with_free_gate(crate::free_routes::FreeGate::configured().at(1_790_000_000))
            .with_intelligence_routing(true)
            .with_auto_provider_override(true, &["codex", "aihorde", "deepseek"])
            .with_manual_levels(true)
            .with_rotation(false)
            .with_auto_escalation(false);
        router.attach_intelligence(Arc::new(crate::intelligence::IntelligenceStore::load(&db)));
        for class in TaskClass::ALL {
            let mut req = request(&format!("auto/{}", class.as_str()));
            req.extra
                .insert(task_class::TASK_CLASS_FIELD.into(), json!(class.as_str()));
            let plan = router.auto_plan(&req);
            let debug = router.auto_plan_debug(&req);
            for row in &debug {
                assert!(
                    !matches!(
                        row.excluded.as_str(),
                        "unknown_intelligence"
                            | "below_intelligence_minimum"
                            | "task_demand_unavailable"
                            | "stale_intelligence"
                    ),
                    "manual table must not gate {} by AA scores: {} excluded as {}",
                    class.as_str(),
                    row.model,
                    row.excluded
                );
            }
            if class != TaskClass::Vision {
                assert!(
                    !plan.steps.is_empty(),
                    "manual table must serve {} with zero AA scores",
                    class.as_str()
                );
                let head = debug
                    .iter()
                    .find(|r| r.excluded.is_empty())
                    .expect("eligible head");
                assert!(
                    head.intelligence.as_ref().and_then(|d| d.band).is_some(),
                    "band attached for {}",
                    class.as_str()
                );
            }
        }
        let req = request("auto/general");
        router.resolve(&req.model, &req).unwrap();
        let factors: String = db
            .connection()
            .query_row(
                "SELECT factors_json FROM routing_decisions ORDER BY rowid DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let v: serde_json::Value = serde_json::from_str(&factors).unwrap();
        assert_eq!(v["policy"], json!("manual_levels"));
        assert!(v["band"].is_u64(), "manual band persisted: {v}");

        let aa_only = router.with_manual_levels(false);
        assert!(!aa_only.manual_levels);
    }

    #[test]
    #[ignore = "isolated manual-levels check on a live DB copy (HETERION_STAGE3_DB); zero network calls"]
    fn isolated_manual_levels_on_live_db_copy() {
        let path = std::env::var("HETERION_STAGE3_DB").expect("HETERION_STAGE3_DB");
        let db = Arc::new(heterion_router_db::Db::open(std::path::Path::new(&path)).unwrap());
        db.migrate().unwrap();
        let mut backends: HashMap<String, Arc<dyn ChatBackend>> = HashMap::new();
        for p in [
            "opencode-free",
            "codex",
            "openrouter",
            "groq",
            "gemini",
            "mistral",
            "zai",
            "kilocode",
            "llm7",
            "bazaarlink",
            "oneminai",
            "nvidia",
        ] {
            backends.insert(p.to_string(), Arc::new(AnonymousBackend));
        }
        let catalog_state = Arc::new(crate::catalog::CatalogState::new());
        let coord = crate::provider_sync::SyncCoordinator::new(4);
        catalog_state.publish_from(|| crate::provider_sync::live_catalog(&db, &coord.health()));
        let router = RoutingBackend::new(backends, Router::new(vec![], vec![]))
            .with_catalog_state(catalog_state)
            .with_combo_source(Arc::clone(&db), Arc::new(ProviderRegistry::load()))
            .with_free_gate(
                crate::free_routes::FreeGate::configured().at(crate::sticky::unix_now()),
            )
            .with_intelligence_routing(true)
            .with_auto_provider_override(true, &["codex", "aihorde", "deepseek"])
            .with_manual_levels(true)
            .with_rotation(false)
            .with_auto_escalation(false);
        router.attach_intelligence(Arc::new(crate::intelligence::IntelligenceStore::load(&db)));
        for class in crate::task_class::TaskClass::ALL {
            let mut req = request(&format!("auto/{}", class.as_str()));
            req.extra
                .insert(task_class::TASK_CLASS_FIELD.into(), json!(class.as_str()));
            let debug = router.auto_plan_debug(&req);
            let heads: Vec<String> = debug
                .iter()
                .filter(|r| r.excluded.is_empty())
                .take(3)
                .map(|r| {
                    format!(
                        "{} (band {:?}, {:?})",
                        r.model,
                        r.intelligence.as_ref().and_then(|d| d.band),
                        r.intelligence.as_ref().map(|d| d.cost_class)
                    )
                })
                .collect();
            if heads.is_empty() {
                let mut reasons = std::collections::HashMap::new();
                for r in &debug {
                    *reasons.entry(r.excluded.clone()).or_insert(0usize) += 1;
                }
                println!(
                    "CLASS {} empty; excluded reasons: {:?}",
                    class.as_str(),
                    reasons
                );
            } else {
                println!("CLASS {} -> {:?}", class.as_str(), heads);
            }
            if class != crate::task_class::TaskClass::Vision {
                assert!(
                    !heads.is_empty(),
                    "class {} has no live plan",
                    class.as_str()
                );
            }
        }
        let req = request("auto/edit");
        router.resolve(&req.model, &req).unwrap();
        let n: i64 = db.connection().query_row("SELECT count(*) FROM routing_decisions WHERE json_extract(factors_json, '$.policy') = 'manual_levels'", [], |r| r.get(0)).unwrap();
        assert!(n >= 1, "manual_levels decision persisted in copy DB");
    }
}

#[cfg(test)]
mod w0_order {
    use crate::auto_intelligence::{self, Candidate, CostClass, Request};
    use crate::task_class::TaskClass;

    const BANDS: &[f64] = &[0.0, 20.0, 25.0, 30.0, 45.0, 55.0, 65.0];

    fn candidate(id: &'static str, seconds: f64, reserve: bool) -> Candidate<'static> {
        Candidate {
            id,
            scores: vec![("general".into(), Some(56.0))],
            stale: false,
            cost_class: CostClass::Free,
            request_cost: Some(0.01),
            seconds_per_task: Some(seconds),
            priority: 0.0,
            qualified_unknown_mechanical: false,
            reserve,
        }
    }

    #[test]
    fn w0_order() {
        // Fixed synthetic pool in its original (pre-intelligence) order.
        let pool = [
            candidate("local-reserve", 0.1, true),
            candidate("fast", 1.0, false),
            candidate("sticky", 10.0, false),
        ];
        let baseline = Request {
            enabled: false,
            class: TaskClass::Design,
            required_scores: vec![("general".into(), 55.0)],
            primary_dimension: Some("general"),
            band_thresholds: BANDS,
            sticky_id: None,
        };
        assert_eq!(
            auto_intelligence::rank_candidates(&pool, baseline),
            [0, 1, 2]
        );

        let ranked = auto_intelligence::rank_candidates(
            &pool,
            Request {
                enabled: true,
                class: TaskClass::Design,
                required_scores: vec![("general".into(), 55.0)],
                primary_dimension: Some("general"),
                band_thresholds: BANDS,
                sticky_id: Some("sticky"),
            },
        );
        let order: Vec<_> = ranked.iter().map(|&i| pool[i].id).collect();
        assert_eq!(order, ["sticky", "fast", "local-reserve"]);
    }
}

#[cfg(test)]
mod w2_auto_replay {
    use super::*;
    use crate::backend::EchoBackend;
    use crate::sticky::{STICKY_SESSION_FIELD, StickyStore};
    use heterion_router_core::ChatMessage;
    use serde_json::json;

    #[test]
    fn w2_auto_selection_replays_order_and_reasons_with_sticky_and_reserve() {
        let backends: HashMap<String, Arc<dyn ChatBackend>> =
            ["codex", "heterion-local", "fixture-denied"]
                .into_iter()
                .map(|provider| {
                    (
                        provider.into(),
                        Arc::new(EchoBackend) as Arc<dyn ChatBackend>,
                    )
                })
                .collect();
        let catalog = Arc::new(crate::catalog::CatalogState::new());
        let sticky = Arc::new(StickyStore::new(vec![1], 10, 3600));
        let mut router = RoutingBackend::new(backends, Router::new(vec![], vec![]))
            .with_catalog_state(Arc::clone(&catalog))
            .with_auto_provider_override(true, &["fixture-denied"])
            // This replay exercises legacy sticky ordering, without score evidence.
            .with_intelligence_routing(false)
            .with_rotation(true)
            .with_sticky(Arc::clone(&sticky));
        // Only provider metadata (including the local reserve marker) is needed.
        router.registry = Some(Arc::new(ProviderRegistry::load()));

        let mut request = ChatCompletionRequest {
            model: "auto".into(),
            messages: vec![ChatMessage::plain("user", "hi")],
            seed: Some(1218),
            ..Default::default()
        };
        request
            .extra
            .insert(STICKY_SESSION_FIELD.into(), json!("w2-replay"));
        request
            .extra
            .insert(task_class::TASK_CLASS_FIELD.into(), json!("general"));
        let now = Instant::now();
        let select = || router.auto_selection(&request, now);
        let publish = |reverse: bool| {
            let mut entries = [
                (
                    "codex".into(),
                    vec!["fixture-c".into(), "fixture-a".into(), "fixture-b".into()],
                ),
                ("heterion-local".into(), vec!["default".into()]),
                ("fixture-denied".into(), vec!["fixture-off".into()]),
            ];
            if reverse {
                entries[0].1.reverse();
                entries.reverse();
            }
            catalog.publish(HashMap::from(entries));
        };
        publish(false);
        let (unbound_rows, _) = select();
        let head = &unbound_rows[0];
        assert_eq!(head.provider, "codex");
        assert!(head.excluded.is_empty());
        let bound = if head.model == "fixture-c" {
            "fixture-b"
        } else {
            "fixture-c"
        };

        for (provider, model) in [("codex", bound), ("heterion-local", "default")] {
            sticky.bind("anonymous", "w2-replay", provider, model);
            let expected_binding = Some((provider.to_owned(), model.to_owned()));
            let (rows, ticket) = select();
            let ticket = ticket.expect("sticky session must produce a ticket");
            assert_eq!(ticket.bound, expected_binding);

            let selected: Vec<_> = rows.iter().filter(|row| row.excluded.is_empty()).collect();
            // The pool also contains the curated ladder. Check the fixture subset
            // separately; replay below still compares every row and reason.
            let fixtures: Vec<_> = selected
                .iter()
                .filter(|row| {
                    row.model.starts_with("fixture-")
                        || row.provider == "heterion-local" && row.model == "default"
                })
                .collect();
            assert_eq!(fixtures.len(), 4);
            assert!(fixtures[..3].iter().all(|row| row.provider == "codex"));
            let expected_head = if provider == "codex" {
                bound
            } else {
                head.model.as_str()
            };
            assert_eq!(selected[0].model, expected_head);
            assert_eq!(fixtures[3].provider, "heterion-local");
            assert_eq!(fixtures[3].model, "default");
            assert!(rows.iter().any(|row| {
                row.provider == "fixture-denied"
                    && row.model == "fixture-off"
                    && row.excluded == "excluded_by_auto_policy"
            }));

            let expected = serde_json::to_value(rows).unwrap();
            for i in 0..8 {
                // Replay the same logical snapshot in both insertion orders.
                if i == 4 {
                    publish(true);
                }
                let (replay, replay_ticket) = select();
                let replay_ticket = replay_ticket.expect("sticky session must persist");
                assert_eq!(replay_ticket.bound, expected_binding);
                assert_eq!(replay_ticket.fingerprint, ticket.fingerprint);
                assert_eq!(
                    serde_json::to_value(replay).unwrap(),
                    expected,
                    "replay {i}"
                );
            }
            publish(false);
        }
    }
}
