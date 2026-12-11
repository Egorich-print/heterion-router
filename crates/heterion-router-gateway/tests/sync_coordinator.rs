//! R2b — the measurement coordinator (ADR-034).
//!
//! Contracts:
//! 1. `the_schedule_uses_base_interval_jitter_and_failure_backoff` — 30 min
//!    base ±20%, failures retry at 2→5→10→30 min, success restores the base.
//! 2. `a_local_target_uses_the_short_interval` — local backends are probed
//!    twice as often.
//! 3. `concurrent_measurements_of_one_connection_are_coalesced` — startup,
//!    manual sync and a burst share one listing (single-flight).
//! 4. `the_listing_sends_the_platform_session_header` — the catalogue request
//!    reuses the platform's own path headers (OpenCode).
//! 5. `periodic_probe_can_be_switched_off` — the loop is on unless disabled.

use heterion_router_gateway::provider_sync::{
    EXTERNAL_PROBE_INTERVAL_SECS, LOCAL_PROBE_INTERVAL_SECS, ProbeSchedule, SyncCoordinator,
    SyncTarget, catalog_eviction_enabled_from, fetch_catalog, periodic_probe_enabled_from,
    sync_connection,
};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{header_exists, method, path},
};

fn target(base_url: String) -> SyncTarget {
    SyncTarget {
        provider: "sambanova".to_string(),
        format: "openai".to_string(),
        base_url,
        model: Some("model-a".to_string()),
        connection_id: "connection-1".to_string(),
        token: "sk-test".to_string(),
        proxy_url: None,
        free_only: false,
    }
}

#[test]
fn the_schedule_uses_base_interval_jitter_and_failure_backoff() {
    let mut schedule = ProbeSchedule::new(EXTERNAL_PROBE_INTERVAL_SECS);
    assert_eq!(schedule.freshness_ttl_secs(), 3600);
    schedule.record_success(1_000);
    let key = "sambanova|connection-1";
    let first = schedule.next_due_unix(key) - 1_000;
    assert!(
        (1_440..=2_160).contains(&first),
        "the base interval carries ±20% jitter, got {first}s"
    );
    let mut again = ProbeSchedule::new(EXTERNAL_PROBE_INTERVAL_SECS);
    again.record_success(1_000);
    assert_eq!(
        again.next_due_unix(key),
        schedule.next_due_unix(key),
        "jitter is deterministic per key"
    );

    schedule.record_failure(2_000);
    assert_eq!(schedule.backoff_secs(), 120);
    assert_eq!(schedule.next_due_unix(key), 2_120);
    schedule.record_failure(3_000);
    assert_eq!(schedule.backoff_secs(), 300);
    schedule.record_failure(4_000);
    assert_eq!(schedule.backoff_secs(), 600);
    schedule.record_failure(5_000);
    assert_eq!(schedule.backoff_secs(), 1_800);
    schedule.record_failure(6_000);
    assert_eq!(schedule.backoff_secs(), 1_800, "the backoff is capped");
    schedule.record_success(7_000);
    assert_eq!(schedule.backoff_secs(), 0, "success restores the base");
}

#[test]
fn a_local_target_uses_the_short_interval() {
    let mut local = target("http://127.0.0.1:8084/v1".to_string());
    local.provider = "heterion-local".to_string();
    assert_eq!(local.base_interval_secs(), LOCAL_PROBE_INTERVAL_SECS);
    let mut qwen = local.clone();
    qwen.provider = "heterion-qwen4".to_string();
    assert_eq!(qwen.base_interval_secs(), LOCAL_PROBE_INTERVAL_SECS);
}

#[tokio::test]
async fn a_local_target_is_measured_by_listing_only() {
    let upstream = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(
            ResponseTemplate::new(200).set_body_string(r#"{"data":[{"id":"qwen4-iq2s"}]}"#),
        )
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"id":"x","choices":[]}"#))
        .mount(&upstream)
        .await;

    let http = reqwest::Client::new();
    let mut local = target(format!("{}/v1", upstream.uri()));
    local.provider = "heterion-local".to_string();
    let outcome = sync_connection(&http, &local).await;

    assert_eq!(outcome.catalog.len(), 1);
    assert!(
        outcome.quota.is_none(),
        "the local reserve reports no quota: listing only"
    );
    assert!(
        outcome.error.is_none(),
        "a listing-only measurement is complete"
    );
    let probes = upstream
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|request| request.url.path() == "/v1/chat/completions")
        .count();
    assert_eq!(probes, 0, "the reserve must not receive a generation probe");
}

#[test]
fn catalog_eviction_can_be_switched_off() {
    assert!(catalog_eviction_enabled_from(None));
    assert!(catalog_eviction_enabled_from(Some("1")));
    assert!(!catalog_eviction_enabled_from(Some("0")));
    assert!(!catalog_eviction_enabled_from(Some("false")));
}

#[test]
fn periodic_probe_can_be_switched_off() {
    assert!(periodic_probe_enabled_from(None));
    assert!(periodic_probe_enabled_from(Some("1")));
    assert!(!periodic_probe_enabled_from(Some("0")));
    assert!(!periodic_probe_enabled_from(Some("false")));
}

#[tokio::test]
async fn concurrent_measurements_of_one_connection_are_coalesced() {
    let upstream = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(r#"{"data":[{"id":"model-a","context_length":131072}]}"#),
        )
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"id":"x","choices":[]}"#))
        .mount(&upstream)
        .await;

    let coordinator = SyncCoordinator::new(2);
    let http = reqwest::Client::new();
    let target = target(format!("{}/v1", upstream.uri()));
    let (first, second) = tokio::join!(
        coordinator.measure(&http, target.clone()),
        coordinator.measure(&http, target)
    );

    assert_eq!(first.connection_id, second.connection_id);
    assert_eq!(first.catalog, second.catalog);
    let listings = upstream
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|request| request.url.path() == "/v1/models")
        .count();
    assert_eq!(
        listings, 1,
        "two concurrent callers must share one listing, got {listings}"
    );
}

#[tokio::test]
async fn the_listing_sends_the_platform_session_header() {
    let upstream = MockServer::start().await;
    // Only a request that carries the platform's session header is answered;
    // anything else falls through to wiremock's 404.
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .and(header_exists("x-opencode-session"))
        .respond_with(
            ResponseTemplate::new(200).set_body_string(r#"{"data":[{"id":"big-pickle"}]}"#),
        )
        .mount(&upstream)
        .await;

    let http = reqwest::Client::new();
    let catalog = fetch_catalog(
        &http,
        "opencode-free",
        Some("openai"),
        &format!("{}/v1", upstream.uri()),
        "public",
    )
    .await
    .expect("the listing must carry the session header");
    assert_eq!(catalog.len(), 1);
    assert_eq!(catalog[0].id, "big-pickle");
}
