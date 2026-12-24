//! D14 — catalogue sync edge cases on the real path
//! `sync_connection -> store_outcome -> live_catalog`.
//!
//! Synthetic in-memory database, loopback-only wiremock stubs on random ports
//! and a no-proxy reqwest client. No live gateway, upstream, credential or
//! real provider data is touched.
//!
//! Contract under test:
//! 1. a valid 200 listing with an empty list is an answer, not a failure, and
//!    is not evidence of disappearance (last success stays in Auto);
//! 2. duplicate model ids collapse to one published model;
//! 3. a removed model leaves Auto only after two consecutive fresh non-empty
//!    misses and returns on the next fresh listing;
//! 4. a corrupted JSON body or wrong-shape 200 body is a catalogue failure,
//!    not a silent valid empty listing;
//! 5. 401/403/429/5xx and a timeout preserve the last successful catalogue;
//! 6. catalogue history and Auto admission are distinct: the preserved row is
//!    admitted inside the seven-day eviction window (or with a real successful
//!    call), and evicted from Auto otherwise while the row stays in history.

use std::time::Duration;

use heterion_router_db::{Db, repos};
use heterion_router_gateway::provider_status::ProviderHealth;
use heterion_router_gateway::provider_sync::{
    SyncOutcome, SyncTarget, live_catalog_with, store_outcome, sync_connection, unix_now,
};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const PROVIDER: &str = "fixture-d14";
const CONNECTION: &str = "fixture-d14-conn";
const FIXTURE_MODEL: &str = "fixture-d14-probe";
const SAVED_MODEL: &str = "saved-model";

fn database() -> Db {
    let db = Db::open_in_memory().expect("in-memory database");
    db.migrate().expect("database schema");
    db
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| (*item).to_string()).collect()
}

fn http_client(timeout: Duration) -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(timeout)
        .build()
        .expect("loopback HTTP client")
}

fn assert_loopback(server: &MockServer) {
    let uri = server.uri();
    let rest = uri.strip_prefix("http://").unwrap_or(&uri);
    let authority = rest.split('/').next().unwrap_or_default();
    let host = authority.split(':').next().unwrap_or_default();
    assert_eq!(host, "127.0.0.1", "wiremock must bind loopback: {uri}");
}

fn base_url(server: &MockServer) -> String {
    format!("{}/v1", server.uri())
}

fn target(base_url: &str) -> SyncTarget {
    SyncTarget {
        provider: PROVIDER.to_string(),
        format: "openai".to_string(),
        base_url: base_url.to_string(),
        model: Some(FIXTURE_MODEL.to_string()),
        connection_id: CONNECTION.to_string(),
        token: "fixture-token".to_string(),
        proxy_url: None,
        free_only: false,
    }
}

async fn mount_listing(server: &MockServer, status: u16, body: &str) {
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(status).set_body_string(body.to_string()))
        .mount(server)
        .await;
}

async fn mount_quota(server: &MockServer) {
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("x-ratelimit-remaining-requests", "3")
                .insert_header("x-ratelimit-limit-requests", "12")
                .set_body_string(r#"{"id":"fixture","choices":[]}"#),
        )
        .mount(server)
        .await;
}

async fn listing_server(status: u16, body: &str) -> MockServer {
    let server = MockServer::start().await;
    assert_loopback(&server);
    mount_listing(&server, status, body).await;
    mount_quota(&server).await;
    server
}

async fn models_server(models: &[&str]) -> MockServer {
    let entries: Vec<serde_json::Value> = models
        .iter()
        .map(|model| serde_json::json!({"id": *model}))
        .collect();
    let body = serde_json::json!({"data": entries}).to_string();
    listing_server(200, &body).await
}

async fn sync_store(db: &Db, server: &MockServer, timeout: Duration) -> SyncOutcome {
    let http = http_client(timeout);
    let target = target(&base_url(server));
    let outcome = sync_connection(&http, &target).await;
    store_outcome(db, &outcome);
    outcome
}

async fn seed_last_success(db: &Db) {
    let server = models_server(&[SAVED_MODEL]).await;
    let outcome = sync_store(db, &server, Duration::from_secs(5)).await;
    assert!(
        outcome.error.is_none(),
        "seed sync must succeed: {:?}",
        outcome.error
    );
    assert!(
        outcome
            .observed_catalog
            .iter()
            .any(|model| model.id == SAVED_MODEL),
        "seed listing must carry the saved model: {:?}",
        outcome.observed_catalog
    );
}

fn published(db: &Db, evict: bool) -> Vec<String> {
    live_catalog_with(db, &ProviderHealth::default(), evict)
        .get(PROVIDER)
        .cloned()
        .unwrap_or_default()
}

fn row_exists(db: &Db, model: &str) -> bool {
    let guard = db.connection();
    repos::list_provider_catalog(&guard)
        .iter()
        .any(|row| row.provider == PROVIDER && row.model_id == model)
}

fn backdate_first_seen(db: &Db, model: &str, age_secs: i64) {
    let first_seen = unix_now() as i64 - age_secs;
    let guard = db.connection();
    guard
        .execute(
            "UPDATE provider_catalog
                SET first_seen_unix = ?1
              WHERE provider = ?2 AND model_id = ?3",
            rusqlite::params![first_seen, PROVIDER, model],
        )
        .expect("backdate first_seen fixture");
}

#[tokio::test]
async fn valid_empty_200_keeps_last_success_and_is_not_a_failure() {
    let db = database();
    seed_last_success(&db).await;

    let server = listing_server(200, r#"{"data":[]}"#).await;
    let outcome = sync_store(&db, &server, Duration::from_secs(5)).await;

    assert!(
        outcome.error.is_none(),
        "a valid 200 empty listing is an answer, not a failure: {:?}",
        outcome.error
    );
    assert!(outcome.observed_catalog.is_empty());
    assert!(outcome.catalog.is_empty());
    assert_eq!(
        published(&db, true),
        strings(&[SAVED_MODEL]),
        "an empty listing is not evidence of disappearance and keeps the last success"
    );
}

#[tokio::test]
async fn duplicate_listing_entries_collapse_to_one_published_model() {
    let db = database();
    let body = r#"{"data":[
        {"id":"dup-model","context_length":100},
        {"id":"dup-model","context_length":200},
        {"id":"other-model"}
    ]}"#;
    let server = listing_server(200, body).await;
    let outcome = sync_store(&db, &server, Duration::from_secs(5)).await;

    assert!(
        outcome.error.is_none(),
        "a listing with duplicate ids is still a valid answer: {:?}",
        outcome.error
    );
    assert_eq!(
        outcome.observed_catalog.len(),
        2,
        "duplicate ids must collapse in the measured catalogue: {:?}",
        outcome.observed_catalog
    );
    assert_eq!(
        published(&db, true),
        strings(&["dup-model", "other-model"]),
        "each model id is published once"
    );
    let guard = db.connection();
    let rows = repos::list_provider_catalog(&guard);
    let provider_rows = rows.iter().filter(|row| row.provider == PROVIDER).count();
    assert_eq!(provider_rows, 2, "duplicates must not create extra rows");
}

#[tokio::test]
async fn removed_model_leaves_auto_after_two_fresh_misses_and_returns_on_fresh_listing() {
    let db = database();
    let initial = models_server(&["keep-model", "removed-model"]).await;
    let outcome = sync_store(&db, &initial, Duration::from_secs(5)).await;
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        published(&db, true),
        strings(&["keep-model", "removed-model"])
    );

    let without = models_server(&["keep-model"]).await;
    let first_miss = sync_store(&db, &without, Duration::from_secs(5)).await;
    assert!(first_miss.error.is_none(), "{:?}", first_miss.error);
    assert_eq!(
        published(&db, true),
        strings(&["keep-model", "removed-model"]),
        "one fresh miss is not disappearance"
    );

    let second_miss = sync_store(&db, &without, Duration::from_secs(5)).await;
    assert!(second_miss.error.is_none(), "{:?}", second_miss.error);
    assert_eq!(
        published(&db, true),
        strings(&["keep-model"]),
        "the second consecutive fresh miss removes the model from Auto"
    );

    let restored = models_server(&["keep-model", "removed-model"]).await;
    let restored_outcome = sync_store(&db, &restored, Duration::from_secs(5)).await;
    assert!(
        restored_outcome.error.is_none(),
        "{:?}",
        restored_outcome.error
    );
    assert_eq!(
        published(&db, true),
        strings(&["keep-model", "removed-model"]),
        "a fresh listing returns the model to Auto"
    );
}

#[tokio::test]
async fn malformed_json_200_is_a_catalogue_error_and_preserves_last_success() {
    let db = database();
    seed_last_success(&db).await;

    let server = listing_server(200, r#"{"data":[{"id":"broken""#).await;
    let outcome = sync_store(&db, &server, Duration::from_secs(5)).await;

    assert!(outcome.observed_catalog.is_empty());
    assert_eq!(
        published(&db, true),
        strings(&[SAVED_MODEL]),
        "a corrupted answer must not clear the last successful catalogue"
    );
    assert!(
        outcome.error.is_some(),
        "a truncated 200 JSON body is a catalogue failure, not a valid empty listing; error was {:?}",
        outcome.error
    );
}

#[tokio::test]
async fn wrong_shape_200_is_a_catalogue_error_and_preserves_last_success() {
    let db = database();
    seed_last_success(&db).await;

    let server = listing_server(200, r#"{"data":{"items":[{"id":"nested"}]}}"#).await;
    let outcome = sync_store(&db, &server, Duration::from_secs(5)).await;

    assert!(outcome.observed_catalog.is_empty());
    assert_eq!(
        published(&db, true),
        strings(&[SAVED_MODEL]),
        "a wrong-shape answer must not clear the last successful catalogue"
    );
    assert!(
        outcome.error.is_some(),
        "a 200 body with an unexpected listing shape is a catalogue failure, not a valid empty listing; error was {:?}",
        outcome.error
    );
}

async fn assert_status_preserves_last_success(status: u16) {
    let db = database();
    seed_last_success(&db).await;

    let server = listing_server(status, r#"{"error":"fixture failure"}"#).await;
    let outcome = sync_store(&db, &server, Duration::from_secs(5)).await;

    assert!(outcome.observed_catalog.is_empty());
    assert!(
        outcome
            .error
            .as_deref()
            .is_some_and(|error| error.contains(&format!("HTTP {status}"))),
        "HTTP {status} must surface as a catalogue error, got {:?}",
        outcome.error
    );
    assert_eq!(
        published(&db, true),
        strings(&[SAVED_MODEL]),
        "HTTP {status} must preserve the last successful catalogue"
    );
}

#[tokio::test]
async fn http_401_preserves_last_success() {
    assert_status_preserves_last_success(401).await;
}

#[tokio::test]
async fn http_403_preserves_last_success() {
    assert_status_preserves_last_success(403).await;
}

#[tokio::test]
async fn http_429_preserves_last_success() {
    assert_status_preserves_last_success(429).await;
}

#[tokio::test]
async fn http_500_preserves_last_success() {
    assert_status_preserves_last_success(500).await;
}

#[tokio::test]
async fn http_503_preserves_last_success() {
    assert_status_preserves_last_success(503).await;
}

#[tokio::test]
async fn timeout_preserves_last_success() {
    let db = database();
    seed_last_success(&db).await;

    let slow = MockServer::start().await;
    assert_loopback(&slow);
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_millis(600))
                .set_body_string(r#"{"data":[{"id":"late-model"}]}"#),
        )
        .mount(&slow)
        .await;
    mount_quota(&slow).await;

    let outcome = sync_store(&db, &slow, Duration::from_millis(100)).await;

    assert!(outcome.observed_catalog.is_empty());
    assert!(
        outcome
            .error
            .as_deref()
            .is_some_and(|error| error.starts_with("catalogue request failed")),
        "a timed-out listing must surface as a catalogue error, got {:?}",
        outcome.error
    );
    assert_eq!(
        published(&db, true),
        strings(&[SAVED_MODEL]),
        "a timed-out listing must preserve the last successful catalogue"
    );
}

#[tokio::test]
async fn preserved_last_success_is_admitted_inside_the_eviction_window() {
    let db = database();
    seed_last_success(&db).await;
    backdate_first_seen(&db, SAVED_MODEL, 6 * 24 * 60 * 60);

    let failing = listing_server(500, r#"{"error":"fixture failure"}"#).await;
    let outcome = sync_store(&db, &failing, Duration::from_secs(5)).await;
    assert!(outcome.error.is_some());

    assert!(
        row_exists(&db, SAVED_MODEL),
        "a failed refresh keeps the last success in catalogue history"
    );
    assert_eq!(
        published(&db, true),
        strings(&[SAVED_MODEL]),
        "inside the seven-day window the preserved catalogue stays admitted to Auto"
    );
}

#[tokio::test]
async fn preserved_catalogue_older_than_seven_days_without_real_call_is_evicted_from_auto() {
    let db = database();
    seed_last_success(&db).await;
    backdate_first_seen(&db, SAVED_MODEL, 8 * 24 * 60 * 60);

    let failing = listing_server(503, r#"{"error":"fixture failure"}"#).await;
    let outcome = sync_store(&db, &failing, Duration::from_secs(5)).await;
    assert!(outcome.error.is_some());

    assert!(
        row_exists(&db, SAVED_MODEL),
        "eviction removes the model from Auto, not from catalogue history"
    );
    assert!(
        published(&db, true).is_empty(),
        "older than seven days without a real successful call, the preserved row leaves Auto"
    );
    assert_eq!(
        published(&db, false),
        strings(&[SAVED_MODEL]),
        "with eviction switched off the preserved row is still offered"
    );

    {
        let guard = db.connection();
        guard
            .execute(
                "INSERT INTO call_logs (id, timestamp, status, provider, model)
                 VALUES ('fixture-d14-real-call', datetime('now', '-1 day'), 200, ?1, ?2)",
                rusqlite::params![PROVIDER, SAVED_MODEL],
            )
            .expect("insert real-call fixture");
    }
    assert_eq!(
        published(&db, true),
        strings(&[SAVED_MODEL]),
        "a real 200 call inside seven days keeps an old first-seen model admitted"
    );
}
