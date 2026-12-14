//! Codex OAuth pool, end to end through the router.
//!
//! The unit tests in codex.rs prove the executor's own contract. These tests
//! add the layer above it: a model reference routed to the codex backend, the
//! router's breaker and its model-scoped 429 cooldown.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use heterion_router_core::{ChatCompletionRequest, GatewayError};
use heterion_router_db::Db;
use heterion_router_gateway::{
    backend::ChatBackend,
    codex::{CodexBackend, CodexCredential, authorize_url, pkce_pair},
    codex_login::{CodexLoginManager, LoginError},
    routing::RoutingBackend,
};
use heterion_router_routing::Router;
use heterion_router_routing::breaker::BreakerState;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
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

fn query_params(url: &str) -> HashMap<&str, &str> {
    url.split_once('?')
        .map(|(_, query)| {
            query
                .split('&')
                .filter_map(|pair| pair.split_once('='))
                .collect()
        })
        .unwrap_or_default()
}

fn query_param<'a>(url: &'a str, key: &str) -> &'a str {
    query_params(url)
        .get(key)
        .copied()
        .unwrap_or_else(|| panic!("missing {key} in {url}"))
}

fn base64url(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let mut buffer = 0u32;
        for (index, byte) in chunk.iter().enumerate() {
            buffer |= u32::from(*byte) << (16 - index * 8);
        }
        for index in 0..=chunk.len() {
            let shift = 18 - index * 6;
            out.push(ALPHABET[((buffer >> shift) & 0x3f) as usize] as char);
        }
    }
    out
}

fn login_manager(port: u16) -> Arc<CodexLoginManager> {
    let db = Arc::new(Db::open_in_memory().unwrap());
    db.migrate().unwrap();
    Arc::new(CodexLoginManager::new(db, None).with_callback_port(port))
}

#[test]
fn authorize_url_forces_account_selection() {
    let (_, challenge) = pkce_pair();
    let url = authorize_url(
        "state-select",
        &challenge,
        "http://localhost:1455/auth/callback",
        "pi",
    );
    let params = query_params(&url);
    assert_eq!(
        params.get("prompt").copied(),
        Some("select_account"),
        "authorize_url must force the account picker: {url}"
    );
    assert_eq!(params.get("state").copied(), Some("state-select"));
    assert_eq!(params.get("response_type").copied(), Some("code"));
    assert!(
        params
            .get("client_id")
            .is_some_and(|value| !value.is_empty()),
        "authorize_url must carry a client id: {url}"
    );
}

#[test]
fn authorize_url_carries_a_fresh_s256_pkce_challenge() {
    let (verifier, challenge) = pkce_pair();
    let (other_verifier, other_challenge) = pkce_pair();
    assert_ne!(verifier, other_verifier);
    assert_ne!(challenge, other_challenge);
    assert!((43..=128).contains(&verifier.len()), "{}", verifier.len());
    let digest = Sha256::digest(verifier.as_bytes());
    assert_eq!(
        challenge,
        base64url(&digest),
        "PKCE challenge must be S256 of the verifier"
    );

    let url = authorize_url(
        "state-pkce",
        &challenge,
        "http://localhost:1455/auth/callback",
        "pi",
    );
    let params = query_params(&url);
    assert_eq!(
        params.get("code_challenge").copied(),
        Some(challenge.as_str())
    );
    assert_eq!(params.get("code_challenge_method").copied(), Some("S256"));
    assert!(
        !params.contains_key("code_verifier"),
        "the verifier must not travel in the browser URL: {url}"
    );
}

#[tokio::test]
async fn cancel_is_scoped_to_the_pending_login_and_frees_the_slot() {
    let manager = login_manager(0);
    let first = manager.start_browser(None, None).await.unwrap();
    assert_eq!(
        manager.status(&first.login_id).await.unwrap().state,
        "pending"
    );
    assert!(manager.status("codexlogin-not-current").await.is_none());
    assert!(!manager.cancel("codexlogin-not-current").await);
    assert_eq!(
        manager.status(&first.login_id).await.unwrap().state,
        "pending"
    );
    assert!(manager.cancel(&first.login_id).await);
    assert_eq!(
        manager.status(&first.login_id).await.unwrap().state,
        "cancelled"
    );

    let second = manager.start_browser(None, None).await.unwrap();
    assert_ne!(first.login_id, second.login_id);
    assert_eq!(
        manager.status(&second.login_id).await.unwrap().state,
        "pending"
    );
    assert!(manager.cancel(&second.login_id).await);
}

#[tokio::test]
async fn cancelled_login_does_not_release_its_status_or_callback_link_for_reuse() {
    let probe = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let port = probe.local_addr().unwrap().port();
    drop(probe);

    let manager = login_manager(port);
    let first = manager.start_browser(None, None).await.unwrap();
    let first_url = first
        .auth_url
        .as_deref()
        .expect("browser login has auth_url");
    let first_state = query_param(first_url, "state").to_string();
    assert!(manager.cancel(&first.login_id).await);

    // Cancellation must stop the callback listener and release its port so a
    // fresh login can bind the same address.
    let mut second = None;
    let mut busy = None;
    for _ in 0..100 {
        match manager.start_browser(None, None).await {
            Ok(start) => {
                second = Some(start);
                break;
            }
            Err(LoginError::PortsBusy(reason)) => {
                busy = Some(reason);
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Err(error) => panic!("unexpected login error: {error:?}"),
        }
    }
    let second =
        second.unwrap_or_else(|| panic!("cancelled callback port was not released: {busy:?}"));
    let second_url = second
        .auth_url
        .as_deref()
        .expect("browser login has auth_url");
    assert_ne!(first_state.as_str(), query_param(second_url, "state"));
    assert_ne!(
        query_param(first_url, "code_challenge"),
        query_param(second_url, "code_challenge")
    );

    // The old login id must not observe or cancel the new login.
    assert!(manager.status(&first.login_id).await.is_none());
    assert!(!manager.cancel(&first.login_id).await);
    assert_eq!(
        manager.status(&second.login_id).await.unwrap().state,
        "pending"
    );

    // The old auth link's state must not complete the new login.
    let mut socket = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    socket
        .write_all(
            format!(
                "GET /auth/callback?code=stale&state={first_state} HTTP/1.1\r\n\
                 Host: localhost\r\nConnection: close\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let mut response = String::new();
    socket.read_to_string(&mut response).await.unwrap();
    assert!(
        response.starts_with("HTTP/1.1 400"),
        "old auth link must be rejected: {response}"
    );
    assert_eq!(
        manager.status(&second.login_id).await.unwrap().state,
        "pending"
    );
    assert!(manager.cancel(&second.login_id).await);
}
