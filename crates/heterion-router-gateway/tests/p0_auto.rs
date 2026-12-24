//! FULL P0.3: three independent runs of each contract, no sockets or live state.
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use async_trait::async_trait;
use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use heterion_router_core::{
    ChatChoice, ChatCompletionRequest as Chat, ChatCompletionResponse, ChatMessage, GatewayError,
    StreamChunk,
};
use heterion_router_db::{Db, repos::ModelCapabilityRow};
use heterion_router_gateway::{
    AppState, LoopMode,
    auto_intelligence::{B1Policy, B1Reason, BinaryEvidence, ProfileKey, SkillWeight, VariantKey},
    backend::{
        ATTRIBUTION_TOKEN, Attribution, ChatBackend, ChunkStream, FailedAttempt, stamp_attribution,
    },
    build_router_with_state,
    capabilities::CapabilityStore,
    catalog::CatalogState,
    context_pruner::fast_estimate_tokens,
    free_routes::{ConnectionScope, FreeEvidence, FreeGate, ModelScope},
    routing::{AutoSelectionEvidence, AutoSelectionMode as Mode, RoutingBackend},
    sticky::{IDLE_SECS, STICKY_SESSION_FIELD, STICKY_TENANT_FIELD, StickyStore, unix_now},
    task_class::{ClassSource, TaskClass},
};
use heterion_router_providers::ProviderRegistry;
use heterion_router_routing::Router;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

const A: (&str, &str) = ("p0-alpha", "alpha");
const B: (&str, &str) = ("p0-beta", "beta");
const LOCAL: (&str, &str) = ("heterion-local", "default");
const SIBLING: (&str, &str) = (A.0, "sibling");
const AUTO: &str = "heterion-router/auto";
const WINDOW: u32 = 4096;
const RESERVE: u32 = 512;
const RETRY_SECS: u64 = 17;
const TASK_CLASS_FIELD: &str = "_heterion_router_task_class";
const PRIVATE: &str = "P0-private-upstream-canary";

#[derive(Clone, Copy)]
enum Reply {
    Text,
    Tool,
    RateLimit,
    BrokenStream,
}

#[derive(Debug)]
struct Call {
    provider: &'static str,
    id: String,
    request: Chat,
}

#[derive(Default)]
struct Ledger {
    calls: Vec<Call>,
    actions: Vec<String>,
    release_error: Option<tokio::sync::oneshot::Receiver<()>>,
}

struct Mock {
    provider: &'static str,
    replies: HashMap<&'static str, Reply>,
    ledger: Arc<Mutex<Ledger>>,
}

impl Mock {
    fn record(&self, request: Chat) -> (String, String) {
        let mut ledger = self.ledger.lock().unwrap();
        let id = format!("p0-dispatch-{}", ledger.calls.len() + 1);
        let model = request.model.clone();
        ledger.calls.push(Call {
            provider: self.provider,
            id: id.clone(),
            request,
        });
        (id, model)
    }
}

fn tool_call(id: &str) -> Value {
    json!({"id":id,"type":"function","function":{"name":"mock_write","arguments":r#"{"value":7}"#}})
}

#[async_trait]
impl ChatBackend for Mock {
    fn name(&self) -> &'static str {
        self.provider
    }

    async fn complete(&self, request: Chat) -> Result<ChatCompletionResponse, GatewayError> {
        let continuation = request.messages.last().is_some_and(|m| m.role == "tool");
        let (id, model) = self.record(request);
        let (message, finish_reason) = match self.replies[model.as_str()] {
            Reply::Tool if continuation => {
                (ChatMessage::assistant_text("fixture recorded"), "stop")
            }
            Reply::Text => (ChatMessage::assistant_text("fixture answer"), "stop"),
            Reply::Tool => {
                let mut message = ChatMessage::assistant_text(String::new());
                message.content = None;
                message.tool_calls = Some(json!([tool_call(&id)]));
                (message, "tool_calls")
            }
            Reply::RateLimit => {
                return Err(GatewayError::Upstream(format!(
                    "upstream status 429: retry-after: {RETRY_SECS}s {PRIVATE}"
                )));
            }
            Reply::BrokenStream => panic!("expected a streaming dispatch"),
        };
        Ok(ChatCompletionResponse {
            id,
            model,
            object: "chat.completion",
            created: 1,
            usage: Default::default(),
            raw: None,
            choices: vec![ChatChoice {
                index: 0,
                message,
                finish_reason: finish_reason.into(),
            }],
        })
    }

    fn stream(&self, request: Chat) -> ChunkStream {
        use futures::{StreamExt, stream};
        let (id, model) = self.record(request);
        if matches!(self.replies[model.as_str()], Reply::BrokenStream) {
            // Represent a provider-side action that already happened before an
            // error. The same action would be recorded again on any retry.
            let release = {
                let mut ledger = self.ledger.lock().unwrap();
                ledger.actions.push("stream-action".into());
                ledger.release_error.take()
            };
            let mut delta = tool_call(&id);
            delta["index"] = json!(0);
            let first = StreamChunk {
                tool_calls: Some(json!([delta])),
                ..Default::default()
            };
            let error = stream::once(async move {
                if let Some(release) = release {
                    release.await.unwrap();
                }
                Err(GatewayError::Upstream(format!(
                    r#"upstream status 400: {{"error":{{"code":"context_length_exceeded","message":"{PRIVATE}"}}}}"#
                )))
            });
            return stream::iter([Ok(first)]).chain(error).boxed();
        }
        stream::iter([
            Ok(StreamChunk::content("unexpected fallback")),
            Ok(StreamChunk::done("stop")),
        ])
        .boxed()
    }
}

#[derive(Clone, Copy)]
struct Route {
    key: (&'static str, &'static str),
    window: u32,
    tools: bool,
    vision: bool,
    reply: Reply,
}

fn route(key: (&'static str, &'static str)) -> Route {
    Route {
        key,
        window: WINDOW,
        tools: true,
        vision: false,
        reply: Reply::Text,
    }
}

struct Stand {
    router: RoutingBackend,
    db: Arc<Db>,
    ledger: Arc<Mutex<Ledger>>,
}

impl Stand {
    fn new(routes: &[Route], free: &[FreeEvidence]) -> Self {
        let ledger = Arc::new(Mutex::new(Ledger::default()));
        let db = Arc::new(Db::open_in_memory().unwrap());
        db.migrate().unwrap();
        let mut providers: HashMap<String, Arc<dyn ChatBackend>> = HashMap::new();
        let mut models: HashMap<String, Vec<String>> = HashMap::new();
        let mut caps = Vec::new();
        for r in routes {
            let (provider, model) = r.key;
            providers.entry(provider.into()).or_insert_with(|| {
                Arc::new(Mock {
                    provider,
                    ledger: ledger.clone(),
                    replies: routes
                        .iter()
                        .filter(|r| r.key.0 == provider)
                        .map(|r| (r.key.1, r.reply))
                        .collect(),
                })
            });
            models
                .entry(provider.into())
                .or_default()
                .push(model.into());
            caps.push(ModelCapabilityRow {
                provider: provider.into(),
                model_id: model.into(),
                tool_call: Some(r.tools),
                reasoning: Some(true),
                attachment: Some(r.vision),
                limit_context: Some(r.window.into()),
                limit_output: None,
                family: None,
                real_context: None,
                tier: None,
            });
            db.connection()
                .execute(
                    "INSERT INTO model_intelligence
                 (provider,model_id,dimension,score,as_of,source,source_url) VALUES
                 (?1,?2,'general',?3,date('now'),'p0','https://fixture.invalid')",
                    (provider, model, if r.key == SIBLING { 30 } else { 56 }),
                )
                .unwrap();
        }
        let catalog = Arc::new(CatalogState::new());
        catalog.publish(models);
        let gate = FreeGate::with_evidence(free.to_vec()).at(1217);
        let router = RoutingBackend::new(providers, Router::new(vec![], vec![]))
            .with_combo_source(db.clone(), Arc::new(ProviderRegistry::load()))
            .with_catalog_state(catalog)
            .with_capabilities(Arc::new(CapabilityStore::from_rows(&caps)))
            .with_free_gate(gate)
            .with_rotation(false)
            .with_vision_relay(false);
        AppState::with_db(Arc::new(router.clone()), db.clone())
            .with_router(Arc::new(router.clone()));
        Self { router, db, ledger }
    }

    fn trace(&self, expected: &[(&str, &str)]) {
        let ledger = self.ledger.lock().unwrap();
        let actual: Vec<_> = ledger
            .calls
            .iter()
            .map(|c| (c.provider, c.request.model.as_str()))
            .collect();
        assert_eq!(actual, expected);
        for (index, call) in ledger.calls.iter().enumerate() {
            assert_eq!(call.id, format!("p0-dispatch-{}", index + 1));
            for private in [
                ATTRIBUTION_TOKEN,
                STICKY_SESSION_FIELD,
                STICKY_TENANT_FIELD,
                TASK_CLASS_FIELD,
                "conversation_id",
            ] {
                assert!(
                    !call.request.extra.contains_key(private),
                    "leaked {private} to {}",
                    call.provider
                );
            }
        }
    }
}

const fn free(provider: &'static str, ids: &'static [&'static str]) -> FreeEvidence {
    FreeEvidence {
        provider,
        models: ModelScope::Only(ids),
        connections: ConnectionScope::FreePool,
        source: "synthetic no-charge proof",
        expires_unix: None,
    }
}

const FREE: &[FreeEvidence] = &[free(A.0, &[A.1, SIBLING.1]), free(B.0, &[B.1])];

fn variant(provider: &str, model: &str) -> Option<VariantKey<'static>> {
    let (provider, model) = [A, B]
        .into_iter()
        .find(|&(p, m)| (provider, model) == (p, m))?;
    Some(VariantKey {
        provider,
        model,
        version: "fixture-v1",
        effort: "default",
        context_band: "fixture",
        protocol: "chat",
    })
}

fn evidence(winner: (&str, &str), populated: bool) -> Arc<AutoSelectionEvidence> {
    let policy = B1Policy {
        weights: [(
            "general",
            SkillWeight {
                weight: 1.0,
                suite: "p0-io",
                source: "synthetic",
            },
        )]
        .into(),
        min_distinct_tasks: 3,
    };
    let profiles = [A, B]
        .into_iter()
        .filter(|_| populated)
        .map(|key| {
            (
                ProfileKey {
                    variant: variant(key.0, key.1).unwrap(),
                    category: "general",
                    suite: "p0-io",
                    source: "synthetic",
                },
                BinaryEvidence {
                    successes: if key == winner { 10 } else { 1 },
                    valid: 10,
                    distinct_tasks: 10,
                    stale: false,
                },
            )
        })
        .collect();
    Arc::new(AutoSelectionEvidence {
        policies: [(TaskClass::Io, policy)].into(),
        variants: |_, provider, model| variant(provider, model),
        profiles,
    })
}

fn apply(stand: &Stand, winner: (&str, &str)) -> RoutingBackend {
    stand
        .router
        .clone()
        .with_auto_selection(Mode::Apply(evidence(winner, true)))
}

fn chat(n: u8, text: &str) -> Chat {
    Chat {
        model: AUTO.into(),
        seed: Some(1217),
        messages: vec![ChatMessage::plain("user", format!("{text} ({n})"))],
        ..Default::default()
    }
}

fn tools() -> Value {
    json!([{"type":"function","function":{"name":"mock_write", "parameters":{
        "type":"object", "properties":{"value":{"type":"integer"}}, "required":["value"]
    }}}])
}

fn tool_request(n: u8) -> Chat {
    let mut req = chat(n, "Find the symbol Widget");
    req.tools = Some(tools());
    req
}

async fn served(
    router: &RoutingBackend,
    mut req: Chat,
    expected: (&str, &str),
    index: usize,
) -> (ChatCompletionResponse, Attribution, Vec<FailedAttempt>) {
    let token = stamp_attribution(&mut req);
    let out = router.complete(req).await.unwrap();
    assert_eq!(out.id, format!("p0-dispatch-{index}"));
    assert_eq!(out.model, expected.1);
    let attr = router.attribution(&token);
    assert_eq!(
        (attr.provider.as_deref(), attr.model.as_deref()),
        (Some(expected.0), Some(expected.1))
    );
    (out, attr, router.failed_attempts(&token))
}

fn exclusion(router: &RoutingBackend, req: &Chat, key: (&str, &str), reason: &str) {
    let rows = router.auto_plan_debug(req);
    let row = rows
        .iter()
        .find(|r| (r.provider.as_str(), r.model.as_str()) == key)
        .expect("excluded route must be present in diagnostics");
    assert_eq!(row.excluded, reason);
}

async fn direct_id(n: u8) {
    let s = Stand::new(&[route(A), route(B)], FREE);
    let r = apply(&s, B);
    let mut req = tool_request(n);
    req.model = format!("{}/{}", A.0, A.1);
    req.reasoning_effort = Some("high".into());
    for i in 1..=2 {
        let (out, attr, failed) = served(&r, req.clone(), A, i).await;
        assert_eq!(out.choices[0].message.text(), "fixture answer");
        assert_eq!(attr.combo_name, None);
        assert!(failed.is_empty());
    }
    s.trace(&[A, A]);
    let ledger = s.ledger.lock().unwrap();
    for call in &ledger.calls {
        assert_eq!(call.request.messages, req.messages);
        assert_eq!(call.request.reasoning_effort, req.reasoning_effort);
        assert_eq!(call.request.tools, req.tools);
    }
}

async fn provider_ban(n: u8) {
    const CHILD: &str = "P0_PROVIDER_BAN_CHILD";
    // RoutingBackend reads the production policy from env at construction.
    // Pass it only to this same test in a child, never mutate shared env.
    if std::env::var_os(CHILD).is_none() {
        let exact = format!("repeat_{n}::provider_ban");
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &exact, "--nocapture"])
            .env(CHILD, "1")
            .env("HETERION_ROUTER_AUTO_ALLOW_ALL_PROVIDERS", "true")
            .env("HETERION_ROUTER_AUTO_EXCLUDE_PROVIDERS", " P0-ALPHA ")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && stdout.contains("P0 deny checked"),
            "{stdout}
{}",
            String::from_utf8_lossy(&out.stderr)
        );
        return;
    }
    let s = Stand::new(&[route(A), route(B), route(SIBLING)], FREE);
    let r = apply(&s, A);
    let req = tool_request(n);
    for denied in [A, SIBLING] {
        exclusion(&r, &req, denied, "excluded_by_auto_policy");
    }
    served(&r, req.clone(), B, 1).await;
    s.trace(&[B]);
    let mut direct = req;
    direct.model = format!("{}/{}", A.0, A.1);
    served(&r, direct, A, 2).await; // Auto ban is not a broken/missing backend.
    s.trace(&[B, A]);
    println!("P0 deny checked");
}

async fn unknown_price(n: u8) {
    let free_beta = free(B.0, &[B.1]);
    let s = Stand::new(&[route(A), route(B)], &[free_beta]);
    let r = apply(&s, A);
    let req = tool_request(n);
    exclusion(&r, &req, A, "no_free_evidence");
    served(&r, req.clone(), B, 1).await;
    let r = r.with_free_gate(
        FreeGate::with_evidence(vec![FreeEvidence {
            expires_unix: Some(1217),
            ..free_beta
        }])
        .at(1217),
    );
    exclusion(&r, &req, B, "free_evidence_expired");
    let error = r.complete(req).await.unwrap_err();
    assert!(
        matches!(error, GatewayError::UnknownModel(ref model) if model.starts_with(AUTO)),
        "{error:?}"
    );
    s.trace(&[B]);
}

async fn native_tools(n: u8) {
    let s = Stand::new(
        &[
            Route {
                tools: false,
                ..route(A)
            },
            Route {
                reply: Reply::Tool,
                ..route(B)
            },
        ],
        FREE,
    );
    let r = apply(&s, A);
    let mut req = tool_request(n);
    // Giving the incapable model a B1 advantage must not make it dispatchable.
    exclusion(&r, &req, A, "no_tools");
    let (out, _, _) = served(&r, req.clone(), B, 1).await;
    assert_eq!(out.choices.len(), 1);
    assert_eq!(out.choices[0].finish_reason, "tool_calls");
    assert_eq!(
        out.choices[0].message.tool_calls,
        Some(json!([tool_call(&out.id)]))
    );
    // Only the accepted native call is executed, as an in-memory operation.
    let call_id = out.id.as_str();
    let args = out.choices[0].message.tool_calls.as_ref().unwrap()[0]["function"]["arguments"]
        .as_str()
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(args).unwrap(),
        json!({"value":7})
    );
    s.ledger.lock().unwrap().actions.push(call_id.into());
    req.messages.push(out.choices[0].message.clone());
    req.messages.push(
        serde_json::from_value(json!({
            "role":"tool", "tool_call_id":call_id, "content":"wrote fixture value 7"
        }))
        .unwrap(),
    );
    let (continuation, _, failed) = served(&r, req.clone(), B, 2).await;
    assert!(failed.is_empty());
    assert_eq!(continuation.choices[0].message.text(), "fixture recorded");
    assert!(continuation.choices[0].message.tool_calls.is_none());
    s.trace(&[B, B]);
    let ledger = s.ledger.lock().unwrap();
    assert_eq!(ledger.calls[0].request.tools, req.tools);
    assert_eq!(ledger.calls[0].request.messages, req.messages[..1]);
    assert_eq!(ledger.calls[1].request.messages, req.messages);
    assert_eq!(ledger.actions, [call_id]);
}

async fn vision(n: u8) {
    let s = Stand::new(
        &[
            route(A),
            Route {
                vision: true,
                ..route(B)
            },
        ],
        FREE,
    );
    let r = apply(&s, A);
    let mut req = chat(n, "Describe the picture");
    req.messages[0].content = Some(json!([
        {"type":"text","text":format!("image {n}")},
        {"type":"image_url","image_url":{"url":"data:image/png;base64,iVBORw0KGgo="}}
    ]));
    exclusion(&r, &req, A, "no_vision");
    served(&r, req.clone(), B, 1).await;
    s.trace(&[B]);
    assert_eq!(
        s.ledger.lock().unwrap().calls[0].request.messages,
        req.messages
    );
}

async fn size_with_schema(n: u8) {
    let s = Stand::new(&[route(A)], FREE);
    let r = apply(&s, A);
    let mut req = chat(n, &"x".repeat(9000));
    req.max_completion_tokens = Some(RESERVE);
    let mut tool = tools();
    tool[0]["function"]["description"] = json!("d".repeat(1000));
    req.tools = Some(tool);
    req.response_format = Some(
        json!({"type":"json_schema","json_schema":{"name":"fixture","strict":true,
            "schema":{"type":"object","properties":{"value":{"type":"integer","description":"s".repeat(4700)}},
            "required":["value"],"additionalProperties":false}
        }}),
    );
    let bytes_fit_without_reserve = fast_estimate_tokens(&req);
    assert!(bytes_fit_without_reserve <= WINDOW && bytes_fit_without_reserve + RESERVE > WINDOW);
    let error = r.complete(req.clone()).await.unwrap_err();
    assert!(
        matches!(error, GatewayError::InvalidRequest(ref detail)
        if detail.contains("context_budget_exceeded") && detail.contains("4096")),
        "{error:?}"
    );
    s.trace(&[]);
    let mut no_tools = req.clone();
    no_tools.tools = None;
    let mut no_format = req.clone();
    no_format.response_format = None;
    let mut small_reserve = req;
    small_reserve.max_completion_tokens = Some(16);
    let controls = [no_tools, no_format, small_reserve];
    for (i, control) in controls.iter().enumerate() {
        served(&r, control.clone(), A, i + 1).await;
    }
    s.trace(&[A, A, A]);
    for (call, control) in s.ledger.lock().unwrap().calls.iter().zip(controls) {
        assert_eq!(call.request.messages, control.messages);
        assert_eq!(call.request.tools, control.tools);
        assert_eq!(call.request.response_format, control.response_format);
        assert_eq!(
            call.request.max_completion_tokens,
            control.max_completion_tokens
        );
    }
}

async fn smaller_fallback(n: u8) {
    const BIG: u32 = 32_768;
    let s = Stand::new(
        &[
            Route {
                window: BIG,
                reply: Reply::RateLimit,
                ..route(A)
            },
            route(B),
        ],
        FREE,
    );
    let r = apply(&s, A);
    let mut req = tool_request(n);
    req.max_completion_tokens = Some(RESERVE);
    // An old completed group can shrink; the active group and its call ID
    // must arrive intact at the fallback, as must the fixed schemas.
    let mut history: Vec<ChatMessage> = serde_json::from_value(json!([
        {"role":"system","content":"Keep this constraint"},
        {"role":"user","content":"An older request"},
        {"role":"assistant","tool_calls":[tool_call("old-call")]},
        {"role":"tool","tool_call_id":"old-call","content":"large fixture row\n".repeat(800)},
        {"role":"assistant","content":"Old task complete"},
        {"role":"user","content":"Continue with sample data"},
        {"role":"assistant","tool_calls":[tool_call("active-call")]},
        {"role":"tool","tool_call_id":"active-call","content":"active result"},
        {"role":"user","content":"Keep short turn one"},
        {"role":"assistant","content":"Noted"},
        {"role":"user","content":"Keep short turn two"},
        {"role":"assistant","content":"Noted again"}
    ]))
    .unwrap();
    history.append(&mut req.messages);
    req.messages = history;
    req.response_format = Some(json!({"type":"json_object"}));
    let original = fast_estimate_tokens(&req);
    assert!(original + RESERVE > WINDOW && original + RESERVE <= BIG);
    let (_, attr, failed) = served(&r, req.clone(), B, 2).await;
    assert_429(&failed);
    s.trace(&[A, B]);
    let ledger = s.ledger.lock().unwrap();
    let wide = &ledger.calls[0].request;
    let tight = &ledger.calls[1].request;
    assert_eq!(wide.messages, req.messages);
    let actual = fast_estimate_tokens(tight);
    assert!(actual < original && actual + RESERVE <= WINDOW);
    assert!(attr.tokens_compressed.is_some_and(|tokens| tokens > 0));
    assert_eq!(tight.messages.first(), req.messages.first());
    assert!(
        tight
            .messages
            .windows(2)
            .any(|pair| pair == &req.messages[6..8])
    );
    assert_eq!(tight.messages.last(), req.messages.last());
    let old_call = tight
        .messages
        .iter()
        .any(|m| m.tool_calls == Some(json!([tool_call("old-call")])));
    let old_result = tight
        .messages
        .iter()
        .find(|m| m.tool_call_id.as_deref() == Some("old-call"));
    assert_eq!(
        old_call,
        old_result.is_some(),
        "do not split a completed tool group"
    );
    if let Some(result) = old_result {
        assert!(result.text().len() < req.messages[3].text().len());
    }
    for seen in [wide, tight] {
        assert_eq!(seen.tools, req.tools);
        assert_eq!(seen.response_format, req.response_format);
        assert_eq!(seen.max_completion_tokens, req.max_completion_tokens);
    }
    assert!(ledger.actions.is_empty());
}

async fn sse_after_first_byte(n: u8) {
    let s = Stand::new(
        &[
            Route {
                reply: Reply::BrokenStream,
                ..route(A)
            },
            route(B),
        ],
        FREE,
    );
    let (release, wait) = tokio::sync::oneshot::channel();
    s.ledger.lock().unwrap().release_error = Some(wait);
    let sticky = Arc::new(StickyStore::new(vec![121], 16, IDLE_SECS));
    let r = Arc::new(apply(&s, A).with_rotation(true).with_sticky(sticky.clone()));
    let app = build_router_with_state(
        AppState::with_db(r.clone(), s.db.clone())
            .with_router(r)
            .with_loop_mode(LoopMode::Off),
    );
    let req = tool_request(n);
    let response = app
        .oneshot(
            Request::post("/v1/chat/completions")
                .header("content-type", "application/json")
                .header("x-heterion-session", "p0-sse-private-session")
                .body(Body::from(
                    json!({"model":AUTO,"stream":true,"seed":1217,
            "messages":req.messages,"tools":req.tools})
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        response.headers()["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/event-stream")
    );
    let mut body = response.into_body();
    let first = tokio::time::timeout(Duration::from_secs(5), body.frame())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .into_data()
        .unwrap();
    let first_wire = std::str::from_utf8(&first).unwrap();
    let first: Value = serde_json::from_str(first_wire.strip_prefix("data: ").unwrap()).unwrap();
    assert_eq!(
        first["choices"][0]["delta"]["tool_calls"][0]["id"],
        "p0-dispatch-1"
    );
    assert!(first["choices"][0]["finish_reason"].is_null());
    assert!(!first_wire.contains(PRIVATE));
    release.send(()).unwrap();
    let bytes = tokio::time::timeout(Duration::from_secs(5), body.collect())
        .await
        .unwrap()
        .unwrap()
        .to_bytes();
    let text = std::str::from_utf8(&bytes).unwrap();
    let frames: Vec<_> = text
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .collect();
    assert_eq!(frames.len(), 2, "{text}");
    let last: Value = serde_json::from_str(frames[0]).unwrap();
    assert_eq!(last["error"]["status"], 400);
    assert_eq!(
        frames[1], "[DONE]",
        "transport delimiter, not a successful finish"
    );
    assert!(!text.contains(PRIVATE), "upstream body leaked");
    s.trace(&[A]);
    assert_eq!(s.ledger.lock().unwrap().actions, ["stream-action"]);
    let db = s.db.connection();
    let row: (i64, String, String, String) = db
        .query_row(
            "SELECT status, error_summary, provider, model FROM call_logs",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(
        (&row.0, row.1.as_str(), row.2.as_str(), row.3.as_str()),
        (&400, "stream_error", A.0, A.1)
    );
    let calls: i64 = db
        .query_row("SELECT count(*) FROM call_logs", [], |row| row.get(0))
        .unwrap();
    assert_eq!(calls, 1);
    let usage: (String, String, i64) = db
        .query_row(
            "SELECT status, error_code, count(*) FROM usage_history",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(usage, ("failed".into(), "stream_error".into(), 1));
    assert_eq!(
        sticky.len(),
        0,
        "partial SSE must not create/refresh a successful sticky binding"
    );
}

fn assert_429(failed: &[FailedAttempt]) {
    assert_eq!(failed.len(), 1);
    assert_eq!(
        (
            failed[0].provider.as_str(),
            failed[0].model.as_str(),
            failed[0].status
        ),
        (A.0, A.1, 429)
    );
}

async fn quota_429(n: u8) {
    let s = Stand::new(
        &[
            Route {
                reply: Reply::RateLimit,
                ..route(A)
            },
            route(B),
            route(SIBLING),
        ],
        FREE,
    );
    let r = apply(&s, A);
    let req = tool_request(n);
    // Before/after bounds around the real dispatch, not sleep or manual
    // clearing of the cooldown. Its real expiry must lie in this bracket.
    let before = Instant::now();
    let original = r.quality_tracker().get_score_at(A.1, before);
    assert_eq!(original, 1.0);
    let (_, _, failed) = served(&r, req.clone(), B, 2).await;
    let after = Instant::now();
    assert_429(&failed);
    let cd = r.cooldowns();
    let ttl = Duration::from_secs(RETRY_SECS);
    assert!(cd.is_in_cooldown_at(A.0, Some(A.1), before + ttl - Duration::from_nanos(1)));
    assert!(!cd.is_in_cooldown_at(A.0, Some(A.1), after + ttl));
    assert!(!cd.is_in_cooldown_at(A.0, None, after));
    assert!(!cd.is_in_cooldown_at(A.0, Some(SIBLING.1), after));
    assert!(r.breakers().lock().unwrap().allow(A.0, after));
    assert_eq!(r.quality_tracker().get_score_at(A.1, after), original);
    assert!(!r.quality_tracker().is_in_probation_at(A.1, after));
    let (_, _, failed) = served(&r, req.clone(), B, 3).await;
    assert!(failed.is_empty());
    assert_eq!(
        r.auto_plan_at(&req, after + ttl).steps[0],
        (A.0.into(), A.1.into())
    );
    r.cooldowns().record_429(B.0, Some(B.1), Some(ttl));
    let (_, _, failed) = served(&r, req, SIBLING, 4).await;
    assert!(failed.is_empty());
    s.trace(&[A, B, B, SIBLING]);
}

fn pinned(n: u8, tenant: &str) -> Chat {
    let mut req = tool_request(n);
    req.extra.insert(STICKY_TENANT_FIELD.into(), json!(tenant));
    req.extra
        .insert(STICKY_SESSION_FIELD.into(), json!("same-session"));
    req.extra
        .insert("conversation_id".into(), json!("private-conversation"));
    req
}

async fn sticky_isolation(n: u8) {
    let s = Stand::new(
        &[
            route(A),
            Route {
                vision: true,
                ..route(B)
            },
        ],
        FREE,
    );
    let store = Arc::new(StickyStore::new(vec![121, n], 16, IDLE_SECS));
    let r = apply(&s, A).with_rotation(true).with_sticky(store.clone());
    let a = pinned(n, "tenant-a");
    let b = pinned(n, "tenant-b");
    let before = unix_now();
    let ticket = store.ticket(&a, "tenant-a", before).unwrap();
    assert!(store.rebind(&ticket, A.0, A.1, before));
    // Same session ID + same prompt. Its other tenant must not inherit A.
    let mut b_img = b.clone();
    b_img.messages[0].content =
        Some(json!([{"type":"image_url","image_url":{"url":"data:image/png;base64,AA=="}}]));
    served(&r, a.clone(), A, 1).await;
    served(&r, b.clone(), B, 2).await; // rotation would drop A without the tenant-A binding
    served(&r, a.clone(), A, 3).await; // both routes now served, but A is still pinned
    served(&r, b, B, 4).await;
    served(&r, b_img, B, 5).await;
    assert_eq!(store.len(), 2);
    s.trace(&[A, B, A, B, B]);
    // A pin is not a capabilities bypass. It may rebind only to the route
    // that actually answers the image, without changing tenant B.
    let mut a_img = a.clone();
    a_img.messages[0].content =
        Some(json!([{"type":"image_url","image_url":{"url":"data:image/png;base64,AQ=="}}]));
    let ttl_before = unix_now();
    served(&r, a_img, B, 6).await;
    let ttl_after = unix_now();
    s.trace(&[A, B, A, B, B, B]);
    assert_eq!(r.reset_sticky(Some("tenant-b")), 1);
    assert_eq!(store.len(), 1);
    let expired = store.ticket(&a, "tenant-a", ttl_after + IDLE_SECS).unwrap();
    assert_eq!(
        expired.bound, None,
        "no extra idle TTL past the last real dispatch"
    );
    // Use B on an independent synthetic clock to check the other TTL boundary.
    assert!(store.rebind(&expired, B.0, B.1, ttl_before));
    assert_eq!(
        store
            .ticket(&a, "tenant-a", ttl_before + IDLE_SECS - 1)
            .unwrap()
            .bound,
        Some((B.0.into(), B.1.into()))
    );
}

fn keys(rows: &[heterion_router_gateway::routing::PlanCandidate]) -> Vec<(&str, &str)> {
    rows.iter()
        .filter(|row| row.excluded.is_empty())
        .map(|row| (row.provider.as_str(), row.model.as_str()))
        .collect()
}

async fn general_empty_profiles(n: u8) {
    let s = Stand::new(&[route(A), route(B)], FREE);
    let apply = apply(&s, B);
    let empty = s
        .router
        .clone()
        .with_auto_selection(Mode::Apply(evidence(B, false)));
    let mut general = tool_request(n);
    general.metadata = Some(json!({"task_class":"general"}));
    let io = tool_request(n);
    for (i, (r, req, class, reasons)) in [
        (&apply, general, TaskClass::General, B1Reason::Baseline),
        (&empty, io.clone(), TaskClass::Io, B1Reason::MissingProfile),
    ]
    .into_iter()
    .enumerate()
    {
        // Independent, non-sticky diagnostics, never extra planning on a
        // request whose TTL or dispatch state is under observation.
        let (rows, _, comparison) = r.auto_selection_with_hint_at(&req, None, Instant::now());
        let c = comparison.unwrap();
        assert_eq!(keys(&rows), [A, B]);
        assert_eq!(c.assessment.class_for_routing(), Some(class));
        assert_eq!(
            c.assessment.source,
            if class == TaskClass::General {
                ClassSource::Metadata
            } else {
                ClassSource::Heuristic
            }
        );
        assert_eq!(c.ranking.order, [0, 1]);
        assert_eq!(c.ranking.reasons, [reasons; 2]);
        assert_eq!(c.ranking.comparable_candidates, 0);
        served(r, req, A, i + 1).await;
    }
    served(&apply, io, B, 3).await; // positive control: these profiles really can reorder
    s.trace(&[A, A, B]);
}

thread_local! {
    static VARIANT_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

async fn off_after_shadow(n: u8) {
    let free = [FREE[0], FREE[1], free(LOCAL.0, &[LOCAL.1])];
    let s = Stand::new(&[route(A), route(B), route(LOCAL)], &free);
    let mut profile = Arc::try_unwrap(evidence(B, true)).ok().unwrap();
    profile.variants = |_, provider, model| {
        VARIANT_READS.with(|count| count.set(count.get() + 1));
        variant(provider, model)
    };
    let profile = Arc::new(profile);
    let shadow = s
        .router
        .clone()
        .with_auto_selection(Mode::Shadow(profile.clone()));
    let req = tool_request(n);
    let now = Instant::now();
    let (b0, _, none) = s.router.auto_selection_with_hint_at(&req, None, now);
    assert!(none.is_none());
    let (rows, _, diagnostic) = shadow.auto_selection_with_hint_at(&req, None, now);
    let baseline = serde_json::to_value(&b0).unwrap();
    assert_eq!(serde_json::to_value(rows).unwrap(), baseline);
    let diagnostic = diagnostic.unwrap();
    assert_eq!(keys(&b0), [A, B, LOCAL]);
    assert_eq!(diagnostic.ranking.order, [1, 0, 2]);
    assert_eq!(diagnostic.ranking.comparable_candidates, 2);
    let with_ttl = Arc::new(StickyStore::new(vec![n], 16, IDLE_SECS));
    let shadow = shadow.with_rotation(true).with_sticky(with_ttl.clone());
    let active = pinned(n, "active");
    let idle = pinned(n, "idle");
    let expired_at = unix_now();
    let old = with_ttl.ticket(&idle, "idle", expired_at).unwrap();
    assert!(with_ttl.rebind(&old, B.0, B.1, expired_at - IDLE_SECS + 1));
    // Exactly one actual response, no B1 dispatch or extra resolver pass.
    VARIANT_READS.with(|count| count.set(0));
    served(&shadow, active.clone(), A, 1).await;
    assert_eq!(VARIANT_READS.with(|count| count.get()), 3); // A, B and the unprofiled reserve
    assert_eq!(with_ttl.len(), 2);
    assert!(
        with_ttl
            .ticket(&idle, "idle", expired_at + 1)
            .unwrap()
            .bound
            .is_none(),
        "unrelated binding TTL was renewed"
    );
    let rolled = shadow.with_auto_selection(Mode::Off);
    // Disable rotation on the diagnostic copies only: evidence about mode
    // must not be confounded by a legitimate post-dispatch soft cooldown.
    let probe = rolled.clone().with_rotation(false);
    let (off, _, comparison) = probe.auto_selection_with_hint_at(&req, None, now);
    assert!(comparison.is_none());
    assert_eq!(serde_json::to_value(off).unwrap(), baseline);
    VARIANT_READS.with(|count| count.set(0));
    served(&rolled, active, A, 2).await; // same real sticky state survives rollback
    assert_eq!(VARIANT_READS.with(|count| count.get()), 0);
    s.trace(&[A, A]);
    // Apply is a positive control on a fresh stand (no sticky or cooldown).
    let control = Stand::new(&[route(A), route(B), route(LOCAL)], &free);
    served(
        &control
            .router
            .clone()
            .with_auto_selection(Mode::Apply(profile)),
        req,
        B,
        1,
    )
    .await;
    control.trace(&[B]);
}

macro_rules! repeat {
    ($module:ident, $n:literal, $($case:ident),+ $(,)?) => {
        mod $module {
            $(#[tokio::test] async fn $case() { super::$case($n).await; })+
        }
    };
}

macro_rules! scenarios {
    ($($module:ident: $n:literal),+) => {
        $(scenarios!(@one $module, $n);)+
    };
    (@one $module:ident, $n:literal) => {
        repeat!($module, $n, direct_id, provider_ban, unknown_price, native_tools, vision,
            size_with_schema, smaller_fallback, sse_after_first_byte, quota_429,
            sticky_isolation, general_empty_profiles, off_after_shadow);
    };
}
scenarios!(repeat_1: 1, repeat_2: 2, repeat_3: 3);
