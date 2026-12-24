//! Normal quota windows end to end: local stub -> cache -> admin API.
//!
//! These tests cover the shape of ordinary quota readings across the public
//! path: usage JSON and x-codex-* headers are measured on a loopback wiremock
//! server, stored in the shared QuotaCache and returned by
//! `GET /api/accounts/quota`. Parser unit checks, TTL boundaries and cache
//! races have their own tests elsewhere; this file deliberately stays on the
//! normal-window contract and distinct values.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use heterion_router_core::{ChatCompletionRequest, ChatCompletionResponse};
use heterion_router_db::Db;
use heterion_router_gateway::{
    AppState,
    account_quota::QuotaCache,
    backend::{ChatBackend, EchoBackend},
    build_router_with_state,
    codex::{CodexBackend, CodexCredential},
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const MANAGE_TOKEN: &str = "fixture-normal-windows-manage";

fn database() -> Arc<Db> {
    let db = Arc::new(Db::open_in_memory().unwrap());
    db.migrate().unwrap();
    db
}

fn seed_keys(db: &Db) {
    db.connection()
        .execute_batch(&format!(
            "INSERT INTO api_keys (id, name, key, scopes, created_at)
             VALUES ('fixture-normal-manage', 'fixture', '{MANAGE_TOKEN}', '[\"manage\"]', datetime('now'));"
        ))
        .unwrap();
}

fn insert_connection(db: &Db, id: &str) {
    db.connection()
        .execute(
            "INSERT INTO provider_connections (
                 id, provider, auth_type, name, email, is_active, priority,
                 access_token, refresh_token, expires_at, created_at, updated_at
             ) VALUES (?1, 'codex', 'oauth', ?2, ?3, 1, 0, ?4, NULL,
                       '2999-01-01T00:00:00.000Z',
                       datetime('now'), datetime('now'))",
            rusqlite::params![
                id,
                format!("Fixture Account {id}"),
                format!("fixture-{id}@example.test"),
                format!("fixture-access-{id}"),
            ],
        )
        .unwrap();
}

fn credential(connection_id: &str, account_id: &str) -> CodexCredential {
    CodexCredential {
        connection_id: Some(connection_id.to_string()),
        token: format!("fixture-token-{account_id}"),
        refresh_token: None,
        expires_at: Some("2999-01-01T00:00:00.000Z".to_string()),
        account_id: account_id.to_string(),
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

async fn accounts(app: &Router) -> Value {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/accounts/quota")
                .header("authorization", format!("Bearer {MANAGE_TOKEN}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).expect("JSON response body")
}

fn account<'a>(body: &'a Value, connection_id: &str) -> &'a Value {
    body["accounts"]
        .as_array()
        .expect("accounts array")
        .iter()
        .find(|account| account["connection_id"] == json!(connection_id))
        .unwrap_or_else(|| panic!("account {connection_id} missing: {body}"))
}

fn app(db: Arc<Db>, cache: QuotaCache) -> Router {
    let state = AppState::with_db(Arc::new(EchoBackend), db).with_account_quota(cache);
    build_router_with_state(state)
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

/// Two accounts of one provider hold opposite balances. The first publishes
/// its JSON windows in reverse (primary = weekly, secondary = short) with
/// fractional percentages; the second keeps reference order. Both readings
/// carry UTC epoch reset moments and must remain separate from cache to API,
/// with remaining percentages (not the upstream used_percent values).
#[tokio::test]
async fn usage_json_reaches_cache_and_api_for_opposite_accounts_with_swapped_windows() {
    let upstream = MockServer::start().await;

    const WEEKLY_RESET_A: u64 = 1_800_604_800;
    const SHORT_RESET_A: u64 = 1_800_003_600;
    const WEEKLY_RESET_B: u64 = 1_800_518_400;
    const SHORT_RESET_B: u64 = 1_800_001_800;

    Mock::given(method("GET"))
        .and(path("/wham/usage"))
        .and(header("chatgpt-account-id", "acct-json-a"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "rate_limit": {
                "primary_window": {
                    "used_percent": 37.5,
                    "limit_window_seconds": 604_800,
                    "reset_at": WEEKLY_RESET_A
                },
                "secondary_window": {
                    "used_percent": 12.5,
                    "limit_window_seconds": 18_000,
                    "reset_at": SHORT_RESET_A
                }
            }
        })))
        .expect(1)
        .mount(&upstream)
        .await;

    Mock::given(method("GET"))
        .and(path("/wham/usage"))
        .and(header("chatgpt-account-id", "acct-json-b"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "rate_limit": {
                "primary_window": {
                    "used_percent": 80,
                    "limit_window_seconds": 18_000,
                    "reset_at": SHORT_RESET_B
                },
                "secondary_window": {
                    "used_percent": 10,
                    "limit_window_seconds": 604_800,
                    "reset_at": WEEKLY_RESET_B
                }
            }
        })))
        .expect(1)
        .mount(&upstream)
        .await;

    let db = database();
    seed_keys(&db);
    insert_connection(&db, "conn-json-a");
    insert_connection(&db, "conn-json-b");
    let cache = QuotaCache::default();
    let backend = CodexBackend::with_credentials(
        format!("{}/codex/responses", upstream.uri()),
        vec![
            credential("conn-json-a", "acct-json-a"),
            credential("conn-json-b", "acct-json-b"),
        ],
    )
    .unwrap()
    .with_quota_cache(cache.clone());

    let before = now_unix();
    backend.poll_quota_once().await;
    let after = now_unix();
    upstream.verify().await;

    let first = cache.get("conn-json-a").expect("first account cached");
    assert_eq!(first.weekly_remaining_pct, Some(62.5));
    assert_eq!(first.short_remaining_pct, Some(87.5));
    assert_eq!(first.weekly_reset_at, Some(WEEKLY_RESET_A));
    assert_eq!(first.short_reset_at, Some(SHORT_RESET_A));
    assert!(
        (before..=after).contains(&first.checked_at),
        "checked_at must be the measurement moment"
    );

    let second = cache.get("conn-json-b").expect("second account cached");
    assert_eq!(second.weekly_remaining_pct, Some(90.0));
    assert_eq!(second.short_remaining_pct, Some(20.0));
    assert_eq!(second.weekly_reset_at, Some(WEEKLY_RESET_B));
    assert_eq!(second.short_reset_at, Some(SHORT_RESET_B));
    assert!((before..=after).contains(&second.checked_at));

    let body = accounts(&app(db, cache)).await;
    let a = account(&body, "conn-json-a");
    assert_eq!(a["provider"], "codex");
    assert_eq!(a["status"], "fresh");
    assert_eq!(
        a["reading"],
        json!({
            "weekly_remaining_pct": 62.5,
            "short_remaining_pct": 87.5,
            "weekly_reset_at": WEEKLY_RESET_A,
            "short_reset_at": SHORT_RESET_A,
            "checked_at": first.checked_at
        })
    );
    assert_ne!(a["reading"]["weekly_remaining_pct"], json!(37.5));
    assert_ne!(a["reading"]["short_remaining_pct"], json!(12.5));

    let b = account(&body, "conn-json-b");
    assert_eq!(b["provider"], "codex");
    assert_eq!(b["status"], "fresh");
    assert_eq!(
        b["reading"],
        json!({
            "weekly_remaining_pct": 90.0,
            "short_remaining_pct": 20.0,
            "weekly_reset_at": WEEKLY_RESET_B,
            "short_reset_at": SHORT_RESET_B,
            "checked_at": second.checked_at
        })
    );
    assert_ne!(b["reading"]["weekly_remaining_pct"], json!(10.0));
    assert_ne!(b["reading"]["short_remaining_pct"], json!(80.0));

    assert_ne!(
        a["reading"]["weekly_remaining_pct"],
        b["reading"]["weekly_remaining_pct"]
    );
    assert_ne!(
        a["reading"]["short_remaining_pct"],
        b["reading"]["short_remaining_pct"]
    );
}

/// x-codex-* response headers on a normal completion: primary carries the
/// weekly window and secondary the short one (swapped relative to the
/// reference mapping), with a fractional short-window percentage and UTC
/// epoch reset moments. The reading must reach the cache and API with
/// remaining percentages, not the used-percent header values.
#[tokio::test]
async fn codex_headers_with_swapped_windows_reach_cache_and_api() {
    let upstream = MockServer::start().await;

    const WEEKLY_RESET: u64 = 1_800_604_800;
    const SHORT_RESET: u64 = 1_800_003_600;
    let weekly_reset = WEEKLY_RESET.to_string();
    let short_reset = SHORT_RESET.to_string();

    Mock::given(method("POST"))
        .and(path("/codex/responses"))
        .and(header("chatgpt-account-id", "acct-headers"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("x-codex-primary-used-percent", "10")
                .insert_header("x-codex-primary-window-minutes", "10080")
                .insert_header("x-codex-primary-reset-at", weekly_reset.as_str())
                .insert_header("x-codex-secondary-used-percent", "27.5")
                .insert_header("x-codex-secondary-window-minutes", "300")
                .insert_header("x-codex-secondary-reset-at", short_reset.as_str())
                .set_body_string(sse_completion("ok")),
        )
        .expect(1)
        .mount(&upstream)
        .await;

    let db = database();
    seed_keys(&db);
    insert_connection(&db, "conn-headers");
    let cache = QuotaCache::default();
    let backend = CodexBackend::with_credentials(
        format!("{}/codex/responses", upstream.uri()),
        vec![credential("conn-headers", "acct-headers")],
    )
    .unwrap()
    .with_quota_cache(cache.clone());

    let before = now_unix();
    let response = backend
        .complete(request())
        .await
        .expect("stubbed completion");
    let after = now_unix();
    upstream.verify().await;
    assert_eq!(text_of(&response), "ok");

    let cached = cache.get("conn-headers").expect("header reading cached");
    assert_eq!(cached.weekly_remaining_pct, Some(90.0));
    assert_eq!(cached.short_remaining_pct, Some(72.5));
    assert_eq!(cached.weekly_reset_at, Some(WEEKLY_RESET));
    assert_eq!(cached.short_reset_at, Some(SHORT_RESET));
    assert!((before..=after).contains(&cached.checked_at));

    let body = accounts(&app(db, cache)).await;
    let row = account(&body, "conn-headers");
    assert_eq!(row["status"], "fresh");
    assert_eq!(
        row["reading"],
        json!({
            "weekly_remaining_pct": 90.0,
            "short_remaining_pct": 72.5,
            "weekly_reset_at": WEEKLY_RESET,
            "short_reset_at": SHORT_RESET,
            "checked_at": cached.checked_at
        })
    );
    assert_ne!(row["reading"]["weekly_remaining_pct"], json!(10.0));
    assert_ne!(row["reading"]["short_remaining_pct"], json!(27.5));
}

/// An omitted window stays null on the API (not zero), 0/100 boundaries from
/// used_percent invert correctly into remaining, and a 200 answer with an
/// unreadable usage shape publishes nothing instead of a zero reading.
#[tokio::test]
async fn omitted_window_and_unreadable_usage_do_not_become_zero() {
    let upstream = MockServer::start().await;

    const WEEKLY_RESET: u64 = 1_800_604_800;
    const SHORT_RESET: u64 = 1_800_003_600;

    Mock::given(method("GET"))
        .and(path("/wham/usage"))
        .and(header("chatgpt-account-id", "acct-partial-json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "rate_limit": {
                "primary_window": {
                    "used_percent": 100,
                    "limit_window_seconds": 604_800,
                    "reset_at": WEEKLY_RESET
                }
            }
        })))
        .expect(1)
        .mount(&upstream)
        .await;

    Mock::given(method("GET"))
        .and(path("/wham/usage"))
        .and(header("chatgpt-account-id", "acct-unreadable"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "rate_limit": {
                "primary_window": {"used_percent": "not-a-number"},
                "secondary_window": null
            }
        })))
        .expect(1)
        .mount(&upstream)
        .await;

    let short_reset = SHORT_RESET.to_string();
    Mock::given(method("POST"))
        .and(path("/codex/responses"))
        .and(header("chatgpt-account-id", "acct-partial-headers"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("x-codex-primary-used-percent", "0")
                .insert_header("x-codex-primary-window-minutes", "300")
                .insert_header("x-codex-primary-reset-at", short_reset.as_str())
                .set_body_string(sse_completion("ok")),
        )
        .expect(1)
        .mount(&upstream)
        .await;

    let db = database();
    seed_keys(&db);
    for id in [
        "conn-partial-json",
        "conn-unreadable",
        "conn-partial-headers",
    ] {
        insert_connection(&db, id);
    }
    let cache = QuotaCache::default();

    let usage_backend = CodexBackend::with_credentials(
        format!("{}/codex/responses", upstream.uri()),
        vec![
            credential("conn-partial-json", "acct-partial-json"),
            credential("conn-unreadable", "acct-unreadable"),
        ],
    )
    .unwrap()
    .with_quota_cache(cache.clone());
    usage_backend.poll_quota_once().await;

    let header_backend = CodexBackend::with_credentials(
        format!("{}/codex/responses", upstream.uri()),
        vec![credential("conn-partial-headers", "acct-partial-headers")],
    )
    .unwrap()
    .with_quota_cache(cache.clone());
    let response = header_backend
        .complete(request())
        .await
        .expect("stubbed completion");
    assert_eq!(text_of(&response), "ok");
    upstream.verify().await;

    let partial_json = cache
        .get("conn-partial-json")
        .expect("one-sided JSON reading cached");
    assert_eq!(partial_json.weekly_remaining_pct, Some(0.0));
    assert_eq!(partial_json.short_remaining_pct, None);
    assert_eq!(partial_json.weekly_reset_at, Some(WEEKLY_RESET));
    assert_eq!(partial_json.short_reset_at, None);

    assert_eq!(
        cache.get("conn-unreadable"),
        None,
        "an unreadable usage payload must not publish a zero reading"
    );

    let partial_headers = cache
        .get("conn-partial-headers")
        .expect("one-sided header reading cached");
    assert_eq!(partial_headers.short_remaining_pct, Some(100.0));
    assert_eq!(partial_headers.weekly_remaining_pct, None);
    assert_eq!(partial_headers.short_reset_at, Some(SHORT_RESET));
    assert_eq!(partial_headers.weekly_reset_at, None);

    let body = accounts(&app(db, cache)).await;

    let json_row = account(&body, "conn-partial-json");
    assert_eq!(json_row["status"], "fresh");
    assert_eq!(
        json_row["reading"]["weekly_remaining_pct"].as_f64(),
        Some(0.0),
        "100% used leaves 0% remaining"
    );
    assert_eq!(json_row["reading"]["short_remaining_pct"], Value::Null);
    assert_eq!(json_row["reading"]["weekly_reset_at"], json!(WEEKLY_RESET));
    assert_eq!(json_row["reading"]["short_reset_at"], Value::Null);
    assert_eq!(
        json_row["reading"]["checked_at"],
        json!(partial_json.checked_at)
    );

    let header_row = account(&body, "conn-partial-headers");
    assert_eq!(header_row["status"], "fresh");
    assert_eq!(header_row["reading"]["weekly_remaining_pct"], Value::Null);
    assert_eq!(
        header_row["reading"]["short_remaining_pct"].as_f64(),
        Some(100.0),
        "0% used leaves 100% remaining"
    );
    assert_eq!(header_row["reading"]["weekly_reset_at"], Value::Null);
    assert_eq!(header_row["reading"]["short_reset_at"], json!(SHORT_RESET));
    assert_eq!(
        header_row["reading"]["checked_at"],
        json!(partial_headers.checked_at)
    );

    let unknown_row = account(&body, "conn-unreadable");
    assert_eq!(unknown_row["status"], "unknown");
    assert_eq!(unknown_row["reading"], Value::Null);
}

/// The loopback server publishes a competing measurement *after* the poll
/// starts but before its response arrives, even within the same Unix second.
#[tokio::test]
async fn delayed_usage_cannot_replace_a_concurrent_header_reading() {
    use heterion_router_gateway::account_quota::Reading;
    let upstream = MockServer::start().await;
    let cache = QuotaCache::default();
    let concurrent = cache.clone();
    Mock::given(method("GET"))
        .and(path("/wham/usage"))
        .respond_with(move |_: &wiremock::Request| {
            concurrent.put(
                "fixture-race",
                Reading {
                    weekly_remaining_pct: Some(81.0),
                    short_remaining_pct: Some(37.0),
                    checked_at: now_unix(),
                    ..Reading::default()
                },
            );
            ResponseTemplate::new(200).set_body_json(json!({
                "rate_limit": {
                    "primary_window": {"used_percent": 90, "limit_window_seconds": 18000},
                    "secondary_window": {"used_percent": 95, "limit_window_seconds": 604800}
                }
            }))
        })
        .expect(1)
        .mount(&upstream)
        .await;
    let backend = CodexBackend::with_credentials(
        format!("{}/codex/responses", upstream.uri()),
        vec![credential("fixture-race", "fixture")],
    )
    .unwrap()
    .with_quota_cache(cache.clone());
    backend.poll_quota_once().await;
    upstream.verify().await;
    let reading = cache.get("fixture-race").unwrap();
    assert_eq!(reading.weekly_remaining_pct, Some(81.0));
    assert_eq!(reading.short_remaining_pct, Some(37.0));
}
