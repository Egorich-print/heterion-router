//! D13 — account isolation between sibling connections of one provider.
//!
//! Independent synthetic checks: in-memory database, loopback wiremock on a
//! random 127.0.0.1 port (with a no_proxy client where the test owns the HTTP
//! client), and router `oneshot`. No live gateway, port 20128, real keys,
//! real connection identifiers, or external network are used.
//!
//! Coverage (deliberately distinct from `normal_windows.rs` and
//! `normal_freshness.rs`, which cover ordinary window shapes, TTL boundaries,
//! late-write ordering within one connection and the status matrix):
//! 1. a 401 refresh of one Codex connection rotates only that connection's
//!    credential and writes only its cache entry; the sibling keeps its own
//!    token/cache/API row;
//! 2. invalid_grant on one connection quarantines only that connection and
//!    preserves its previous cached reading while the sibling serves and
//!    updates its own row;
//! 3. `SyncCoordinator::invalidate_credential` is scoped to the named
//!    connection: a sibling's dedup cache and in-flight healthy verdict survive;
//! 4. `GET /api/accounts/quota` never borrows a sibling's reading and computes
//!    freshness independently when one sibling is updated;
//! 5. a failed usage poll for one connection preserves its previous reading
//!    while the sibling publishes a fresh one;
//! 6. `GET /api/providers/quota` lists same-provider connections as separate
//!    rows with independent staleness.

use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use heterion_router_core::{ChatCompletionRequest, ChatCompletionResponse};
use heterion_router_db::{Db, repos};
use heterion_router_gateway::{
    AppState,
    account_quota::{QuotaCache, Reading},
    backend::{ChatBackend, EchoBackend},
    build_router_with_state,
    codex::{CodexBackend, CodexCredential, RefreshCallback},
    provider_status::FailureClass,
    provider_sync::{SyncCoordinator, SyncTarget},
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const MANAGE_TOKEN: &str = "fixture-normal-isolation-manage";
const SYNC_PROVIDER: &str = "heterion-local";
type RefreshLog = Arc<Mutex<Vec<(String, String, Option<String>)>>>;

fn database() -> Arc<Db> {
    let db = Arc::new(Db::open_in_memory().unwrap());
    db.migrate().unwrap();
    db
}

fn seed_keys(db: &Db) {
    db.connection()
        .execute_batch(&format!(
            "INSERT INTO api_keys (id, name, key, scopes, created_at)
             VALUES ('fixture-normal-isolation-manage', 'fixture', '{MANAGE_TOKEN}', '[\"manage\"]', datetime('now'));"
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

fn credential(
    connection_id: &str,
    account_id: &str,
    token: &str,
    refresh_token: Option<&str>,
) -> CodexCredential {
    CodexCredential {
        connection_id: Some(connection_id.to_string()),
        token: token.to_string(),
        refresh_token: refresh_token.map(str::to_string),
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

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

fn app(db: Arc<Db>, cache: QuotaCache) -> Router {
    let state = AppState::with_db(Arc::new(EchoBackend), db).with_account_quota(cache);
    build_router_with_state(state)
}

async fn get_json(app: &Router, uri: &str) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(uri)
                .header("authorization", format!("Bearer {MANAGE_TOKEN}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let body: Value = serde_json::from_slice(&bytes).expect("JSON response body");
    (status, body)
}

fn account<'a>(body: &'a Value, connection_id: &str) -> &'a Value {
    body["accounts"]
        .as_array()
        .expect("accounts array")
        .iter()
        .find(|account| account["connection_id"] == json!(connection_id))
        .unwrap_or_else(|| panic!("account {connection_id} missing: {body}"))
}

fn loopback_client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap()
}

fn sync_target(base_url: String, connection_id: &str) -> SyncTarget {
    SyncTarget {
        provider: SYNC_PROVIDER.to_string(),
        format: "openai".to_string(),
        base_url,
        model: Some("model-a".to_string()),
        connection_id: connection_id.to_string(),
        token: "fixture-sync-token".to_string(),
        proxy_url: None,
        free_only: false,
    }
}

async fn listing_platform(delay_ms: u64) -> MockServer {
    let server = MockServer::start().await;
    let response = if delay_ms == 0 {
        ResponseTemplate::new(200)
    } else {
        ResponseTemplate::new(200).set_delay(Duration::from_millis(delay_ms))
    };
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(response.set_body_string(r#"{"data":[{"id":"model-a"}]}"#))
        .mount(&server)
        .await;
    server
}

async fn request_count(server: &MockServer) -> usize {
    server.received_requests().await.unwrap_or_default().len()
}

/// Refreshing A on a 401 must use A's own refresh token, rotate only A's
/// credential and write only A's cache key. At the 5% reserve B serves with its original
/// token and publishes its own reading, and both API rows stay separate.
#[tokio::test]
async fn refreshing_one_codex_connection_leaves_sibling_credential_cache_and_api_row_untouched() {
    const SHORT_RESET_A: u64 = 1_800_003_600;
    const WEEKLY_RESET_A: u64 = 1_800_604_800;
    const SHORT_RESET_B: u64 = 1_800_007_200;
    const WEEKLY_RESET_B: u64 = 1_800_518_400;

    let short_reset_a = SHORT_RESET_A.to_string();
    let weekly_reset_a = WEEKLY_RESET_A.to_string();
    let short_reset_b = SHORT_RESET_B.to_string();
    let weekly_reset_b = WEEKLY_RESET_B.to_string();
    let upstream = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/codex/responses"))
        .and(header("chatgpt-account-id", "acct-iso-a"))
        .and(header("authorization", "Bearer fixture-token-iso-a"))
        .respond_with(ResponseTemplate::new(401).set_body_string("token expired"))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&upstream)
        .await;

    Mock::given(method("POST"))
        .and(path("/codex/responses"))
        .and(header("chatgpt-account-id", "acct-iso-a"))
        .and(header(
            "authorization",
            "Bearer fixture-token-iso-a-refreshed",
        ))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("x-codex-primary-used-percent", "95")
                .insert_header("x-codex-primary-window-minutes", "300")
                .insert_header("x-codex-primary-reset-at", short_reset_a.as_str())
                .insert_header("x-codex-secondary-used-percent", "70")
                .insert_header("x-codex-secondary-window-minutes", "10080")
                .insert_header("x-codex-secondary-reset-at", weekly_reset_a.as_str())
                .set_body_string(sse_completion("from-a")),
        )
        .with_priority(2)
        .expect(1)
        .mount(&upstream)
        .await;

    Mock::given(method("POST"))
        .and(path("/codex/responses"))
        .and(header("chatgpt-account-id", "acct-iso-b"))
        .and(header("authorization", "Bearer fixture-token-iso-b"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("x-codex-primary-used-percent", "30")
                .insert_header("x-codex-primary-window-minutes", "300")
                .insert_header("x-codex-primary-reset-at", short_reset_b.as_str())
                .insert_header("x-codex-secondary-used-percent", "20")
                .insert_header("x-codex-secondary-window-minutes", "10080")
                .insert_header("x-codex-secondary-reset-at", weekly_reset_b.as_str())
                .set_body_string(sse_completion("from-b")),
        )
        .expect(1)
        .mount(&upstream)
        .await;

    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "access_token": "fixture-token-iso-a-refreshed",
            "refresh_token": "fixture-refresh-iso-a-rotated",
            "expires_in": 3600,
        })))
        .expect(1)
        .mount(&upstream)
        .await;

    let db = database();
    seed_keys(&db);
    insert_connection(&db, "conn-iso-a");
    insert_connection(&db, "conn-iso-b");

    let seeded_at = now_unix();
    let cache = QuotaCache::default();
    cache.put(
        "conn-iso-a",
        Reading {
            weekly_remaining_pct: Some(90.0),
            short_remaining_pct: Some(70.0),
            checked_at: seeded_at,
            ..Reading::default()
        },
    );
    cache.put(
        "conn-iso-b",
        Reading {
            weekly_remaining_pct: Some(40.0),
            short_remaining_pct: Some(20.0),
            checked_at: seeded_at,
            ..Reading::default()
        },
    );

    let refreshes: RefreshLog = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&refreshes);
    let callback: RefreshCallback = Arc::new(move |connection_id, token, refresh, _expires| {
        captured.lock().unwrap().push((
            connection_id.to_string(),
            token.to_string(),
            refresh.map(str::to_string),
        ));
        Ok(())
    });

    let backend = CodexBackend::with_credentials(
        format!("{}/codex/responses", upstream.uri()),
        vec![
            credential(
                "conn-iso-a",
                "acct-iso-a",
                "fixture-token-iso-a",
                Some("fixture-refresh-iso-a"),
            ),
            credential("conn-iso-b", "acct-iso-b", "fixture-token-iso-b", None),
        ],
    )
    .unwrap()
    .with_auth_url(upstream.uri())
    .with_quota_cache(cache.clone())
    .with_refresh_callback(callback);

    let before = now_unix();
    let first = backend.complete(request()).await.expect("first completion");
    let second = backend
        .complete(request())
        .await
        .expect("second completion");
    let after = now_unix();
    assert_eq!(text_of(&first), "from-a");
    assert_eq!(text_of(&second), "from-b");
    upstream.verify().await;

    let sent = upstream.received_requests().await.unwrap_or_default();
    let token_calls: Vec<_> = sent
        .iter()
        .filter(|request| request.url.path() == "/oauth/token")
        .collect();
    assert_eq!(token_calls.len(), 1, "exactly one refresh request");
    let form = String::from_utf8_lossy(&token_calls[0].body);
    assert!(form.contains("fixture-refresh-iso-a"));
    assert!(!form.contains("fixture-refresh-iso-b"));

    let a_calls = sent
        .iter()
        .filter(|request| {
            request.url.path() == "/codex/responses"
                && request
                    .headers
                    .get("chatgpt-account-id")
                    .and_then(|value| value.to_str().ok())
                    == Some("acct-iso-a")
        })
        .count();
    assert_eq!(a_calls, 2, "A received the 401 and one refreshed retry");
    let b_calls = sent
        .iter()
        .filter(|request| {
            request.url.path() == "/codex/responses"
                && request
                    .headers
                    .get("chatgpt-account-id")
                    .and_then(|value| value.to_str().ok())
                    == Some("acct-iso-b")
        })
        .count();
    assert_eq!(b_calls, 1, "B was called once with its own token");

    {
        let log = refreshes.lock().unwrap();
        assert_eq!(log.len(), 1, "only the 401 connection refreshes");
        assert_eq!(log[0].0, "conn-iso-a");
        assert_eq!(log[0].1, "fixture-token-iso-a-refreshed");
        assert_eq!(log[0].2.as_deref(), Some("fixture-refresh-iso-a-rotated"));
    }

    let a = cache.get("conn-iso-a").expect("A reading cached");
    assert_eq!(a.weekly_remaining_pct, Some(30.0));
    assert_eq!(a.short_remaining_pct, Some(5.0));
    assert_eq!(a.weekly_reset_at, Some(WEEKLY_RESET_A));
    assert_eq!(a.short_reset_at, Some(SHORT_RESET_A));
    assert!((before..=after).contains(&a.checked_at));

    let b = cache.get("conn-iso-b").expect("B reading cached");
    assert_eq!(b.weekly_remaining_pct, Some(80.0));
    assert_eq!(b.short_remaining_pct, Some(70.0));
    assert_eq!(b.weekly_reset_at, Some(WEEKLY_RESET_B));
    assert_eq!(b.short_reset_at, Some(SHORT_RESET_B));
    assert!((before..=after).contains(&b.checked_at));

    let (status, body) = get_json(&app(db, cache), "/api/accounts/quota").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["connection_error"], Value::Null);

    let row_a = account(&body, "conn-iso-a");
    assert_eq!(row_a["status"], "fresh");
    assert_eq!(row_a["reading"]["weekly_remaining_pct"], json!(30.0));
    assert_eq!(row_a["reading"]["short_remaining_pct"], json!(5.0));
    assert_eq!(row_a["reading"]["weekly_reset_at"], json!(WEEKLY_RESET_A));
    assert_eq!(row_a["reading"]["short_reset_at"], json!(SHORT_RESET_A));
    assert_eq!(row_a["reading"]["checked_at"], json!(a.checked_at));

    let row_b = account(&body, "conn-iso-b");
    assert_eq!(row_b["status"], "fresh");
    assert_eq!(row_b["reading"]["weekly_remaining_pct"], json!(80.0));
    assert_eq!(row_b["reading"]["short_remaining_pct"], json!(70.0));
    assert_eq!(row_b["reading"]["weekly_reset_at"], json!(WEEKLY_RESET_B));
    assert_eq!(row_b["reading"]["short_reset_at"], json!(SHORT_RESET_B));
    assert_eq!(row_b["reading"]["checked_at"], json!(b.checked_at));

    let rendered = body.to_string();
    for secret in [
        "fixture-token-iso-a",
        "fixture-token-iso-a-refreshed",
        "fixture-refresh-iso-a",
        "fixture-token-iso-b",
        "fixture-refresh-iso-b",
    ] {
        assert!(
            !rendered.contains(secret),
            "credential material leaked through the quota API"
        );
    }
}

/// A dead grant on A must not remove B or zero A's last reading: A keeps its
/// previous cache/API reading, B serves with its own token and publishes its
/// own fresh reading, and no refresh persistence callback runs on failure.
#[tokio::test]
async fn invalid_grant_on_one_codex_connection_preserves_sibling_and_prior_reading() {
    const SHORT_RESET_B: u64 = 1_800_003_600;
    const WEEKLY_RESET_B: u64 = 1_800_604_800;

    let short_reset_b = SHORT_RESET_B.to_string();
    let weekly_reset_b = WEEKLY_RESET_B.to_string();
    let upstream = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/codex/responses"))
        .and(header("chatgpt-account-id", "acct-grant-a"))
        .respond_with(ResponseTemplate::new(401).set_body_string("token expired"))
        .expect(1)
        .mount(&upstream)
        .await;

    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "error": "invalid_grant",
            "error_description": "revoked fixture grant",
        })))
        .expect(1)
        .mount(&upstream)
        .await;

    Mock::given(method("POST"))
        .and(path("/codex/responses"))
        .and(header("chatgpt-account-id", "acct-grant-b"))
        .and(header("authorization", "Bearer fixture-token-grant-b"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("x-codex-primary-used-percent", "20")
                .insert_header("x-codex-primary-window-minutes", "300")
                .insert_header("x-codex-primary-reset-at", short_reset_b.as_str())
                .insert_header("x-codex-secondary-used-percent", "35")
                .insert_header("x-codex-secondary-window-minutes", "10080")
                .insert_header("x-codex-secondary-reset-at", weekly_reset_b.as_str())
                .set_body_string(sse_completion("from-grant-b")),
        )
        .expect(1)
        .mount(&upstream)
        .await;

    let db = database();
    seed_keys(&db);
    insert_connection(&db, "conn-grant-a");
    insert_connection(&db, "conn-grant-b");

    let seeded_at = now_unix().saturating_sub(60);
    let cache = QuotaCache::default();
    let seeded_a = Reading {
        weekly_remaining_pct: Some(77.0),
        short_remaining_pct: Some(66.0),
        weekly_reset_at: Some(1_800_604_800),
        short_reset_at: Some(1_800_003_600),
        checked_at: seeded_at,
    };
    cache.put("conn-grant-a", seeded_a.clone());
    cache.put(
        "conn-grant-b",
        Reading {
            weekly_remaining_pct: Some(33.0),
            short_remaining_pct: Some(22.0),
            checked_at: seeded_at,
            ..Reading::default()
        },
    );

    let refreshes: RefreshLog = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&refreshes);
    let callback: RefreshCallback = Arc::new(move |connection_id, token, refresh, _expires| {
        captured.lock().unwrap().push((
            connection_id.to_string(),
            token.to_string(),
            refresh.map(str::to_string),
        ));
        Ok(())
    });

    let backend = CodexBackend::with_credentials(
        format!("{}/codex/responses", upstream.uri()),
        vec![
            credential(
                "conn-grant-a",
                "acct-grant-a",
                "fixture-token-grant-a",
                Some("fixture-refresh-grant-a"),
            ),
            credential(
                "conn-grant-b",
                "acct-grant-b",
                "fixture-token-grant-b",
                None,
            ),
        ],
    )
    .unwrap()
    .with_auth_url(upstream.uri())
    .with_quota_cache(cache.clone())
    .with_refresh_callback(callback);

    let before = now_unix();
    let response = backend
        .complete(request())
        .await
        .expect("sibling serves after invalid_grant");
    let after = now_unix();
    assert_eq!(text_of(&response), "from-grant-b");
    upstream.verify().await;
    assert!(
        refreshes.lock().unwrap().is_empty(),
        "a failed refresh must not persist anything"
    );

    assert_eq!(
        cache.get("conn-grant-a"),
        Some(seeded_a),
        "A's prior reading must survive invalid_grant untouched"
    );
    let b = cache.get("conn-grant-b").expect("B reading cached");
    assert_eq!(b.weekly_remaining_pct, Some(65.0));
    assert_eq!(b.short_remaining_pct, Some(80.0));
    assert_eq!(b.weekly_reset_at, Some(WEEKLY_RESET_B));
    assert_eq!(b.short_reset_at, Some(SHORT_RESET_B));
    assert!((before..=after).contains(&b.checked_at));

    let (status, body) = get_json(&app(db, cache), "/api/accounts/quota").await;
    assert_eq!(status, StatusCode::OK);
    let row_a = account(&body, "conn-grant-a");
    assert_eq!(row_a["status"], "fresh");
    assert_eq!(row_a["reading"]["weekly_remaining_pct"], json!(77.0));
    assert_eq!(row_a["reading"]["short_remaining_pct"], json!(66.0));
    assert_eq!(row_a["reading"]["checked_at"], json!(seeded_at));

    let row_b = account(&body, "conn-grant-b");
    assert_eq!(row_b["status"], "fresh");
    assert_eq!(row_b["reading"]["weekly_remaining_pct"], json!(65.0));
    assert_eq!(row_b["reading"]["short_remaining_pct"], json!(80.0));
    assert_eq!(row_b["reading"]["weekly_reset_at"], json!(WEEKLY_RESET_B));
    assert_eq!(row_b["reading"]["short_reset_at"], json!(SHORT_RESET_B));
    assert_eq!(row_b["reading"]["checked_at"], json!(b.checked_at));
}

/// Invalidating the credential of A bypasses A's dedup window only; B's
/// cached outcome inside the same long dedup window is still reused.
#[tokio::test]
async fn invalidating_one_connection_does_not_drop_sibling_dedup_state() {
    let server_a = listing_platform(0).await;
    let server_b = listing_platform(0).await;
    let coordinator = SyncCoordinator::new(2).with_dedup_window(600);
    let http = loopback_client();
    let target_a = sync_target(format!("{}/v1", server_a.uri()), "conn-iso-a");
    let target_b = sync_target(format!("{}/v1", server_b.uri()), "conn-iso-b");

    let first_a = coordinator.measure(&http, target_a.clone()).await;
    let first_b = coordinator.measure(&http, target_b.clone()).await;
    assert!(first_a.error.is_none());
    assert!(first_b.error.is_none());
    assert_eq!(request_count(&server_a).await, 1);
    assert_eq!(request_count(&server_b).await, 1);

    coordinator.invalidate_credential(SYNC_PROVIDER, Some("conn-iso-a"));

    let again_b = coordinator.measure(&http, target_b.clone()).await;
    assert!(again_b.error.is_none());
    assert_eq!(
        request_count(&server_b).await,
        1,
        "invalidating A must not drop B's dedup cache"
    );

    let again_a = coordinator.measure(&http, target_a.clone()).await;
    assert!(again_a.error.is_none());
    assert_eq!(
        request_count(&server_a).await,
        2,
        "the named connection must be re-measured immediately"
    );
    assert!(
        !coordinator
            .health()
            .is_dead(SYNC_PROVIDER, Some("conn-iso-a"))
    );
    assert!(
        !coordinator
            .health()
            .is_dead(SYNC_PROVIDER, Some("conn-iso-b"))
    );
}

/// While A and B are both measuring in flight, invalidating only A revokes
/// A's late healthy verdict but leaves B's late verdict intact.
#[tokio::test]
async fn invalidating_one_connection_does_not_suppress_sibling_inflight_verdict() {
    let coordinator = Arc::new(SyncCoordinator::new(2).with_dedup_window(0));
    let server_a = Arc::new(listing_platform(500).await);
    let server_b = Arc::new(listing_platform(500).await);

    for connection in ["conn-iso-a", "conn-iso-b"] {
        for _ in 0..3 {
            coordinator.health().record_failure(
                SYNC_PROVIDER,
                Some(connection),
                FailureClass::Credits,
            );
        }
        assert!(
            coordinator
                .health()
                .is_dead(SYNC_PROVIDER, Some(connection)),
            "fixture starts with an evicted route"
        );
    }

    let http = loopback_client();
    let mut tasks = Vec::new();
    for (server, connection) in [(&server_a, "conn-iso-a"), (&server_b, "conn-iso-b")] {
        let server = Arc::clone(server);
        let coordinator = Arc::clone(&coordinator);
        let http = http.clone();
        tasks.push(tokio::spawn(async move {
            let outcome = coordinator
                .measure(
                    &http,
                    sync_target(format!("{}/v1", server.uri()), connection),
                )
                .await;
            assert!(outcome.error.is_none(), "loopback listing should succeed");
        }));
    }

    tokio::time::timeout(Duration::from_secs(3), async {
        while request_count(&server_a).await == 0 || request_count(&server_b).await == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("both requests reached their stubs");
    assert!(tasks.iter().all(|task| !task.is_finished()));
    coordinator.invalidate_credential(SYNC_PROVIDER, Some("conn-iso-a"));
    for task in tasks {
        task.await.unwrap();
    }

    assert!(
        coordinator
            .health()
            .is_dead(SYNC_PROVIDER, Some("conn-iso-a")),
        "the invalidated credential's late success must not reopen A"
    );
    assert!(
        !coordinator
            .health()
            .is_dead(SYNC_PROVIDER, Some("conn-iso-b")),
        "B was not invalidated and its late success must reopen B"
    );
    assert!(!coordinator.health().provider_is_dead(SYNC_PROVIDER));
}

/// Cache and accounts API are keyed per connection: a sibling never borrows
/// A's reading, B's insertion does not touch A, and freshness/update times stay
/// independent when one connection becomes stale and the other is refreshed.
#[tokio::test]
async fn sibling_accounts_never_borrow_readings_and_keep_independent_freshness() {
    let db = database();
    seed_keys(&db);
    insert_connection(&db, "conn-iso-a");
    insert_connection(&db, "conn-iso-b");
    let cache = QuotaCache::default();
    let router = app(db, cache.clone());
    let base = now_unix();

    cache.put(
        "conn-iso-a",
        Reading {
            weekly_remaining_pct: Some(64.0),
            short_remaining_pct: Some(22.0),
            weekly_reset_at: Some(1_800_604_800),
            short_reset_at: Some(1_800_003_600),
            checked_at: base,
        },
    );

    let (status, body) = get_json(&router, "/api/accounts/quota").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["connection_error"], Value::Null);
    let a = account(&body, "conn-iso-a");
    assert_eq!(a["status"], "fresh");
    assert_eq!(
        a["reading"],
        json!({
            "weekly_remaining_pct": 64.0,
            "short_remaining_pct": 22.0,
            "weekly_reset_at": 1_800_604_800u64,
            "short_reset_at": 1_800_003_600u64,
            "checked_at": base
        })
    );
    let b = account(&body, "conn-iso-b");
    assert_eq!(b["status"], "unknown");
    assert_eq!(
        b["reading"],
        Value::Null,
        "a sibling of the same provider must not borrow A's reading"
    );

    let b_checked = base.saturating_sub(60);
    cache.put(
        "conn-iso-b",
        Reading {
            weekly_remaining_pct: Some(11.5),
            short_remaining_pct: Some(88.5),
            weekly_reset_at: Some(1_800_518_400),
            short_reset_at: Some(1_800_007_200),
            checked_at: b_checked,
        },
    );

    let (status, body) = get_json(&router, "/api/accounts/quota").await;
    assert_eq!(status, StatusCode::OK);
    let a = account(&body, "conn-iso-a");
    assert_eq!(a["status"], "fresh");
    assert_eq!(a["reading"]["weekly_remaining_pct"], json!(64.0));
    assert_eq!(
        a["reading"]["checked_at"],
        json!(base),
        "B's insertion must not touch A"
    );
    let b = account(&body, "conn-iso-b");
    assert_eq!(b["status"], "fresh");
    assert_eq!(b["reading"]["weekly_remaining_pct"], json!(11.5));
    assert_eq!(b["reading"]["short_remaining_pct"], json!(88.5));
    assert_eq!(b["reading"]["checked_at"], json!(b_checked));

    // A late sample cannot age an existing fresh reading: QuotaCache
    // rejects it. Seed the stale snapshot independently before refreshing A.
    let db = database();
    seed_keys(&db);
    insert_connection(&db, "conn-iso-a");
    insert_connection(&db, "conn-iso-b");
    let cache = QuotaCache::default();
    let router = app(db, cache.clone());
    let b_stale_at = base.saturating_sub(661);
    cache.put(
        "conn-iso-b",
        Reading {
            weekly_remaining_pct: Some(55.0),
            short_remaining_pct: Some(44.0),
            checked_at: b_stale_at,
            ..Reading::default()
        },
    );
    cache.put(
        "conn-iso-a",
        Reading {
            weekly_remaining_pct: Some(90.0),
            short_remaining_pct: Some(40.0),
            weekly_reset_at: Some(1_800_604_800),
            short_reset_at: Some(1_800_003_600),
            checked_at: base,
        },
    );

    let (_, body) = get_json(&router, "/api/accounts/quota").await;
    let a = account(&body, "conn-iso-a");
    assert_eq!(a["status"], "fresh");
    assert_eq!(a["reading"]["weekly_remaining_pct"], json!(90.0));
    assert_eq!(a["reading"]["short_remaining_pct"], json!(40.0));
    let b = account(&body, "conn-iso-b");
    assert_eq!(b["status"], "stale", "refreshing A must not make B fresh");
    assert_eq!(b["reading"]["weekly_remaining_pct"], json!(55.0));
    assert_eq!(b["reading"]["short_remaining_pct"], json!(44.0));
    assert_eq!(
        b["reading"]["checked_at"],
        json!(b_stale_at),
        "refreshing A must not advance B's measurement time"
    );
}

/// One account's usage poll failing with a transport answer must leave its
/// cached reading unchanged (never zeroed or replaced by the sibling's) while
/// the other account publishes its fresh reading into its own cache/API row.
#[tokio::test]
async fn usage_poll_failure_on_one_connection_preserves_its_reading_while_sibling_refreshes() {
    const SHORT_RESET_B: u64 = 1_800_003_600;
    const WEEKLY_RESET_B: u64 = 1_800_604_800;

    let upstream = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/wham/usage"))
        .and(header("chatgpt-account-id", "acct-watch-a"))
        .respond_with(ResponseTemplate::new(500).set_body_string("fixture upstream failure"))
        .expect(1)
        .mount(&upstream)
        .await;
    Mock::given(method("GET"))
        .and(path("/wham/usage"))
        .and(header("chatgpt-account-id", "acct-watch-b"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "rate_limit": {
                "primary_window": {
                    "used_percent": 30,
                    "limit_window_seconds": 18_000,
                    "reset_at": SHORT_RESET_B
                },
                "secondary_window": {
                    "used_percent": 15,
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
    insert_connection(&db, "conn-iso-a");
    insert_connection(&db, "conn-iso-b");

    let seeded_at = now_unix().saturating_sub(120);
    let cache = QuotaCache::default();
    let seeded_a = Reading {
        weekly_remaining_pct: Some(44.0),
        short_remaining_pct: Some(33.0),
        checked_at: seeded_at,
        ..Reading::default()
    };
    cache.put("conn-iso-a", seeded_a.clone());
    cache.put(
        "conn-iso-b",
        Reading {
            weekly_remaining_pct: Some(22.0),
            short_remaining_pct: Some(11.0),
            checked_at: seeded_at,
            ..Reading::default()
        },
    );

    let backend = CodexBackend::with_credentials(
        format!("{}/codex/responses", upstream.uri()),
        vec![
            credential("conn-iso-a", "acct-watch-a", "fixture-token-watch-a", None),
            credential("conn-iso-b", "acct-watch-b", "fixture-token-watch-b", None),
        ],
    )
    .unwrap()
    .with_quota_cache(cache.clone());

    let before = now_unix();
    backend.poll_quota_once().await;
    let after = now_unix();
    upstream.verify().await;

    assert_eq!(
        cache.get("conn-iso-a"),
        Some(seeded_a),
        "a failed poll must not overwrite or zero A's reading"
    );
    let b = cache.get("conn-iso-b").expect("B refreshed");
    assert_eq!(b.weekly_remaining_pct, Some(85.0));
    assert_eq!(b.short_remaining_pct, Some(70.0));
    assert_eq!(b.weekly_reset_at, Some(WEEKLY_RESET_B));
    assert_eq!(b.short_reset_at, Some(SHORT_RESET_B));
    assert!((before..=after).contains(&b.checked_at));
    let b_checked_at = b.checked_at;

    let (status, body) = get_json(&app(db, cache), "/api/accounts/quota").await;
    assert_eq!(status, StatusCode::OK);
    let a = account(&body, "conn-iso-a");
    assert_eq!(a["status"], "fresh");
    assert_eq!(a["reading"]["weekly_remaining_pct"], json!(44.0));
    assert_eq!(a["reading"]["short_remaining_pct"], json!(33.0));
    assert_eq!(a["reading"]["checked_at"], json!(seeded_at));

    let b = account(&body, "conn-iso-b");
    assert_eq!(b["status"], "fresh");
    assert_eq!(b["reading"]["weekly_remaining_pct"], json!(85.0));
    assert_eq!(b["reading"]["short_remaining_pct"], json!(70.0));
    assert_eq!(b["reading"]["checked_at"], json!(b_checked_at));

    let rendered = body.to_string();
    assert!(!rendered.contains("fixture upstream failure"));
    assert!(!rendered.contains("fixture-token-watch"));
}

/// The provider-level quota projection keeps one row per connection of the
/// same provider, with each row's own window/percentage and its own staleness.
#[tokio::test]
async fn provider_quota_keeps_sibling_connection_rows_and_staleness_separate() {
    let db = database();
    seed_keys(&db);
    {
        let guard = db.connection();
        repos::insert_quota_snapshot(
            &guard,
            &repos::QuotaSnapshotRow {
                provider: "codex".to_string(),
                connection_id: "conn-iso-a".to_string(),
                window_key: "weekly".to_string(),
                remaining_percentage: Some(71.5),
                is_exhausted: false,
                next_reset_at: Some("1800604800".to_string()),
                window_duration_ms: Some(604_800_000),
                raw_data: Some(json!({"state": "available", "detail": "fixture a"}).to_string()),
                created_at: String::new(),
            },
        )
        .unwrap();
        repos::insert_quota_snapshot(
            &guard,
            &repos::QuotaSnapshotRow {
                provider: "codex".to_string(),
                connection_id: "conn-iso-b".to_string(),
                window_key: "short".to_string(),
                remaining_percentage: Some(12.0),
                is_exhausted: false,
                next_reset_at: Some("1800003600".to_string()),
                window_duration_ms: Some(18_000_000),
                raw_data: Some(json!({"state": "available", "detail": "fixture b"}).to_string()),
                created_at: String::new(),
            },
        )
        .unwrap();
        guard
            .execute(
                "UPDATE quota_snapshots SET created_at = datetime('now', '-2 days')
                 WHERE connection_id = ?1",
                rusqlite::params!["conn-iso-b"],
            )
            .unwrap();
    }

    let (status, body) = get_json(&app(db, QuotaCache::default()), "/api/providers/quota").await;
    assert_eq!(status, StatusCode::OK);
    let rows = body["providers"].as_array().expect("providers array");
    assert_eq!(
        rows.len(),
        2,
        "one row per connection, not a provider aggregate: {body}"
    );

    let a = rows
        .iter()
        .find(|row| row["connection_id"] == json!("conn-iso-a"))
        .expect("A row present");
    assert_eq!(a["provider"], "codex");
    assert_eq!(a["window"], "weekly");
    assert_eq!(a["remaining_percentage"], json!(71.5));
    assert_eq!(a["state"], "available");
    assert_eq!(a["stale"], json!(false));

    let b = rows
        .iter()
        .find(|row| row["connection_id"] == json!("conn-iso-b"))
        .expect("B row present");
    assert_eq!(b["provider"], "codex");
    assert_eq!(b["window"], "short");
    assert_eq!(b["remaining_percentage"], json!(12.0));
    assert_eq!(b["state"], "available");
    assert_eq!(
        b["stale"],
        json!(true),
        "an old sibling reading is stale on its own"
    );
    assert_ne!(a["detail"], b["detail"]);
}
