//! Codex OAuth pool, end to end through the router.
//!
//! The unit tests in codex.rs prove the executor's own contract. These tests
//! add the layer above it: a model reference routed to the codex backend, the
//! router's breaker and its model-scoped 429 cooldown.

use std::collections::HashMap;
use std::sync::Arc;

use heterion_router_core::{ChatCompletionRequest, GatewayError};
use heterion_router_gateway::{
    backend::ChatBackend,
    codex::{CodexBackend, CodexCredential},
    routing::RoutingBackend,
};
use heterion_router_routing::Router;
use heterion_router_routing::breaker::BreakerState;
use serde_json::{Value, json};
use wiremock::matchers::{header, method};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn credential(account: &str) -> CodexCredential {
    CodexCredential {
        connection_id: Some(format!("conn-{account}")),
        token: format!("tok-{account}"),
        refresh_token: None,
        expires_at: Some("2999-01-01T00:00:00.000Z".to_string()),
        account_id: account.to_string(),
        proxy_url: None,
    }
}

fn request() -> ChatCompletionRequest {
    serde_json::from_value(json!({
        "model": "codex/gpt-5.6-sol",
        "messages": [{"role": "user", "content": "hello"}]
    }))
    .unwrap()
}

/// One SSE answer: the upstream only speaks streams (measured 2026-12-11:
/// a non-streaming request is refused with "Stream must be set to true").
fn sse_completion(text: &str) -> String {
    format!(
        "data: {{\"type\":\"response.output_text.delta\",\"delta\":{}}}\n\ndata: [DONE]\n\n",
        json!(text)
    )
}

fn text_of(response: &heterion_router_core::ChatCompletionResponse) -> String {
    response.choices[0]
        .message
        .content
        .as_ref()
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn routing_with(codex: CodexBackend) -> RoutingBackend {
    let mut backends: HashMap<String, Arc<dyn ChatBackend>> = HashMap::new();
    backends.insert("codex".to_string(), Arc::new(codex));
    RoutingBackend::new(backends, Router::new(vec![], vec![]))
}

/// The pool rotates inside the executor, and the model stays served: the
/// client sees an answer, not the first account's 429.
#[tokio::test]
async fn a_codex_account_pool_rotates_without_taking_the_model_down() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(header("chatgpt-account-id", "acct-a"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after", "30")
                .set_body_string("quota spent"),
        )
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(header("chatgpt-account-id", "acct-b"))
        .respond_with(ResponseTemplate::new(200).set_body_string(sse_completion("from-b")))
        .mount(&upstream)
        .await;

    let codex = CodexBackend::with_credentials(
        format!("{}/codex/responses", upstream.uri()),
        vec![credential("acct-a"), credential("acct-b")],
    )
    .unwrap();
    let routing = routing_with(codex);

    let first = routing.complete(request()).await.unwrap();
    let second = routing.complete(request()).await.unwrap();
    assert_eq!(text_of(&first), "from-b");
    assert_eq!(text_of(&second), "from-b");

    let sent = upstream.received_requests().await.unwrap();
    let to_a = sent
        .iter()
        .filter(|request| {
            request
                .headers
                .get("chatgpt-account-id")
                .and_then(|value| value.to_str().ok())
                == Some("acct-a")
        })
        .count();
    assert_eq!(to_a, 1, "the cooling account must not be retried");
}

/// A dead proxy is an egress failure, not a provider outage: with a breaker
/// threshold of one, a single misclassification would take the model down.
#[tokio::test]
async fn proxy_failure_does_not_trip_the_breaker() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(header("chatgpt-account-id", "acct-b"))
        .respond_with(ResponseTemplate::new(200).set_body_string(sse_completion("from-b")))
        .mount(&upstream)
        .await;

    let mut proxied = credential("acct-a");
    proxied.proxy_url = Some("http://127.0.0.1:1".to_string());
    let codex = CodexBackend::with_credentials(
        format!("{}/codex/responses", upstream.uri()),
        vec![proxied, credential("acct-b")],
    )
    .unwrap();

    let mut backends: HashMap<String, Arc<dyn ChatBackend>> = HashMap::new();
    backends.insert("codex".to_string(), Arc::new(codex));
    let routing =
        RoutingBackend::with_breaker_settings(backends, Router::new(vec![], vec![]), 1, 60);

    let first = routing.complete(request()).await.unwrap();
    let second = routing.complete(request()).await.unwrap();
    assert_eq!(text_of(&first), "from-b");
    assert_eq!(text_of(&second), "from-b");

    let state = routing.breakers().lock().unwrap().state("codex");
    assert_eq!(
        state,
        BreakerState::Closed,
        "an egress failure must not open the provider breaker"
    );
}

/// When the whole pool is rate-limited the 429 reaches the client with the
/// longest Retry-After, and the cooldown lands on the model, not the
/// provider: sibling models stay reachable.
#[tokio::test]
async fn all_accounts_exhausted_records_a_model_scoped_cooldown() {
    let upstream = MockServer::start().await;
    for (account, after) in [("acct-a", "30"), ("acct-b", "120")] {
        Mock::given(method("POST"))
            .and(header("chatgpt-account-id", account))
            .respond_with(
                ResponseTemplate::new(429)
                    .insert_header("retry-after", after)
                    .set_body_string("quota spent"),
            )
            .mount(&upstream)
            .await;
    }

    let codex = CodexBackend::with_credentials(
        format!("{}/codex/responses", upstream.uri()),
        vec![credential("acct-a"), credential("acct-b")],
    )
    .unwrap();
    let routing = routing_with(codex);

    let error = routing.complete(request()).await.unwrap_err();
    let message = match error {
        GatewayError::Upstream(message) => message,
        other => panic!("expected an upstream refusal, got {other:?}"),
    };
    assert!(
        message.contains("120"),
        "the longest Retry-After must reach the client: {message}"
    );

    assert!(
        routing
            .cooldowns()
            .is_in_cooldown("codex", Some("gpt-5.6-sol")),
        "the rate-limited model must be in cooldown"
    );
    assert!(
        !routing.cooldowns().is_in_cooldown("codex", None),
        "a model-scoped 429 must not put the whole provider in cooldown"
    );
}
