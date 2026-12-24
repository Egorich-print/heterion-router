//! Quota freshness boundary, late-measurement ordering and API status matrix.
//!
//! Contracts under test on synthetic in-memory databases (no network, no live
//! data):
//! 1. the 660-second TTL boundary: ages 659 s are fresh, 660 s and 661 s are
//!    stale, both on `Reading::fresh` and through `GET /api/accounts/quota`;
//! 2. a late (older) measurement must not overwrite a fresher cached reading,
//!    while a newer measurement still replaces an older one;
//! 3. the account status vocabulary (`disabled`, `needs_key`, `unsupported`,
//!    `unknown`, `fresh`, `stale`), the storage-failure envelope
//!    (`connection_error` without leaking SQL details) and the provider-level
//!    `exhausted` reading that carries no percentage.
//!
//! End-to-end parsing of usage JSON and x-codex-* headers on the normal wire
//! path already lives in `normal_windows.rs`; this file stays on the boundary,
//! ordering and status edges that are not covered there.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use heterion_router_db::{Db, repos};
use heterion_router_gateway::{
    AppState,
    account_quota::{QuotaCache, Reading},
    backend::EchoBackend,
    build_router_with_state,
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

const MANAGE_TOKEN: &str = "fixture-normal-freshness-manage";

fn database() -> Arc<Db> {
    let db = Arc::new(Db::open_in_memory().unwrap());
    db.migrate().unwrap();
    db
}

fn seed_keys(db: &Db) {
    db.connection()
        .execute_batch(&format!(
            "INSERT INTO api_keys (id, name, key, scopes, created_at)
             VALUES ('fixture-normal-freshness-manage', 'fixture', '{MANAGE_TOKEN}', '[\"manage\"]', datetime('now'));"
        ))
        .unwrap();
}

fn insert_connection(
    db: &Db,
    id: &str,
    provider: &str,
    auth_type: &str,
    is_active: bool,
    credential: Option<&str>,
) {
    let (access_token, api_key) = if auth_type == "oauth" {
        (credential, None)
    } else {
        (None, credential)
    };
    db.connection()
        .execute(
            "INSERT INTO provider_connections (
                 id, provider, auth_type, name, email, is_active, priority,
                 access_token, api_key, created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, ?7, ?8,
                       datetime('now'), datetime('now'))",
            rusqlite::params![
                id,
                provider,
                auth_type,
                format!("Fixture Account {id}"),
                format!("fixture-{id}@example.test"),
                i64::from(is_active),
                access_token,
                api_key,
            ],
        )
        .unwrap();
}

fn reading(weekly: Option<f64>, short: Option<f64>, checked_at: u64) -> Reading {
    Reading {
        weekly_remaining_pct: weekly,
        short_remaining_pct: short,
        checked_at,
        ..Default::default()
    }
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

/// Start a request early in a wall-clock second so 659/660/661 offsets are
/// observed by the handler in the same second they were seeded in.
async fn wait_for_fresh_second() {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let into_second = u64::from(elapsed.subsec_nanos());
    if into_second > 100_000_000 {
        let remaining = Duration::from_nanos(1_000_000_000 - into_second);
        tokio::time::sleep(remaining + Duration::from_millis(10)).await;
    }
}

async fn get(app: &Router, uri: &str, credential: Option<&str>) -> (StatusCode, Value) {
    let mut builder = Request::builder().method("GET").uri(uri);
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

/// The TTL condition itself: `now - checked_at < 660`.
#[test]
fn reading_ttl_boundary_is_659_fresh_660_and_661_stale() {
    let measured = reading(Some(50.0), Some(50.0), 1_000);
    assert!(measured.fresh(1_000), "the measurement moment is fresh");
    assert!(
        measured.fresh(1_000 + 659),
        "t+659 is still inside the 660-second TTL"
    );
    assert!(
        !measured.fresh(1_000 + 660),
        "t+660 is the first stale second"
    );
    assert!(!measured.fresh(1_000 + 661), "t+661 is stale");
}

/// The same boundary as seen through the admin API on a synthetic database:
/// one GET observes all three ages in the same wall-clock second.
#[tokio::test]
async fn account_status_switches_from_fresh_to_stale_at_660_seconds() {
    wait_for_fresh_second().await;
    let db = database();
    seed_keys(&db);
    for id in ["conn-659", "conn-660", "conn-661"] {
        insert_connection(
            &db,
            id,
            "codex",
            "oauth",
            true,
            Some("fixture-access-token"),
        );
    }

    let base = now_unix();
    let cache = QuotaCache::default();
    cache.put(
        "conn-659",
        reading(Some(70.0), Some(50.0), base.saturating_sub(659)),
    );
    cache.put(
        "conn-660",
        reading(Some(70.0), Some(50.0), base.saturating_sub(660)),
    );
    cache.put(
        "conn-661",
        reading(Some(70.0), Some(50.0), base.saturating_sub(661)),
    );

    let (status, body) = get(&app(db, cache), "/api/accounts/quota", Some(MANAGE_TOKEN)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["connection_error"], Value::Null);

    assert_eq!(
        account(&body, "conn-659")["status"],
        "fresh",
        "age 659 s stays fresh under the 660 s TTL: {body}"
    );
    assert_eq!(
        account(&body, "conn-660")["status"],
        "stale",
        "age 660 s is the first stale second: {body}"
    );
    assert_eq!(
        account(&body, "conn-661")["status"],
        "stale",
        "age 661 s is stale: {body}"
    );
    for id in ["conn-660", "conn-661"] {
        let row = account(&body, id);
        assert_eq!(
            row["reading"]["weekly_remaining_pct"],
            json!(70.0),
            "a stale row still reports its last reading: {body}"
        );
    }
}

/// Guard against over-correcting the ordering rule: a newer reading replaces
/// an older one.
#[test]
fn a_newer_reading_replaces_an_older_one() {
    let cache = QuotaCache::default();
    let older = reading(Some(80.0), Some(60.0), 1_000);
    let newer = reading(Some(50.0), Some(40.0), 1_060);
    cache.put("conn-order", older);
    cache.put("conn-order", newer.clone());
    assert_eq!(cache.get("conn-order"), Some(newer));
}

/// A late measurement (older `checked_at`) must not overwrite a fresher one,
/// neither in the cache nor on the API projection.
///
/// This is the reproduced defect: `QuotaCache::put` currently inserts
/// unconditionally, so an older reading replaces a newer one.
#[tokio::test]
async fn a_late_reading_does_not_overwrite_a_fresher_one() {
    let db = database();
    seed_keys(&db);
    insert_connection(
        &db,
        "conn-late",
        "codex",
        "oauth",
        true,
        Some("fixture-access-token"),
    );
    let now = now_unix();
    let newer = Reading {
        weekly_remaining_pct: Some(80.0),
        short_remaining_pct: Some(60.0),
        checked_at: now,
        ..Default::default()
    };
    let late = Reading {
        weekly_remaining_pct: Some(20.0),
        short_remaining_pct: Some(10.0),
        checked_at: now.saturating_sub(30),
        ..Default::default()
    };

    let cache = QuotaCache::default();
    cache.put("conn-late", newer.clone());
    cache.put("conn-late", late);
    assert_eq!(
        cache.get("conn-late"),
        Some(newer.clone()),
        "a late measurement must not replace the newer cached reading"
    );

    let (status, body) = get(&app(db, cache), "/api/accounts/quota", Some(MANAGE_TOKEN)).await;
    assert_eq!(status, StatusCode::OK);
    let row = account(&body, "conn-late");
    assert_eq!(row["status"], "fresh");
    assert_eq!(row["reading"]["weekly_remaining_pct"], json!(80.0));
    assert_eq!(row["reading"]["short_remaining_pct"], json!(60.0));
    assert_eq!(row["reading"]["checked_at"], json!(now));
}

/// Every account status on one synthetic database, reached through the router.
/// Cached readings on disabled/needs_key rows must not change their status.
#[tokio::test]
async fn accounts_quota_reports_each_status_on_a_synthetic_database() {
    let db = database();
    seed_keys(&db);
    insert_connection(
        &db,
        "conn-disabled",
        "codex",
        "oauth",
        false,
        Some("fixture-access-token"),
    );
    insert_connection(&db, "conn-needs-key", "codex", "oauth", true, None);
    insert_connection(
        &db,
        "conn-unsupported",
        "openai",
        "apikey",
        true,
        Some("fixture-key-unsupported"),
    );
    insert_connection(
        &db,
        "conn-unknown",
        "codex",
        "oauth",
        true,
        Some("fixture-access-token"),
    );
    insert_connection(
        &db,
        "conn-fresh",
        "codex",
        "oauth",
        true,
        Some("fixture-access-token"),
    );
    insert_connection(
        &db,
        "conn-stale",
        "codex",
        "oauth",
        true,
        Some("fixture-access-token"),
    );

    let now = now_unix();
    let cache = QuotaCache::default();
    cache.put("conn-disabled", reading(Some(10.0), Some(10.0), now));
    cache.put("conn-needs-key", reading(Some(10.0), Some(10.0), now));
    cache.put("conn-fresh", reading(Some(62.5), Some(87.5), now));
    cache.put(
        "conn-stale",
        reading(Some(90.0), Some(10.0), now.saturating_sub(661)),
    );

    let (status, body) = get(&app(db, cache), "/api/accounts/quota", Some(MANAGE_TOKEN)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["connection_error"], Value::Null);

    let disabled = account(&body, "conn-disabled");
    assert_eq!(disabled["status"], "disabled");
    assert_eq!(disabled["is_active"], json!(false));
    assert_eq!(disabled["reading"], Value::Null);

    let needs_key = account(&body, "conn-needs-key");
    assert_eq!(needs_key["status"], "needs_key");
    assert_eq!(needs_key["reading"], Value::Null);

    let unsupported = account(&body, "conn-unsupported");
    assert_eq!(unsupported["status"], "unsupported");
    assert_eq!(unsupported["provider"], "openai");
    assert_eq!(unsupported["reading"], Value::Null);

    let unknown = account(&body, "conn-unknown");
    assert_eq!(unknown["status"], "unknown");
    assert_eq!(unknown["provider"], "codex");
    assert_eq!(unknown["reading"], Value::Null);

    let fresh = account(&body, "conn-fresh");
    assert_eq!(fresh["status"], "fresh");
    assert_eq!(fresh["reading"]["weekly_remaining_pct"], json!(62.5));
    assert_eq!(fresh["reading"]["short_remaining_pct"], json!(87.5));
    assert_eq!(fresh["reading"]["checked_at"], json!(now));

    let stale = account(&body, "conn-stale");
    assert_eq!(stale["status"], "stale");
    assert_eq!(stale["reading"]["weekly_remaining_pct"], json!(90.0));
    assert_eq!(stale["reading"]["short_remaining_pct"], json!(10.0));
    assert_eq!(
        stale["reading"]["checked_at"],
        json!(now.saturating_sub(661))
    );
}

/// A storage failure while listing connections is reported as the fixed
/// `connection_error` envelope; SQL text and details are not echoed.
#[tokio::test]
async fn a_storage_failure_on_connections_is_reported_without_echoing_details() {
    let db = database();
    seed_keys(&db);
    insert_connection(
        &db,
        "conn-before-failure",
        "codex",
        "oauth",
        true,
        Some("fixture-access-token"),
    );
    {
        let guard = db.connection();
        guard
            .execute_batch("DROP TABLE provider_connections")
            .unwrap();
    }

    let cache = QuotaCache::default();
    cache.put(
        "conn-before-failure",
        reading(Some(50.0), Some(50.0), now_unix()),
    );
    let (status, body) = get(&app(db, cache), "/api/accounts/quota", Some(MANAGE_TOKEN)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["accounts"], json!([]));
    assert_eq!(body["connection_error"], json!("connections unavailable"));
    let rendered = body.to_string();
    assert!(
        !rendered.contains("no such table"),
        "SQL error text leaked: {rendered}"
    );
    assert!(
        !rendered.contains("provider_connections"),
        "table name leaked: {rendered}"
    );
}

/// Provider-level measurement: an exhausted reading without a percentage stays
/// `exhausted` with a null percentage, never a fabricated zero.
#[tokio::test]
async fn provider_quota_reports_exhausted_without_a_percentage() {
    let db = database();
    seed_keys(&db);
    {
        let guard = db.connection();
        repos::insert_quota_snapshot(
            &guard,
            &repos::QuotaSnapshotRow {
                provider: "gemini".to_string(),
                connection_id: "conn-gemini".to_string(),
                window_key: "rate_limit".to_string(),
                remaining_percentage: None,
                is_exhausted: true,
                next_reset_at: None,
                window_duration_ms: None,
                raw_data: Some(
                    "{\"state\":\"exhausted\",\"detail\":\"rate limit reached\"}".to_string(),
                ),
                created_at: String::new(),
            },
        )
        .unwrap();
    }

    let (status, body) = get(
        &app(db, QuotaCache::default()),
        "/api/providers/quota",
        Some(MANAGE_TOKEN),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let providers = body["providers"].as_array().expect("providers array");
    assert_eq!(providers.len(), 1, "one provider reading: {body}");
    let row = &providers[0];
    assert_eq!(row["provider"], "gemini");
    assert_eq!(row["connection_id"], "conn-gemini");
    assert_eq!(row["state"], "exhausted");
    assert_eq!(row["exhausted"], json!(true));
    assert_eq!(
        row["remaining_percentage"],
        Value::Null,
        "an exhausted reading without a percentage must stay null, not zero"
    );
    assert_eq!(row["stale"], json!(false), "a snapshot taken now is fresh");
}
