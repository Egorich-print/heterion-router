//! The platforms' own catalogue and quota — measured, stored, reported.
//!
//! Contracts:
//! 1. `a_measured_catalogue_is_stored_as_it_arrived` — the models a platform
//!    lists land in `provider_catalog`, under the connection they were
//!    fetched with.
//! 2. `a_quota_reading_is_read_from_the_answer` — the rate-limit headers and
//!    the text of a refusal say how much of the budget is left.
//! 3. `the_admin_api_reports_both` — `GET /api/providers/catalog` and
//!    `GET /api/providers/quota` show what was measured, and a fresh
//!    measurement replaces the old catalogue instead of adding to it.

use std::sync::Arc;

use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use heterion_router_db::{Db, repos};
use heterion_router_gateway::{
    AppState, backend::EchoBackend, build_router_with_state, provider_sync,
};
use http_body_util::BodyExt;
use tower::ServiceExt;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

/// A platform that lists two models and reports its rate-limit headers.
async fn platform() -> MockServer {
    let upstream = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"data":[{"id":"model-b","type":"embedding"},{"id":"model-a","context_length":131072}]}"#,
        ))
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("x-ratelimit-remaining-requests", "3")
                .insert_header("x-ratelimit-limit-requests", "12")
                .set_body_string(r#"{"id":"x","choices":[]}"#),
        )
        .mount(&upstream)
        .await;
    upstream
}

#[tokio::test]
async fn a_measured_catalogue_is_stored_as_it_arrived() {
    let upstream = platform().await;
    let db = Db::open_in_memory().unwrap();
    db.migrate().unwrap();
    let http = reqwest::Client::new();

    let outcome = provider_sync::sync_connection(
        &http,
        &provider_sync::SyncTarget {
            provider: "sambanova".to_string(),
            format: "openai".to_string(),
            base_url: format!("{}/v1", upstream.uri()),
            model: Some("model-a".to_string()),
            connection_id: "connection-1".to_string(),
            token: "sk-test".to_string(),
            proxy_url: None,
            free_only: false,
        },
    )
    .await;

    assert_eq!(outcome.catalog.len(), 2, "the platform listed two models");
    assert!(
        outcome.catalog.iter().any(|model| model.id == "model-a"),
        "the catalogue must carry the platform's own ids: {:?}",
        outcome.catalog
    );

    provider_sync::store_outcome(&db, &outcome);

    let guard = db.connection();
    let rows = repos::list_provider_catalog(&guard);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].provider, "sambanova");
    assert_eq!(rows[0].connection_id, "connection-1");
    assert_eq!(rows[1].model_kind.as_deref(), Some("embedding"));
    assert_eq!(
        repos::catalog_snapshot_evicted(&guard, false, 0)["sambanova"],
        ["model-a"]
    );
}

#[tokio::test]
async fn a_quota_reading_is_read_from_the_answer() {
    let upstream = platform().await;
    let http = reqwest::Client::new();

    let outcome = provider_sync::sync_connection(
        &http,
        &provider_sync::SyncTarget {
            provider: "sambanova".to_string(),
            format: "openai".to_string(),
            base_url: format!("{}/v1", upstream.uri()),
            model: Some("model-a".to_string()),
            connection_id: "connection-1".to_string(),
            token: "sk-test".to_string(),
            proxy_url: None,
            free_only: false,
        },
    )
    .await;

    let reading = outcome.quota.expect("the platform answered");
    assert_eq!(reading.state.as_str(), "available");
    assert_eq!(
        reading.remaining_percentage,
        Some(25.0),
        "3 of 12 requests left"
    );
}

#[tokio::test]
async fn a_refusal_names_the_remaining_budget() {
    let upstream = MockServer::start().await;
    // Both routes answer the same way: the probe of an `openai-responses`
    // provider goes to `/responses`, of an `openai` one to `/chat/completions`.
    for route in ["/v1/chat/completions", "/v1/responses"] {
        Mock::given(method("POST"))
            .and(path(route))
            .respond_with(ResponseTemplate::new(403).set_body_string(
                r#"{"error":{"message":"pre-consume quota failed, user quota: $0.004456, need quota: $0.032528"}}"#,
            ))
            .mount(&upstream)
            .await;
    }
    let http = reqwest::Client::new();

    let outcome = provider_sync::sync_connection(
        &http,
        &provider_sync::SyncTarget {
            provider: "agentrouter".to_string(),
            format: "openai-responses".to_string(),
            base_url: format!("{}/v1", upstream.uri()),
            model: Some("gpt-5.6-sol".to_string()),
            connection_id: "connection-2".to_string(),
            token: "sk-test".to_string(),
            proxy_url: None,
            free_only: false,
        },
    )
    .await;

    let reading = outcome.quota.expect("the platform answered");
    assert_eq!(reading.state.as_str(), "exhausted");
    let percentage = reading.remaining_percentage.expect("a percentage");
    assert!(
        (13.0..14.0).contains(&percentage),
        "expected ~13.7% left, got {percentage}"
    );
}

#[tokio::test]
async fn a_fresh_measurement_replaces_the_old_catalogue() {
    let db = Db::open_in_memory().unwrap();
    db.migrate().unwrap();
    let guard = db.connection();
    repos::replace_provider_catalog(
        &guard,
        "sambanova",
        "connection-1",
        &[("model-a".to_string(), None), ("model-b".to_string(), None)],
    )
    .unwrap();
    drop(guard);
    let guard = db.connection();
    repos::replace_provider_catalog(
        &guard,
        "sambanova",
        "connection-1",
        &[("model-c".to_string(), None)],
    )
    .unwrap();
    let rows = repos::list_provider_catalog(&guard);
    assert_eq!(
        rows.len(),
        1,
        "the old models must be gone, not kept alongside the new ones"
    );
    assert_eq!(rows[0].model_id, "model-c");
}

#[tokio::test]
async fn the_admin_api_reports_both() {
    let db = Db::open_in_memory().unwrap();
    db.migrate().unwrap();
    {
        let guard = db.connection();
        repos::replace_provider_catalog(
            &guard,
            "sambanova",
            "connection-1",
            &[("model-a".to_string(), Some(131072))],
        )
        .unwrap();
        repos::insert_quota_snapshot(
            &guard,
            &repos::QuotaSnapshotRow {
                provider: "sambanova".to_string(),
                connection_id: "connection-1".to_string(),
                window_key: "credits".to_string(),
                remaining_percentage: Some(13.7),
                is_exhausted: true,
                next_reset_at: Some("2026-11-18T00:00:00Z".to_string()),
                window_duration_ms: None,
                raw_data: Some("{\"state\":\"exhausted\"}".to_string()),
                created_at: String::new(),
            },
        )
        .unwrap();
    }

    let router = build_router_with_state(AppState::with_db(Arc::new(EchoBackend), Arc::new(db)));

    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/providers/catalog")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let payload: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(payload["providers"][0]["provider"], "sambanova");
    assert_eq!(payload["providers"][0]["count"], 1);
    let model = &payload["providers"][0]["models"][0];
    assert_eq!(model["id"], "model-a");
    assert_eq!(model["support"], "supported");
    assert_eq!(model["support_basis"], "heuristic");
    assert_eq!(model["freshness"], "listed");
    assert_eq!(model["source"], "live_listing");
    assert!(model["as_of"].is_null());

    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/providers/quota")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let payload: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(payload["providers"][0]["provider"], "sambanova");
    assert_eq!(payload["providers"][0]["exhausted"], true);
    assert_eq!(payload["providers"][0]["remaining_percentage"], 13.7);
    assert_eq!(payload["providers"][0]["remaining"], 13.7);
    assert_eq!(payload["providers"][0]["unit"], "percent");
    assert_eq!(
        payload["providers"][0]["stale"], false,
        "a reading taken now is not stale"
    );
}

#[tokio::test]
async fn a_reading_from_the_js_era_is_marked_stale() {
    let db = Db::open_in_memory().unwrap();
    db.migrate().unwrap();
    {
        let guard = db.connection();
        // The JS server wrote ISO timestamps with a `T` and a `Z`.
        guard
            .execute(
                "INSERT INTO quota_snapshots (provider, connection_id, window_key, is_exhausted, created_at)
                 VALUES ('deepseek', 'old-1', 'credits_usd', 0, '2026-09-16T23:13:55.320Z')",
                [],
            )
            .unwrap();
    }

    let router = build_router_with_state(AppState::with_db(Arc::new(EchoBackend), Arc::new(db)));
    let response = router
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/providers/quota")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let payload: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        payload["providers"][0]["stale"], true,
        "a reading from another era must not pass as a measurement: {payload}"
    );
}

/// The catalogue of a provider with several connections lists the same models
/// once: the area publishes one list, the connections only differ in the key.
#[tokio::test]
async fn the_catalogue_of_a_provider_lists_each_model_once() {
    let db = Db::open_in_memory().unwrap();
    db.migrate().unwrap();
    {
        let guard = db.connection();
        for connection in ["connection-1", "connection-2"] {
            repos::replace_provider_catalog(
                &guard,
                "sealion",
                connection,
                &[
                    ("model-a".to_string(), None),
                    ("model-b".to_string(), Some(131072)),
                ],
            )
            .unwrap();
        }
    }

    let router = build_router_with_state(AppState::with_db(Arc::new(EchoBackend), Arc::new(db)));
    let response = router
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/providers/catalog")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let payload: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        payload["providers"][0]["count"], 2,
        "two connections of one provider must not double the catalogue: {payload}"
    );
    assert_eq!(
        payload["providers"][0]["models"].as_array().unwrap().len(),
        2,
        "each model must be listed once: {payload}"
    );
}

/// A platform that answers with a pretty-printed body must not lose the state
/// of its reading: the payload is stored as JSON, and a line break inside it
/// would break the JSON around it (measured 17.11.2026 — gemini answered with a
/// multi-line body, and its reading came back as `unknown` instead of
/// `exhausted`).
#[tokio::test]
async fn a_reading_with_a_multiline_answer_keeps_its_state() {
    let db = Db::open_in_memory().unwrap();
    db.migrate().unwrap();

    let outcome = provider_sync::SyncOutcome {
        provider: "gemini".to_string(),
        connection_id: "connection-1".to_string(),
        catalog: Vec::new(),
        observed_catalog: Vec::new(),
        free_only: false,
        quota: Some(heterion_router_gateway::quota::QuotaReading {
            state: heterion_router_gateway::quota::QuotaState::Exhausted,
            window_key: "rate_limit".to_string(),
            remaining_percentage: None,
            next_reset_at: None,
            window_duration_ms: None,
            detail: "{\n  'error': {\n    'code': 429,\n    'message': 'You exceeded your current quota'\n  }\n}"
                .to_string(),
        }),
        error: None,
    };
    provider_sync::store_outcome(&db, &outcome);

    let router = build_router_with_state(AppState::with_db(Arc::new(EchoBackend), Arc::new(db)));
    let response = router
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/providers/quota")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let payload: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        payload["providers"][0]["state"], "exhausted",
        "the state of the reading must survive a multi-line answer: {payload}"
    );
}

/// An anonymous area serves the models it prices at zero and refuses the rest
/// (`401 Missing API key`, OpenCode Zen, probed live 2026-11-20). The
/// measured catalogue of such a provider keeps only the free models, so the
/// ladder does not offer models that cannot answer.
#[tokio::test]
async fn a_free_only_provider_keeps_only_the_models_the_platform_prices_at_zero() {
    let upstream = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"data":[
                {"id":"free-model","cost":{"text":{"input":{"price":0}}}},
                {"id":"paid-model","cost":{"text":{"input":{"price":2.5}}}},
                {"id":"unpriced-model"}
            ]}"#,
        ))
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"id":"x","choices":[]}"#))
        .mount(&upstream)
        .await;

    let http = reqwest::Client::new();
    let outcome = provider_sync::sync_connection(
        &http,
        &provider_sync::SyncTarget {
            provider: "opencode-free".to_string(),
            format: "openai".to_string(),
            base_url: format!("{}/v1", upstream.uri()),
            model: Some("free-model".to_string()),
            connection_id: "connection-1".to_string(),
            token: "public".to_string(),
            proxy_url: None,
            free_only: true,
        },
    )
    .await;

    let ids: Vec<&str> = outcome
        .catalog
        .iter()
        .map(|model| model.id.as_str())
        .collect();
    assert_eq!(
        ids,
        vec!["free-model"],
        "only the zero-priced model may be offered: {ids:?}"
    );
}

/// A token shaped like the platform's: the account id is a JWT claim, not a
/// separate field.
fn codex_token(account: &str) -> String {
    fn encode(bytes: &[u8]) -> String {
        const ALPHABET: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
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
    let payload =
        format!("{{\"https://api.openai.com/auth\":{{\"chatgpt_account_id\":\"{account}\"}}}}");
    format!(
        "{}.{}.signature",
        encode(b"{\"alg\":\"none\"}"),
        encode(payload.as_bytes())
    )
}

/// The Codex catalogue lives on its own backend path and needs the account
/// header; a measurement must read it there and never send a generation
/// request (that would spend the quota the pool rotates on).
#[tokio::test]
async fn a_codex_catalogue_is_read_through_the_accounts_headers() {
    use wiremock::matchers::{header, query_param};

    let upstream = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/backend-api/codex/models"))
        .and(query_param("client_version", "0.200.0"))
        .and(header("chatgpt-account-id", "acct-1"))
        .and(header("originator", "pi"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"models":[
                {"slug":"gpt-6.2-sol","visibility":"list","context_window":282000},
                {"slug":"internal-hidden","visibility":"hidden"}
            ]}"#,
        ))
        .mount(&upstream)
        .await;

    let http = reqwest::Client::new();
    let outcome = provider_sync::sync_connection(
        &http,
        &provider_sync::SyncTarget {
            provider: "codex".to_string(),
            format: "openai-responses".to_string(),
            base_url: format!("{}/backend-api/codex/responses", upstream.uri()),
            model: Some("gpt-6.2-sol".to_string()),
            connection_id: "codex-1".to_string(),
            token: codex_token("acct-1"),
            proxy_url: None,
            free_only: false,
        },
    )
    .await;

    assert_eq!(
        outcome.error, None,
        "a listing-only target must not be failed over an expected-absent quota"
    );
    assert!(outcome.quota.is_none(), "no quota probe may be sent");
    assert_eq!(outcome.catalog.len(), 1, "hidden models are not offered");
    assert_eq!(outcome.catalog[0].id, "gpt-6.2-sol");
    assert_eq!(outcome.catalog[0].context_length, Some(282_000));

    let posts = upstream
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|request| request.method.as_str() == "POST")
        .count();
    assert_eq!(posts, 0, "discovery must not generate");
}

/// An empty or failed listing is not evidence of disappearance: the stored
/// catalogue survives (ADR-034, rule B2/B3).
#[tokio::test]
async fn an_empty_codex_catalogue_does_not_erase_the_stored_one() {
    let upstream = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/backend-api/codex/models"))
        .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"models":[]}"#))
        .mount(&upstream)
        .await;

    let db = Db::open_in_memory().unwrap();
    db.migrate().unwrap();
    {
        let guard = db.connection();
        repos::replace_provider_catalog(
            &guard,
            "codex",
            "codex-1",
            &[("gpt-5.6-sol".to_string(), None)],
        )
        .unwrap();
    }

    let http = reqwest::Client::new();
    let outcome = provider_sync::sync_connection(
        &http,
        &provider_sync::SyncTarget {
            provider: "codex".to_string(),
            format: "openai-responses".to_string(),
            base_url: format!("{}/backend-api/codex/responses", upstream.uri()),
            model: Some("gpt-5.6-sol".to_string()),
            connection_id: "codex-1".to_string(),
            token: codex_token("acct-1"),
            proxy_url: None,
            free_only: false,
        },
    )
    .await;

    provider_sync::store_outcome(&db, &outcome);
    let guard = db.connection();
    let snapshot = repos::catalog_snapshot_evicted(&guard, false, 0);
    let models = snapshot.get("codex").cloned().unwrap_or_default();
    assert!(
        models.iter().any(|model| model == "gpt-5.6-sol"),
        "an empty listing must not erase the stored catalogue: {models:?}"
    );
}
