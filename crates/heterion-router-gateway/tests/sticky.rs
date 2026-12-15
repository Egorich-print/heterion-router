//! R3 — conversation stickiness (ADR-033) and the D4 measurements.
//!
//! Contracts:
//! 1. d4_baseline_sticky_off / d4_with_sticky — the measurement pair.
//! 2. sticky_survives_soft_cooldown — the bound candidate keeps the head
//!    through its own 45-second rotation.
//! 3. sticky_rebinds_after_429_in_both_paths — a failed candidate is not
//!    bound; the success rebinds, non-stream and stream.
//! 4. sticky_keeps_tenants_separate — the same session id in two tenants is
//!    two conversations.
//! 5. sticky_does_not_bypass_admission_or_capabilities — a candidate the
//!    capabilities dropped cannot be forced back in.
//! 6. stateless_keeps_old_seed — with rotation off the plan is unchanged.

use async_trait::async_trait;
use futures::StreamExt;
use heterion_router_core::{
    ChatChoice, ChatCompletionRequest, ChatCompletionResponse, ChatMessage, GatewayError,
    StreamChunk, Usage,
};
use heterion_router_db::Db;
use heterion_router_gateway::{
    backend::{ChatBackend, ChunkStream, stamp_attribution},
    routing::RoutingBackend,
    sticky::{STICKY_SESSION_FIELD, STICKY_TENANT_FIELD, StickyStore, unix_now},
};
use heterion_router_providers::ProviderRegistry;
use heterion_router_routing::Router;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

struct ModelMock {
    model: String,
    calls: AtomicUsize,
    cache_read: AtomicUsize,
    last_model: Arc<Mutex<Option<String>>>,
    fail: Arc<AtomicBool>,
}

impl ModelMock {
    fn new(model: &str) -> Self {
        Self::new_shared(model, Arc::new(Mutex::new(None)))
    }

    fn new_shared(model: &str, last_model: Arc<Mutex<Option<String>>>) -> Self {
        Self {
            model: model.to_string(),
            calls: AtomicUsize::new(0),
            cache_read: AtomicUsize::new(0),
            last_model,
            fail: Arc::new(AtomicBool::new(false)),
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::Relaxed)
    }

    fn cache_read(&self) -> usize {
        self.cache_read.load(Ordering::Relaxed)
    }

    fn fail(&self) {
        self.fail.store(true, Ordering::Relaxed);
    }
}

#[async_trait]
impl ChatBackend for ModelMock {
    fn name(&self) -> &'static str {
        "sticky-mock"
    }

    async fn complete(
        &self,
        request: ChatCompletionRequest,
    ) -> Result<ChatCompletionResponse, GatewayError> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        if self.fail.load(Ordering::Relaxed) {
            return Err(GatewayError::Upstream(
                "upstream status 429: rate limited".to_string(),
            ));
        }
        let warm = {
            let mut last = self.last_model.lock().unwrap();
            let warm = last.as_deref() == Some(self.model.as_str());
            *last = Some(self.model.clone());
            warm
        };
        if warm {
            self.cache_read.fetch_add(64, Ordering::Relaxed);
        }
        Ok(ChatCompletionResponse {
            id: "sticky".into(),
            object: "chat.completion",
            created: 1,
            model: request.model.clone(),
            usage: Usage {
                prompt_tokens: 100,
                completion_tokens: 1,
                total_tokens: 101,
            },
            choices: vec![ChatChoice {
                index: 0,
                message: ChatMessage::assistant_text("ok".to_string()),
                finish_reason: "stop".into(),
            }],
            raw: None,
        })
    }

    fn stream(&self, _request: ChatCompletionRequest) -> ChunkStream {
        self.calls.fetch_add(1, Ordering::Relaxed);
        if self.fail.load(Ordering::Relaxed) {
            return Box::pin(futures::stream::once(async {
                Err(GatewayError::Upstream(
                    "upstream status 429: rate limited".into(),
                ))
            }));
        }
        Box::pin(futures::stream::iter(vec![
            Ok(StreamChunk {
                content: Some("ok".to_string()),
                ..Default::default()
            }),
            Ok(StreamChunk {
                finish_reason: Some("stop".to_string()),
                ..Default::default()
            }),
        ]))
    }
}

fn router(
    entries: &[(&str, &str, Arc<ModelMock>)],
    store: Option<Arc<StickyStore>>,
    rotation: bool,
) -> RoutingBackend {
    let db = Arc::new(Db::open_in_memory().unwrap());
    let mut backends: HashMap<String, Arc<dyn ChatBackend>> = HashMap::new();
    let mut catalog: HashMap<String, Vec<String>> = HashMap::new();
    for (provider, model, mock) in entries {
        backends.insert(
            (*provider).to_string(),
            mock.clone() as Arc<dyn ChatBackend>,
        );
        catalog.insert((*provider).to_string(), vec![(*model).to_string()]);
    }
    let mut routing = RoutingBackend::new(backends, Router::new(vec![], vec![]))
        .with_combo_source(db, Arc::new(ProviderRegistry::load()))
        .with_catalog_cache(Arc::new(std::sync::RwLock::new(catalog)));
    if !rotation {
        routing = routing.with_rotation(false);
    }
    if let Some(store) = store {
        routing = routing.with_sticky(store);
    }
    routing
}

fn conversation(step: usize) -> ChatCompletionRequest {
    ChatCompletionRequest {
        model: "heterion-router/auto".into(),
        messages: vec![
            ChatMessage::plain("system", "You are a coding agent."),
            ChatMessage::plain(
                "user",
                "Refactor the router module without changing contracts.",
            ),
            ChatMessage::plain("user", format!("step {step}: continue")),
        ],
        ..Default::default()
    }
}

fn pinned(session: &str, tenant: &str, step: usize) -> ChatCompletionRequest {
    let mut request = conversation(step);
    request
        .extra
        .insert(STICKY_SESSION_FIELD.to_string(), serde_json::json!(session));
    request
        .extra
        .insert(STICKY_TENANT_FIELD.to_string(), serde_json::json!(tenant));
    request
}

async fn serve(routing: &RoutingBackend, mut request: ChatCompletionRequest) -> (String, String) {
    let token = stamp_attribution(&mut request);
    routing.complete(request).await.expect("a mock answers");
    let attribution = routing.attribution(&token);
    (
        attribution.provider.unwrap_or_default(),
        attribution.model.unwrap_or_default(),
    )
}

#[tokio::test]
async fn sticky_survives_soft_cooldown() {
    let a = Arc::new(ModelMock::new("m-a"));
    let b = Arc::new(ModelMock::new("m-b"));
    // A seed whose spread would head to p-b when nothing is bound.
    let plain = router(
        &[("p-a", "m-a", a.clone()), ("p-b", "m-b", b.clone())],
        None,
        true,
    );
    let mut chosen = None;
    for seed in 0..1000u64 {
        let mut probe = pinned("conv", "anonymous", 1);
        probe.seed = Some(seed as i64);
        if plain.auto_plan(&probe).steps[0].0 == "p-b" {
            chosen = Some(seed);
            break;
        }
    }
    let seed = chosen.expect("a seed that heads to p-b") as i64;

    let store = Arc::new(StickyStore::new(b"salt".to_vec(), 16, 1800));
    store.bind("anonymous", "conv", "p-a", "m-a");
    let routing = router(
        &[("p-a", "m-a", a.clone()), ("p-b", "m-b", b.clone())],
        Some(store),
        true,
    );

    let mut first = pinned("conv", "anonymous", 1);
    first.seed = Some(seed);
    let plan = routing.auto_plan(&first);
    assert_eq!(
        plan.steps[0],
        ("p-a".to_string(), "m-a".to_string()),
        "the binding takes the head over the spread"
    );
    let (provider, _) = serve(&routing, first).await;
    assert_eq!(provider, "p-a");

    // A just served: its soft cooldown is active, and the binding still wins.
    let mut second = pinned("conv", "anonymous", 2);
    second.seed = Some(seed);
    assert_eq!(
        routing.auto_plan(&second).steps[0],
        ("p-a".to_string(), "m-a".to_string()),
        "the binding bypasses its own 45-second rotation"
    );
    let (again, _) = serve(&routing, second).await;
    assert_eq!(again, "p-a");
    assert_eq!(a.calls(), 2);
    assert_eq!(b.calls(), 0);
}

#[tokio::test]
async fn sticky_rebinds_after_429_in_both_paths() {
    // Non-streaming: A is bound, answers 429, B serves and the binding moves.
    let a = Arc::new(ModelMock::new("m-a"));
    let b = Arc::new(ModelMock::new("m-b"));
    a.fail();
    let store = Arc::new(StickyStore::new(b"salt".to_vec(), 16, 1800));
    store.bind("anonymous", "conv-1", "p-a", "m-a");
    let routing = router(
        &[("p-a", "m-a", a.clone()), ("p-b", "m-b", b.clone())],
        Some(store.clone()),
        true,
    );
    let (provider, _) = serve(&routing, pinned("conv-1", "anonymous", 1)).await;
    assert_eq!(provider, "p-b", "the bound candidate failed, B served");
    let ticket = store
        .ticket(&pinned("conv-1", "anonymous", 2), "anonymous", unix_now())
        .expect("the session has an identity");
    assert_eq!(
        ticket.bound,
        Some(("p-b".to_string(), "m-b".to_string())),
        "the success rebound the conversation"
    );

    // Streaming: the same rule on the first SSE frame.
    let a2 = Arc::new(ModelMock::new("m-a"));
    let b2 = Arc::new(ModelMock::new("m-b"));
    a2.fail();
    let store2 = Arc::new(StickyStore::new(b"salt".to_vec(), 16, 1800));
    store2.bind("anonymous", "conv-2", "p-a", "m-a");
    let routing2 = router(
        &[("p-a", "m-a", a2.clone()), ("p-b", "m-b", b2.clone())],
        Some(store2.clone()),
        true,
    );
    let chunks: Vec<_> = routing2
        .stream(pinned("conv-2", "anonymous", 1))
        .collect()
        .await;
    assert!(
        chunks.iter().any(std::result::Result::is_ok),
        "the stream fails over to B"
    );
    let ticket2 = store2
        .ticket(&pinned("conv-2", "anonymous", 2), "anonymous", unix_now())
        .expect("the session has an identity");
    assert_eq!(
        ticket2.bound,
        Some(("p-b".to_string(), "m-b".to_string())),
        "the terminal stream rebound the conversation"
    );
}

#[test]
fn sticky_keeps_tenants_separate() {
    let store = StickyStore::new(b"salt".to_vec(), 16, 1800);
    store.bind("tenant-a", "shared-session", "p-a", "m-a");
    let mine = store
        .ticket(&pinned("shared-session", "tenant-a", 1), "tenant-a", 10)
        .expect("identity");
    assert_eq!(mine.bound, Some(("p-a".to_string(), "m-a".to_string())));
    let other = store
        .ticket(&pinned("shared-session", "tenant-b", 1), "tenant-b", 10)
        .expect("identity");
    assert_eq!(
        other.bound, None,
        "the same id in another tenant is not shared"
    );
}

#[tokio::test]
async fn sticky_does_not_bypass_admission_or_capabilities() {
    let a = Arc::new(ModelMock::new("exa-search"));
    let b = Arc::new(ModelMock::new("m-b"));
    let store = Arc::new(StickyStore::new(b"salt".to_vec(), 16, 1800));
    store.bind("anonymous", "caps", "p-a", "exa-search");
    let routing = router(
        &[("p-a", "exa-search", a.clone()), ("p-b", "m-b", b.clone())],
        Some(store),
        true,
    );

    let mut request = pinned("caps", "anonymous", 1);
    request.tools = Some(serde_json::json!([{
        "type": "function",
        "function": {
            "name": "read_file",
            "description": "reads a file",
            "parameters": { "type": "object", "properties": {} }
        }
    }]));
    let (provider, _) = serve(&routing, request).await;

    assert_eq!(
        provider, "p-b",
        "the text-only bound candidate is not in the tool plan"
    );
    assert_eq!(
        a.calls(),
        0,
        "a candidate the capabilities excluded must not be called"
    );
}

#[tokio::test]
async fn a_direct_call_ignores_the_binding() {
    let a = Arc::new(ModelMock::new("m-a"));
    let b = Arc::new(ModelMock::new("m-b"));
    let store = Arc::new(StickyStore::new(b"salt".to_vec(), 16, 1800));
    store.bind("anonymous", "direct", "p-a", "m-a");
    let routing = router(
        &[("p-a", "m-a", a.clone()), ("p-b", "m-b", b.clone())],
        Some(store),
        true,
    );
    let mut request = pinned("direct", "anonymous", 1);
    request.model = "p-b/m-b".to_string();
    let (provider, _) = serve(&routing, request).await;
    assert_eq!(provider, "p-b", "a named model keeps its own contract");
    assert_eq!(a.calls(), 0);
}

#[tokio::test]
async fn stateless_keeps_old_seed() {
    let a = Arc::new(ModelMock::new("m-a"));
    let b = Arc::new(ModelMock::new("m-b"));
    let plain = router(
        &[("p-a", "m-a", a.clone()), ("p-b", "m-b", b.clone())],
        None,
        false,
    );
    let store = Arc::new(StickyStore::new(b"salt".to_vec(), 16, 1800));
    store.bind("anonymous", "x", "p-a", "m-a");
    let disabled = router(&[("p-a", "m-a", a), ("p-b", "m-b", b)], Some(store), false);

    let mut first = conversation(1);
    first.seed = Some(42);
    let mut second = conversation(1);
    second.seed = Some(42);
    let plain_plan = plain.auto_plan(&first);
    let disabled_plan = disabled.auto_plan(&second);

    assert_eq!(
        plain_plan.steps, disabled_plan.steps,
        "rotation off keeps the old order"
    );
    assert!(!plain.sticky_enabled());
    assert!(disabled.sticky_enabled());
}

/// D4 baseline: 100 unique requests of one conversation, three candidates,
/// rotation on, sticky off.
#[tokio::test]
#[ignore = "measurement (D4), run explicitly"]
async fn d4_baseline_sticky_off() {
    let last_model = Arc::new(Mutex::new(None));
    let a = Arc::new(ModelMock::new_shared("d4-model-a", last_model.clone()));
    let b = Arc::new(ModelMock::new_shared("d4-model-b", last_model.clone()));
    let c = Arc::new(ModelMock::new_shared("d4-model-c", last_model.clone()));
    let routing = router(
        &[
            ("d4-a", "d4-model-a", a.clone()),
            ("d4-b", "d4-model-b", b.clone()),
            ("d4-c", "d4-model-c", c.clone()),
        ],
        None,
        true,
    );
    let mocks = [&a, &b, &c];
    let (models, providers, cache, median, calls) = run_conversation(&routing, &mocks).await;
    println!(
        "d4 baseline: requests=100 upstream_calls={calls} distinct_models={models} distinct_providers={providers} cache_read_tokens={cache} latency_median_ms={median}"
    );
    assert_eq!(calls, 100);
    assert!(providers > 1, "rotation spreads the head");
    assert!(cache < 100 * 64, "rotation keeps the cache mostly cold");
}

/// D4 with the sticky layer on: the same conversation stays on one candidate
/// and keeps the upstream cache warm.
#[tokio::test]
#[ignore = "measurement (D4), run explicitly"]
async fn d4_with_sticky() {
    let last_model = Arc::new(Mutex::new(None));
    let a = Arc::new(ModelMock::new_shared("d4-model-a", last_model.clone()));
    let b = Arc::new(ModelMock::new_shared("d4-model-b", last_model.clone()));
    let c = Arc::new(ModelMock::new_shared("d4-model-c", last_model.clone()));
    let store = Arc::new(StickyStore::new(b"d4-salt".to_vec(), 64, 1800));
    let routing = router(
        &[
            ("d4-a", "d4-model-a", a.clone()),
            ("d4-b", "d4-model-b", b.clone()),
            ("d4-c", "d4-model-c", c.clone()),
        ],
        Some(store),
        true,
    );
    let mocks = [&a, &b, &c];
    let (models, providers, cache, median, calls) = run_conversation(&routing, &mocks).await;
    println!(
        "d4 sticky: requests=100 upstream_calls={calls} distinct_models={models} distinct_providers={providers} cache_read_tokens={cache} latency_median_ms={median}"
    );
    assert_eq!(calls, 100);
    assert_eq!(providers, 1, "the conversation stays on one provider");
    assert_eq!(models, 1);
    assert_eq!(cache, 99 * 64, "the upstream cache stays warm");
}

async fn run_conversation(
    routing: &RoutingBackend,
    mocks: &[&Arc<ModelMock>],
) -> (usize, usize, usize, u128, usize) {
    let mut distinct_models: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut distinct_providers: std::collections::HashSet<String> =
        std::collections::HashSet::new();
    let mut latencies = Vec::new();
    for step in 0..100 {
        let mut request = conversation(step);
        let token = stamp_attribution(&mut request);
        let started = std::time::Instant::now();
        routing.complete(request).await.expect("the mock answers");
        latencies.push(started.elapsed().as_millis());
        let attribution = routing.attribution(&token);
        if let Some(model) = attribution.model {
            distinct_models.insert(model);
        }
        if let Some(provider) = attribution.provider {
            distinct_providers.insert(provider);
        }
    }
    latencies.sort_unstable();
    let calls = mocks.iter().map(|mock| mock.calls()).sum();
    let cache = mocks.iter().map(|mock| mock.cache_read()).sum();
    (
        distinct_models.len(),
        distinct_providers.len(),
        cache,
        latencies[latencies.len() / 2],
        calls,
    )
}
