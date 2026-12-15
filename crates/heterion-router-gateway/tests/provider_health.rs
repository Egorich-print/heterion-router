//! R2c — measured health (ADR-034).
//!
//! Contracts:
//! 1. `three_probe_failures_evict_and_success_restores` — three unambiguous
//!    refusals take the route out of the catalogue; one measured success puts
//!    it back without a restart.
//! 2. `one_dead_key_does_not_evict_the_provider` — a dead credential is not a
//!    dead provider while a sibling measures healthy.
//! 3. `a_quota_window_is_not_death` — a 429 says nothing about the route.

use heterion_router_db::{Db, repos};
use heterion_router_gateway::provider_status::FailureClass;
use heterion_router_gateway::provider_sync::{SyncCoordinator, SyncTarget, live_catalog};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

fn target(base_url: String, connection: &str) -> SyncTarget {
    SyncTarget {
        provider: "stand-health".to_string(),
        format: "openai".to_string(),
        base_url,
        model: Some("model-a".to_string()),
        connection_id: connection.to_string(),
        token: "sk-test".to_string(),
        proxy_url: None,
        free_only: false,
    }
}

fn seed_catalog(db: &Db) {
    let guard = db.connection();
    repos::replace_provider_catalog(
        &guard,
        "stand-health",
        "c1",
        &[("model-a".to_string(), None)],
    )
    .unwrap();
}

async fn refusing_platform(status: u16) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(
            ResponseTemplate::new(status)
                .set_body_string(r#"{"error":{"message":"insufficient balance"}}"#),
        )
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(status).set_body_string("insufficient balance"))
        .mount(&server)
        .await;
    server
}

async fn working_platform() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(r#"{"data":[{"id":"model-a","context_length":131072}]}"#),
        )
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("x-ratelimit-remaining-requests", "3")
                .insert_header("x-ratelimit-limit-requests", "12")
                .set_body_string(r#"{"id":"x","choices":[]}"#),
        )
        .mount(&server)
        .await;
    server
}

#[tokio::test]
async fn three_probe_failures_evict_and_success_restores() {
    let db = Db::open_in_memory().unwrap();
    db.migrate().unwrap();
    seed_catalog(&db);
    let http = reqwest::Client::new();
    let coordinator = SyncCoordinator::new(2).with_dedup_window(0);
    let bad = refusing_platform(402).await;

    for _ in 0..3 {
        coordinator
            .measure(&http, target(format!("{}/v1", bad.uri()), "c1"))
            .await;
    }
    assert!(
        coordinator.health().is_dead("stand-health", Some("c1")),
        "three unambiguous refusals mark the route dead"
    );
    assert!(
        !live_catalog(&db, &coordinator.health()).contains_key("stand-health"),
        "a dead route leaves the published catalogue"
    );

    // The built-in recovery: one positive measurement opens the route again.
    let good = working_platform().await;
    coordinator
        .measure(&http, target(format!("{}/v1", good.uri()), "c1"))
        .await;
    assert!(!coordinator.health().is_dead("stand-health", Some("c1")));
    assert!(
        live_catalog(&db, &coordinator.health()).contains_key("stand-health"),
        "a measured success restores the route without a restart"
    );
}

#[tokio::test]
async fn a_stale_credential_result_cannot_reopen_route() {
    let db = Db::open_in_memory().unwrap();
    db.migrate().unwrap();
    seed_catalog(&db);
    let coordinator = std::sync::Arc::new(SyncCoordinator::new(2).with_dedup_window(0));
    for _ in 0..3 {
        coordinator
            .health()
            .record_failure("stand-health", Some("c1"), FailureClass::Credits);
    }
    assert!(coordinator.health().is_dead("stand-health", Some("c1")));

    // Slow the platform down so the credential change lands mid-flight.
    let slow = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(std::time::Duration::from_millis(300))
                .set_body_string(r#"{"data":[{"id":"model-a"}]}"#),
        )
        .mount(&slow)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(std::time::Duration::from_millis(300))
                .insert_header("x-ratelimit-remaining-requests", "3")
                .insert_header("x-ratelimit-limit-requests", "12")
                .set_body_string(r#"{"id":"x","choices":[]}"#),
        )
        .mount(&slow)
        .await;
    let slow_uri = format!("{}/v1", slow.uri());
    let task_coordinator = coordinator.clone();
    let http = reqwest::Client::new();
    let handle = tokio::spawn(async move {
        task_coordinator
            .measure(&http, target(slow_uri, "c1"))
            .await
    });
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
    coordinator.invalidate_credential("stand-health", Some("c1"));
    handle.await.unwrap();

    assert!(
        coordinator.health().is_dead("stand-health", Some("c1")),
        "a late result of the old credential generation must not reopen the route"
    );
}

#[tokio::test]
async fn one_dead_key_does_not_evict_the_provider() {
    let db = Db::open_in_memory().unwrap();
    db.migrate().unwrap();
    seed_catalog(&db);
    let http = reqwest::Client::new();
    let coordinator = SyncCoordinator::new(2).with_dedup_window(0);
    let bad = refusing_platform(401).await;
    let good = working_platform().await;

    for _ in 0..3 {
        coordinator
            .measure(&http, target(format!("{}/v1", bad.uri()), "c1"))
            .await;
    }
    coordinator
        .measure(&http, target(format!("{}/v1", good.uri()), "c2"))
        .await;

    assert!(coordinator.health().is_dead("stand-health", Some("c1")));
    assert!(!coordinator.health().is_dead("stand-health", Some("c2")));
    assert!(
        !coordinator.health().provider_is_dead("stand-health"),
        "a healthy sibling keeps the provider in"
    );
    assert!(live_catalog(&db, &coordinator.health()).contains_key("stand-health"));
}

/// The quota reset keeps the sibling: a 429 window on one key is not death,
/// and the healthy key of the same provider stays in the catalogue.
#[tokio::test]
async fn quota_reset_keeps_healthy_sibling() {
    let db = Db::open_in_memory().unwrap();
    db.migrate().unwrap();
    seed_catalog(&db);
    let http = reqwest::Client::new();
    let coordinator = SyncCoordinator::new(2).with_dedup_window(0);
    let limited = refusing_platform(429).await;
    let good = working_platform().await;

    for _ in 0..3 {
        coordinator
            .measure(&http, target(format!("{}/v1", limited.uri()), "c1"))
            .await;
    }
    coordinator
        .measure(&http, target(format!("{}/v1", good.uri()), "c2"))
        .await;

    assert!(
        !coordinator.health().is_dead("stand-health", Some("c1")),
        "a quota window is not a dead route"
    );
    assert!(!coordinator.health().is_dead("stand-health", Some("c2")));
    assert!(!coordinator.health().provider_is_dead("stand-health"));
    assert!(live_catalog(&db, &coordinator.health()).contains_key("stand-health"));
}

#[tokio::test]
async fn a_quota_window_is_not_death() {
    let db = Db::open_in_memory().unwrap();
    db.migrate().unwrap();
    seed_catalog(&db);
    let http = reqwest::Client::new();
    let coordinator = SyncCoordinator::new(2).with_dedup_window(0);
    let limited = refusing_platform(429).await;

    for _ in 0..5 {
        coordinator
            .measure(&http, target(format!("{}/v1", limited.uri()), "c1"))
            .await;
    }
    assert!(
        !coordinator.health().is_dead("stand-health", Some("c1")),
        "429 is a quota window, not a dead route"
    );
    assert!(live_catalog(&db, &coordinator.health()).contains_key("stand-health"));
}
