//! The platform's own model catalogue, fetched live.
//!
//! The registry says what a platform looked like on the day the catalogue was
//! written. The platform says what it serves *today* — and only its own answer
//! counts (AGENTS.md: «перечень моделей в реестре берётся из площадки, а не из
//! памяти»). A stale registry promises clients models the area no longer has,
//! and hides models it just added.
//!
//! The fetch is therefore a measurement, not a claim: it goes out with the
//! connection's own credential, and what comes back is stored as it arrived.

use serde_json::Value;

/// The immutable catalogue `auto` is planned against.
///
/// A plan reads one snapshot and one generation; a commit publishes a new
/// snapshot atomically, so a request never sees half of a measurement and a
/// manual sync takes effect without a restart (ADR-034).
#[derive(Debug, Clone, Default)]
pub struct CatalogSnapshot {
    /// Increases with every publish; a plan is reproducible for one value.
    pub generation: u64,
    /// Provider → the fresh, admitted model ids it published.
    pub models: std::collections::HashMap<String, Vec<String>>,
}

impl CatalogSnapshot {
    /// AgentRouter lists models per API key. A published empty snapshot
    /// must not resurrect the global registry or the historical ladder.
    pub fn account_models(&self, provider: &str) -> Option<&[String]> {
        (provider == "agentrouter" && self.generation > 0).then(|| {
            self.models
                .get(provider)
                .map(Vec::as_slice)
                .unwrap_or_default()
        })
    }
}

/// Shared handle to the current snapshot.
#[derive(Debug, Default)]
pub struct CatalogState {
    inner: std::sync::RwLock<std::sync::Arc<CatalogSnapshot>>,
    publish_guard: std::sync::Mutex<()>,
}

impl CatalogState {
    /// An empty snapshot (generation 0): nothing admitted yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// The snapshot a plan must read once and use throughout.
    pub fn snapshot(&self) -> std::sync::Arc<CatalogSnapshot> {
        match self.inner.read() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    /// Publish a complete snapshot; returns its generation.
    pub fn publish(&self, models: std::collections::HashMap<String, Vec<String>>) -> u64 {
        let _serial = self
            .publish_guard
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.publish_inner(models)
    }

    /// Read and publish as one serialised step: an older read cannot replace a
    /// snapshot published while it was running.
    pub fn publish_from(
        &self,
        read: impl FnOnce() -> std::collections::HashMap<String, Vec<String>>,
    ) -> u64 {
        let _serial = self
            .publish_guard
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.publish_inner(read())
    }

    fn publish_inner(&self, models: std::collections::HashMap<String, Vec<String>>) -> u64 {
        let mut guard = match self.inner.write() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let generation = guard.generation + 1;
        *guard = std::sync::Arc::new(CatalogSnapshot { generation, models });
        generation
    }
}

/// One model a platform lists.
#[derive(Debug, Clone, PartialEq)]
pub struct CatalogModel {
    /// The model id, exactly as the platform writes it.
    pub id: String,
    /// The context window the platform publishes, when it publishes one.
    pub context_length: Option<i64>,
    /// The price of one input token, as the platform publishes it.
    ///
    /// `None` means the platform said nothing about the price — not that the
    /// model is free.
    pub cost_input: Option<f64>,
    /// What the platform says the model is for, when the listing says it.
    ///
    /// Kept raw and lowercased: platforms name the field differently
    /// (`type`, `model_type`, `modality`, `pipeline_tag`, `task`) and use
    /// their own vocabulary. Reading it is what lets an embedding be
    /// recognised *by the platform's own word* instead of by a pattern
    /// guessed from its id; an absent field is not evidence either way.
    pub kind: Option<String>,
}

impl CatalogModel {
    /// Whether the platform prices this model at zero.
    ///
    /// A model whose price the platform did not publish is *not* free: the
    /// anonymous access of OpenCode Zen serves the models it prices at zero
    /// and refuses the rest with `401 Missing API key` (probed live
    /// 2026-11-20), so an unknown price must not be treated as a free one.
    pub fn is_free(&self) -> bool {
        self.cost_input == Some(0.0)
    }
}

/// The non-chat use a model id can name.
///
/// These are the classes seen in the platforms own listings: BAAI/bge-m3
/// and BAAI/bge-reranker-v2-m3 on sealion, text-embedding-* on the
/// OpenAI-shaped areas, whisper-* speech models, image generators. A chat
/// endpoint refuses them («Unmapped LLM provider for this endpoint»,
/// measured 17.11.2026), so they must not be offered as chat routes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelKind {
    /// *embedding*, bge-*.
    Embedding,
    /// *rerank*.
    Rerank,
    /// whisper-*, tts-*, speech-to-text.
    Speech,
    /// Image or video generation: dall-e-*, *-flux, stable-diffusion.
    Image,
}

impl ModelKind {
    /// Stable string for the API, the UI and the logs.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Embedding => "embedding",
            Self::Rerank => "rerank",
            Self::Speech => "speech",
            Self::Image => "image",
        }
    }
}

/// Where a support verdict came from.
///
/// The distinction is the point: a verdict read off the platform own
/// metadata is evidence, a verdict guessed from the model id is heuristic and
/// says so (plan §6.1: «иначе по явному allow/deny паттерну с записью
/// «эвристика»»).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SupportBasis {
    /// The listing published the model kind.
    PublishedMetadata,
    /// The listing said nothing; the id was matched against the patterns.
    IdHeuristic,
}

impl SupportBasis {
    /// Stable string for the API and the UI.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PublishedMetadata => "metadata",
            Self::IdHeuristic => "heuristic",
        }
    }
}

/// Whether a listed model may be offered to clients as a chat route.
///
/// Supported means *nothing known contradicts it* — the platform declared a
/// chat kind, or the id matched none of the non-chat patterns. It is **not**
/// a proof of chat capability: a 2xx answer to the listing proves only that
/// the platform lists the id, never that a chat request is served (plan §6.1:
/// «chat-способность не доказывается 2xx листинга»). A measured chat answer
/// (or its refusal) is the only thing that proves that.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelSupport {
    /// The non-chat kind, when one was named.
    pub kind: Option<ModelKind>,
    /// Where the verdict came from.
    pub basis: SupportBasis,
    /// The id fragment or metadata value that decided it.
    pub detail: String,
}

impl ModelSupport {
    /// Whether the model is not known to be a non-chat model.
    pub fn is_supported(&self) -> bool {
        self.kind.is_none()
    }
}

/// The non-chat kinds the id patterns name, as (needle, kind, whole_segment).
///
/// A substring needle is used only where it cannot appear inside a chat id
/// (embed, rerank, whisper, stable-diffusion); the short needles are matched
/// against whole id segments so influx-* is not read as the FLUX image
/// generator. The list is deliberately short: a new pattern needs a measured
/// id the platform actually lists.
const NON_CHAT_IDS: &[(&str, ModelKind, bool)] = &[
    ("embed", ModelKind::Embedding, false),
    ("rerank", ModelKind::Rerank, false),
    ("whisper", ModelKind::Speech, false),
    ("text-to-speech", ModelKind::Speech, false),
    ("text-to-image", ModelKind::Image, false),
    ("stable-diffusion", ModelKind::Image, false),
    ("dall-e", ModelKind::Image, false),
    ("gpt-image", ModelKind::Image, false),
    ("bge", ModelKind::Embedding, true),
    ("tts", ModelKind::Speech, true),
    ("flux", ModelKind::Image, true),
    ("sdxl", ModelKind::Image, true),
    ("imagen", ModelKind::Image, true),
    ("veo", ModelKind::Image, true),
    ("sora", ModelKind::Image, true),
];

/// The non-chat kind a model id names, with the fragment that named it.
fn non_chat_id_kind(id: &str) -> Option<(ModelKind, String)> {
    let lowered = id.to_ascii_lowercase();
    let segments: Vec<&str> = lowered
        .split(|character: char| !character.is_ascii_alphanumeric())
        .filter(|segment| !segment.is_empty())
        .collect();
    for (needle, kind, whole_segment) in NON_CHAT_IDS {
        if *whole_segment {
            if segments.iter().any(|segment| segment.starts_with(needle)) {
                return Some((*kind, (*needle).to_string()));
            }
        } else if lowered.contains(needle) {
            return Some((*kind, (*needle).to_string()));
        }
    }
    None
}

/// The non-chat kind the platform own metadata names.
///
/// Only unambiguous words count: embedding, rerank, text-to-speech,
/// text-to-image (and their usual spellings). A word this function does not
/// know — text-generation, language, chat — is not evidence against the
/// model, and is not evidence for it either.
fn published_kind_kind(kind: &str) -> Option<ModelKind> {
    let lowered = kind.to_ascii_lowercase();
    if lowered.contains("embed") {
        Some(ModelKind::Embedding)
    } else if lowered.contains("rerank") {
        Some(ModelKind::Rerank)
    } else if lowered.contains("text-to-speech")
        || lowered.contains("speech-to-text")
        || lowered.contains("speech")
        || lowered.contains("audio")
        || lowered.contains("tts")
        || lowered.contains("asr")
    {
        Some(ModelKind::Speech)
    } else if lowered.contains("text-to-image")
        || lowered.contains("image-generation")
        || lowered.contains("diffusion")
    {
        Some(ModelKind::Image)
    } else {
        None
    }
}

/// Classify one listed model: chat-capable, or a non-chat model with a reason.
///
/// The platform own metadata is read first; the id patterns are the fallback,
/// and the verdict records which one decided it.
pub fn classify_support(model: &CatalogModel) -> ModelSupport {
    if let Some(kind) = model.kind.as_deref()
        && let Some(named) = published_kind_kind(kind)
    {
        return ModelSupport {
            kind: Some(named),
            basis: SupportBasis::PublishedMetadata,
            detail: kind.to_string(),
        };
    }
    if let Some((kind, fragment)) = non_chat_id_kind(&model.id) {
        return ModelSupport {
            kind: Some(kind),
            basis: SupportBasis::IdHeuristic,
            detail: fragment,
        };
    }
    ModelSupport {
        kind: None,
        basis: if model.kind.is_some() {
            SupportBasis::PublishedMetadata
        } else {
            SupportBasis::IdHeuristic
        },
        detail: model.kind.clone().unwrap_or_default(),
    }
}

/// Where a catalogue entry came from: only a live listing is a measurement.
///
/// The registry is a snapshot taken when it was written; a client must be
/// able to tell the two apart (plan §6.1: «источником (live listing)»).
pub const OBSERVATION_SOURCE_LIVE_LISTING: &str = "live_listing";

/// The state of one measured (provider, model), reported as three words.
///
/// Support and freshness are **separate axes**: a model can be supported and
/// stale at once (the platform listed it, then stopped naming it twice). The
/// single word exists for filters and badges, and stale wins: an absent model
/// is not offered even if its id says chat.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelStatus {
    /// Supported and named by a fresh listing.
    Supported,
    /// Listed, but the platform metadata or the id patterns name a non-chat
    /// use: visible in the UI, never offered.
    Unsupported,
    /// Supported, but absent from the last two fresh authoritative listings
    /// (ADR-034). Absence is not death: the direct route stays and nothing is
    /// deleted.
    Stale,
}

impl ModelStatus {
    /// Stable string for the API, the UI and the logs.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Supported => "supported",
            Self::Unsupported => "unsupported",
            Self::Stale => "stale",
        }
    }
}

/// One measured catalogue entry with what is known about it.
///
/// The fields are kept separate on purpose: the UI shows support and
/// freshness as different facts, and merging them would hide a supported model
/// that merely went stale.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelObservation {
    /// Provider id, as the registry spells it.
    pub provider: String,
    /// Model id, as the platform wrote it.
    pub model: String,
    /// Whether the model is chat-capable, and on what evidence.
    pub support: ModelSupport,
    /// Whether the last two fresh listings stopped naming it (ADR-034).
    pub stale: bool,
    /// When the listing that named it arrived (unix seconds); 0 when the row
    /// predates the observation column.
    pub as_of_unix: i64,
    /// Where the entry came from; see OBSERVATION_SOURCE_LIVE_LISTING.
    pub source: &'static str,
}

impl ModelObservation {
    /// The one-word status a filter or a badge shows.
    pub fn status(&self) -> ModelStatus {
        if self.stale {
            ModelStatus::Stale
        } else if !self.support.is_supported() {
            ModelStatus::Unsupported
        } else {
            ModelStatus::Supported
        }
    }

    /// Whether the model may be offered to clients: supported and fresh.
    pub fn is_offered(&self) -> bool {
        self.status() == ModelStatus::Supported
    }
}

/// The price of one input token in a price container.
///
/// Platforms write it either as a number (`"input": 0.25`) or as an object
/// with a `price` field (`"input": {"price": 0.25}`).
fn price_from(container: &serde_json::Map<String, Value>) -> Option<f64> {
    match container.get("input")? {
        Value::Number(number) => number.as_f64(),
        Value::Object(object) => object.get("price").and_then(Value::as_f64),
        _ => None,
    }
}

/// The price of one input token, wherever the platform keeps it.
fn input_price(object: &serde_json::Map<String, Value>) -> Option<f64> {
    for key in ["cost", "pricing"] {
        let Some(Value::Object(container)) = object.get(key) else {
            continue;
        };
        if let Some(price) = price_from(container) {
            return Some(price);
        }
        if let Some(Value::Object(text)) = container.get("text")
            && let Some(price) = price_from(text)
        {
            return Some(price);
        }
    }
    None
}

/// The kind the platform published for one model, lowercased.
///
/// The field is named differently by different platforms: type
/// (text-generation / embedding), model_type, modality, pipeline_tag
/// (HuggingFace: feature-extraction, text-generation), task. An absent field
/// stays None: the classifier must be able to say «the heuristic decided it»
/// instead of pretending the platform spoke.
fn published_kind(object: &serde_json::Map<String, Value>) -> Option<String> {
    for key in ["type", "model_type", "modality", "pipeline_tag", "task"] {
        if let Some(Value::String(value)) = object.get(key) {
            let trimmed = value.trim().to_ascii_lowercase();
            if !trimmed.is_empty() {
                return Some(trimmed);
            }
        }
    }
    None
}

/// The URL a platform lists its models at.
///
/// The registry declares either an API root or the endpoint itself, so the
/// path is resolved the way the backends resolve it: the chat path is
/// swapped for the models path, and a root gets `/models` appended.
pub fn models_url(format: Option<&str>, base_url: &str) -> Option<String> {
    if !matches!(
        format.unwrap_or("openai"),
        "openai" | "openai-responses" | "claude" | "gemini"
    ) || base_url.contains(['{', '}'])
    {
        return None;
    }
    let mut url = reqwest::Url::parse(base_url.trim()).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    // Change the path only: a query is not part of the chat endpoint.
    let path = url.path().trim_end_matches('/');
    let root = ["/chat/completions", "/responses", "/messages", "/models"]
        .iter()
        .find_map(|suffix| path.strip_suffix(suffix))
        .unwrap_or(path);
    url.set_path(&format!("{root}/models"));
    Some(url.into())
}

/// How a registry entry can be measured.
///
/// The three cases of plan §6.1: an HTTP dialect with a models endpoint is
/// listed; Codex publishes its catalogue on its own backend path; a web page,
/// a CLI over stdio or a proprietary protocol has no listing at all — that is
/// **not an error**, it is the absence of a measurement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Measurability {
    /// A plain HTTP dialect: GET <root>/models is the measurement.
    Http,
    /// Codex: its own backend path, read through the account egress.
    Codex,
    /// No listing exists; nothing to measure.
    NotMeasurable,
}

/// Classify one registry entry.
///
/// Only the generic transport (no executor, or default) and the executors
/// with a measured models endpoint are listable. opencode is included because
/// the platform publishes a live catalogue of its models (measured
/// 2026-11-20: 103 entries); codex has its own path. Every other named
/// executor speaks a web page, a CLI over stdio or a proprietary protocol, so
/// a probe there would measure nothing (ADR-025).
pub fn measurability(
    format: Option<&str>,
    executor: Option<&str>,
    base_url: Option<&str>,
) -> Measurability {
    if executor == Some("codex") {
        return Measurability::Codex;
    }
    if models_url(format, base_url.unwrap_or_default()).is_none() {
        return Measurability::NotMeasurable;
    }
    match executor {
        None | Some("default") | Some("opencode") => Measurability::Http,
        Some(_) => Measurability::NotMeasurable,
    }
}

/// The models a platform lists, as its answer says.
///
/// Platforms write the catalogue differently: OpenAI-shaped areas answer
/// `{"data": [{"id": …}]}`, Gemini answers `{"models": [{"name": "models/…"}]}`,
/// and some answer with plain strings. All three are read here — a catalogue
/// that is parsed strictly would report "no models" for a platform that
/// listed a hundred.
pub fn parse_catalog(body: &str) -> Vec<CatalogModel> {
    try_parse_catalog(body).unwrap_or_default()
}

/// A valid empty listing is a successful measurement, malformed input is not.
pub(crate) fn try_parse_catalog(body: &str) -> Result<Vec<CatalogModel>, String> {
    parse_catalog_with(body, |_| true)
}

/// AgentRouter also publishes Gemini-only routes, which its Responses
/// transport cannot serve. Keep the provider-specific filter local.
pub(crate) fn agentrouter_catalog(body: &str) -> Result<Vec<CatalogModel>, String> {
    parse_catalog_with(body, |entry| {
        entry
            .get("supported_endpoint_types")
            .and_then(Value::as_array)
            .is_none_or(|types| {
                types.iter().any(|t| {
                    matches!(
                        t.as_str(),
                        Some("openai" | "responses" | "openai-responses")
                    )
                })
            })
    })
}

/// The Codex catalogue: only the entries the platform marks visible.
///
/// Keeping this filter out of the generic parser matters: another platform may
/// publish a `visibility` field with its own vocabulary, and silently dropping
/// its models would be a regression no measurement asked for.
pub fn parse_codex_catalog(body: &str) -> Vec<CatalogModel> {
    try_parse_codex_catalog(body).unwrap_or_default()
}

pub(crate) fn try_parse_codex_catalog(body: &str) -> Result<Vec<CatalogModel>, String> {
    parse_catalog_with(body, |entry| {
        entry
            .get("visibility")
            .and_then(Value::as_str)
            .is_none_or(|visibility| visibility == "list")
    })
}

fn parse_catalog_with(
    body: &str,
    keep: impl Fn(&Value) -> bool,
) -> Result<Vec<CatalogModel>, String> {
    let value =
        serde_json::from_str::<Value>(body).map_err(|_| "catalogue: invalid JSON".to_string())?;
    let entries = value
        .get("data")
        .or_else(|| value.get("models"))
        .and_then(Value::as_array)
        .ok_or_else(|| "catalogue: missing model list".to_string())?;

    let mut models: Vec<CatalogModel> = entries
        .iter()
        .filter(|entry| keep(entry))
        .filter(|entry| {
            // Gemini publishes supportedGenerationMethods; an entry that
            // cannot generate content (embedding, aqa, …) is not a chat model.
            match entry
                .get("supportedGenerationMethods")
                .and_then(Value::as_array)
            {
                Some(methods) => methods.iter().any(|method| {
                    matches!(
                        method.as_str(),
                        Some("generateContent" | "streamGenerateContent")
                    )
                }),
                None => true,
            }
        })
        .filter_map(|entry| match entry {
            Value::String(id) => Some(CatalogModel {
                id: id.clone(),
                context_length: None,
                cost_input: None,
                kind: None,
            }),
            Value::Object(object) => {
                // `slug` is the Codex catalogue's id (measured 2026-12-11).
                let raw = object
                    .get("id")
                    .or_else(|| object.get("slug"))
                    .or_else(|| object.get("name"))
                    .and_then(Value::as_str)?;
                Some(CatalogModel {
                    id: raw.strip_prefix("models/").unwrap_or(raw).to_string(),
                    context_length: object
                        .get("context_length")
                        .or_else(|| object.get("context_window"))
                        .or_else(|| object.get("max_context_window"))
                        .or_else(|| object.get("max_context_length"))
                        .or_else(|| object.get("input_token_limit"))
                        .or_else(|| object.get("inputTokenLimit"))
                        .or_else(|| object.get("max_input_tokens"))
                        .or_else(|| object.get("maxInputTokens"))
                        .and_then(Value::as_i64),
                    cost_input: input_price(object),
                    kind: published_kind(object),
                })
            }
            _ => None,
        })
        .filter(|model| !model.id.is_empty())
        .collect();
    models.sort_by(|a, b| a.id.cmp(&b.id));
    models.dedup_by(|a, b| a.id == b.id);
    Ok(models)
}

/// The credential and headers a catalogue fetch needs.
///
/// The session header matters: OpenCode's Console refuses a request without
/// `x-opencode-session` outright, so a fetch that omits it would report "no
/// models" for a platform that has hundreds.
pub fn catalog_headers(provider: &str, format: Option<&str>, token: &str) -> Vec<(String, String)> {
    let mut headers = Vec::new();
    // A keyless backend gets no Authorization header at all (AGENTS.md:
    // «Keyless-бэкенды не шлют Authorization»). An empty bearer is a
    // different request, and a platform may refuse it where it would have
    // answered — the same rule the executors obey (keyless_provider_sends_no_bearer).
    if !token.is_empty() {
        if format == Some("gemini") {
            // Gemini takes the key in its own header, not as a bearer token.
            headers.push(("x-goog-api-key".to_string(), token.to_string()));
        } else {
            headers.push(("authorization".to_string(), format!("Bearer {token}")));
        }
    }
    // The listing and quota checks use the same provider profile as inference.
    headers.extend(
        crate::client_profile::headers_for(provider)
            .iter()
            .map(|&(name, value)| (name.to_owned(), value.to_owned())),
    );
    if provider.starts_with("opencode") {
        // The catalogue request is not part of a conversation, so a stable
        // per-provider id is enough — it only has to be present.
        headers.push((
            "x-opencode-session".to_string(),
            format!("ses_catalog_{}", short_hash(provider)),
        ));
    }
    headers
}

/// A short, stable hash of a provider id.
fn short_hash(value: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(value.as_bytes());
    hex::encode(&hasher.finalize()[..8])
}

#[cfg(test)]
mod tests {
    #[test]
    fn agentrouter_listing_uses_the_same_profile_as_responses() {
        let headers = super::catalog_headers("agentrouter", Some("openai-responses"), "fixture");
        for &(name, value) in crate::client_profile::headers_for("agentrouter") {
            assert!(headers.contains(&(name.into(), value.into())));
            assert!(
                !super::catalog_headers("other", Some("openai-responses"), "fixture")
                    .contains(&(name.into(), value.into()))
            );
        }
    }

    use super::*;

    #[test]
    fn the_models_url_swaps_the_chat_path_for_the_models_path() {
        assert_eq!(
            models_url(
                Some("openai"),
                "https://api.sambanova.ai/v1/chat/completions"
            )
            .as_deref(),
            Some("https://api.sambanova.ai/v1/models")
        );
        assert_eq!(
            models_url(Some("openai"), "https://api.openrouter.ai/api/v1").as_deref(),
            Some("https://api.openrouter.ai/api/v1/models")
        );
        assert_eq!(
            models_url(Some("claude"), "https://api.kimi.com/coding/v1/messages").as_deref(),
            Some("https://api.kimi.com/coding/v1/models")
        );
        assert_eq!(
            models_url(
                Some("gemini"),
                "https://generativelanguage.googleapis.com/v1beta"
            )
            .as_deref(),
            Some("https://generativelanguage.googleapis.com/v1beta/models")
        );
    }

    #[test]
    fn a_non_http_base_url_has_no_models_url() {
        assert!(models_url(Some("openai"), "not-a-url").is_none());
    }

    /// The price the platform publishes decides whether a model is reachable
    /// for an anonymous client: OpenCode Zen serves the models it prices at
    /// zero and refuses the rest (probed live 2026-11-20).
    #[test]
    fn the_published_price_decides_whether_a_model_is_free() {
        let body = r#"{"data":[
            {"id":"big-pickle","cost":{"text":{"input":{"price":0},"output":{"price":0}}}},
            {"id":"gpt-5.4","cost":{"text":{"input":{"price":2.5},"output":{"price":15}}}},
            {"id":"flat","cost":{"input":0.5}},
            {"id":"mystery"}
        ]}"#;
        let models = parse_catalog(body);
        let by_id = |id: &str| {
            models
                .iter()
                .find(|model| model.id == id)
                .unwrap_or_else(|| panic!("{id} parsed"))
        };
        assert_eq!(by_id("big-pickle").cost_input, Some(0.0));
        assert!(by_id("big-pickle").is_free());
        assert_eq!(by_id("gpt-5.4").cost_input, Some(2.5));
        assert!(!by_id("gpt-5.4").is_free());
        assert_eq!(by_id("flat").cost_input, Some(0.5));
        assert_eq!(
            by_id("mystery").cost_input,
            None,
            "an unpublished price is not a free one"
        );
        assert!(
            !by_id("mystery").is_free(),
            "a model of unknown price must not be offered as free"
        );
    }

    #[test]
    fn an_openai_catalogue_is_read() {
        let body = r#"{"data":[{"id":"glm-5.3"},{"id":"gpt-oss-120b","context_length":131072}]}"#;
        let models = parse_catalog(body);
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].id, "glm-5.3");
        assert_eq!(models[1].id, "gpt-oss-120b");
        assert_eq!(models[1].context_length, Some(131_072));
    }

    #[test]
    fn a_gemini_catalogue_is_read() {
        let body = r#"{"models":[{"name":"models/gemini-3.1-flash-preview"}]}"#;
        let models = parse_catalog(body);
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, "gemini-3.1-flash-preview");
    }

    #[test]
    fn a_plain_string_catalogue_is_read() {
        let body = r#"{"data":["model-a","model-b"]}"#;
        let models = parse_catalog(body);
        assert_eq!(
            models
                .iter()
                .map(|model| model.id.as_str())
                .collect::<Vec<_>>(),
            vec!["model-a", "model-b"]
        );
    }

    #[test]
    fn a_broken_answer_is_no_catalogue() {
        assert!(parse_catalog("not json at all").is_empty());
        assert!(parse_catalog(r#"{"error":"nope"}"#).is_empty());
    }

    #[test]
    fn the_session_header_is_only_for_opencode() {
        let opencode = catalog_headers("opencode-go", Some("openai"), "token");
        assert!(
            opencode
                .iter()
                .any(|(name, value)| name == "x-opencode-session" && !value.is_empty()),
            "OpenCode refuses a request without a session id: {opencode:?}"
        );
        let other = catalog_headers("sambanova", Some("openai"), "token");
        assert!(!other.iter().any(|(name, _)| name == "x-opencode-session"));
    }

    #[test]
    fn gemini_takes_its_key_in_its_own_header() {
        let headers = catalog_headers("gemini", Some("gemini"), "key-1");
        assert_eq!(
            headers,
            vec![("x-goog-api-key".to_string(), "key-1".to_string())],
            "Gemini does not read a bearer token"
        );
    }

    /// The Codex catalogue names models by slug, publishes the context as
    /// context_window or max_context_window, and marks internal builds with
    /// visibility != "list".
    #[test]
    fn a_codex_catalogue_is_read_by_slug_and_visibility() {
        let body = r#"{"models":[
            {"slug":"gpt-6.2-sol","display_name":"GPT-6.2","visibility":"list","context_window":282000,"supported_reasoning_levels":["low","medium","high"]},
            {"slug":"internal-hidden","visibility":"hidden"},
            {"slug":"gpt-5.6-sol","visibility":"list","max_context_window":400000}
        ]}"#;
        let models = parse_codex_catalog(body);
        let ids: Vec<&str> = models.iter().map(|model| model.id.as_str()).collect();
        assert_eq!(ids, vec!["gpt-5.6-sol", "gpt-6.2-sol"]);
        assert_eq!(models[0].context_length, Some(400_000));
        assert_eq!(models[1].context_length, Some(282_000));
    }

    /// Plan §6.1: support is read from the platform own metadata first, and a
    /// verdict guessed from the id says so instead of pretending otherwise.
    #[test]
    fn published_metadata_outranks_the_id_heuristic() {
        let body = r#"{"data":[
            {"id":"glm-5.3","type":"embedding"},
            {"id":"mystery-service","model_type":"Text-To-Image"},
            {"id":"some-embedding-thing"},
            {"id":"GLM-5.3"},
            {"id":"influx-chat-1"}
        ]}"#;
        let models = parse_catalog(body);
        let support = |id: &str| {
            let model = models
                .iter()
                .find(|model| model.id == id)
                .unwrap_or_else(|| panic!("{id} parsed"));
            classify_support(model)
        };

        let metadata = support("glm-5.3");
        assert_eq!(metadata.kind, Some(ModelKind::Embedding));
        assert_eq!(
            metadata.basis,
            SupportBasis::PublishedMetadata,
            "the platform said embedding: that is evidence, not a guess"
        );
        assert!(!metadata.is_supported());

        let generated = support("mystery-service");
        assert_eq!(generated.kind, Some(ModelKind::Image));
        assert_eq!(generated.basis, SupportBasis::PublishedMetadata);

        let guessed = support("some-embedding-thing");
        assert_eq!(guessed.kind, Some(ModelKind::Embedding));
        assert_eq!(
            guessed.basis,
            SupportBasis::IdHeuristic,
            "no metadata: the id pattern decided, and the verdict says so"
        );

        let chat = support("GLM-5.3");
        assert!(chat.is_supported());
        assert_eq!(chat.basis, SupportBasis::IdHeuristic);

        let influx = support("influx-chat-1");
        assert!(
            influx.is_supported(),
            "a segment needle must not match inside another word"
        );
    }

    /// Multimodal chat models name vision or image input and must stay in the
    /// ladder; only generators and the non-chat families leave it.
    #[test]
    fn a_multimodal_chat_model_is_not_an_image_generator() {
        let body = r#"{"data":[
            {"id":"meta-llama/Llama-3.2-11B-Vision-Instruct"},
            {"id":"gpt-4o"},
            {"id":"dall-e-3"},
            {"id":"black-forest-labs/FLUX.1-schnell"},
            {"id":"BAAI/bge-m3"},
            {"id":"BAAI/bge-reranker-v2-m3"},
            {"id":"whisper-large-v3"}
        ]}"#;
        let models = parse_catalog(body);
        let support = |id: &str| {
            classify_support(
                models
                    .iter()
                    .find(|model| model.id == id)
                    .unwrap_or_else(|| panic!("{id} parsed")),
            )
        };
        assert!(support("meta-llama/Llama-3.2-11B-Vision-Instruct").is_supported());
        assert!(support("gpt-4o").is_supported());
        assert_eq!(support("dall-e-3").kind, Some(ModelKind::Image));
        assert_eq!(
            support("black-forest-labs/FLUX.1-schnell").kind,
            Some(ModelKind::Image)
        );
        assert_eq!(support("BAAI/bge-m3").kind, Some(ModelKind::Embedding));
        assert_eq!(
            support("BAAI/bge-reranker-v2-m3").kind,
            Some(ModelKind::Rerank),
            "a bge reranker is a non-chat model, like the embedding sibling"
        );
        assert_eq!(support("whisper-large-v3").kind, Some(ModelKind::Speech));
    }

    /// AGENTS.md: a keyless backend sends no Authorization header. The
    /// catalogue request obeys the same rule, or a platform that answers an
    /// anonymous listing would refuse an empty bearer instead.
    #[test]
    fn a_keyless_catalogue_request_carries_no_authorization() {
        assert_eq!(
            catalog_headers("sambanova", Some("openai"), ""),
            Vec::new(),
            "an empty token means no credential at all"
        );
        assert_eq!(
            catalog_headers("gemini", Some("gemini"), ""),
            Vec::new(),
            "no empty api key is sent either"
        );
        let opencode = catalog_headers("opencode-free", Some("openai"), "");
        assert!(!opencode.iter().any(|(name, _)| name == "authorization"));
        assert!(
            opencode
                .iter()
                .any(|(name, _)| name == "x-opencode-session"),
            "the session header is still required: {opencode:?}"
        );
    }

    /// Plan §6.1: an HTTP dialect with a models endpoint is listable; codex
    /// has its own path; a web page or a CLI has no listing at all — the
    /// absence is not an error.
    #[test]
    fn a_web_or_cli_executor_has_no_models_endpoint() {
        assert_eq!(
            measurability(
                Some("openai"),
                Some("default"),
                Some("https://api.sambanova.ai/v1/chat/completions")
            ),
            Measurability::Http
        );
        assert_eq!(
            measurability(Some("openai"), None, Some("https://api.x.ai/v1")),
            Measurability::Http,
            "the generic transport is listable without an executor name"
        );
        assert_eq!(
            measurability(
                Some("openai"),
                Some("opencode"),
                Some("https://opencode.ai/inference/openai/v1")
            ),
            Measurability::Http,
            "OpenCode publishes a measured catalogue of 103 models"
        );
        assert_eq!(
            measurability(
                Some("openai"),
                Some("duckduckgo-web"),
                Some("https://duck.ai/duckchat/v1/chat")
            ),
            Measurability::NotMeasurable,
            "a chat page answers anything and lists nothing"
        );
        assert_eq!(
            measurability(Some("openai"), Some("zcode"), Some("https://example.test")),
            Measurability::NotMeasurable,
            "a CLI over stdio has no models endpoint"
        );
        assert_eq!(
            measurability(
                Some("openai-responses"),
                Some("codex"),
                Some("https://chatgpt.com/backend-api/codex/responses")
            ),
            Measurability::Codex,
            "codex keeps its own catalogue path (ADR-037)"
        );
        assert_eq!(
            measurability(Some("openai"), Some("default"), None),
            Measurability::NotMeasurable,
            "no address, nothing to list"
        );
    }

    /// Support and freshness are reported separately; a stale model is not
    /// offered even when its id says chat, and a stale row is not death.
    #[test]
    fn support_and_freshness_are_separate_facts() {
        let chat = ModelSupport {
            kind: None,
            basis: SupportBasis::IdHeuristic,
            detail: String::new(),
        };
        let embedding = ModelSupport {
            kind: Some(ModelKind::Embedding),
            basis: SupportBasis::IdHeuristic,
            detail: "embed".to_string(),
        };
        let observation = |support: ModelSupport, stale: bool| ModelObservation {
            provider: "sealion".to_string(),
            model: "BAAI/bge-m3".to_string(),
            support,
            stale,
            as_of_unix: 1_760_000_000,
            source: OBSERVATION_SOURCE_LIVE_LISTING,
        };

        let fresh_chat = observation(chat.clone(), false);
        assert_eq!(fresh_chat.status(), ModelStatus::Supported);
        assert!(fresh_chat.is_offered());
        assert_eq!(fresh_chat.source, "live_listing");

        let stale_chat = observation(chat, true);
        assert_eq!(stale_chat.status(), ModelStatus::Stale);
        assert!(
            !stale_chat.is_offered(),
            "absence from two fresh listings removes the offer, not the route"
        );

        let fresh_embedding = observation(embedding, false);
        assert_eq!(fresh_embedding.status(), ModelStatus::Unsupported);
        assert!(!fresh_embedding.is_offered());
    }

    /// The three words are the API and UI contract; renaming them silently
    /// would break every consumer that filters on them.
    #[test]
    fn status_words_are_stable() {
        assert_eq!(ModelStatus::Supported.as_str(), "supported");
        assert_eq!(ModelStatus::Unsupported.as_str(), "unsupported");
        assert_eq!(ModelStatus::Stale.as_str(), "stale");
        assert_eq!(ModelKind::Embedding.as_str(), "embedding");
        assert_eq!(ModelKind::Rerank.as_str(), "rerank");
        assert_eq!(ModelKind::Speech.as_str(), "speech");
        assert_eq!(ModelKind::Image.as_str(), "image");
        assert_eq!(SupportBasis::PublishedMetadata.as_str(), "metadata");
        assert_eq!(SupportBasis::IdHeuristic.as_str(), "heuristic");
        assert_eq!(OBSERVATION_SOURCE_LIVE_LISTING, "live_listing");
    }

    #[test]
    fn gemini_catalog_reads_generate_content_models_and_input_limit() {
        let body = r#"{
            "models": [
                {"name":"models/gemini-3.8-flash","inputTokenLimit":1048576,"supportedGenerationMethods":["generateContent","streamGenerateContent"]},
                {"name":"models/text-embedding-005","input_token_limit":2048,"supportedGenerationMethods":["embedContent"]},
                {"name":"models/gemini-2.5-flash","input_token_limit":1048576,"supportedGenerationMethods":["generateContent"]}
            ]
        }"#;
        let models = parse_catalog(body);
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].id, "gemini-2.5-flash");
        assert_eq!(models[0].context_length, Some(1_048_576));
        assert_eq!(models[1].id, "gemini-3.8-flash");
        assert_eq!(models[1].context_length, Some(1_048_576));
    }
}
