//! Account quota cache surface: `GET /api/accounts/quota`.
//!
//! The endpoint lists provider connections with their cached weekly quota
//! reading and never exposes personal account fields. It is an operator
//! endpoint, gated by `ManageAuthenticated`.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use heterion_router_db::Db;
use heterion_router_gateway::{
    AppState,
    account_quota::{QuotaCache, Reading},
    backend::EchoBackend,
    build_router_with_state,
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

const MANAGE_TOKEN: &str = "fixture-accounts-quota-manage";
const READER_TOKEN: &str = "fixture-accounts-quota-reader";

fn database() -> Arc<Db> {
    let db = Arc::new(Db::open_in_memory().unwrap());
    db.migrate().unwrap();
    db
}

fn seed_keys(db: &Db) {
    db.connection()
        .execute_batch(&format!(
            "INSERT INTO api_keys (id, name, key, scopes, created_at)
             VALUES ('fixture-manage', 'fixture', '{MANAGE_TOKEN}', '[\"manage\"]', datetime('now'));
             INSERT INTO api_keys (id, name, key, scopes, created_at)
             VALUES ('fixture-reader', 'fixture', '{READER_TOKEN}', '[\"self:usage\"]', datetime('now'));"
        ))
        .unwrap();
}

fn insert_connection(db: &Db, id: &str, provider: &str, is_active: bool) {
    db.connection()
        .execute(
            "INSERT INTO provider_connections (
                 id, provider, name, email, is_active, priority,
                 access_token, api_key, proxy_url, provider_specific_data,
                 created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, 0, ?6, ?7, ?8, ?9,
                       datetime('now'), datetime('now'))",
            rusqlite::params![
                id,
                provider,
                format!("Personal Name {id}"),
                format!("private-{id}@example.test"),
                i64::from(is_active),
                format!("fixture-access-{id}"),
                format!("fixture-api-key-{id}"),
                format!("http://fixture-proxy.invalid/{id}"),
                format!("{{\"account_id\":\"private-account-{id}\"}}"),
            ],
        )
        .unwrap();
}

fn reading(weekly_remaining_pct: Option<f64>, checked_at: u64) -> Reading {
    Reading {
        weekly_remaining_pct,
        checked_at,
        ..Default::default()
    }
}

fn cache_with(readings: Vec<(&str, Reading)>) -> QuotaCache {
    let mut cache = QuotaCache::default();
    {
        let cache = &mut cache;
        for (connection_id, value) in readings {
            cache.put(connection_id, value);
        }
    }
    cache
}

fn app(db: Arc<Db>, cache: QuotaCache) -> Router {
    let state = AppState::with_db(Arc::new(EchoBackend), db).with_account_quota(cache);
    build_router_with_state(state)
}

async fn get(app: &Router, credential: Option<&str>) -> (StatusCode, Value) {
    let mut builder = Request::builder().method("GET").uri("/api/accounts/quota");
    if let Some(credential) = credential {
        builder = builder.header("authorization", format!("Bearer {credential}"));
    }
    let response = app
        .clone()
        .oneshot(builder.body(Body::empty()).unwrap())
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

fn keys(value: &Value) -> Vec<String> {
    let mut keys: Vec<String> = value.as_object().expect("object").keys().cloned().collect();
    keys.sort();
    keys
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

fn assert_known_status(account: &Value) -> &str {
    let status = account["status"].as_str().expect("status string");
    assert!(!status.is_empty(), "status must not be empty");
    assert_ne!(status, "disabled");
    assert_ne!(status, "unknown");
    status
}

#[tokio::test]
async fn accounts_quota_lists_the_reading_without_personal_fields() {
    let db = database();
    seed_keys(&db);
    insert_connection(&db, "conn-personal", "codex", true);

    let checked_at = now_unix();
    let app = app(
        db,
        cache_with(vec![("conn-personal", reading(Some(73.5), checked_at))]),
    );

    let (status, body) = get(&app, Some(MANAGE_TOKEN)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(keys(&body), vec!["accounts", "connection_error"]);
    assert_eq!(body["connection_error"], Value::Null);

    let accounts = body["accounts"].as_array().expect("accounts array");
    assert_eq!(accounts.len(), 1);
    assert_eq!(
        keys(&accounts[0]),
        vec![
            "connection_id",
            "is_active",
            "provider",
            "reading",
            "status"
        ]
    );
    let listed = &accounts[0];
    assert_eq!(listed["connection_id"], "conn-personal");
    assert_eq!(listed["provider"], "codex");
    assert_eq!(listed["is_active"], true);
    assert_eq!(
        listed["reading"],
        json!({
            "weekly_remaining_pct": 73.5,
            "short_remaining_pct": null,
            "weekly_reset_at": null,
            "short_reset_at": null,
            "checked_at": checked_at
        })
    );
    assert_known_status(listed);

    let rendered = body.to_string();
    for private in [
        "Personal Name conn-personal",
        "private-conn-personal@example.test",
        "fixture-access-conn-personal",
        "fixture-api-key-conn-personal",
        "fixture-proxy.invalid",
        "private-account-conn-personal",
    ] {
        assert!(
            !rendered.contains(private),
            "personal value leaked ({private}): {rendered}"
        );
    }
    for field in ["name", "email", "access_token", "api_key", "proxy_url"] {
        assert!(
            !rendered.contains(&format!("\"{field}\"")),
            "personal field leaked ({field}): {rendered}"
        );
    }
}

#[tokio::test]
async fn a_disabled_connection_is_listed_as_disabled() {
    let db = database();
    seed_keys(&db);
    insert_connection(&db, "conn-disabled", "codex", false);
    let app = app(db, QuotaCache::default());

    let (status, body) = get(&app, Some(MANAGE_TOKEN)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["connection_error"], Value::Null);

    let listed = account(&body, "conn-disabled");
    assert_eq!(listed["provider"], "codex");
    assert_eq!(listed["is_active"], false);
    assert_eq!(listed["status"], "disabled");
    assert_eq!(listed["reading"], Value::Null);
}

#[tokio::test]
async fn an_account_without_a_usable_reading_is_unknown() {
    let db = database();
    seed_keys(&db);
    insert_connection(&db, "conn-unmeasured", "codex", true);
    insert_connection(&db, "conn-blank", "codex", true);

    let checked_at = now_unix();
    let app = app(
        db,
        cache_with(vec![("conn-blank", reading(None, checked_at))]),
    );

    let (status, body) = get(&app, Some(MANAGE_TOKEN)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["connection_error"], Value::Null);

    let unmeasured = account(&body, "conn-unmeasured");
    assert_eq!(unmeasured["is_active"], true);
    assert_eq!(unmeasured["status"], "unknown");
    assert_eq!(unmeasured["reading"], Value::Null);

    let blank = account(&body, "conn-blank");
    assert_eq!(blank["is_active"], true);
    assert_eq!(blank["status"], "unknown");
    assert_eq!(blank["reading"], Value::Null);
}

#[tokio::test]
async fn several_accounts_keep_their_own_readings() {
    let db = database();
    seed_keys(&db);
    insert_connection(&db, "conn-a", "codex", true);
    insert_connection(&db, "conn-b", "codex", true);

    let first_checked = now_unix();
    let second_checked = first_checked.saturating_sub(120);
    let app = app(
        db,
        cache_with(vec![
            ("conn-a", reading(Some(91.0), first_checked)),
            ("conn-b", reading(Some(12.5), second_checked)),
            ("conn-ghost", reading(Some(50.0), first_checked)),
        ]),
    );

    let (status, body) = get(&app, Some(MANAGE_TOKEN)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["connection_error"], Value::Null);
    let accounts = body["accounts"].as_array().expect("accounts array");
    assert_eq!(accounts.len(), 2, "one entry per connection: {body}");

    let first = account(&body, "conn-a");
    assert_eq!(first["provider"], "codex");
    assert_eq!(first["is_active"], true);
    assert_eq!(
        first["reading"],
        json!({
            "weekly_remaining_pct": 91.0,
            "short_remaining_pct": null,
            "weekly_reset_at": null,
            "short_reset_at": null,
            "checked_at": first_checked
        })
    );
    assert_known_status(first);

    let second = account(&body, "conn-b");
    assert_eq!(second["provider"], "codex");
    assert_eq!(second["is_active"], true);
    assert_eq!(
        second["reading"],
        json!({
            "weekly_remaining_pct": 12.5,
            "short_remaining_pct": null,
            "weekly_reset_at": null,
            "short_reset_at": null,
            "checked_at": second_checked
        })
    );
    assert_known_status(second);

    assert!(
        !accounts
            .iter()
            .any(|account| account["connection_id"] == "conn-ghost"),
        "a cached reading for an unknown connection has no account: {body}"
    );
}

#[tokio::test]
async fn an_empty_account_list_is_reported_without_error() {
    let db = database();
    seed_keys(&db);
    let app = app(db, QuotaCache::default());

    let (status, body) = get(&app, Some(MANAGE_TOKEN)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({ "accounts": [], "connection_error": null }));
}

#[tokio::test]
async fn accounts_quota_requires_management_authentication() {
    let db = database();
    seed_keys(&db);
    insert_connection(&db, "conn-auth", "codex", true);
    let app = app(
        db,
        cache_with(vec![("conn-auth", reading(Some(50.0), now_unix()))]),
    );

    let (status, body) = get(&app, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(body.get("accounts").is_none(), "{body}");

    let (status, _) = get(&app, Some("fixture-not-a-key")).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, _) = get(&app, Some(READER_TOKEN)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}
