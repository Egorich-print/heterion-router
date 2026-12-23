//! Weekly-quota rotation of the Codex account pool through the public API:
//! a local wiremock upstream, the shared QuotaCache, and CodexBackend.

use heterion_router_core::{ChatCompletionRequest, ChatCompletionResponse};
use heterion_router_gateway::{
    account_quota::{QuotaCache, Reading},
    backend::ChatBackend,
    codex::{CodexBackend, CodexCredential},
};
use serde_json::{Value, json};
use wiremock::matchers::{header, method};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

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
        "model": "gpt-5.6-sol",
        "messages": [{"role": "user", "content": "hello"}]
    }))
    .unwrap()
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

fn reading(weekly_remaining_pct: f64, short_remaining_pct: f64) -> Reading {
    Reading {
        weekly_remaining_pct: Some(weekly_remaining_pct),
        short_remaining_pct: Some(short_remaining_pct),
        checked_at: now_unix(),
        ..Reading::default()
    }
}

fn cache_with(entries: Vec<(&str, Reading)>) -> QuotaCache {
    let cache = QuotaCache::default();
    for (id, reading) in entries {
        cache.put(id, reading);
    }
    cache
}

async fn serve(upstream: &MockServer, account: &str, text: &str) {
    Mock::given(method("POST"))
        .and(header("chatgpt-account-id", account))
        .respond_with(ResponseTemplate::new(200).set_body_string(sse_completion(text)))
        .mount(upstream)
        .await;
}

async fn sent_accounts(upstream: &MockServer) -> Vec<String> {
    upstream
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|request| {
            request
                .headers
                .get("chatgpt-account-id")
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default()
                .to_string()
        })
        .collect()
}

#[tokio::test]
async fn weekly_changes_preserve_the_pin_until_the_short_window_reserve() {
    let upstream = MockServer::start().await;
    serve(&upstream, "acct-a", "from-a").await;
    serve(&upstream, "acct-b", "from-b").await;

    let cache = cache_with(vec![
        ("conn-acct-a", reading(80.0, 80.0)),
        ("conn-acct-b", reading(40.0, 80.0)),
    ]);
    let backend = CodexBackend::with_credentials(
        format!("{}/codex/responses", upstream.uri()),
        vec![credential("acct-a"), credential("acct-b")],
    )
    .unwrap()
    .with_quota_cache(cache.clone());

    let first = backend.complete(request()).await.unwrap();
    assert_eq!(text_of(&first), "from-a");

    cache.put("conn-acct-a", reading(15.0, 80.0));
    cache.put("conn-acct-b", reading(70.0, 80.0));

    let second = backend.complete(request()).await.unwrap();
    assert_eq!(text_of(&second), "from-a");
    cache.put("conn-acct-a", reading(15.0, 5.0));
    let third = backend.complete(request()).await.unwrap();
    assert_eq!(text_of(&third), "from-b");
    assert_eq!(
        sent_accounts(&upstream).await,
        vec!["acct-a", "acct-a", "acct-b"],
        "switch only when the active account reaches its short-window reserve"
    );
}

#[tokio::test]
async fn a_429_falls_back_in_descending_weekly_remaining_order() {
    let upstream = MockServer::start().await;
    for (account, retry_after) in [("acct-b", "30"), ("acct-c", "40")] {
        Mock::given(method("POST"))
            .and(header("chatgpt-account-id", account))
            .respond_with(
                ResponseTemplate::new(429)
                    .insert_header("retry-after", retry_after)
                    .set_body_string("quota spent"),
            )
            .mount(&upstream)
            .await;
    }
    serve(&upstream, "acct-a", "from-a").await;

    let cache = cache_with(vec![
        ("conn-acct-a", reading(30.0, 80.0)),
        ("conn-acct-b", reading(85.0, 80.0)),
        ("conn-acct-c", reading(60.0, 80.0)),
    ]);
    let backend = CodexBackend::with_credentials(
        format!("{}/codex/responses", upstream.uri()),
        vec![
            credential("acct-a"),
            credential("acct-b"),
            credential("acct-c"),
        ],
    )
    .unwrap()
    .with_quota_cache(cache);

    let response = backend.complete(request()).await.unwrap();
    assert_eq!(text_of(&response), "from-a");
    assert_eq!(
        sent_accounts(&upstream).await,
        vec![
            "acct-b".to_string(),
            "acct-c".to_string(),
            "acct-a".to_string()
        ],
        "after each 429 the next account is the highest weekly remaining"
    );
}

#[tokio::test]
async fn a_soft_stopped_account_is_not_called() {
    let upstream = MockServer::start().await;
    serve(&upstream, "acct-a", "from-a").await;

    let cache = cache_with(vec![("conn-acct-a", reading(95.0, 4.0))]);
    let backend = CodexBackend::with_credentials(
        format!("{}/codex/responses", upstream.uri()),
        vec![credential("acct-a")],
    )
    .unwrap()
    .with_quota_cache(cache);

    assert!(
        backend.complete(request()).await.is_err(),
        "only a soft-stopped account is unavailable"
    );
    assert!(
        sent_accounts(&upstream).await.is_empty(),
        "a soft-stop (<= 5% short window) must not reach the upstream"
    );
}
