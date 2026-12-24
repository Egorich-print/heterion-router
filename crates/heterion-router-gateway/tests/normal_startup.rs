//! Startup catalogue sync: target selection, loopback measurement and key rotation.
//!
//! Every test uses an in-memory database, synthetic keys and strict loopback
//! endpoints. Nothing here talks to a live gateway, port 20128, real provider
//! data or the internet.
//!
//! The registry type has no public constructor (`ProviderRegistry::from_entries`
//! is private), so the selection tests use the real registry with a database
//! limited to its loopback providers and every measured target is asserted to
//! be loopback before any request is made. The stub-based tests construct
//! `SyncTarget` values directly, which is the public shape `sync_targets`
//! produces.

use std::time::Duration;

use heterion_router_crypto::FieldCrypto;
use heterion_router_db::{Db, repos};
use heterion_router_gateway::catalog::CatalogState;
use heterion_router_gateway::provider_status::{ProviderReason, is_keyless, keyless_candidate};
use heterion_router_gateway::provider_sync::{
    ANONYMOUS_CONNECTION, SyncCoordinator, SyncTarget, live_catalog, sync_targets,
};
use heterion_router_gateway::quota::QuotaState;
use heterion_router_providers::ProviderRegistry;
use serde_json::json;
use wiremock::matchers::{header, header_exists, method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

const FIXTURE_CRYPTO_SECRET: &str =
    "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn database() -> Db {
    let db = Db::open_in_memory().unwrap();
    db.migrate().unwrap();
    db
}

fn connection(
    id: &str,
    provider: &str,
    priority: i64,
    is_active: bool,
    api_key: Option<&str>,
) -> repos::ConnectionRow {
    repos::ConnectionRow {
        id: id.to_string(),
        provider: provider.to_string(),
        auth_type: Some("apikey".to_string()),
        name: Some(format!("Fixture {id}")),
        email: Some(format!("fixture-{id}@example.test")),
        priority,
        is_active,
        access_token: None,
        refresh_token: None,
        expires_at: None,
        api_key: api_key.map(str::to_string),
        proxy_url: None,
        proxy_enabled: true,
        provider_specific_data: None,
    }
}

fn upsert_connection(db: &Db, row: &repos::ConnectionRow) {
    let guard = db.connection();
    repos::upsert_connection(&guard, row).unwrap();
}

fn seed_probe(db: &Db, provider: &str, reason: ProviderReason) {
    seed_probe_at(
        db,
        provider,
        reason,
        "http://127.0.0.1:9/v1/chat/completions",
    );
}

fn seed_probe_at(db: &Db, provider: &str, reason: ProviderReason, url: &str) {
    let guard = db.connection();
    repos::upsert_provider_probe(
        &guard,
        &repos::ProviderProbeRow {
            provider: provider.to_string(),
            url: url.to_string(),
            status: Some(if reason == ProviderReason::Served {
                200
            } else {
                401
            }),
            reason: reason.as_str().to_string(),
            body_excerpt: String::new(),
            probed_at: String::new(),
        },
    )
    .unwrap();
}

fn loopback_client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap()
}

fn target(
    provider: &str,
    base_url: String,
    connection_id: &str,
    token: &str,
    model: Option<&str>,
    free_only: bool,
) -> SyncTarget {
    SyncTarget {
        provider: provider.to_string(),
        format: "openai".to_string(),
        base_url,
        model: model.map(str::to_string),
        connection_id: connection_id.to_string(),
        token: token.to_string(),
        proxy_url: None,
        free_only,
    }
}

fn url_host(url: &str) -> String {
    let rest = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))
        .unwrap_or_else(|| panic!("not an http(s) URL: {url}"));
    let authority = rest.split('/').next().unwrap_or(rest);
    assert!(!authority.contains('@'), "userinfo in URL: {url}");
    if let Some(inner) = authority.strip_prefix('[') {
        return inner
            .split(']')
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
    }
    authority
        .split(':')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase()
}

fn assert_loopback_url(url: &str) {
    let host = url_host(url);
    assert!(
        matches!(host.as_str(), "127.0.0.1" | "localhost" | "::1"),
        "test endpoint is not loopback: {url}"
    );
}

// Also check Host on received requests: wiremock prepends a synthetic
// http://localhost (without a port) to origin-form request paths.
fn assert_all_targets_loopback(targets: &[SyncTarget]) {
    for target in targets {
        assert_loopback_url(&target.base_url);
    }
}

fn authorization(request: &Request) -> Option<&str> {
    request
        .headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
}

fn approx(actual: Option<f64>, expected: f64) {
    let actual = actual.expect("a numeric percentage");
    assert!(
        (actual - expected).abs() < 0.01,
        "expected about {expected}%, got {actual}%"
    );
}

/// The keyless gate: both `none` and `optional` are keyless, but only the
/// plain OpenAI dialect on a real HTTP endpoint with no connection of its own
/// may enter the anonymous pass.
#[test]
fn keyless_gate_accepts_none_and_optional_only_for_a_plain_http_openai_provider() {
    assert!(is_keyless(Some("none")));
    assert!(is_keyless(Some("optional")));
    assert!(!is_keyless(Some("apikey")));
    assert!(!is_keyless(Some("oauth")));
    assert!(!is_keyless(None));

    let loopback = "http://127.0.0.1:11435/v1";
    assert!(keyless_candidate(
        Some("openai"),
        Some("optional"),
        Some(loopback),
        Some("default"),
        false
    ));
    assert!(keyless_candidate(
        Some("openai"),
        Some("none"),
        Some(loopback),
        Some("default"),
        false
    ));
    assert!(
        !keyless_candidate(
            Some("openai"),
            Some("optional"),
            Some(loopback),
            Some("default"),
            true
        ),
        "a provider with its own connection is measured through that connection"
    );
    assert!(
        !keyless_candidate(
            Some("openai"),
            Some("optional"),
            Some(loopback),
            Some("web"),
            false
        ),
        "a web executor is not an HTTP models endpoint"
    );
    assert!(
        !keyless_candidate(
            Some("gemini"),
            Some("optional"),
            Some(loopback),
            Some("default"),
            false
        ),
        "only the OpenAI dialect can be served without a credential"
    );
    assert!(
        !keyless_candidate(
            Some("openai"),
            Some("optional"),
            Some("ftp://127.0.0.1/v1"),
            Some("default"),
            false
        ),
        "a non-http endpoint is not measurable"
    );

    let registry = ProviderRegistry::load();
    assert_eq!(
        registry
            .get("opencode-free")
            .and_then(|entry| entry.auth_type.as_deref()),
        Some("optional")
    );
    assert!(registry.allows_keyless("opencode-free"));
    assert_eq!(
        registry
            .get("heterion-local")
            .and_then(|entry| entry.auth_type.as_deref()),
        Some("none")
    );
    assert!(registry.allows_keyless("heterion-local"));
}

/// Empty registry connections, an inactive connection, an unknown provider,
/// an unserved keyless provider, a non-measurable web executor and a served
/// apikey provider all stay out of the target list.
#[test]
fn sync_targets_skips_disabled_unknown_and_unserved_providers() {
    let db = database();
    let registry = ProviderRegistry::load();

    upsert_connection(
        &db,
        &connection(
            "conn-gemma",
            "mlx-gemma",
            0,
            true,
            Some("fixture-key-gemma"),
        ),
    );
    upsert_connection(
        &db,
        &connection(
            "conn-qwen-off",
            "mlx-qwen",
            0,
            false,
            Some("fixture-key-qwen"),
        ),
    );
    upsert_connection(
        &db,
        &connection(
            "conn-ghost",
            "ghost-provider-not-in-registry",
            0,
            true,
            Some("fixture-key-ghost"),
        ),
    );
    seed_probe(&db, "heterion-local", ProviderReason::NeedsKey);
    seed_probe(&db, "duckduckgo-web", ProviderReason::Served);
    seed_probe(&db, "openai", ProviderReason::Served);

    let targets = sync_targets(&db, &registry, None);
    let providers: Vec<&str> = targets
        .iter()
        .map(|target| target.provider.as_str())
        .collect();
    assert_eq!(
        providers,
        vec!["mlx-gemma"],
        "only the active loopback apikey connection is measurable: {targets:?}"
    );
    assert_eq!(targets.len(), 1);
    assert_eq!(targets[0].connection_id, "conn-gemma");
    assert_eq!(targets[0].token, "fixture-key-gemma");
    assert_eq!(targets[0].base_url, "http://localhost:11435/v1");
    assert!(targets[0].proxy_url.is_none());
    assert!(!targets[0].free_only);
    assert_all_targets_loopback(&targets);
}

#[test]
fn sync_targets_rejects_a_served_probe_for_another_local_port() {
    let db = database();
    let registry = ProviderRegistry::load();
    assert_eq!(
        registry.base_url("heterion-local"),
        Some("http://127.0.0.1:8080/v1")
    );
    seed_probe(&db, "heterion-local", ProviderReason::Served);
    assert!(sync_targets(&db, &registry, None).is_empty());
}

/// A served keyless provider without a connection becomes one anonymous
/// target with no credential at all.
#[test]
fn sync_targets_adds_a_served_keyless_provider_anonymously() {
    let db = database();
    let registry = ProviderRegistry::load();
    seed_probe_at(
        &db,
        "heterion-local",
        ProviderReason::Served,
        "http://127.0.0.1:8080/v1/chat/completions",
    );

    let targets = sync_targets(&db, &registry, None);
    assert_eq!(
        targets.len(),
        1,
        "one served keyless loopback provider: {targets:?}"
    );
    let target = &targets[0];
    assert_eq!(target.provider, "heterion-local");
    assert_eq!(target.connection_id, ANONYMOUS_CONNECTION);
    assert_eq!(target.connection_id, "anonymous");
    assert!(target.token.is_empty(), "keyless listings carry no bearer");
    assert_eq!(target.base_url, "http://127.0.0.1:8080/v1");
    assert_eq!(target.format, "openai");
    assert!(target.proxy_url.is_none());
    assert!(!target.free_only);
    assert_all_targets_loopback(&targets);
}

/// Two active connections of one provider must each be one target with its
/// own credential. The current selection loop loads every credential for the
/// provider inside every connection row, so this is expected to fail with
/// four targets (a repeated pair) until the implementation is fixed.
#[test]
fn multiple_active_connections_yield_one_target_each() {
    let db = database();
    let registry = ProviderRegistry::load();

    upsert_connection(
        &db,
        &connection(
            "conn-gemma-high",
            "mlx-gemma",
            10,
            true,
            Some("fixture-key-high"),
        ),
    );
    upsert_connection(
        &db,
        &connection(
            "conn-gemma-low",
            "mlx-gemma",
            5,
            true,
            Some("fixture-key-low"),
        ),
    );
    upsert_connection(
        &db,
        &connection(
            "conn-gemma-off",
            "mlx-gemma",
            1,
            false,
            Some("fixture-key-off"),
        ),
    );

    let targets: Vec<SyncTarget> = sync_targets(&db, &registry, None)
        .into_iter()
        .filter(|target| target.provider == "mlx-gemma")
        .collect();
    let seen: Vec<(&str, &str)> = targets
        .iter()
        .map(|target| (target.connection_id.as_str(), target.token.as_str()))
        .collect();
    assert_eq!(
        targets.len(),
        2,
        "two active connections must produce two targets, got {seen:?}"
    );
    assert_eq!(
        seen,
        vec![
            ("conn-gemma-high", "fixture-key-high"),
            ("conn-gemma-low", "fixture-key-low"),
        ],
        "active connections keep priority order and the disabled row stays out"
    );
    assert_all_targets_loopback(&targets);
}

/// Changing a stored key is reflected by the next target selection without a
/// restart, and an encrypted key is never measured without the crypto key.
#[test]
fn rotating_a_key_changes_the_target_token() {
    let db = database();
    let registry = ProviderRegistry::load();
    let crypto = FieldCrypto::from_secret(FIXTURE_CRYPTO_SECRET).unwrap();

    let first_key = crypto.encrypt("fixture-key-one");
    upsert_connection(
        &db,
        &connection("conn-gemma", "mlx-gemma", 0, true, Some(first_key.as_str())),
    );
    assert!(
        sync_targets(&db, &registry, None).is_empty(),
        "an encrypted credential is skipped when no crypto key is supplied"
    );

    let first = sync_targets(&db, &registry, Some(&crypto));
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].connection_id, "conn-gemma");
    assert_eq!(first[0].token, "fixture-key-one");
    assert_all_targets_loopback(&first);

    let second_key = crypto.encrypt("fixture-key-two");
    upsert_connection(
        &db,
        &connection(
            "conn-gemma",
            "mlx-gemma",
            0,
            true,
            Some(second_key.as_str()),
        ),
    );
    let rotated = sync_targets(&db, &registry, Some(&crypto));
    assert_eq!(rotated.len(), 1);
    assert_eq!(rotated[0].connection_id, "conn-gemma");
    assert_eq!(rotated[0].token, "fixture-key-two");
    assert_ne!(rotated[0].token, first[0].token);
    assert_all_targets_loopback(&rotated);
}

/// Two connections of one provider sent to a loopback stub keep their own
/// keys and results; the stored catalogue publishes both connections' models.
#[tokio::test]
async fn measure_targets_measures_each_connection_with_its_own_key() {
    let stub = MockServer::start().await;
    let base_url = format!("{}/v1", stub.uri());
    let client = loopback_client();

    for (key, model, remaining) in [
        ("fixture-key-a", "model-a", "3"),
        ("fixture-key-b", "model-b", "1"),
    ] {
        let bearer = format!("Bearer {key}");
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .and(header("authorization", bearer.as_str()))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"data": [{"id": model}]})),
            )
            .expect(1)
            .mount(&stub)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(header("authorization", bearer.as_str()))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("x-ratelimit-remaining-requests", remaining)
                    .insert_header("x-ratelimit-limit-requests", "4")
                    .set_body_string(r#"{"id":"probe","choices":[]}"#),
            )
            .expect(1)
            .mount(&stub)
            .await;
    }

    let db = database();
    let coordinator = SyncCoordinator::new(2).with_dedup_window(0);
    let targets = vec![
        target(
            "fixture-provider",
            base_url.clone(),
            "conn-a",
            "fixture-key-a",
            Some("model-a"),
            false,
        ),
        target(
            "fixture-provider",
            base_url,
            "conn-b",
            "fixture-key-b",
            Some("model-b"),
            false,
        ),
    ];
    assert_all_targets_loopback(&targets);

    let outcomes = coordinator.measure_targets(&db, targets, &client).await;
    assert_eq!(outcomes.len(), 2);

    let a = outcomes
        .iter()
        .find(|outcome| outcome.connection_id == "conn-a")
        .expect("connection a outcome");
    let b = outcomes
        .iter()
        .find(|outcome| outcome.connection_id == "conn-b")
        .expect("connection b outcome");
    assert_eq!(a.provider, "fixture-provider");
    assert_eq!(
        a.catalog
            .iter()
            .map(|model| model.id.as_str())
            .collect::<Vec<_>>(),
        vec!["model-a"]
    );
    approx(
        a.quota
            .as_ref()
            .and_then(|quota| quota.remaining_percentage),
        75.0,
    );
    assert!(a.error.is_none(), "unexpected error: {:?}", a.error);
    assert_eq!(
        b.catalog
            .iter()
            .map(|model| model.id.as_str())
            .collect::<Vec<_>>(),
        vec!["model-b"]
    );
    approx(
        b.quota
            .as_ref()
            .and_then(|quota| quota.remaining_percentage),
        25.0,
    );
    assert!(b.error.is_none(), "unexpected error: {:?}", b.error);

    let models = live_catalog(&db, &coordinator.health());
    let mut published = models.get("fixture-provider").cloned().unwrap_or_default();
    published.sort();
    assert_eq!(
        published,
        vec!["model-a".to_string(), "model-b".to_string()]
    );
    let state = CatalogState::new();
    assert_eq!(state.publish(models), 1);
    let mut snapshot_published = state
        .snapshot()
        .models
        .get("fixture-provider")
        .cloned()
        .unwrap_or_default();
    snapshot_published.sort();
    assert_eq!(
        snapshot_published,
        vec!["model-a".to_string(), "model-b".to_string()]
    );

    let requests = stub.received_requests().await.unwrap();
    assert_eq!(requests.len(), 4, "2 listings and 2 quota probes");
    let mut keys: Vec<&str> = requests
        .iter()
        .filter_map(|request| {
            authorization(request).map(|value| value.trim_start_matches("Bearer "))
        })
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        vec![
            "fixture-key-a",
            "fixture-key-a",
            "fixture-key-b",
            "fixture-key-b"
        ]
    );
    for request in &requests {
        assert_eq!(request.headers["host"], stub.address().to_string());
        assert!(
            matches!(request.url.path(), "/v1/models" | "/v1/chat/completions"),
            "unexpected stub path {}",
            request.url.path()
        );
    }
    stub.verify().await;
}

/// The anonymous optional area sends no Authorization header, carries the
/// OpenCode session header, keeps only zero-priced models in the catalogue,
/// and records the full listing as the observed catalogue.
#[tokio::test]
async fn optional_free_only_target_is_measured_anonymously_with_the_session_header() {
    let stub = MockServer::start().await;
    let base_url = format!("{}/v1", stub.uri());
    let client = loopback_client();

    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .and(header_exists("authorization"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&stub)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .and(header_exists("x-opencode-session"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [
                {"id": "free-model", "cost": {"text": {"input": {"price": 0}}}},
                {"id": "paid-model", "cost": {"text": {"input": {"price": 0.5}}}},
                {"id": "unknown-price"}
            ]
        })))
        .expect(1)
        .mount(&stub)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(header_exists("authorization"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&stub)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(header_exists("x-opencode-session"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("x-ratelimit-remaining-requests", "4")
                .insert_header("x-ratelimit-limit-requests", "5")
                .set_body_string(r#"{"id":"probe","choices":[]}"#),
        )
        .expect(1)
        .mount(&stub)
        .await;

    let db = database();
    let coordinator = SyncCoordinator::new(2).with_dedup_window(0);
    let targets = vec![target(
        "opencode-free",
        base_url,
        ANONYMOUS_CONNECTION,
        "",
        Some("free-model"),
        true,
    )];
    assert_all_targets_loopback(&targets);

    let outcomes = coordinator.measure_targets(&db, targets, &client).await;
    assert_eq!(outcomes.len(), 1);
    let outcome = &outcomes[0];
    assert!(outcome.free_only);
    assert_eq!(outcome.connection_id, ANONYMOUS_CONNECTION);
    assert!(
        outcome.error.is_none(),
        "unexpected error: {:?}",
        outcome.error
    );
    assert_eq!(
        outcome
            .catalog
            .iter()
            .map(|model| model.id.as_str())
            .collect::<Vec<_>>(),
        vec!["free-model"],
        "only the zero-priced model is offered"
    );
    assert_eq!(
        outcome
            .observed_catalog
            .iter()
            .map(|model| model.id.as_str())
            .collect::<Vec<_>>(),
        vec!["free-model", "paid-model", "unknown-price"],
        "the observed catalogue keeps the full listing"
    );
    let quota = outcome.quota.as_ref().expect("stub quota reading");
    assert_eq!(quota.state, QuotaState::Available);
    approx(quota.remaining_percentage, 80.0);

    let models = live_catalog(&db, &coordinator.health());
    assert_eq!(
        models.get("opencode-free").cloned().unwrap_or_default(),
        vec!["free-model".to_string()]
    );
    let state = CatalogState::new();
    assert_eq!(state.publish(models), 1);
    assert_eq!(
        state
            .snapshot()
            .models
            .get("opencode-free")
            .cloned()
            .unwrap_or_default(),
        vec!["free-model".to_string()]
    );

    let requests = stub.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2, "one listing and one quota probe");
    for request in &requests {
        assert_eq!(request.headers["host"], stub.address().to_string());
        assert!(
            authorization(request).is_none(),
            "anonymous target sent a bearer"
        );
        assert!(
            request.headers.contains_key("x-opencode-session"),
            "the OpenCode session header is required"
        );
    }
    stub.verify().await;
}

/// The local reserve is keyless and measured by listing only: no Authorization
/// header and no chat-generation probe load the model.
#[tokio::test]
async fn local_keyless_target_is_listed_without_a_bearer_or_generation_probe() {
    let stub = MockServer::start().await;
    let base_url = format!("{}/v1", stub.uri());
    let client = loopback_client();

    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .and(header_exists("authorization"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&stub)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"data": [{"id": "default"}]})),
        )
        .expect(1)
        .mount(&stub)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&stub)
        .await;

    let db = database();
    let coordinator = SyncCoordinator::new(2).with_dedup_window(0);
    let targets = vec![target(
        "heterion-local",
        base_url,
        ANONYMOUS_CONNECTION,
        "",
        Some("default"),
        false,
    )];
    assert_all_targets_loopback(&targets);

    let outcomes = coordinator.measure_targets(&db, targets, &client).await;
    assert_eq!(outcomes.len(), 1);
    let outcome = &outcomes[0];
    assert_eq!(outcome.provider, "heterion-local");
    assert_eq!(outcome.connection_id, ANONYMOUS_CONNECTION);
    assert!(outcome.quota.is_none(), "a local listing reports no quota");
    assert!(
        outcome.error.is_none(),
        "unexpected error: {:?}",
        outcome.error
    );
    assert_eq!(
        outcome
            .catalog
            .iter()
            .map(|model| model.id.as_str())
            .collect::<Vec<_>>(),
        vec!["default"]
    );

    let models = live_catalog(&db, &coordinator.health());
    assert_eq!(
        models.get("heterion-local").cloned().unwrap_or_default(),
        vec!["default".to_string()]
    );
    let state = CatalogState::new();
    assert_eq!(state.publish(models), 1);

    let requests = stub.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1, "only the listing request");
    assert_eq!(requests[0].url.path(), "/v1/models");
    assert_eq!(requests[0].headers["host"], stub.address().to_string());
    assert!(authorization(&requests[0]).is_none());
    stub.verify().await;
}

async fn mount_mlx_key(stub: &MockServer, key: &str, model_id: &str, remaining: &str) {
    let bearer = format!("Bearer {key}");
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .and(header("authorization", bearer.as_str()))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": [{"id": model_id}]})))
        .expect(1)
        .mount(stub)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(header("authorization", bearer.as_str()))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("x-ratelimit-remaining-requests", remaining)
                .insert_header("x-ratelimit-limit-requests", "5")
                .set_body_string(r#"{"id":"probe","choices":[]}"#),
        )
        .expect(1)
        .mount(stub)
        .await;
}

/// The startup pass on the real registry: a fresh database produces no target
/// and no request; a database with only the loopback mlx-gemma connection
/// produces exactly one loopback target, measures it through the local stub,
/// stores and publishes its catalogue, then follows a rotated key.
#[tokio::test]
async fn startup_measure_all_uses_the_loopback_stub_and_follows_key_rotation() {
    let listener = std::net::TcpListener::bind("127.0.0.1:11435").unwrap_or_else(|error| {
        panic!(
            "loopback port 11435 is unavailable ({error}); refusing to point the test at another service"
        )
    });
    let stub = MockServer::builder().listener(listener).start().await;
    let client = loopback_client();
    let registry = ProviderRegistry::load();
    let model_id = registry
        .get("mlx-gemma")
        .and_then(|entry| entry.models.first())
        .map(|model| model.id.clone())
        .expect("mlx-gemma fixture model");
    mount_mlx_key(&stub, "fixture-key-alpha", &model_id, "4").await;
    mount_mlx_key(&stub, "fixture-key-beta", &model_id, "2").await;

    let coordinator = SyncCoordinator::new(8);

    let empty_db = database();
    let empty_outcomes = coordinator
        .measure_all(&empty_db, &registry, None, &client)
        .await;
    assert!(
        empty_outcomes.is_empty(),
        "a fresh database has no served targets: {}",
        empty_outcomes.len()
    );
    assert!(
        stub.received_requests()
            .await
            .unwrap_or_default()
            .is_empty(),
        "measure_all on a fresh database must not touch the stub"
    );

    let db = database();
    upsert_connection(
        &db,
        &connection(
            "conn-mlx-gemma",
            "mlx-gemma",
            0,
            true,
            Some("fixture-key-alpha"),
        ),
    );
    let targets = sync_targets(&db, &registry, None);
    assert_eq!(
        targets.len(),
        1,
        "only mlx-gemma is selected: {:?}",
        targets
            .iter()
            .map(|target| (target.provider.as_str(), target.base_url.as_str()))
            .collect::<Vec<_>>()
    );
    assert_eq!(targets[0].provider, "mlx-gemma");
    assert_eq!(targets[0].base_url, "http://localhost:11435/v1");
    assert_all_targets_loopback(&targets);

    let outcomes = coordinator.measure_all(&db, &registry, None, &client).await;
    assert_eq!(outcomes.len(), 1);
    let outcome = &outcomes[0];
    assert_eq!(outcome.provider, "mlx-gemma");
    assert_eq!(outcome.connection_id, "conn-mlx-gemma");
    assert!(
        outcome.error.is_none(),
        "unexpected error: {:?}",
        outcome.error
    );
    assert_eq!(
        outcome
            .catalog
            .iter()
            .map(|model| model.id.as_str())
            .collect::<Vec<_>>(),
        vec![model_id.as_str()]
    );
    let quota = outcome.quota.as_ref().expect("stub quota reading");
    assert_eq!(quota.state, QuotaState::Available);
    approx(quota.remaining_percentage, 80.0);

    let state = CatalogState::new();
    let models = live_catalog(&db, &coordinator.health());
    assert_eq!(state.publish(models), 1);
    assert_eq!(
        state
            .snapshot()
            .models
            .get("mlx-gemma")
            .cloned()
            .unwrap_or_default(),
        vec![model_id.clone()]
    );

    let first_requests = stub.received_requests().await.unwrap_or_default();
    assert_eq!(first_requests.len(), 2, "one listing and one quota probe");
    for request in &first_requests {
        assert_eq!(request.url.scheme(), "http");
        assert_eq!(request.headers["host"], "localhost:11435");
        assert_eq!(authorization(request), Some("Bearer fixture-key-alpha"));
        assert!(matches!(
            request.url.path(),
            "/v1/models" | "/v1/chat/completions"
        ));
    }

    upsert_connection(
        &db,
        &connection(
            "conn-mlx-gemma",
            "mlx-gemma",
            0,
            true,
            Some("fixture-key-beta"),
        ),
    );
    let rotated = sync_targets(&db, &registry, None);
    assert_eq!(rotated.len(), 1);
    assert_eq!(rotated[0].token, "fixture-key-beta");
    assert_all_targets_loopback(&rotated);
    // Same invalidation as admin::trigger_measurement, inside the default dedup window.
    coordinator.invalidate_credential(&rotated[0].provider, Some(&rotated[0].connection_id));

    let outcomes = coordinator.measure_all(&db, &registry, None, &client).await;
    assert_eq!(outcomes.len(), 1);
    let quota = outcomes[0].quota.as_ref().expect("rotated quota reading");
    assert_eq!(quota.state, QuotaState::Available);
    approx(quota.remaining_percentage, 40.0);

    let models = live_catalog(&db, &coordinator.health());
    assert_eq!(state.publish(models), 2);
    assert_eq!(
        state
            .snapshot()
            .models
            .get("mlx-gemma")
            .cloned()
            .unwrap_or_default(),
        vec![model_id]
    );

    let all_requests = stub.received_requests().await.unwrap_or_default();
    assert_eq!(all_requests.len(), 4, "two listings and two quota probes");
    for request in &all_requests[2..] {
        assert_eq!(request.headers["host"], "localhost:11435");
        assert_eq!(authorization(request), Some("Bearer fixture-key-beta"));
    }
    stub.verify().await;
}
