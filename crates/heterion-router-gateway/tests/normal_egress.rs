//! D19 NORMAL — independent routing and Codex egress regressions.
//!
//! Every scenario uses an in-memory database, synthetic credentials, local
//! loopback wiremock stubs and no external network or live gateway. The tests
//! pin contracts from AGENTS.md and 03-ENGINEERING.md at the gateway/router
//! seam rather than duplicating the existing executor-level tests:
//!
//! - model-scoped 429 honours a real Retry-After header and never penalises
//!   quality (score stays 1.0, no probation);
//! - the direct `provider/model` path is not gated by an active cooldown,
//!   even when that cooldown was established through a failover combo;
//! - 402 and 403 freeze the provider (siblings skipped) and leave the breaker
//!   closed;
//! - keyless gateway traffic carries no Authorization header;
//! - a Codex account with a dead pinned proxy fails closed as HTTP 502
//!   `egress_unavailable`, makes zero direct upstream calls and never trips
//!   the breaker;
//! - two concurrent 401s share one refresh under the account lock and persist
//!   the rotated pair to the in-memory row;
//! - invalid_grant never deletes or rewrites the provider_connections row and
//!   quarantines the account after one refresh attempt.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use heterion_router_core::{ChatCompletionRequest, ChatCompletionResponse, GatewayError};
use heterion_router_db::{Db, repos};
use heterion_router_gateway::{
    AppState,
    backend::ChatBackend,
    build_router_with_state,
    codex::{CodexBackend, CodexCredential, RefreshCallback},
    openai::ProviderOpenAiBackend,
    routing::RoutingBackend,
};
use heterion_router_providers::ProviderRegistry;
use heterion_router_routing::{Router, breaker::BreakerState};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn database() -> Arc<Db> {
    let db = Db::open_in_memory().unwrap();
    db.migrate().unwrap();
    Arc::new(db)
}

fn chat_request(model: &str) -> ChatCompletionRequest {
    serde_json::from_value(json!({
        "model": model,
        "messages": [{"role": "user", "content": "hello"}]
    }))
    .unwrap()
}

fn openai_ok(text: &str) -> Value {
    json!({
        "id": "chatcmpl-fixture",
        "object": "chat.completion",
        "created": 1,
        "model": "fixture",
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": text},
            "finish_reason": "stop"
        }],
        "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
    })
}

fn sse_completion(text: &str) -> String {
    format!(
        "data: {{\"type\":\"response.output_text.delta\",\"delta\":{}}}\n\ndata: [DONE]\n\n",
        json!(text)
    )
}

fn text_of(response: &ChatCompletionResponse) -> String {
    response.choices[0]
        .message
        .content
        .as_ref()
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn provider_backend(provider: &str, server: &MockServer, tokens: &[&str]) -> Arc<dyn ChatBackend> {
    Arc::new(
        ProviderOpenAiBackend::new(
            provider.to_string(),
            format!("{}/v1/chat/completions", server.uri()),
            tokens.iter().map(|token| (*token).to_string()).collect(),
        )
        .unwrap(),
    )
}

fn seed_combo(db: &Db, name: &str, entries: &[(&str, &str, &str)]) {
    let models: Vec<Value> = entries
        .iter()
        .map(|(provider, model, id)| {
            json!({
                "kind": "model",
                "id": id,
                "providerId": provider,
                "model": model,
                "weight": 0
            })
        })
        .collect();
    let guard = db.connection();
    repos::upsert_combo(
        &guard,
        &repos::ComboRow {
            id: format!("fixture-combo-{name}"),
            name: name.to_string(),
            data: json!({
                "strategy": "priority",
                "isHidden": false,
                "models": models
            })
            .to_string(),
            sort_order: 0,
            active: true,
        },
    )
    .unwrap();
}

fn combo_routing(db: Arc<Db>, backends: HashMap<String, Arc<dyn ChatBackend>>) -> RoutingBackend {
    RoutingBackend::new(backends, Router::new(vec![], vec![]))
        .with_combo_source(db, Arc::new(ProviderRegistry::load()))
        .with_rotation(false)
}

fn connection_row(id: &str, token: &str, refresh: &str) -> repos::ConnectionRow {
    repos::ConnectionRow {
        id: id.to_string(),
        provider: "codex".to_string(),
        auth_type: Some("oauth".to_string()),
        name: Some("Synthetic Codex".to_string()),
        email: None,
        priority: 10,
        is_active: true,
        access_token: Some(token.to_string()),
        refresh_token: Some(refresh.to_string()),
        expires_at: Some("2999-01-01 00:00:00".to_string()),
        api_key: None,
        proxy_url: None,
        proxy_enabled: true,
        provider_specific_data: None,
    }
}

fn codex_credential(
    connection_id: &str,
    account_id: &str,
    token: &str,
    refresh_token: Option<&str>,
    proxy_url: Option<String>,
) -> CodexCredential {
    CodexCredential {
        connection_id: Some(connection_id.to_string()),
        token: token.to_string(),
        refresh_token: refresh_token.map(str::to_string),
        expires_at: Some("2999-01-01T00:00:00.000Z".to_string()),
        account_id: account_id.to_string(),
        proxy_url,
    }
}

async fn post_chat(app: &axum::Router, payload: Value) -> (StatusCode, Value, String) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("content-type", "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let raw = String::from_utf8_lossy(&bytes).to_string();
    let parsed: Value = serde_json::from_str(&raw)
        .unwrap_or_else(|error| panic!("response is not JSON ({error}): {raw}"));
    (status, parsed, raw)
}

/// A 429 carrying a real Retry-After header through the HTTP executor reaches
/// the router as a 300s model-scoped cooldown and never touches the quality
/// score or probation (QualityScore stays 1.0, no -0.3 penalty).
#[tokio::test]
async fn model_429_honours_real_retry_after_without_quality_penalty() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after", "300")
                .set_body_json(json!({"error": {"message": "synthetic quota"}})),
        )
        .mount(&server)
        .await;

    let mut backends: HashMap<String, Arc<dyn ChatBackend>> = HashMap::new();
    backends.insert(
        "gemini".to_string(),
        provider_backend("gemini", &server, &["fixture-gemini-key"]),
    );
    let routing = RoutingBackend::new(backends, Router::new(vec![], vec![])).with_rotation(false);

    let error = routing
        .complete(chat_request("gemini/gemini-3-flash-preview"))
        .await
        .unwrap_err();
    let message = error.to_string();
    assert!(
        message.contains("retry-after: 300"),
        "the real Retry-After header must reach the gateway error: {message}"
    );

    let remaining = routing
        .cooldowns()
        .get_cooldown_remaining("gemini", Some("gemini-3-flash-preview"))
        .expect("the rate-limited model must carry a cooldown");
    assert!(
        remaining >= Duration::from_secs(290) && remaining <= Duration::from_secs(300),
        "the requested Retry-After must set the model cooldown, got {remaining:?}"
    );
    assert!(
        !routing.cooldowns().is_in_cooldown("gemini", None),
        "a 429 is model-scoped, never provider-scoped"
    );
    assert!(
        !routing
            .cooldowns()
            .is_in_cooldown("gemini", Some("gemini-3-flash-sibling")),
        "a sibling model must remain available"
    );
    assert_eq!(
        routing
            .quality_tracker()
            .get_score("gemini-3-flash-preview"),
        1.0,
        "a 429 must not apply the -0.3 quality penalty"
    );
    assert!(
        !routing
            .quality_tracker()
            .is_in_probation("gemini-3-flash-preview"),
        "a 429 must not place the model into 15-minute probation"
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

/// A cooldown recorded by the failover ladder does not gate the explicit
/// direct `provider/model` path: the client named the model and it is called
/// again instead of being answered by a sibling.
#[tokio::test]
async fn direct_provider_model_is_not_gated_by_ladder_cooldown() {
    let db = database();
    seed_combo(
        &db,
        "fixture-failover",
        &[
            ("gemini", "gemini-3-flash-preview", "primary"),
            ("agentrouter", "synthetic-fallback", "fallback"),
        ],
    );

    let gemini_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after", "300")
                .set_body_string("synthetic quota"),
        )
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&gemini_server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(openai_ok("direct served")))
        .with_priority(2)
        .mount(&gemini_server)
        .await;

    let agent_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(openai_ok("fallback served")))
        .mount(&agent_server)
        .await;

    let mut backends: HashMap<String, Arc<dyn ChatBackend>> = HashMap::new();
    backends.insert(
        "gemini".to_string(),
        provider_backend("gemini", &gemini_server, &["fixture-gemini-key"]),
    );
    backends.insert(
        "agentrouter".to_string(),
        provider_backend("agentrouter", &agent_server, &["fixture-agent-key"]),
    );
    let routing = combo_routing(Arc::clone(&db), backends);

    let combo = routing
        .complete(chat_request("fixture-failover"))
        .await
        .expect("the sibling in the combo serves after the model-scoped 429");
    assert_eq!(text_of(&combo), "fallback served");
    assert!(
        routing
            .cooldowns()
            .is_in_cooldown("gemini", Some("gemini-3-flash-preview")),
        "the ladder must record the model-scoped cooldown"
    );

    let direct = routing
        .complete(chat_request("gemini/gemini-3-flash-preview"))
        .await
        .expect("a direct provider/model request must bypass the cooldown gate");
    assert_eq!(text_of(&direct), "direct served");
    assert_eq!(
        gemini_server.received_requests().await.unwrap().len(),
        2,
        "the direct request must reach the named model again despite its cooldown"
    );
    assert_eq!(agent_server.received_requests().await.unwrap().len(), 1);
}

async fn assert_provider_freeze(status: u16) {
    let db = database();
    seed_combo(
        &db,
        "fixture-freeze",
        &[
            ("gemini", "synthetic-first", "first"),
            ("gemini", "synthetic-sibling", "sibling"),
            ("agentrouter", "synthetic-fallback", "fallback"),
        ],
    );

    let gemini_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(status)
                .set_body_json(json!({"error": {"message": "synthetic balance refusal"}})),
        )
        .mount(&gemini_server)
        .await;

    let agent_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(openai_ok("fallback served")))
        .mount(&agent_server)
        .await;

    let mut backends: HashMap<String, Arc<dyn ChatBackend>> = HashMap::new();
    backends.insert(
        "gemini".to_string(),
        provider_backend("gemini", &gemini_server, &["fixture-gemini-key"]),
    );
    backends.insert(
        "agentrouter".to_string(),
        provider_backend("agentrouter", &agent_server, &["fixture-agent-key"]),
    );
    let routing = combo_routing(Arc::clone(&db), backends);

    let response = routing
        .complete(chat_request("fixture-freeze"))
        .await
        .unwrap_or_else(|error| panic!("fallback must serve after {status}: {error}"));
    assert_eq!(text_of(&response), "fallback served");

    assert!(
        routing.cooldowns().is_in_cooldown("gemini", None),
        "{status} must freeze the provider, not only the model"
    );
    assert!(
        routing
            .cooldowns()
            .is_in_cooldown("gemini", Some("synthetic-first")),
        "{status} must cover the refused model"
    );
    assert!(
        routing
            .cooldowns()
            .is_in_cooldown("gemini", Some("synthetic-sibling")),
        "{status} must cover the sibling model as well"
    );
    assert!(
        routing
            .cooldowns()
            .get_cooldown_remaining("gemini", None)
            .is_some_and(|remaining| remaining > Duration::from_secs(3000)),
        "{status} must install the long balance freeze"
    );
    assert_eq!(
        routing.breakers().lock().unwrap().state("gemini"),
        BreakerState::Closed,
        "{status} must not trip the provider breaker"
    );
    assert_eq!(
        gemini_server.received_requests().await.unwrap().len(),
        1,
        "the sibling on the frozen provider must be skipped"
    );
    assert_eq!(agent_server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn provider_402_freezes_the_whole_provider_and_skips_siblings() {
    assert_provider_freeze(402).await;
}

#[tokio::test]
async fn provider_403_freezes_the_whole_provider_and_skips_siblings() {
    assert_provider_freeze(403).await;
}

/// Keyless traffic through the full gateway surface must reach the upstream
/// with no Authorization header at all.
#[tokio::test]
async fn keyless_gateway_request_sends_no_authorization_header() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(openai_ok("keyless served")))
        .mount(&server)
        .await;

    let backend = Arc::new(
        ProviderOpenAiBackend::new(
            "pollinations".to_string(),
            format!("{}/v1/chat/completions", server.uri()),
            Vec::new(),
        )
        .unwrap(),
    );
    assert_eq!(backend.token_count(), 0);
    let mut backends: HashMap<String, Arc<dyn ChatBackend>> = HashMap::new();
    backends.insert("pollinations".to_string(), backend);
    let routing: Arc<dyn ChatBackend> =
        Arc::new(RoutingBackend::new(backends, Router::new(vec![], vec![])));
    let app = build_router_with_state(AppState::with_db(routing, database()));

    let (status, payload, _) = post_chat(
        &app,
        json!({
            "model": "pollinations/synthetic-keyless",
            "messages": [{"role": "user", "content": "hello"}]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{payload}");
    assert_eq!(
        payload["choices"][0]["message"]["content"],
        "keyless served"
    );

    let sent = server.received_requests().await.unwrap();
    assert_eq!(sent.len(), 1);
    assert!(
        sent[0].headers.get("authorization").is_none(),
        "a keyless backend must not receive Authorization, got {:?}",
        sent[0].headers.get("authorization")
    );
}

/// A proxied Codex account whose pinned egress is dead fails closed: the
/// client sees HTTP 502 with `egress_unavailable`, the configured upstream
/// receives zero direct requests, and a threshold-1 breaker stays closed.
#[tokio::test]
async fn codex_egress_failure_is_fail_closed_502_without_breaker_or_direct_fallback() {
    let upstream = MockServer::start().await;
    let dead_port = {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        listener.local_addr().unwrap().port()
    };
    let credential = codex_credential(
        "conn-egress",
        "acct-egress",
        "fixture-token-egress",
        None,
        Some(format!("http://127.0.0.1:{dead_port}")),
    );
    let codex = CodexBackend::with_credentials(
        format!("{}/codex/responses", upstream.uri()),
        vec![credential],
    )
    .unwrap();
    let mut backends: HashMap<String, Arc<dyn ChatBackend>> = HashMap::new();
    backends.insert("codex".to_string(), Arc::new(codex));
    let routing = Arc::new(
        RoutingBackend::with_breaker_settings(backends, Router::new(vec![], vec![]), 1, 60)
            .with_rotation(false),
    );
    let backend: Arc<dyn ChatBackend> = routing.clone();
    let app = build_router_with_state(AppState::with_db(backend, database()));
    let body = json!({
        "model": "codex/gpt-5.6-sol",
        "messages": [{"role": "user", "content": "hello"}]
    });

    let (status, payload, raw) = post_chat(&app, body.clone()).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{raw}");
    assert_eq!(payload["error"]["type"], "egress_unavailable", "{raw}");
    assert_eq!(payload["error"]["code"], "egress_unavailable", "{raw}");
    assert_eq!(payload["error"]["message"], "egress unavailable", "{raw}");
    assert!(
        !raw.contains(&dead_port.to_string()),
        "the proxy endpoint must not leak into the response: {raw}"
    );
    assert!(
        upstream.received_requests().await.unwrap().is_empty(),
        "a proxied account must never fall back to a direct request"
    );
    assert_eq!(
        routing.breakers().lock().unwrap().state("codex"),
        BreakerState::Closed,
        "an egress failure must not trip the provider breaker"
    );
    assert_eq!(
        routing.quality_tracker().get_score("gpt-5.6-sol"),
        1.0,
        "an egress failure must not penalise model quality"
    );
    assert!(
        !routing.quality_tracker().is_in_probation("gpt-5.6-sol"),
        "an egress failure must not put the model in probation"
    );

    // A second request must still avoid the direct upstream and keep the
    // breaker closed while the account remains fail-closed.
    let (second_status, _, _) = post_chat(&app, body).await;
    assert_eq!(second_status, StatusCode::BAD_GATEWAY);
    assert!(upstream.received_requests().await.unwrap().is_empty());
    assert_eq!(
        routing.breakers().lock().unwrap().state("codex"),
        BreakerState::Closed
    );
}

/// Two concurrent 401 responses for one account share a single refresh under
/// the per-account lock; both retries use the fresh token and the rotated pair
/// is persisted to the in-memory provider_connections row once.
#[tokio::test]
async fn concurrent_401s_share_one_locked_refresh_and_persist_rotated_tokens() {
    let db = database();
    {
        let guard = db.connection();
        repos::upsert_connection(
            &guard,
            &connection_row(
                "conn-refresh",
                "fixture-access-stale",
                "fixture-refresh-initial",
            ),
        )
        .unwrap();
    }

    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/codex/responses"))
        .and(header("authorization", "Bearer fixture-access-stale"))
        .respond_with(
            ResponseTemplate::new(401)
                .set_delay(Duration::from_millis(80))
                .set_body_string("token expired"),
        )
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/codex/responses"))
        .and(header("authorization", "Bearer fixture-access-fresh"))
        .respond_with(
            ResponseTemplate::new(200).set_body_string(sse_completion("refreshed answer")),
        )
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_millis(150))
                .set_body_json(json!({
                    "access_token": "fixture-access-fresh",
                    "refresh_token": "fixture-refresh-rotated",
                    "expires_in": 3600
                })),
        )
        .mount(&upstream)
        .await;

    type RefreshEntry = (String, String, Option<String>);
    let callbacks: Arc<Mutex<Vec<RefreshEntry>>> = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&callbacks);
    let callback_db = Arc::clone(&db);
    let callback: RefreshCallback = Arc::new(move |connection_id, token, refresh, expires| {
        captured.lock().unwrap().push((
            connection_id.to_string(),
            token.to_string(),
            refresh.map(str::to_string),
        ));
        let guard = callback_db.connection();
        repos::update_connection_tokens(&guard, connection_id, token, refresh, expires)
            .map_err(|error| error.to_string())
    });
    let credential = codex_credential(
        "conn-refresh",
        "acct-refresh",
        "fixture-access-stale",
        Some("fixture-refresh-initial"),
        None,
    );
    let backend = Arc::new(
        CodexBackend::with_credentials(
            format!("{}/codex/responses", upstream.uri()),
            vec![credential],
        )
        .unwrap()
        .with_auth_url(upstream.uri())
        .with_refresh_callback(callback),
    );

    let (first, second) = futures::future::join(
        backend.complete(chat_request("codex/gpt-5.6-sol")),
        backend.complete(chat_request("codex/gpt-5.6-sol")),
    )
    .await;
    assert_eq!(text_of(&first.unwrap()), "refreshed answer");
    assert_eq!(text_of(&second.unwrap()), "refreshed answer");

    assert_eq!(
        callbacks.lock().unwrap().len(),
        1,
        "two concurrent 401s must share exactly one refresh"
    );
    let sent = upstream.received_requests().await.unwrap();
    let refresh_calls = sent
        .iter()
        .filter(|request| request.url.path() == "/oauth/token")
        .count();
    assert_eq!(refresh_calls, 1, "only one token endpoint call is allowed");
    let fresh_calls = sent
        .iter()
        .filter(|request| {
            request.url.path() == "/codex/responses"
                && request
                    .headers
                    .get("authorization")
                    .and_then(|value| value.to_str().ok())
                    == Some("Bearer fixture-access-fresh")
        })
        .count();
    assert_eq!(
        fresh_calls, 2,
        "both requests retry once with the fresh token"
    );

    let stored = {
        let guard = db.connection();
        repos::get_connection(&guard, "conn-refresh")
            .unwrap()
            .expect("the connection row must remain")
    };
    assert_eq!(stored.access_token.as_deref(), Some("fixture-access-fresh"));
    assert_eq!(
        stored.refresh_token.as_deref(),
        Some("fixture-refresh-rotated")
    );
}

/// invalid_grant is terminal for one grant without deleting the row: the
/// refresh callback never runs, the stored credentials stay unchanged, and the
/// quarantined account is not contacted again.
#[tokio::test]
async fn invalid_grant_preserves_connection_row_and_stops_upstream_retries() {
    let db = database();
    {
        let guard = db.connection();
        repos::upsert_connection(
            &guard,
            &connection_row(
                "conn-dead-grant",
                "fixture-access-dead",
                "fixture-refresh-dead",
            ),
        )
        .unwrap();
    }

    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/codex/responses"))
        .and(header("authorization", "Bearer fixture-access-dead"))
        .respond_with(ResponseTemplate::new(401).set_body_string("token expired"))
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "error": "invalid_grant",
            "error_description": "synthetic revoked grant"
        })))
        .mount(&upstream)
        .await;

    let callbacks: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&callbacks);
    let callback: RefreshCallback = Arc::new(move |connection_id, token, _refresh, _expires| {
        captured
            .lock()
            .unwrap()
            .push(format!("{connection_id}:{token}"));
        Ok(())
    });
    let credential = codex_credential(
        "conn-dead-grant",
        "acct-dead-grant",
        "fixture-access-dead",
        Some("fixture-refresh-dead"),
        None,
    );
    let backend = CodexBackend::with_credentials(
        format!("{}/codex/responses", upstream.uri()),
        vec![credential],
    )
    .unwrap()
    .with_auth_url(upstream.uri())
    .with_refresh_callback(callback);

    let error = backend
        .complete(chat_request("codex/gpt-5.6-sol"))
        .await
        .unwrap_err();
    assert!(
        matches!(error, GatewayError::Upstream(_)),
        "invalid_grant must surface as an upstream refusal, got {error:?}"
    );
    assert!(
        callbacks.lock().unwrap().is_empty(),
        "a failed refresh must not invoke the persistence callback"
    );

    let stored = {
        let guard = db.connection();
        repos::get_connection(&guard, "conn-dead-grant")
            .unwrap()
            .expect("invalid_grant must not delete the provider_connections row")
    };
    assert_eq!(stored.access_token.as_deref(), Some("fixture-access-dead"));
    assert_eq!(
        stored.refresh_token.as_deref(),
        Some("fixture-refresh-dead")
    );
    assert_eq!(stored.auth_type.as_deref(), Some("oauth"));
    assert!(stored.is_active);

    let before_retry = upstream.received_requests().await.unwrap().len();
    assert_eq!(
        before_retry
            .checked_sub(2)
            .expect("one responses call plus one refresh call"),
        0,
        "the first request must make one upstream call and one refresh attempt"
    );

    let again = backend
        .complete(chat_request("codex/gpt-5.6-sol"))
        .await
        .unwrap_err();
    assert!(
        matches!(again, GatewayError::Upstream(_)),
        "a quarantined account must stay unavailable, got {again:?}"
    );
    let sent = upstream.received_requests().await.unwrap();
    assert_eq!(
        sent.iter()
            .filter(|request| request.url.path() == "/codex/responses")
            .count(),
        1,
        "the quarantined account must not be retried upstream"
    );
    assert_eq!(
        sent.iter()
            .filter(|request| request.url.path() == "/oauth/token")
            .count(),
        1,
        "invalid_grant must not trigger a refresh loop"
    );
    assert!(callbacks.lock().unwrap().is_empty());
}
