//! P0-CG: real HTTP handlers and Codex executor; only the Codex upstream is mocked.
use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use axum::{Router as App, body::Body, http::Request};
use heterion_router_db::{Db, repos::ModelCapabilityRow};
use heterion_router_gateway::{
    AppState, LoopMode,
    backend::ChatBackend,
    build_router_with,
    cache::CacheLayer,
    capabilities::CapabilityStore,
    codex::{CodexBackend, CodexCredential},
    routing::RoutingBackend,
};
use heterion_router_routing::{Router, breaker::BreakerState};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::{Duration, timeout},
};
use tower::ServiceExt;
use tracing::instrument::WithSubscriber;
use tracing_subscriber::{Layer, layer::SubscriberExt};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

const MODEL: &str = "gpt-5.6-sol";
const WINDOW: &str = "context_length_exceeded";
const SECRET: &str = "p0-cg-synthetic-refusal-canary";
const READY: &str = "p0-cg-complete";
const PARTIAL: &str = "p0-cg-partial";
const DEADLINE: Duration = Duration::from_secs(8);
const CHAT: &str = "/v1/chat/completions";
const RESPONSES: &str = "/v1/responses";

#[derive(Clone, Copy)]
struct Cell {
    auto: bool,
    stream: bool,
}

struct Stand {
    cell: Cell,
    mock: MockServer,
    routing: Arc<RoutingBackend>,
    db: Arc<Db>,
}

// Accumulate independent subcases without ever formatting a body or headers.
#[derive(Default)]
struct Checks(Vec<String>);
impl Checks {
    fn that(&mut self, case: &str, check: &str, ok: bool) {
        if !ok {
            self.0.push(format!("{case}: {check}"));
        }
    }
}

fn local_listener() -> std::net::TcpListener {
    loop {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("loopback bind");
        if !matches!(
            listener.local_addr().expect("local address").port(),
            20128 | 20129
        ) {
            listener
                .set_nonblocking(true)
                .expect("nonblocking listener");
            return listener;
        }
    }
}

impl Stand {
    async fn new(cell: Cell, limit: u32) -> Self {
        Self::with_pool(cell, limit, false).await
    }

    async fn with_pool(cell: Cell, limit: u32, alternate: bool) -> Self {
        let mock = MockServer::builder()
            .listener(local_listener())
            .start()
            .await;
        let codex = CodexBackend::with_credentials(
            format!("{}/codex/responses", mock.uri()),
            ["a", "b"]
                .map(|suffix| CodexCredential {
                    connection_id: Some(format!("fixture-connection-{suffix}")),
                    account_id: format!("fixture-account-{suffix}"),
                    token: format!("fixture-token-{suffix}"),
                    refresh_token: None,
                    expires_at: None,
                    proxy_url: None,
                })
                .into(),
        )
        .expect("synthetic Codex credentials")
        .with_auth_url(mock.uri());
        let db = Arc::new(Db::open_in_memory().expect("in-memory DB"));
        db.migrate().expect("in-memory schema");
        let backends: HashMap<String, Arc<dyn ChatBackend>> =
            HashMap::from([("codex".into(), Arc::new(codex) as Arc<dyn ChatBackend>)]);
        let registry = heterion_router_providers::ProviderRegistry::load();
        let models = &registry.get("codex").expect("Codex registry entry").models;
        let secondary = models
            .iter()
            .find(|m| m.id != MODEL)
            .expect("second registered Codex model");
        let rows: Vec<_> = models
            .iter()
            .map(|model| ModelCapabilityRow {
                provider: "codex".into(),
                model_id: model.id.clone(),
                // Single-model cases make alternative Codex slugs ineligible for these tool requests.
                tool_call: Some(model.id == MODEL || (alternate && model.id == secondary.id)),
                reasoning: Some(true),
                attachment: None,
                limit_context: None,
                limit_output: None,
                family: None,
                real_context: Some(limit.into()),
                tier: Some(
                    if model.id == MODEL {
                        "frontier"
                    } else {
                        "fallback"
                    }
                    .into(),
                ),
            })
            .collect();
        let routing = Arc::new(
            RoutingBackend::with_breaker_settings(backends, Router::new(vec![], vec![]), 1, 60)
                .with_rotation(false)
                .with_vision_relay(false)
                .with_combo_source(db.clone(), Arc::new(registry))
                .with_catalog_cache(Arc::new(std::sync::RwLock::new(HashMap::from([(
                    "codex".into(),
                    vec![MODEL.into()],
                )]))))
                .with_capabilities(Arc::new(CapabilityStore::from_rows(&rows))),
        );
        Self {
            cell,
            mock,
            routing,
            db,
        }
    }

    fn app(&self, policy: LoopMode) -> App {
        let state = AppState::with_db(self.routing.clone(), self.db.clone()).with_loop_mode(policy);
        let no_cache = CacheLayer::new(&AppState::new(self.routing.clone()));
        build_router_with(state, no_cache)
    }

    fn request(&self, endpoint: &str, mut input: Value) -> Request<Body> {
        input["model"] = if self.cell.auto {
            json!("heterion-router/auto")
        } else {
            json!("codex/gpt-5.6-sol")
        };
        input["stream"] = json!(self.cell.stream);
        Request::post(endpoint)
            .header("content-type", "application/json")
            .body(Body::from(input.to_string()))
            .expect("fixture request")
    }

    async fn script(&self, steps: Vec<ResponseTemplate>) {
        self.mock.reset().await;
        let cursor = AtomicUsize::new(0);
        Mock::given(method("POST"))
            .and(path("/codex/responses"))
            .respond_with(move |_: &wiremock::Request| {
                let i = cursor.fetch_add(1, Ordering::SeqCst);
                steps
                    .get(i)
                    .cloned()
                    .unwrap_or_else(|| ResponseTemplate::new(418))
            })
            .mount(&self.mock)
            .await;
    }

    async fn call(&self, endpoint: &str, body: Value, policy: LoopMode) -> Client {
        let future = async {
            let response = self
                .app(policy)
                .oneshot(self.request(endpoint, body))
                .await
                .expect("gateway service");
            let status = response.status().as_u16();
            let sse = response
                .headers()
                .get("content-type")
                .is_some_and(|h| h.as_bytes().starts_with(b"text/event-stream"));
            let bytes = response
                .into_body()
                .collect()
                .await
                .expect("client body read")
                .to_bytes();
            let raw = std::str::from_utf8(&bytes).expect("client UTF-8");
            let containing_secret = raw.contains(SECRET);
            let frames = if sse {
                raw.lines()
                    .filter_map(|line| line.strip_prefix("data: "))
                    .filter(|data| *data != "[DONE]")
                    .map(|data| {
                        serde_json::from_str(data)
                            .unwrap_or_else(|_| panic!("invalid client SSE JSON"))
                    })
                    .collect()
            } else {
                vec![serde_json::from_str(raw).unwrap_or_else(|_| panic!("invalid client JSON"))]
            };
            Client {
                status,
                sse,
                frames,
                containing_secret,
            }
        };
        timeout(DEADLINE, future).await.expect("client deadline")
    }

    async fn sends(
        &self,
        c: &mut Checks,
        case: &str,
        count: usize,
    ) -> Vec<(wiremock::Request, Value)> {
        let requests = self
            .mock
            .received_requests()
            .await
            .expect("wire recording enabled");
        if requests.len() != count {
            c.0.push(format!(
                "{case}: sends expected {count}, got {}",
                requests.len()
            ));
        }
        c.that(
            case,
            "all sends reached Codex POST",
            requests
                .iter()
                .all(|r| r.method.as_str() == "POST" && r.url.path() == "/codex/responses"),
        );
        let sent: Vec<_> = requests
            .into_iter()
            .map(|request| {
                let body: Value = request
                    .body_json()
                    .unwrap_or_else(|_| panic!("invalid mock request JSON"));
                (request, body)
            })
            .collect();
        c.that(
            case,
            "actual wire model and streaming protocol",
            sent.iter()
                .all(|(_, body)| body["model"] == MODEL && body["stream"] == true),
        );
        sent
    }

    fn no_penalty(&self, c: &mut Checks, case: &str) {
        c.that(
            case,
            "breaker remains closed",
            self.routing.breakers().lock().unwrap().state("codex") == BreakerState::Closed,
        );
        let quality = self.routing.quality_tracker();
        c.that(
            case,
            "quality unchanged and no probation",
            quality.get_score(MODEL) == 1.0 && !quality.is_in_probation(MODEL),
        );
        c.that(
            case,
            "no provider/model cooldown",
            self.routing.cooldowns().is_available("codex", Some(MODEL)),
        );
    }
}

struct Client {
    status: u16,
    sse: bool,
    frames: Vec<Value>,
    containing_secret: bool,
}
impl Client {
    fn terminal(&self) -> usize {
        self.frames
            .iter()
            .filter(|v| {
                v["type"] == "response.completed"
                    || v.pointer("/choices/0/finish_reason")
                        .is_some_and(|v| !v.is_null())
                    || v["status"] == "completed"
            })
            .count()
    }
    fn error(&self) -> Option<&Value> {
        self.frames.iter().find_map(|v| v.get("error"))
    }
    fn error_is(&self, reason: &str) -> bool {
        self.error().is_some_and(|err| {
            err["code"] == reason
                || err["message"].as_str().is_some_and(|m| {
                    m.split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                        .any(|part| part == reason)
                })
        })
    }
    fn ok(&self, sse: bool) -> bool {
        self.status == 200
            && self.sse == sse
            && self.terminal() == 1
            && self.error().is_none()
            && self.frames.iter().any(|v| {
                [
                    "/choices/0/message/content",
                    "/choices/0/delta/content",
                    "/delta",
                    "/output/0/content/0/text",
                ]
                .iter()
                .any(|p| v.pointer(p).is_some_and(|v| v == READY))
            })
    }
    fn refusal(&self, c: &mut Checks, case: &str, status: u16, reason: &str) {
        if self.status != status {
            c.0.push(format!(
                "{case}: client status expected {status}, got {}",
                self.status
            ));
        }
        c.that(
            case,
            "exactly one refusal frame and no successful termination",
            self.frames
                .iter()
                .filter(|v| v.get("error").is_some())
                .count()
                == 1
                && self.terminal() == 0,
        );
        c.that(case, "client refusal reason", self.error_is(reason));
        c.that(case, "no raw refusal canary", !self.containing_secret);
    }
}

fn event(v: Value) -> String {
    format!("data: {v}\n\n")
}
fn sse(body: String) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(body, "text/event-stream")
}
fn success() -> ResponseTemplate {
    sse(event(json!({"type":"response.output_text.delta","delta":READY})) + "data: [DONE]\n\n")
}

#[derive(Clone, Copy)]
enum Refusal {
    Http,
    Error,
    Failed,
}
impl Refusal {
    fn shapes() -> [(&'static str, Self); 3] {
        [
            ("http400", Self::Http),
            ("sse-error", Self::Error),
            ("response.failed", Self::Failed),
        ]
    }
    fn template(self, code: &str, prefix: String) -> ResponseTemplate {
        let err = json!({"code":code,"status":400,"message":SECRET});
        match self {
            Self::Http => ResponseTemplate::new(400).set_body_json(json!({"error":err})),
            Self::Error => {
                sse(prefix
                    + &event(json!({"type":"error","code":code,"status":400,"message":SECRET})))
            }
            Self::Failed => sse(prefix
                + "event: response.failed\n"
                + &event(json!({"response":{"status":"failed","error":err}}))),
        }
    }
}

fn msg(role: &str, content: &str) -> Value {
    json!({"role":role,"content":content})
}
fn call(id: &str, name: &str, args: &str) -> Value {
    json!({"type":"function","id":id,"function":{"name":name,"arguments":args}})
}
fn assistant(calls: Vec<Value>) -> Value {
    json!({"role":"assistant","tool_calls":calls})
}
fn result(id: &str, content: &str) -> Value {
    json!({"role":"tool","tool_call_id":id,"content":content})
}

#[derive(Clone)]
struct Signals(Arc<AtomicUsize>);
impl<S: tracing::Subscriber> Layer<S> for Signals {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        struct Message(bool);
        impl tracing::field::Visit for Message {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                if field.name() == "message" && format!("{value:?}") == "tool_loop_detected" {
                    self.0 = true;
                }
            }
        }
        let mut flag = Message(false);
        event.record(&mut flag);
        if flag.0 {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
}

fn history(
    goal: &str,
    turns: usize,
    tool: &str,
    args: impl Fn(usize) -> String,
    output: impl Fn(usize) -> String,
) -> Vec<Value> {
    let mut messages = vec![msg("user", goal)];
    for i in 0..turns {
        let id = format!("loop-{i}");
        messages.push(assistant(vec![call(&id, tool, &args(i))]));
        messages.push(result(&id, &output(i)));
    }
    messages
}

fn loop_body(messages: &[Value]) -> Value {
    json!({"messages":messages,"tools":[{"type":"function","function":{"name":"lookup","parameters":{"type":"object"}}}]})
}

async fn loops(cell: Cell, c: &mut Checks) {
    let stand = Stand::new(cell, 8192).await;
    for (cycle, period) in [("A-A", 1), ("A-B", 2)] {
        for (policy_name, policy) in [("observe", LoopMode::Observe), ("apply", LoopMode::Apply)] {
            for (bound, turns) in [("below", 5 * period - 1), ("threshold", 5 * period)] {
                let case = format!("{cycle}/{policy_name}/{bound}");
                let block = bound == "threshold" && policy == LoopMode::Apply;
                let signals = Signals(Arc::default());
                stand.script(vec![success()]).await;
                let messages = history(
                    "loop goal",
                    turns,
                    "lookup",
                    |i| json!({"step": i % period}).to_string(),
                    |i| format!("result-{}", i % period),
                );
                let res = stand
                    .call(CHAT, loop_body(&messages), policy)
                    .with_subscriber(tracing_subscriber::registry().with(signals.clone()))
                    .await;
                c.that(
                    &case,
                    "one signal only at threshold",
                    signals.0.load(Ordering::SeqCst) == usize::from(bound == "threshold"),
                );
                if block {
                    res.refusal(c, &case, 409, "tool_loop_detected");
                } else {
                    c.that(
                        &case,
                        "client got one successful answer",
                        res.ok(cell.stream),
                    );
                }
                let sent = stand.sends(c, &case, usize::from(!block)).await;
                if let Some((_, body)) = sent.first() {
                    c.that(
                        &case,
                        "full tool history sent",
                        wire_ids(body) == expected_ids(&messages),
                    );
                }
            }
        }
    }
}

async fn controls(cell: Cell, c: &mut Checks) {
    let stand = Stand::new(cell, 8192).await;
    let mut batch = vec![
        msg("user", "parallel goal"),
        assistant(
            (0..5)
                .map(|i| call(&format!("batch-{i}"), "lookup", "{}"))
                .collect(),
        ),
    ];
    batch.extend((0..5).rev().map(|i| result(&format!("batch-{i}"), "same")));
    let mut cases = vec![
        ("batch-of-five", batch, true),
        (
            "five-separate",
            history("goal", 5, "lookup", |_| "{}".into(), |_| "same".into()),
            false,
        ),
        (
            "changed-result",
            history(
                "goal",
                5,
                "lookup",
                |_| "{}".into(),
                |i| if i == 4 { "progress" } else { "same" }.into(),
            ),
            true,
        ),
        (
            "pagination",
            history(
                "goal",
                5,
                "lookup",
                |i| json!({"page":i}).to_string(),
                |_| "same".into(),
            ),
            true,
        ),
        (
            "task-poll",
            history(
                "goal",
                5,
                "task_query",
                |_| "{}".into(),
                |_| "pending".into(),
            ),
            true,
        ),
    ];
    // Interleave two conversation histories; their four matching turns must not be accumulated across requests.
    for turns in 1..=4 {
        for (case, goal) in [("dialog-a", "first goal"), ("dialog-b", "independent goal")] {
            cases.push((
                case,
                history(goal, turns, "lookup", |_| "{}".into(), |_| "same".into()),
                true,
            ));
        }
    }
    let mut sessions = HashMap::new();
    for (case, messages, allowed) in cases {
        stand.script(vec![success()]).await;
        let signals = Signals(Arc::default());
        let res = stand
            .call(CHAT, loop_body(&messages), LoopMode::Apply)
            .with_subscriber(tracing_subscriber::registry().with(signals.clone()))
            .await;
        c.that(
            case,
            "signal only for the true loop",
            signals.0.load(Ordering::SeqCst) == usize::from(!allowed),
        );
        if allowed {
            c.that(case, "no false client stop", res.ok(cell.stream));
        } else {
            res.refusal(c, case, 409, "tool_loop_detected");
        }
        if let Some((request, body)) = stand.sends(c, case, usize::from(allowed)).await.first() {
            c.that(
                case,
                "all original call IDs in order",
                wire_ids(body) == expected_ids(&messages),
            );
            if case.starts_with("dialog-") {
                let header = request.headers.get("session-id").cloned();
                let first = sessions.entry(case).or_insert_with(|| header.clone());
                c.that(
                    case,
                    "stable dialogue session",
                    header.is_some() && header == *first,
                );
            }
        }
    }
    c.that(
        "dialogs",
        "different upstream sessions",
        sessions.len() == 2 && sessions["dialog-a"] != sessions["dialog-b"],
    );
}

fn wire_ids(body: &Value) -> Vec<(String, String)> {
    body["input"]
        .as_array()
        .expect("wire input array")
        .iter()
        .filter_map(|item| {
            let kind = item["type"].as_str()?;
            let id = item["call_id"].as_str()?;
            Some((kind.to_string(), id.to_string()))
        })
        .collect()
}

fn expected_ids(messages: &[Value]) -> Vec<(String, String)> {
    let mut ids = Vec::new();
    for message in messages {
        if let Some(calls) = message["tool_calls"].as_array() {
            ids.extend(
                calls
                    .iter()
                    .map(|call| ("function_call".into(), call["id"].as_str().unwrap().into())),
            );
        }
        if let Some(id) = message["tool_call_id"].as_str() {
            ids.push(("function_call_output".into(), id.into()));
        }
    }
    ids
}

fn window_history(active: bool) -> Vec<Value> {
    let large_args = json!({"query": "p".repeat(8000)}).to_string();
    let mut h = vec![
        msg("user", "initial goal"),
        assistant(vec![
            call("old-a", "lookup", &large_args),
            call("old-b", "lookup", "{}"),
        ]),
        result("old-b", "old second"),
        result("old-a", "old first"),
        msg("assistant", "old answer"),
        msg("user", "middle goal"),
        msg("assistant", "middle answer"),
        msg("user", "current goal"),
    ];
    if active {
        // The active group starts exactly at the four-turn tail boundary.
        h.splice(
            5..5,
            [
                assistant(vec![
                    call("active-a", "lookup", "{}"),
                    call("active-b", "lookup", "{}"),
                ]),
                result("active-b", &"z".repeat(20_000)),
                result("active-a", "active first"),
            ],
        );
    }
    h
}

fn window_body(endpoint: &str, h: &[Value], reserve: u32) -> Value {
    let parameters = json!({"type":"object","properties":{"query":{"type":"string","description":"t".repeat(480)}}});
    let schema = json!({"name":"fixture","strict":true,"schema":{"type":"object","properties":{"answer":{"type":"string","description":"f".repeat(480)}}}});
    if endpoint == CHAT {
        let messages: Vec<_> = std::iter::once(msg("system", "fixture instructions"))
            .chain(h.iter().cloned())
            .collect();
        return json!({"messages":messages,"max_completion_tokens":reserve,
            "tools":[{"type":"function","function":{"name":"lookup","description":"test lookup","parameters":parameters}}],
            "response_format":{"type":"json_schema","json_schema":schema}});
    }
    let mut format = schema;
    format["type"] = json!("json_schema");
    let mut input = Vec::new();
    for m in h {
        if let Some(calls) = m["tool_calls"].as_array() {
            input.extend(calls.iter().map(|call| {
                json!({"type":"function_call","call_id":call["id"],
                "name":call["function"]["name"],"arguments":call["function"]["arguments"]})
            }));
        } else if let Some(id) = m.get("tool_call_id") {
            input.push(json!({"type":"function_call_output","call_id":id,"output":m["content"]}));
        } else {
            input.push(json!({"type":"message","role":m["role"],"content":m["content"]}));
        }
    }
    json!({"input":input,"instructions":"fixture instructions","max_output_tokens":reserve,
        "tools":[{"type":"function","name":"lookup","description":"test lookup","parameters":parameters}],
        "text":{"format":format},"store":false})
}

fn budget_on_fixture(body: &Value) -> u32 {
    let bytes = |v: &Value| v.to_string().len();
    let (tools, format, history) = if let Some(messages) = body["messages"].as_array() {
        (
            body["tools"].clone(),
            &body["response_format"],
            messages
                .iter()
                .map(|m| {
                    16 + m["role"].as_str().unwrap().len()
                        + m["content"].as_str().map_or(0, str::len)
                        + m.get("tool_calls").map_or(0, bytes)
                        + m["tool_call_id"].as_str().map_or(0, str::len)
                })
                .sum(),
        )
    } else {
        let tool = &body["tools"][0];
        (
            json!([{"type":"function","function":{"name":tool["name"],"description":tool["description"],"parameters":tool["parameters"]}}]),
            &body["text"],
            bytes(&body["input"]) + bytes(&body["instructions"]),
        )
    };
    ((bytes(&tools) + bytes(format) + history) / 4 + 1) as u32
}

fn without_input(body: &Value) -> Value {
    let mut body = body.clone();
    body.as_object_mut().unwrap().remove("input");
    body
}

fn without_old(history: &[Value]) -> Vec<Value> {
    history
        .iter()
        .enumerate()
        .filter(|(i, _)| !(1..4).contains(i))
        .map(|(_, m)| m.clone())
        .collect()
}

async fn context(cell: Cell, c: &mut Checks) {
    const RESERVE: u32 = 730;
    for (api, endpoint) in [("chat", CHAT), ("native", RESPONSES)] {
        let history = window_history(true);
        let full = window_body(endpoint, &history, RESERVE);
        let boundary = budget_on_fixture(&full) + RESERVE;
        let stand = Stand::new(cell, boundary).await;
        stand.script(vec![success()]).await;
        let case = format!("{api}/exact-fit");
        let reply = stand.call(endpoint, full.clone(), LoopMode::Off).await;
        c.that(&case, "client success", reply.ok(cell.stream));
        let sent = stand.sends(c, &case, 1).await;
        let baseline = sent.first().map(|(_, v)| v);
        if let Some(body) = baseline {
            c.that(
                &case,
                "all call/result IDs in original reverse-output order",
                wire_ids(body) == expected_ids(&history),
            );
            c.that(
                &case,
                "instructions, tools, format and reserve reached mock",
                body["instructions"] == "fixture instructions"
                    && &body["tools"][0]["parameters"]
                        == if endpoint == CHAT {
                            &full["tools"][0]["function"]["parameters"]
                        } else {
                            &full["tools"][0]["parameters"]
                        }
                    && body["text"]["format"]["name"] == "fixture"
                    && body["max_output_tokens"] == RESERVE,
            );
            if endpoint == RESPONSES {
                c.that(
                    &case,
                    "native input preserved exactly",
                    body["input"] == full["input"],
                );
            }
        }
        for (label, reserve, emergency) in [
            ("one-over", RESERVE + 1, false),
            ("emergency", boundary - 1024, true),
        ] {
            let case = format!("{api}/{label}");
            stand.script(vec![success()]).await;
            let reply = stand
                .call(
                    endpoint,
                    window_body(endpoint, &history, reserve),
                    LoopMode::Off,
                )
                .await;
            c.that(
                &case,
                "client success after local pruning",
                reply.ok(cell.stream),
            );
            if let Some((_, body)) = stand.sends(c, &case, 1).await.first() {
                let expected = without_old(&history);
                c.that(
                    &case,
                    "whole old group gone and reversed active IDs preserved",
                    wire_ids(body) == expected_ids(&expected),
                );
                let output = |input: &Value| {
                    input
                        .as_array()
                        .unwrap()
                        .iter()
                        .filter(|item| item["type"] == "function_call_output")
                        .map(|item| item["output"].clone())
                        .collect::<Vec<_>>()
                };
                let outputs = output(&body["input"]);
                c.that(
                    &case,
                    "active payload intact except required emergency digest",
                    outputs.len() == 2
                        && outputs[1] == "active first"
                        && outputs[0].as_str().is_some_and(|s| {
                            if emergency {
                                s.starts_with("[Tool Output Digest: id=active-b")
                            } else {
                                s == "z".repeat(20_000)
                            }
                        }),
                );
                if let Some(before) = baseline {
                    let mut envelope = without_input(before);
                    envelope["max_output_tokens"] = json!(reserve);
                    c.that(
                        &case,
                        "only input and requested reserve changed",
                        without_input(body) == envelope,
                    );
                    let expected_input: Vec<_> = before["input"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .filter(|v| !matches!(v["call_id"].as_str(), Some("old-a" | "old-b")))
                        .cloned()
                        .map(|mut item| {
                            if emergency
                                && item["type"] == "function_call_output"
                                && item["call_id"] == "active-b"
                                && outputs.len() == 2
                            {
                                item["output"] = outputs[0].clone();
                            }
                            item
                        })
                        .collect();
                    c.that(
                        &case,
                        "other actual input items unchanged",
                        body["input"] == json!(expected_input),
                    );
                }
            }
        }
        let mut incomplete = history.clone();
        incomplete.retain(|m| m["tool_call_id"] != "active-a");
        for (label, reason, request) in [
            (
                "mandatory-tail",
                "context_budget_exceeded",
                window_body(
                    endpoint,
                    &[msg("user", &"q".repeat((boundary * 4) as usize))],
                    RESERVE,
                ),
            ),
            (
                "incomplete-group",
                "invalid_tool_group",
                window_body(endpoint, &incomplete, RESERVE),
            ),
        ] {
            let case = format!("{api}/{label}");
            stand.script(vec![]).await;
            let res = stand.call(endpoint, request, LoopMode::Off).await;
            res.refusal(c, &case, if cell.stream { 200 } else { 400 }, reason);
            stand.sends(c, &case, 0).await;
        }
    }
}

async fn overflow(cell: Cell, c: &mut Checks) {
    for (api, endpoint) in [("chat", CHAT), ("native", RESPONSES)] {
        for (shape, first) in Refusal::shapes() {
            for (end, retry, recovered) in [
                ("recovered", true, true),
                ("second-refusal", true, false),
                ("nothing-to-shrink", false, false),
            ] {
                let case = format!("{api}/{shape}/{end}");
                // Include one eligible alternate in Auto: a terminal context refusal must not advance the ladder.
                let stand = Stand::with_pool(cell, 8192, cell.auto).await;
                let h = if retry {
                    window_history(false)
                } else {
                    vec![msg("user", "mandatory goal")]
                };
                let mut script = vec![first.template(WINDOW, String::new())];
                if retry {
                    script.push(if recovered {
                        success()
                    } else {
                        first.template(WINDOW, String::new())
                    });
                }
                stand.script(script).await;
                let payload = window_body(endpoint, &h, 730);
                let res = stand.call(endpoint, payload.clone(), LoopMode::Off).await;
                if recovered {
                    c.that(
                        &case,
                        "only one client success, no error frame",
                        res.ok(cell.stream) && !res.containing_secret,
                    );
                } else {
                    res.refusal(c, &case, if cell.stream { 200 } else { 400 }, WINDOW);
                }
                let sent = stand.sends(c, &case, if retry { 2 } else { 1 }).await;
                stand.no_penalty(c, &case);
                if let Some((_, original)) = sent.first() {
                    c.that(
                        &case,
                        "first wire history is unshortened",
                        wire_ids(original) == expected_ids(&h),
                    );
                    if endpoint == RESPONSES {
                        c.that(
                            &case,
                            "first native input intact",
                            original["input"] == payload["input"],
                        );
                    }
                }
                if retry && let [(first, before), (second, after), ..] = sent.as_slice() {
                    c.that(
                        &case,
                        "retry pinned to model/account/session with distinct sends",
                        ["authorization", "chatgpt-account-id", "session-id"]
                            .iter()
                            .all(|key| {
                                first.headers.get(*key).is_some()
                                    && first.headers.get(*key) == second.headers.get(*key)
                            })
                            && first.headers.get("x-client-request-id").is_some()
                            && second.headers.get("x-client-request-id").is_some()
                            && first.headers.get("x-client-request-id")
                                != second.headers.get("x-client-request-id"),
                    );
                    c.that(
                        &case,
                        "retry changes only wire input",
                        without_input(before) == without_input(after),
                    );
                    let expected: Vec<_> = before["input"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .filter(|v| !matches!(v["call_id"].as_str(), Some("old-a" | "old-b")))
                        .cloned()
                        .collect();
                    c.that(
                        &case,
                        "retry removes complete group only",
                        after["input"] == json!(expected) && wire_ids(before) != wire_ids(after),
                    );
                }
            }
        }
    }
}

async fn other_400(cell: Cell, c: &mut Checks) {
    for (api, endpoint) in [("chat", CHAT), ("native", RESPONSES)] {
        for code in [
            "invalid_request_message_order",
            "context_length_exceeded_other",
            "invalid_parameter",
        ] {
            let case = format!("{api}/{code}");
            let stand = Stand::new(cell, 8192).await;
            stand
                .script(vec![Refusal::Http.template(code, String::new())])
                .await;
            let h = window_history(false);
            let res = stand
                .call(endpoint, window_body(endpoint, &h, 730), LoopMode::Off)
                .await;
            c.that(
                &case,
                "client upstream 400, not a local refusal/window limit",
                res.status == if cell.stream { 200 } else { 400 }
                    && res.error().is_some_and(|e| e["status"] == 400)
                    && !res.error_is(WINDOW)
                    && !res.error_is("invalid_tool_group")
                    && !res.error_is("context_budget_exceeded")
                    && res.terminal() == 0
                    && !res.containing_secret,
            );
            if let Some((_, body)) = stand.sends(c, &case, 1).await.first() {
                c.that(
                    &case,
                    "original retryable history sent once",
                    wire_ids(body) == expected_ids(&h),
                );
            }
        }
    }
}

fn tool_prefix() -> String {
    event(
        json!({"type":"response.output_item.added","item":{"type":"function_call","id":"fixture-item","call_id":"fixture-action","name":"lookup"}}),
    ) + &event(
        json!({"type":"response.function_call_arguments.delta","item_id":"fixture-item","delta":"{"}),
    )
}

fn failed_usage(stand: &Stand, c: &mut Checks, case: &str) {
    let db = stand.db.connection();
    let counts: (i64, i64) = db.query_row("SELECT count(CASE WHEN status = 'succeeded' THEN 1 END), count(CASE WHEN status = 'failed' THEN 1 END) FROM usage_history", [],
        |row| Ok((row.get(0)?, row.get(1)?))).expect("fixture usage counters");
    if counts != (0, 1) {
        c.0.push(format!(
            "{case}: expected accounting succeeded=0 failed=1, got succeeded={} failed={}",
            counts.0, counts.1
        ));
    }
}

fn tool_delta(v: &Value) -> Option<&Value> {
    v.pointer("/choices/0/delta/tool_calls/0")
        .or_else(|| v.pointer("/item/tool_calls/0"))
}

async fn partial(cell: Cell, c: &mut Checks) {
    for endpoint in [CHAT, RESPONSES] {
        let stand = Stand::new(cell, 8192).await;
        let prefix = event(
            json!({"type":"response.function_call_arguments.delta","item_id":"fixture-item","delta":"{"}),
        );
        stand
            .script(vec![
                Refusal::Failed.template("server_error", prefix),
                success(),
            ])
            .await;
        let res = stand
            .call(
                endpoint,
                window_body(endpoint, &window_history(false), 730),
                LoopMode::Off,
            )
            .await;
        let case = format!("{endpoint}/buffered-tool-server-error");
        stand.sends(c, &case, 1).await;
        c.that(
            &case,
            "terminal error without retry or tool output",
            res.error().is_some()
                && res.terminal() == 0
                && !res.containing_secret
                && res.frames.iter().all(|v| tool_delta(v).is_none()),
        );
        failed_usage(&stand, c, &case);
    }
    if !cell.stream {
        return disconnect(cell, c).await;
    }
    for (api, endpoint) in [("chat", CHAT), ("native", RESPONSES)] {
        for (shape, refusal) in [
            ("sse-error", Refusal::Error),
            ("response.failed", Refusal::Failed),
        ] {
            for kind in ["text-delta", "tool-fragment", "buffered-tool-fragment"] {
                let case = format!("{api}/{shape}/{kind}");
                let stand = Stand::new(cell, 8192).await;
                let prefix = match kind {
                    "tool-fragment" => tool_prefix(),
                    "buffered-tool-fragment" => event(
                        json!({"type":"response.function_call_arguments.delta","item_id":"fixture-item","delta":"{"}),
                    ),
                    _ => event(json!({"type":"response.output_text.delta","delta":PARTIAL})),
                };
                stand.script(vec![refusal.template(WINDOW, prefix)]).await;
                let res = stand
                    .call(
                        endpoint,
                        window_body(endpoint, &window_history(false), 730),
                        LoopMode::Off,
                    )
                    .await;
                let failure_index = res.frames.iter().position(|v| v.get("error").is_some());
                let delta_count = res
                    .frames
                    .iter()
                    .enumerate()
                    .filter(|(_, v)| {
                        if kind != "text-delta" {
                            // Codex exposes the call ID/name first; argument bytes are buffered until item.done.
                            tool_delta(v).is_some_and(|call| {
                                call["id"] == "fixture-action"
                                    && call["function"]["name"] == "lookup"
                                    && call["function"]["arguments"] == ""
                            })
                        } else {
                            ["/choices/0/delta/content", "/delta"]
                                .iter()
                                .any(|p| v.pointer(p).is_some_and(|a| a == PARTIAL))
                        }
                    })
                    .collect::<Vec<_>>();
                if kind == "buffered-tool-fragment" {
                    c.that(
                        &case,
                        "no unfinished buffered tool data delivered",
                        res.frames.iter().all(|v| tool_delta(v).is_none()),
                    );
                } else {
                    c.that(
                        &case,
                        "one client delta precedes the failure",
                        delta_count.len() == 1
                            && failure_index.is_some_and(|i| delta_count[0].0 < i),
                    );
                }
                c.that(
                    &case,
                    "one error, no completed response or dispatchable tool action",
                    res.sse
                        && res.status == 200
                        && res.error_is(WINDOW)
                        && res.terminal() == 0
                        && !res.containing_secret
                        && res
                            .frames
                            .iter()
                            .filter(|v| v.get("error").is_some())
                            .count()
                            == 1
                        && res
                            .frames
                            .iter()
                            .filter_map(tool_delta)
                            .all(|call| call["function"]["arguments"] == ""),
                );
                stand.sends(c, &case, 1).await;
                failed_usage(&stand, c, &case);
            }
        }
    }
}

async fn disconnect(cell: Cell, c: &mut Checks) {
    for (case, endpoint) in [("chat/disconnect", CHAT), ("native/disconnect", RESPONSES)] {
        let stand = Stand::new(cell, 8192).await;
        // Keep the actual gateway body in the transport. A buffer-and-replay
        // middleware would already have acknowledged every byte to the gateway.
        let mut completed_tool = String::new();
        for i in 0..24 {
            let id = format!("item-{i}");
            let call_id = format!("fixture-action-{i}");
            let args = json!({"value":"x".repeat(256 * 1024)}).to_string();
            completed_tool += &event(
                json!({"type":"response.output_item.added","item":{"type":"function_call","id":id,"call_id":call_id,"name":"lookup"}}),
            );
            completed_tool += &event(
                json!({"type":"response.output_item.done","item":{"type":"function_call","id":id,"call_id":call_id,"name":"lookup","arguments":args}}),
            );
        }
        completed_tool += "data: [DONE]\n\n";
        let control = Stand::new(cell, 8192).await;
        control.script(vec![sse(completed_tool.clone())]).await;
        let full = control
            .call(
                endpoint,
                window_body(endpoint, &window_history(false), 730),
                LoopMode::Off,
            )
            .await;
        let action = full.frames.first().and_then(|v| {
            v.pointer("/choices/0/message/tool_calls/0")
                .or_else(|| v.pointer("/output/0"))
        });
        c.that(
            case,
            "complete control has a callable action",
            action.is_some_and(|v| {
                let args = v
                    .pointer("/function/arguments")
                    .or_else(|| v.get("arguments"))
                    .and_then(Value::as_str);
                let id = if endpoint == CHAT {
                    &v["id"]
                } else {
                    &v["call_id"]
                };
                id == "fixture-action-0"
                    && args.is_some_and(|a| {
                        a.len() > 256 * 1024 && serde_json::from_str::<Value>(a).is_ok()
                    })
            }),
        );
        control.sends(c, case, 1).await;
        let successful: i64 = control
            .db
            .connection()
            .query_row(
                "SELECT count(*) FROM usage_history WHERE status='succeeded'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        c.that(case, "full body recorded successful", successful == 1);
        stand.script(vec![sse(completed_tool)]).await;
        let app = stand.app(LoopMode::Off);
        let listener = TcpListener::from_std(local_listener()).expect("loopback client listener");
        let address: SocketAddr = listener.local_addr().expect("client address");
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let mut req = window_body(endpoint, &window_history(false), 730);
        req["model"] = if cell.auto {
            json!("heterion-router/auto")
        } else {
            json!("codex/gpt-5.6-sol")
        };
        let payload = req.to_string();
        let mut client = TcpStream::connect(address)
            .await
            .expect("raw loopback client");
        let header = format!(
            "POST {endpoint} HTTP/1.1\r\nHost: {address}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            payload.len()
        );
        client
            .write_all(header.as_bytes())
            .await
            .expect("send headers");
        client
            .write_all(payload.as_bytes())
            .await
            .expect("send body");
        let received = timeout(DEADLINE, async {
            let mut wire = Vec::new();
            let mut buf = [0; 1024];
            loop {
                let n = client.read(&mut buf).await.expect("receive prefix");
                if n == 0 {
                    return false;
                }
                wire.extend_from_slice(&buf[..n]);
                if let Some(header_end) = wire.windows(4).position(|w| w == b"\r\n\r\n") {
                    let headers =
                        std::str::from_utf8(&wire[..header_end]).expect("HTTP header encoding");
                    let body = &wire[header_end + 4..];
                    let (length, body) = if let Some(len) = headers
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length: "))
                    {
                        (len.parse::<usize>().unwrap(), body)
                    } else {
                        assert!(headers.contains("transfer-encoding: chunked"));
                        let Some(end) = body.windows(2).position(|w| w == b"\r\n") else {
                            continue;
                        };
                        (
                            usize::from_str_radix(std::str::from_utf8(&body[..end]).unwrap(), 16)
                                .unwrap(),
                            &body[end + 2..],
                        )
                    };
                    if body.len() >= 512 {
                        return wire.starts_with(b"HTTP/1.1 200 ")
                            && body.starts_with(b"{")
                            && body.len() < length
                            && serde_json::from_slice::<Value>(body).is_err();
                    }
                }
            }
        })
        .await
        .expect("response prefix deadline");
        c.that(
            case,
            "client read a successful-status JSON prefix, not a complete dispatchable reply",
            received,
        );
        drop(client);
        timeout(DEADLINE, async {
            while stand
                .db
                .connection()
                .query_row("SELECT count(*) FROM usage_history", [], |row| {
                    row.get::<_, i64>(0)
                })
                .unwrap()
                == 0
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("accounting after disconnect");
        server.abort();
        let _ = server.await;
        let abandoned: i64 = stand.db.connection().query_row("SELECT count(*) FROM usage_history WHERE status='failed' AND error_code='response_body_abandoned'", [], |row| row.get(0)).unwrap();
        c.that(case, "abandoned body reason recorded", abandoned == 1);
        stand.sends(c, case, 1).await;
        failed_usage(&stand, c, case);
    }
}

macro_rules! matrix {
    ($module:ident, $auto:literal, $stream:literal) => {
        mod $module {
            use super::*;
            const CELL: Cell = Cell {
                auto: $auto,
                stream: $stream,
            };
            macro_rules! scenario {
                ($test:ident, $run:ident) => {
                    #[tokio::test]
                    async fn $test() {
                        let mut checks = Checks::default();
                        $run(CELL, &mut checks).await;
                        assert!(checks.0.is_empty(), "{}", checks.0.join("\n"));
                    }
                };
            }
            scenario!(s1_loops, loops);
            scenario!(s2_false_positive_controls, controls);
            scenario!(s3_window_and_groups, context);
            scenario!(s4_before_output_overflow, overflow);
            scenario!(s5_other_http_400, other_400);
            scenario!(s6_after_output_failure, partial);
        }
    };
}

matrix!(direct_normal, false, false);
matrix!(direct_sse, false, true);
matrix!(auto_normal, true, false);
matrix!(auto_sse, true, true);
