//! R0 — the isolated stand.
//!
//! One loopback HTTP edge over a synthetic upstream, an in-memory database and
//! a fresh data directory. Nothing here reads the production data dir, the
//! production ports (:20128, :20129) or a real platform: every upstream call
//! lands on wiremock.
//!
//! The stand is what the R0 matrix is measured on: text, tools and vision
//! requests, the candidates/attempts the Auto plan chose, the reasons a
//! candidate was excluded, the latency and the cache-read the upstream
//! reported.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::Instant;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use futures::StreamExt;
use heterion_router_db::{
    Db,
    repos::{NewApiKey, api_key_hash, insert_full_api_key},
};
use heterion_router_gateway::{
    AppState, backend::ChatBackend, build_router_with_state, openai::ProviderOpenAiBackend,
    routing::RoutingBackend,
};
use heterion_router_providers::ProviderRegistry;
use heterion_router_routing::Router;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const STAND_KEY: &str = "stand-secret";
const UPSTREAM_KEY: &str = "stand-upstream-token";

static STAND_INDEX: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

struct Stand {
    router: axum::Router,
    routing: Arc<RoutingBackend>,
    db: Arc<Db>,
    upstream: MockServer,
    data_dir: std::path::PathBuf,
    api_key_id: String,
}

/// A completion the stand upstream answers with; the cache-read is part of the
/// payload so the matrix can prove it was attributed rather than invented.
fn completion() -> Value {
    json!({
        "id": "cmpl-stand",
        "object": "chat.completion",
        "created": 1,
        "model": "stand-text",
        "choices": [{
            "index": 0,
            "message": { "role": "assistant", "content": "pong" },
            "finish_reason": "stop"
        }],
        "usage": {
            "prompt_tokens": 100,
            "completion_tokens": 2,
            "total_tokens": 102,
            "prompt_tokens_details": { "cached_tokens": 64 }
        }
    })
}

async fn stand() -> Stand {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(completion()))
        .mount(&upstream)
        .await;
    // The streaming path of the same upstream.
    Mock::given(method("POST"))
        .and(path("/stream/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(
                    "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"stand-stream\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"hi\"},\"finish_reason\":null}]}\n\ndata: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"stand-stream\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
                ),
        )
        .mount(&upstream)
        .await;

    let db = Arc::new(Db::open_in_memory().unwrap());
    db.migrate().unwrap();
    let api_key_id = "stand-key".to_string();
    {
        let guard = db.connection();
        insert_full_api_key(
            &guard,
            &NewApiKey {
                id: api_key_id.clone(),
                name: "stand".to_string(),
                key: STAND_KEY.to_string(),
                key_prefix: "stand".to_string(),
                key_hash: api_key_hash(STAND_KEY),
                allowed_models: json!(["*"]).to_string(),
                scopes: json!(["all"]).to_string(),
            },
        )
        .unwrap();
    }

    let mut backends: HashMap<String, Arc<dyn ChatBackend>> = HashMap::new();
    let chat_url = format!("{}/v1/chat/completions", upstream.uri());
    let stream_url = format!("{}/stream/v1/chat/completions", upstream.uri());
    backends.insert(
        "stand-free".to_string(),
        Arc::new(
            ProviderOpenAiBackend::new(
                "stand-free".to_string(),
                chat_url,
                vec![UPSTREAM_KEY.to_string()],
            )
            .unwrap(),
        ),
    );
    backends.insert(
        "stand-stream".to_string(),
        Arc::new(
            ProviderOpenAiBackend::new(
                "stand-stream".to_string(),
                stream_url,
                vec![UPSTREAM_KEY.to_string()],
            )
            .unwrap(),
        ),
    );
    // Only the plain provider is in the Auto catalogue: the streaming one is
    // reached by its explicit `provider/model` id, so the matrix does not depend
    // on which tail candidate the spread picks.
    let mut catalog: HashMap<String, Vec<String>> = HashMap::new();
    catalog.insert("stand-free".to_string(), vec!["stand-text".to_string()]);
    // The measured catalogue is only consulted together with a registry;
    // the registry itself contributes no provider that has a stand backend.
    let routing = Arc::new(
        RoutingBackend::new(backends, Router::new(vec![], vec![]))
            .with_combo_source(db.clone(), Arc::new(ProviderRegistry::load()))
            .with_catalog_cache(Arc::new(RwLock::new(catalog))),
    );
    let data_dir = std::env::temp_dir().join(format!(
        "heterion-stand-{}-{}",
        std::process::id(),
        STAND_INDEX.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&data_dir).unwrap();
    let state = AppState::with_db(routing.clone() as Arc<dyn ChatBackend>, db.clone())
        .with_require_auth(true)
        .with_data_dir(data_dir.clone());
    Stand {
        router: build_router_with_state(state),
        routing,
        db,
        upstream,
        data_dir,
        api_key_id,
    }
}

impl Drop for Stand {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.data_dir);
    }
}

async fn calls(stand: &Stand) -> usize {
    stand.upstream.received_requests().await.unwrap().len()
}

fn chat_body(model: &str) -> Value {
    json!({ "model": model, "messages": [{ "role": "user", "content": "ping" }] })
}

fn tools_body(model: &str) -> Value {
    json!({
        "model": model,
        "messages": [{ "role": "user", "content": "read a file" }],
        "tools": [{
            "type": "function",
            "function": {
                "name": "read_file",
                "description": "reads a file",
                "parameters": { "type": "object", "properties": { "path": { "type": "string" } } }
            }
        }]
    })
}

fn vision_body(model: &str) -> Value {
    json!({
        "model": model,
        "messages": [{
            "role": "user",
            "content": [
                { "type": "text", "text": "what is on the picture" },
                { "type": "image_url", "image_url": { "url": "data:image/png;base64,iVBORw0KGgo=" } }
            ]
        }]
    })
}

fn request(body: &Value, key: Option<&str>) -> Request<Body> {
    let mut builder = Request::builder()
        .method("POST")
        .uri("/v1/chat/completions")
        .header("content-type", "application/json");
    if let Some(key) = key {
        builder = builder.header("authorization", format!("Bearer {key}"));
    }
    builder.body(Body::from(body.to_string())).unwrap()
}

fn as_request<B: serde::de::DeserializeOwned>(value: &Value) -> B {
    serde_json::from_value(value.clone()).expect("stand request parses")
}

/// The stand never touches the production ports or the production data dir.
#[tokio::test]
async fn the_stand_is_isolated_from_production() {
    let stand = stand().await;
    assert_ne!(
        stand.data_dir,
        Db::data_dir(),
        "the stand must not share the production data dir"
    );
    let response = stand
        .router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/healthz")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    // The API key the stand seeded is its own, not a production credential.
    assert_eq!(stand.api_key_id, "stand-key");
}

/// Without a bearer the stand refuses; with its own key it serves, and the
/// upstream sees the stand's token, never the client's.
#[tokio::test]
async fn the_stand_refuses_without_a_key_and_serves_with_one() {
    let stand = stand().await;
    let refused = stand
        .router
        .clone()
        .oneshot(request(&chat_body("stand-free/stand-text"), None))
        .await
        .unwrap();
    assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);

    let served = stand
        .router
        .clone()
        .oneshot(request(
            &chat_body("stand-free/stand-text"),
            Some(STAND_KEY),
        ))
        .await
        .unwrap();
    assert_eq!(served.status(), StatusCode::OK);
    let bytes = served.into_body().collect().await.unwrap().to_bytes();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["choices"][0]["message"]["content"], "pong");

    let seen = stand.upstream.received_requests().await.unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(
        seen[0]
            .headers
            .get("authorization")
            .unwrap()
            .to_str()
            .unwrap(),
        format!("Bearer {UPSTREAM_KEY}")
    );
}

/// The measured matrix: text and tools are served, vision is excluded with a
/// named reason, and the cache-read the upstream reported survives.
#[tokio::test]
async fn the_stand_measures_text_tools_vision_and_cache_read() {
    let stand = stand().await;

    let started = Instant::now();
    let text = stand
        .router
        .clone()
        .oneshot(request(&chat_body("auto"), Some(STAND_KEY)))
        .await
        .unwrap();
    let text_latency_ms = started.elapsed().as_millis();
    assert_eq!(text.status(), StatusCode::OK);
    let bytes = text.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes).unwrap()["choices"][0]["message"]["content"],
        "pong"
    );
    // The client body keeps the OpenAI-shaped totals; the cache-read is
    // booked in the journal, where an operator can audit it.
    let (provider, served, cache_read): (Option<String>, Option<String>, i64) = {
        let guard = stand.db.connection();
        guard
            .query_row(
                "SELECT provider, model, tokens_cache_read FROM call_logs ORDER BY rowid DESC LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap()
    };
    assert_eq!(
        cache_read, 64,
        "the upstream cache-read must be attributed, not dropped"
    );
    assert_eq!(provider.as_deref(), Some("stand-free"));

    let tools = stand
        .router
        .clone()
        .oneshot(request(&tools_body("auto"), Some(STAND_KEY)))
        .await
        .unwrap();
    assert_eq!(tools.status(), StatusCode::OK);
    tools.into_body().collect().await.unwrap();

    let before_vision = calls(&stand).await;
    let vision = stand
        .router
        .clone()
        .oneshot(request(&vision_body("auto"), Some(STAND_KEY)))
        .await
        .unwrap();
    assert_ne!(
        vision.status(),
        StatusCode::OK,
        "a text-only pool cannot serve a picture"
    );
    assert_eq!(
        calls(&stand).await,
        before_vision,
        "an excluded candidate must not be called"
    );

    let text_plan = stand
        .routing
        .auto_plan_debug(&as_request(&chat_body("auto")));
    let vision_plan = stand
        .routing
        .auto_plan_debug(&as_request(&vision_body("auto")));
    let vision_reasons: Vec<&str> = vision_plan
        .iter()
        .filter(|row| !row.excluded.is_empty())
        .map(|row| row.excluded.as_str())
        .collect();
    println!(
        "matrix: latency_ms={text_latency_ms} provider={provider:?} served={served:?} cache_read={cache_read} text_candidates={} text_excluded={:?} vision_excluded={:?}",
        text_plan
            .iter()
            .filter(|row| row.excluded.is_empty())
            .count(),
        text_plan
            .iter()
            .filter(|row| !row.excluded.is_empty())
            .map(|row| row.excluded.as_str())
            .collect::<Vec<_>>(),
        vision_reasons
    );
    assert!(
        vision_reasons.contains(&"no_vision"),
        "the vision exclusion must be named, got {vision_reasons:?}"
    );
}

/// A streaming request reaches the first chunk through the stand's own edge.
#[tokio::test]
async fn the_stand_streams_and_measures_ttft() {
    let stand = stand().await;
    let started = Instant::now();
    let response = stand
        .router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {STAND_KEY}"))
                .body(Body::from(
                    json!({
                        "model": "stand-stream/stand-stream",
                        "stream": true,
                        "messages": [{ "role": "user", "content": "ping" }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut stream = response.into_body().into_data_stream();
    let first = stream.next().await.expect("a chunk arrives").unwrap();
    let ttft_ms = started.elapsed().as_millis();
    println!(
        "matrix: stream_ttft_ms={ttft_ms} first_chunk_bytes={}",
        first.len()
    );
    assert!(!first.is_empty());
}
