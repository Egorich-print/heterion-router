//! Synthetic mixed Auto plan/attempt matrix for intelligence routing (ADR-038)
//! and the Codex pool contract (ADR-037).
//!
//! Everything is local and deterministic: an in-memory database, the real
//! registry and task demands, synthetic intelligence rows and in-process fake
//! backends. Only synthetic plan steps and attempt labels are printed; no raw
//! upstream response is stored or printed.

use super::*;
use async_trait::async_trait;
use futures::StreamExt;
use heterion_router_core::{ChatChoice, ChatMessage, StreamChunk, Usage};
use serde_json::json;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::auto_intelligence::CostScope;

/// Real opencode-free registry ids in the deterministic pool order (provider,
/// then model id).
const FREE_SORTED: [&str; 12] = [
    "beam-free",
    "big-pickle",
    "deepseek-v4.1-flash-free",
    "flint-40b-free",
    "hy4-flash-free",
    "iceman-free",
    "jev-1.13-free",
    "longcat-2.5-free",
    "mimo-v2.6-flash-free",
    "nemotron-3.5-lightning-free",
    "nemotron-3.5-super-vl-free",
    "tidepool-alpha-free",
];

/// Real codex registry ids whose model_spec_for tier is FrontierReasoning, in
/// the deterministic pool order.
const CODEX_FRONTIER_SORTED: [&str; 14] = [
    "gpt-5.6-luna",
    "gpt-5.6-luna-high",
    "gpt-5.6-luna-low",
    "gpt-5.6-luna-max",
    "gpt-5.6-luna-medium",
    "gpt-5.6-luna-xhigh",
    "gpt-6-astra",
    "gpt-6-astra-high",
    "gpt-6-astra-low",
    "gpt-6-astra-max",
    "gpt-6-astra-medium",
    "gpt-6-astra-ultra",
    "gpt-6-astra-xhigh",
    "gpt-6.3-astra",
];

fn free_top10() -> Vec<String> {
    FREE_SORTED
        .iter()
        .take(10)
        .map(|model| format!("opencode-free/{model}"))
        .collect()
}

fn codex_frontier_top10() -> Vec<String> {
    CODEX_FRONTIER_SORTED
        .iter()
        .take(10)
        .map(|model| format!("codex/{model}"))
        .collect()
}

fn expected_top10(class: &str, intelligence: bool, scope: CostScope) -> Vec<String> {
    // Only the edit class gives codex a strictly closer intelligence band
    // (coding 30 = band 4) than the free routes (coding 55 = band 6); there
    // codex leading is the deserved rank. Everywhere else free must lead.
    if class == "edit" && intelligence && scope == CostScope::FreeAndSubscription {
        codex_frontier_top10()
    } else {
        free_top10()
    }
}

fn top10(plan: &Plan) -> Vec<String> {
    plan.steps
        .iter()
        .take(10)
        .map(|(provider, model)| format!("{provider}/{model}"))
        .collect()
}

fn scope_name(scope: CostScope) -> &'static str {
    match scope {
        CostScope::Free => "free",
        CostScope::FreeAndSubscription => "free_and_subscription",
        CostScope::All => "all",
    }
}

/// In-process fake backend: records only "provider/model@ok|status" labels,
/// never a raw response body.
struct MixBackend {
    provider: &'static str,
    status: u16,
    attempts: Arc<Mutex<Vec<String>>>,
}

impl MixBackend {
    fn new(provider: &'static str, status: u16, attempts: Arc<Mutex<Vec<String>>>) -> Self {
        Self {
            provider,
            status,
            attempts,
        }
    }

    fn record(&self, model: &str) {
        let outcome = if self.status == 0 {
            "ok".to_string()
        } else {
            self.status.to_string()
        };
        self.attempts
            .lock()
            .unwrap()
            .push(format!("{}/{}@{}", self.provider, model, outcome));
    }
}

#[async_trait]
impl ChatBackend for MixBackend {
    fn name(&self) -> &'static str {
        self.provider
    }

    async fn complete(
        &self,
        request: ChatCompletionRequest,
    ) -> Result<ChatCompletionResponse, GatewayError> {
        self.record(&request.model);
        if self.status != 0 {
            return Err(GatewayError::Upstream(format!(
                "upstream status {}: synthetic refusal",
                self.status
            )));
        }
        Ok(ChatCompletionResponse {
            id: "synthetic-mix".to_string(),
            object: "chat.completion",
            created: 0,
            model: request.model,
            choices: vec![ChatChoice {
                index: 0,
                message: ChatMessage::assistant_text("synthetic-ok".to_string()),
                finish_reason: "stop".to_string(),
            }],
            usage: Usage::default(),
            raw: None,
        })
    }

    fn stream(&self, request: ChatCompletionRequest) -> ChunkStream {
        self.record(&request.model);
        let item = if self.status != 0 {
            Err(GatewayError::Upstream(format!(
                "upstream status {}: synthetic refusal",
                self.status
            )))
        } else {
            Ok(StreamChunk {
                content: Some(format!("synthetic-stream:{}", self.provider)),
                finish_reason: Some("stop".to_string()),
                ..Default::default()
            })
        };
        Box::pin(futures::stream::iter(vec![item]))
    }
}

fn seed_intelligence(db: &Db, registry: &ProviderRegistry) {
    let guard = db.connection();
    let mut insert = guard
        .prepare(
            "INSERT INTO model_intelligence \
             (provider, model_id, dimension, score, as_of, source, source_url) \
             VALUES (?1, ?2, ?3, ?4, date('now'), 'synthetic-fixture', ?5)",
        )
        .unwrap();
    let rows = [
        ("opencode-free", 55.0_f64, 30.0_f64),
        ("codex", 30.0_f64, 30.0_f64),
        ("heterion-local", 55.0_f64, 30.0_f64),
    ];
    let mut index = 0usize;
    for (provider, coding, general) in rows {
        let entry = registry.get(provider).expect("registry provider");
        for model in &entry.models {
            for (dimension, score) in [("coding", coding), ("general", general)] {
                index += 1;
                let url = format!("https://example.test/synthetic/{index}");
                insert
                    .execute((provider, model.id.as_str(), dimension, score, url.as_str()))
                    .unwrap();
            }
        }
    }
}

fn build_router(
    codex_status: u16,
    intelligence: bool,
    scope: CostScope,
    rotation: bool,
) -> (RoutingBackend, Arc<Mutex<Vec<String>>>) {
    let db = Arc::new(Db::open_in_memory().unwrap());
    db.migrate().unwrap();
    let registry = ProviderRegistry::load();
    seed_intelligence(&db, &registry);
    let attempts = Arc::new(Mutex::new(Vec::new()));
    let mut backends: HashMap<String, Arc<dyn ChatBackend>> = HashMap::new();
    for provider in [
        "codex",
        "opencode-free",
        "heterion-local",
        "gemini",
        "agentrouter",
        "mistral",
    ] {
        let status = if provider == "codex" { codex_status } else { 0 };
        backends.insert(
            provider.to_string(),
            Arc::new(MixBackend::new(provider, status, Arc::clone(&attempts))),
        );
    }
    let mut router = RoutingBackend::new(backends, Router::new(vec![], vec![]))
        .with_combo_source(Arc::clone(&db), Arc::new(registry))
        .with_free_gate(crate::free_routes::FreeGate::configured().at(1_790_000_000))
        .with_intelligence_routing(intelligence)
        .with_rotation(rotation);
    router.intelligence_routing.cost_scope = scope;
    router.attach_intelligence(Arc::new(crate::intelligence::IntelligenceStore::load(&db)));
    (router, attempts)
}

fn mix_request(class: &str, tools: bool) -> (ChatCompletionRequest, String) {
    let mut request = ChatCompletionRequest {
        model: "heterion-router/auto".to_string(),
        messages: vec![ChatMessage::plain(
            "user".to_string(),
            "synthetic mix task".to_string(),
        )],
        tools: tools.then(|| {
            json!([{
                "type": "function",
                "function": {
                    "name": "read_file",
                    "description": "synthetic tool",
                    "parameters": {
                        "type": "object",
                        "properties": { "path": { "type": "string" } },
                        "required": ["path"]
                    }
                }
            }])
        }),
        ..Default::default()
    };
    request
        .extra
        .insert(task_class::TASK_CLASS_FIELD.to_string(), json!(class));
    let token = crate::backend::stamp_attribution(&mut request);
    (request, token)
}

#[test]
fn resolve_auto_class_suffix_obeys_thresholds_and_client_hints() {
    let (router, _) = build_router(0, true, CostScope::Free, false);
    let db = router.db.as_ref().unwrap();
    db.connection().execute_batch("UPDATE model_intelligence SET score = NULL; UPDATE model_intelligence SET score = CASE WHEN model_id = 'beam-free' AND dimension = 'general' THEN 25 WHEN model_id = 'beam-free' AND dimension = 'coding' THEN 24 WHEN model_id = 'big-pickle' AND dimension = 'general' THEN 24 WHEN model_id = 'big-pickle' AND dimension = 'coding' THEN 25 ELSE NULL END WHERE provider = 'opencode-free'").unwrap();
    router.attach_intelligence(Arc::new(crate::intelligence::IntelligenceStore::load(db)));
    let (mut req, _) = mix_request("general", false);
    req.extra.remove(task_class::TASK_CLASS_FIELD);
    let pick = |router: &RoutingBackend, req: &ChatCompletionRequest| {
        router
            .resolve(&req.model, req)
            .unwrap()
            .steps
            .into_iter()
            .map(|(_, m)| m)
            .collect::<Vec<_>>()
    };
    for (model, expected) in [
        ("auto/general", "beam-free"),
        ("auto/edit", "big-pickle"),
        ("heterion-router/auto/edit", "big-pickle"),
    ] {
        req.model = model.into();
        assert_eq!(pick(&router, &req), [expected], "{model}");
    }
    req.model = "auto/edit".into();
    req.metadata = Some(json!({"task_class":"general"}));
    task_class::stamp_task_class(&mut req, &Default::default());
    assert_eq!(pick(&router, &req), ["beam-free"]);
    req.model = "auto/general".into();
    req.metadata = Some(json!({"task_class":"general"}));
    let mut headers = axum::http::HeaderMap::new();
    headers.insert(task_class::TASK_CLASS_HEADER, "edit".parse().unwrap());
    task_class::stamp_task_class(&mut req, &headers);
    assert_eq!(pick(&router, &req), ["big-pickle"]);
    headers.insert(task_class::TASK_CLASS_HEADER, "invalid".parse().unwrap());
    req.metadata = Some(json!({"task_class":"edit"}));
    req.model = "auto/edit".into();
    task_class::stamp_task_class(&mut req, &headers);
    assert_eq!(pick(&router, &req), ["beam-free"]);
    let evidence = Arc::new(AutoSelectionEvidence {
        policies: Default::default(),
        variants: |_, _, _| None,
        profiles: Default::default(),
    });
    for mode in [
        AutoSelectionMode::Shadow(Arc::clone(&evidence)),
        AutoSelectionMode::Apply(Arc::clone(&evidence)),
    ] {
        let router = router.clone().with_auto_selection(mode);
        assert_eq!(pick(&router, &req), ["beam-free"]);
        req.extra.remove(task_class::TASK_CLASS_FIELD);
        assert_eq!(pick(&router, &req), ["big-pickle"]);
        req.extra
            .insert(task_class::TASK_CLASS_FIELD.into(), json!("general"));
    }
}

#[test]
fn general_plan_requires_fresh_general_and_escalates_by_band() {
    let (router, _) = build_router(0, true, CostScope::FreeAndSubscription, false);
    let db = router.db.as_ref().unwrap();
    db.connection().execute_batch("UPDATE model_intelligence SET score = CASE model_id WHEN 'beam-free' THEN 25 WHEN 'big-pickle' THEN 60 WHEN 'deepseek-v4.1-flash-free' THEN 24 ELSE NULL END WHERE provider = 'opencode-free' AND dimension = 'general'; UPDATE model_intelligence SET as_of = '2000-01-01' WHERE provider = 'opencode-free' AND model_id = 'flint-40b-free' AND dimension = 'general';").unwrap();
    router.attach_intelligence(Arc::new(crate::intelligence::IntelligenceStore::load(db)));
    let (request, _) = mix_request("general", false);
    let rows = router.auto_plan_debug(&request);
    let get = |model: &str| {
        rows.iter()
            .find(|r| r.provider == "opencode-free" && r.model == model)
            .unwrap()
    };
    assert_eq!(
        get("deepseek-v4.1-flash-free").excluded,
        "below_intelligence_minimum"
    );
    assert_eq!(get("flint-40b-free").excluded, "stale_intelligence");
    assert_eq!(get("hy4-flash-free").excluded, "unknown_intelligence");
    assert_eq!(
        get("beam-free").intelligence.as_ref().unwrap().band,
        Some(3)
    );
    assert_eq!(
        get("big-pickle").intelligence.as_ref().unwrap().band,
        Some(6)
    );
    let promoted = RoutingBackend::escalate_rows(rows.clone(), 1);
    assert_eq!(promoted[0].model, "big-pickle");
    assert!(
        promoted
            .iter()
            .any(|r| r.model == "beam-free" && r.excluded.is_empty())
    );
    db.connection()
        .execute_batch("UPDATE model_intelligence SET score = NULL WHERE dimension = 'general'")
        .unwrap();
    router.attach_intelligence(Arc::new(crate::intelligence::IntelligenceStore::load(db)));
    assert!(router.auto_plan(&request).steps.is_empty());
}

/// RED for the unjustified dominance defect: with intelligence routing on,
/// scope free_and_subscription and the general class, the plan must still order
/// free routes before subscription routes (ADR-038 1.1) and serve the free
/// alternative without one Codex model/attempt consuming the plan head.
#[tokio::test]
async fn general_intelligence_keeps_free_first_and_codex_exhaustion_serves_free() {
    let (router, attempts) = build_router(0, true, CostScope::FreeAndSubscription, false);
    let (request, token) = mix_request("general", false);
    let plan = router.auto_plan(&request);
    let response = router.complete(request).await.unwrap();
    let recorded = attempts.lock().unwrap().clone();
    println!(
        "[mix] class=general intel=on scope=free_and_subscription codex=healthy top10={:?} attempts={:?}",
        top10(&plan),
        recorded
    );
    assert_eq!(
        top10(&plan),
        free_top10(),
        "ADR-038: free routes must precede subscription routes in intelligence mode"
    );
    assert_eq!(recorded, vec!["opencode-free/beam-free@ok".to_string()]);
    assert_eq!(response.model, "beam-free");
    assert_eq!(
        router.attribution(&token).provider.as_deref(),
        Some("opencode-free")
    );

    let (router, attempts) = build_router(429, true, CostScope::FreeAndSubscription, false);
    let (request, token) = mix_request("general", false);
    let plan = router.auto_plan(&request);
    let response = router.complete(request).await.unwrap();
    let recorded = attempts.lock().unwrap().clone();
    println!(
        "[mix] class=general intel=on scope=free_and_subscription codex=429 top10={:?} attempts={:?}",
        top10(&plan),
        recorded
    );
    assert_eq!(top10(&plan), free_top10());
    assert_eq!(recorded, vec!["opencode-free/beam-free@ok".to_string()]);
    assert_eq!(response.model, "beam-free");
    assert_eq!(
        router.attribution(&token).provider.as_deref(),
        Some("opencode-free")
    );
}

/// RED for the attempt-starvation defect: the edit class gives codex a higher
/// band (deserved rank), but an outward 429 means the whole Codex account pool
/// is exhausted (ADR-037), so the router must move to the equivalent free
/// alternative instead of spending the attempt budget on 23 Codex siblings.
#[tokio::test]
async fn codex_ranked_by_band_is_deserved_and_exhaustion_reaches_the_free_alternative() {
    let (router, attempts) = build_router(429, true, CostScope::FreeAndSubscription, false);
    let (request, token) = mix_request("edit", true);
    let plan = router.auto_plan(&request);
    let response = router.complete(request).await.unwrap();
    let recorded = attempts.lock().unwrap().clone();
    println!(
        "[mix] class=edit intel=on scope=free_and_subscription codex=429 top10={:?} attempts={:?}",
        top10(&plan),
        recorded
    );
    assert_eq!(
        top10(&plan),
        codex_frontier_top10(),
        "codex band 4 before free band 6 is the deserved intelligence rank"
    );
    assert_eq!(
        plan.steps.last().cloned(),
        Some(("heterion-local".to_string(), "default".to_string())),
        "the local reserve keeps the last slot"
    );
    assert_eq!(response.model, "beam-free");
    assert_eq!(
        recorded,
        vec![
            "codex/gpt-5.6-luna@429".to_string(),
            "opencode-free/beam-free@ok".to_string()
        ]
    );
    assert_eq!(
        router.attribution(&token).provider.as_deref(),
        Some("opencode-free")
    );
    // 429 stays model-scoped in state and does not penalise quality.
    assert!(
        router
            .cooldowns()
            .is_in_cooldown("codex", Some("gpt-5.6-luna"))
    );
    assert!(
        !router
            .cooldowns()
            .is_in_cooldown("codex", Some("gpt-6.3-astra"))
    );
    assert!(!router.quality_tracker().is_in_probation("gpt-5.6-luna"));
    assert_eq!(router.quality_tracker().get_score("gpt-5.6-luna"), 1.0);
}

#[tokio::test]
async fn codex_exhaustion_skips_siblings_in_streaming_too() {
    let (router, attempts) = build_router(429, true, CostScope::FreeAndSubscription, false);
    let (mut request, token) = mix_request("edit", true);
    request.stream = true;
    let chunks: Vec<_> = router.stream(request).collect().await;
    let content: String = chunks
        .iter()
        .filter_map(|item| item.as_ref().ok())
        .filter_map(|chunk| chunk.content.clone())
        .collect();
    let recorded = attempts.lock().unwrap().clone();
    println!(
        "[mix] class=edit intel=on scope=free_and_subscription codex=429 stream=true attempts={:?}",
        recorded
    );
    assert_eq!(content, "synthetic-stream:opencode-free");
    assert_eq!(
        recorded,
        vec![
            "codex/gpt-5.6-luna@429".to_string(),
            "opencode-free/beam-free@ok".to_string()
        ]
    );
    assert_eq!(
        router.attribution(&token).provider.as_deref(),
        Some("opencode-free")
    );
}

/// Sticky respects the (reserve, band, cost_class) group and rebinds only the
/// candidate that actually answered; rotation off ignores sticky.
#[tokio::test]
async fn sticky_stays_inside_its_cost_group_and_rebinds_only_when_rotation_is_on() {
    let (router, attempts) = build_router(0, true, CostScope::FreeAndSubscription, true);
    let sticky = Arc::new(crate::sticky::StickyStore::new(vec![1], 16, 3600));
    sticky.bind(
        "anonymous",
        "mix-session",
        "opencode-free",
        "tidepool-alpha-free",
    );
    let router = router.with_sticky(Arc::clone(&sticky));
    let (mut request, _) = mix_request("io", true);
    request.extra.insert(
        crate::sticky::STICKY_SESSION_FIELD.to_string(),
        json!("mix-session"),
    );
    let plan = router.auto_plan(&request);
    println!(
        "[mix] sticky=free-group class=io intel=on scope=free_and_subscription top_first={:?}",
        plan.steps.first()
    );
    assert_eq!(
        plan.steps.first().cloned(),
        Some((
            "opencode-free".to_string(),
            "tidepool-alpha-free".to_string()
        ))
    );
    assert!(plan.sticky.is_some());
    let response = router.complete(request.clone()).await.unwrap();
    assert_eq!(response.model, "tidepool-alpha-free");
    assert_eq!(
        attempts.lock().unwrap().clone(),
        vec!["opencode-free/tidepool-alpha-free@ok".to_string()]
    );
    assert_eq!(
        sticky
            .ticket(&request, "anonymous", crate::sticky::unix_now())
            .unwrap()
            .bound,
        Some((
            "opencode-free".to_string(),
            "tidepool-alpha-free".to_string()
        ))
    );

    let sticky_codex = Arc::new(crate::sticky::StickyStore::new(vec![1], 16, 3600));
    sticky_codex.bind("anonymous", "mix-codex-session", "codex", "gpt-6.3-astra");
    let (router_codex, attempts_codex) =
        build_router(0, true, CostScope::FreeAndSubscription, true);
    let router_codex = router_codex.with_sticky(Arc::clone(&sticky_codex));
    let (mut request_codex, _) = mix_request("io", true);
    request_codex.extra.insert(
        crate::sticky::STICKY_SESSION_FIELD.to_string(),
        json!("mix-codex-session"),
    );
    let plan_codex = router_codex.auto_plan(&request_codex);
    println!(
        "[mix] sticky=subscription-group class=io top_first={:?} group_first={:?}",
        plan_codex.steps.first(),
        plan_codex.steps.get(12)
    );
    assert!(
        plan_codex
            .steps
            .iter()
            .take(12)
            .all(|(provider, _)| provider == "opencode-free")
    );
    assert_eq!(
        plan_codex.steps.get(12).cloned(),
        Some(("codex".to_string(), "gpt-6.3-astra".to_string()))
    );
    let response = router_codex.complete(request_codex.clone()).await.unwrap();
    assert_eq!(response.model, "beam-free");
    assert_eq!(
        attempts_codex.lock().unwrap().clone(),
        vec!["opencode-free/beam-free@ok".to_string()]
    );
    assert_eq!(
        sticky_codex
            .ticket(&request_codex, "anonymous", crate::sticky::unix_now())
            .unwrap()
            .bound,
        Some(("opencode-free".to_string(), "beam-free".to_string()))
    );

    let sticky_off = Arc::new(crate::sticky::StickyStore::new(vec![1], 16, 3600));
    sticky_off.bind(
        "anonymous",
        "mix-off-session",
        "opencode-free",
        "tidepool-alpha-free",
    );
    let (router_off, _) = build_router(0, true, CostScope::FreeAndSubscription, false);
    let router_off = router_off.with_sticky(Arc::clone(&sticky_off));
    let (mut request_off, _) = mix_request("io", true);
    request_off.extra.insert(
        crate::sticky::STICKY_SESSION_FIELD.to_string(),
        json!("mix-off-session"),
    );
    let plan_off = router_off.auto_plan(&request_off);
    println!(
        "[mix] sticky=rotation-off class=io top_first={:?}",
        plan_off.steps.first()
    );
    assert_eq!(
        plan_off.steps.first().cloned(),
        Some(("opencode-free".to_string(), "beam-free".to_string()))
    );
    assert!(plan_off.sticky.is_none());
    let response = router_off.complete(request_off.clone()).await.unwrap();
    assert_eq!(response.model, "beam-free");
    assert_eq!(
        sticky_off
            .ticket(&request_off, "anonymous", crate::sticky::unix_now())
            .unwrap()
            .bound,
        Some((
            "opencode-free".to_string(),
            "tidepool-alpha-free".to_string()
        )),
        "rotation-off plan carries no sticky ticket, so nothing is rebound"
    );
}

/// Cooldown is model-scoped and quality demotion/probation are visible in the
/// rank and in dispatch without touching Codex until the free group is spent.
#[tokio::test]
async fn cooldown_and_quality_demote_within_the_free_group_without_touching_codex() {
    let (router, attempts) = build_router(0, true, CostScope::FreeAndSubscription, false);
    router.cooldowns().record_429(
        "opencode-free",
        Some("beam-free"),
        Some(Duration::from_secs(30)),
    );
    let (request, _) = mix_request("io", true);
    let plan = router.auto_plan(&request);
    let debug = router.auto_plan_debug(&request);
    println!(
        "[mix] cooldown=beam-free class=io top_first={:?}",
        plan.steps.first()
    );
    assert_eq!(
        plan.steps.first().cloned(),
        Some(("opencode-free".to_string(), "big-pickle".to_string()))
    );
    assert!(
        debug
            .iter()
            .any(|row| row.model == "beam-free" && row.excluded == "cooldown")
    );
    assert!(
        !router
            .cooldowns()
            .is_in_cooldown("opencode-free", Some("big-pickle"))
    );
    let response = router.complete(request).await.unwrap();
    assert_eq!(response.model, "big-pickle");
    assert_eq!(
        attempts.lock().unwrap().clone(),
        vec!["opencode-free/big-pickle@ok".to_string()]
    );

    let (router, attempts) = build_router(0, true, CostScope::FreeAndSubscription, false);
    router.quality_tracker().record_failure("beam-free");
    let (request, _) = mix_request("io", true);
    let plan = router.auto_plan(&request);
    let debug = router.auto_plan_debug(&request);
    let beam = debug.iter().find(|row| row.model == "beam-free").unwrap();
    println!(
        "[mix] quality=penalty class=io beam_effective={} top_first={:?}",
        beam.effective,
        plan.steps.first()
    );
    assert_eq!(
        plan.steps.first().cloned(),
        Some(("opencode-free".to_string(), "big-pickle".to_string()))
    );
    assert!((beam.effective - 35.0).abs() < 1e-6);
    assert!(!router.quality_tracker().is_in_probation("beam-free"));
    let response = router.complete(request).await.unwrap();
    assert_eq!(response.model, "big-pickle");
    assert_eq!(
        attempts.lock().unwrap().clone(),
        vec!["opencode-free/big-pickle@ok".to_string()]
    );

    let (router, attempts) = build_router(0, true, CostScope::FreeAndSubscription, false);
    router.quality_tracker().record_failure("beam-free");
    router.quality_tracker().record_failure("beam-free");
    for model in FREE_SORTED.iter().filter(|model| **model != "beam-free") {
        router
            .cooldowns()
            .record_429("opencode-free", Some(*model), Some(Duration::from_secs(30)));
    }
    let (request, _) = mix_request("io", true);
    let plan = router.auto_plan(&request);
    let debug = router.auto_plan_debug(&request);
    let beam = debug.iter().find(|row| row.model == "beam-free").unwrap();
    println!(
        "[mix] quality=probation class=io beam_effective={} top_first={:?}",
        beam.effective,
        plan.steps.first()
    );
    assert!(router.quality_tracker().is_in_probation("beam-free"));
    assert!((beam.effective - 10.0).abs() < 1e-6);
    assert_eq!(
        plan.steps.first().cloned(),
        Some(("opencode-free".to_string(), "beam-free".to_string()))
    );
    let response = router.complete(request).await.unwrap();
    assert_eq!(
        response.model, "gpt-5.6-luna",
        "probation is skipped in dispatch, so the next admitted candidate serves"
    );
    assert_eq!(
        attempts.lock().unwrap().clone(),
        vec!["codex/gpt-5.6-luna@ok".to_string()]
    );
}

/// The full mixed matrix: general/edit/io × intelligence off/on ×
/// free/free_and_subscription. Top-10 and the real attempt sequence are fixed.
#[tokio::test]
async fn mixed_matrix_pins_top_ten_and_real_attempts() {
    let classes = [("general", false), ("edit", true), ("io", true)];
    for (class, tools) in classes {
        for intelligence in [false, true] {
            for scope in [CostScope::Free, CostScope::FreeAndSubscription] {
                let (router, attempts) = build_router(0, intelligence, scope, false);
                let (request, token) = mix_request(class, tools);
                let plan = router.auto_plan(&request);
                let debug = router.auto_plan_debug(&request);
                let expected = expected_top10(class, intelligence, scope);
                let response = router.complete(request).await.unwrap();
                let recorded = attempts.lock().unwrap().clone();
                println!(
                    "[mix] class={} tools={} intel={} scope={} top10={:?} attempts={:?}",
                    class,
                    tools,
                    if intelligence { "on" } else { "off" },
                    scope_name(scope),
                    top10(&plan),
                    recorded
                );

                assert_eq!(
                    top10(&plan),
                    expected,
                    "class={class} intel={intelligence} scope={}",
                    scope_name(scope)
                );
                let admitted: Vec<String> = debug
                    .iter()
                    .filter(|row| row.excluded.is_empty())
                    .map(|row| format!("{}/{}", row.provider, row.model))
                    .collect();
                let steps: Vec<String> = plan
                    .steps
                    .iter()
                    .map(|(provider, model)| format!("{provider}/{model}"))
                    .collect();
                assert_eq!(
                    admitted,
                    steps,
                    "debug and plan must agree: class={class} intel={intelligence} scope={}",
                    scope_name(scope)
                );
                assert_eq!(
                    plan.steps.last().cloned(),
                    Some(("heterion-local".to_string(), "default".to_string())),
                    "the local reserve stays last"
                );

                for excluded_provider in ["gemini", "agentrouter", "mistral"] {
                    assert!(
                        debug
                            .iter()
                            .filter(|row| row.provider == excluded_provider)
                            .all(|row| row.excluded == "no_free_evidence"),
                        "{excluded_provider} must be refused by the free gate"
                    );
                }
                let codex_row = debug.iter().find(|row| row.provider == "codex").unwrap();
                if !intelligence {
                    assert_eq!(codex_row.excluded, "no_free_evidence");
                    assert!(codex_row.intelligence.is_none());
                } else if scope == CostScope::Free {
                    assert_eq!(codex_row.excluded, "outside_auto_cost_scope");
                    assert_eq!(
                        codex_row.intelligence.as_ref().unwrap().cost_class,
                        CostClass::Subscription
                    );
                } else {
                    assert!(debug.iter().all(|row| row.provider != "codex"
                        || (row.excluded.is_empty()
                            && row.intelligence.as_ref().is_some_and(|detail| {
                                detail.cost_class == CostClass::Subscription
                                    && detail.cost_estimate.is_none()
                            }))));
                }
                let free_row = debug
                    .iter()
                    .find(|row| row.provider == "opencode-free" && row.excluded.is_empty())
                    .unwrap();
                if intelligence {
                    let detail = free_row.intelligence.as_ref().unwrap();
                    assert_eq!(detail.cost_class, CostClass::Free);
                    assert_eq!(detail.cost_estimate, Some(0.0));
                } else {
                    assert!(free_row.intelligence.is_none());
                }
                for row in debug.iter().filter(|row| row.excluded.is_empty()) {
                    if let Some(detail) = &row.intelligence {
                        assert_ne!(detail.cost_class, CostClass::Unknown);
                        assert_ne!(detail.cost_class, CostClass::Metered);
                    }
                }

                let expected_attempt = format!("{}@ok", expected[0]);
                assert_eq!(recorded, vec![expected_attempt]);
                let (expected_provider, expected_model) = expected[0].split_once('/').unwrap();
                assert_eq!(response.model, expected_model);
                assert_eq!(
                    router.attribution(&token).provider.as_deref(),
                    Some(expected_provider)
                );
            }
        }
    }
}

/// Default rotation with a fixed client seed is deterministic too: Assessed
/// General ranks by measured evidence, so the head is the evidence winner
/// (ties fall to id order) and the seed no longer shuffles the free peers;
/// Codex is still never promoted above free.
#[tokio::test]
async fn general_plan_under_default_rotation_and_fixed_seed_pins_the_free_head() {
    let (router, attempts) = build_router(0, true, CostScope::FreeAndSubscription, true);
    let (mut request, _) = mix_request("general", false);
    request.seed = Some(42);
    let plan = router.auto_plan(&request);
    let response = router.complete(request).await.unwrap();
    let recorded = attempts.lock().unwrap().clone();
    println!(
        "[mix] class=general intel=on scope=free_and_subscription rotation=on seed=42 top10={:?} attempts={:?}",
        top10(&plan),
        recorded
    );
    // Evidence ranking is seed-independent: tied synthetic scores fall to id
    // order, so the head is beam-free, not the spread-swapped big-pickle.
    assert_eq!(top10(&plan), free_top10());
    assert_eq!(recorded, vec!["opencode-free/beam-free@ok".to_string()]);
    assert_eq!(response.model, "beam-free");
}

/// Direct provider/model calls keep their frozen contract: no Auto scope,
/// free-gate or cooldown substitution, and no failover to another provider.
#[tokio::test]
async fn direct_provider_model_is_never_substituted() {
    let (router, attempts) = build_router(429, true, CostScope::Free, false);
    let (mut request, _) = mix_request("general", false);
    request.model = "codex/gpt-6.3-astra".to_string();
    let resolved = router.resolve("codex/gpt-6.3-astra", &request).unwrap();
    assert_eq!(
        resolved.steps,
        vec![("codex".to_string(), "gpt-6.3-astra".to_string())]
    );
    assert!(resolved.combo_name.is_none());
    let first = router.complete(request.clone()).await.unwrap_err();
    let second = router.complete(request).await.unwrap_err();
    let recorded = attempts.lock().unwrap().clone();
    println!(
        "[mix] direct=codex/gpt-6.3-astra intel=on scope=free codex=429 attempts={:?}",
        recorded
    );
    assert!(matches!(first, GatewayError::Upstream(_)));
    assert!(matches!(second, GatewayError::Upstream(_)));
    assert_eq!(
        recorded,
        vec![
            "codex/gpt-6.3-astra@429".to_string(),
            "codex/gpt-6.3-astra@429".to_string()
        ]
    );

    let (router, attempts) = build_router(0, true, CostScope::Free, false);
    let (mut request, token) = mix_request("general", false);
    request.model = "codex/gpt-6.3-astra".to_string();
    let response = router.complete(request).await.unwrap();
    assert_eq!(response.model, "gpt-6.3-astra");
    assert_eq!(
        attempts.lock().unwrap().clone(),
        vec!["codex/gpt-6.3-astra@ok".to_string()]
    );
    assert_eq!(
        router.attribution(&token).provider.as_deref(),
        Some("codex")
    );
}

#[test]
fn equal_provider_weight_survives_a_hundred_to_one_catalogue() {
    let (router, _) = build_router(0, true, CostScope::FreeAndSubscription, true);
    let (mut request, _) = mix_request("general", false);
    let template = router
        .auto_plan_debug(&request)
        .into_iter()
        .find(|row| row.excluded.is_empty())
        .unwrap();
    let rows: Vec<_> = (0..101)
        .map(|i| Scored {
            item: PlanCandidate {
                provider: if i == 0 { "small" } else { "large" }.into(),
                model: format!("fixture-{i}"),
                ..template.clone()
            },
            effective: 50.0,
            base_priority: 50.0,
            tier: ModelTier::FastExecution,
            cooling: false,
        })
        .collect();
    let peers: Vec<_> = rows
        .iter()
        .enumerate()
        .map(|(i, row)| Scored {
            item: i,
            effective: row.effective,
            base_priority: row.base_priority,
            tier: row.tier,
            cooling: false,
        })
        .collect();
    let mut small = 0;
    for seed in 0..4096 {
        request.seed = Some(seed);
        let order = router.spread_head(peers.clone(), &request, &rows, |_| CostClass::Free);
        small += usize::from(order[0].item == 0);
    }
    println!("single-model provider won {small}/4096 draws");
    assert!(
        (1900..=2196).contains(&small),
        "biased provider selection: {small}/4096"
    );
}
