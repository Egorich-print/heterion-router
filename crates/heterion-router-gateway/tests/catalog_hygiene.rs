//! R2 — catalogue hygiene (ADR-034) and manual-sync publication.
//!
//! Contracts:
//! 1. `catalog_swap_is_atomic_and_rollback_preserves_history` — a failed
//!    replacement leaves the old catalogue untouched.
//! 2. `two_authoritative_misses_only_mark_absent` — one miss is not absence;
//!    the second consecutive fresh miss marks the row stale (not dead), and a
//!    fresh listing clears it.
//! 3. `live_404_does_not_evict_provider` — a failed measurement is not
//!    evidence of disappearance.
//! 4. `stale_credential_result_cannot_reopen_route` — a result older than the
//!    newest observation is ignored whole.
//! 5. `manual_sync_updates_auto_without_restart` — the admin sync publishes a
//!    new immutable snapshot that the running router plans against.

use async_trait::async_trait;
use heterion_router_core::{
    ChatChoice, ChatCompletionRequest, ChatCompletionResponse, ChatMessage, GatewayError, Usage,
};
use heterion_router_db::{
    Db,
    repos::{self, CatalogObservation, NewApiKey, api_key_hash, insert_full_api_key},
};
use heterion_router_gateway::{
    AppState,
    backend::{ChatBackend, ChunkStream},
    build_router_with_state,
    catalog::CatalogState,
    routing::RoutingBackend,
};
use heterion_router_providers::ProviderRegistry;
use heterion_router_routing::Router;
use http_body_util::BodyExt;
use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tower::ServiceExt;

struct MockBackend {
    calls: AtomicUsize,
}

impl MockBackend {
    fn ok() -> Self {
        Self {
            calls: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl ChatBackend for MockBackend {
    fn name(&self) -> &'static str {
        "catalog-mock"
    }

    async fn complete(
        &self,
        request: ChatCompletionRequest,
    ) -> Result<ChatCompletionResponse, GatewayError> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        Ok(ChatCompletionResponse {
            id: "resp-catalog".into(),
            object: "chat.completion",
            created: 1,
            model: request.model.clone(),
            usage: Usage::default(),
            choices: vec![ChatChoice {
                index: 0,
                message: ChatMessage::assistant_text("ok".to_string()),
                finish_reason: "stop".into(),
            }],
            raw: None,
        })
    }

    fn stream(&self, _request: ChatCompletionRequest) -> ChunkStream {
        Box::pin(futures::stream::once(async {
            Err(GatewayError::Upstream(
                "upstream status 500: catalog mock".into(),
            ))
        }))
    }
}

fn observe(db: &Db, provider: &str, connection: &str, at: i64, models: &[(&str, bool)]) {
    let models: Vec<(String, Option<i64>, bool)> = models
        .iter()
        .map(|(id, admitted)| ((*id).to_string(), None, *admitted))
        .collect();
    let guard = db.connection();
    repos::record_catalog_observation(
        &guard,
        &CatalogObservation {
            provider,
            connection_id: connection,
            observed_unix: at,
            models: &models,
        },
    )
    .unwrap();
}

fn snapshot(db: &Db) -> HashMap<String, Vec<String>> {
    let guard = db.connection();
    repos::catalog_snapshot(&guard)
}

fn auto_request() -> ChatCompletionRequest {
    ChatCompletionRequest {
        model: "heterion-router/auto".into(),
        messages: vec![ChatMessage::plain("user", "ping")],
        ..Default::default()
    }
}

/// Contract 1 — a failed swap leaves history intact.
#[test]
fn catalog_swap_is_atomic_and_rollback_preserves_history() {
    let db = Db::open_in_memory().unwrap();
    db.migrate().unwrap();
    {
        let guard = db.connection();
        repos::replace_provider_catalog(
            &guard,
            "stand",
            "conn",
            &[("old-a".to_string(), None), ("old-b".to_string(), None)],
        )
        .unwrap();
    }
    let failed = {
        let guard = db.connection();
        // The duplicate primary key aborts the second insert mid-swap.
        repos::replace_provider_catalog(
            &guard,
            "stand",
            "conn",
            &[("new".to_string(), None), ("new".to_string(), None)],
        )
    };
    assert!(failed.is_err(), "the duplicate must abort the swap");
    let guard = db.connection();
    let rows = repos::list_provider_catalog(&guard);
    let ids: Vec<&str> = rows.iter().map(|row| row.model_id.as_str()).collect();
    assert_eq!(
        ids,
        vec!["old-a", "old-b"],
        "the old catalogue must survive a failed swap, got {ids:?}"
    );
}

/// Contract 2 — absence needs two consecutive authoritative misses.
#[test]
fn two_authoritative_misses_only_mark_absent() {
    let db = Db::open_in_memory().unwrap();
    db.migrate().unwrap();
    observe(&db, "stand", "conn", 100, &[("a", true), ("b", true)]);
    assert_eq!(
        snapshot(&db).get("stand"),
        Some(&vec!["a".into(), "b".into()])
    );

    observe(&db, "stand", "conn", 101, &[("a", true)]);
    assert!(
        snapshot(&db)["stand"].contains(&"b".to_string()),
        "one miss is not absence"
    );

    observe(&db, "stand", "conn", 102, &[("a", true)]);
    assert_eq!(
        snapshot(&db).get("stand"),
        Some(&vec!["a".to_string()]),
        "the second consecutive miss marks the model absent"
    );

    observe(&db, "stand", "conn", 103, &[("a", true), ("b", true)]);
    assert!(
        snapshot(&db)["stand"].contains(&"b".to_string()),
        "a fresh listing clears the absence"
    );
}

/// Contract 3 — a failed catalogue answer does not evict anything.
#[test]
fn live_404_does_not_evict_provider() {
    let db = Db::open_in_memory().unwrap();
    db.migrate().unwrap();
    observe(&db, "stand", "conn", 100, &[("a", true), ("b", true)]);
    let outcome = heterion_router_gateway::provider_sync::SyncOutcome {
        provider: "stand".to_string(),
        connection_id: "conn".to_string(),
        catalog: Vec::new(),
        observed_catalog: Vec::new(),
        free_only: false,
        quota: None,
        error: Some("catalogue answered HTTP 404".to_string()),
        measured_unix: 0,
        generation: 0,
    };
    heterion_router_gateway::provider_sync::store_outcome(&db, &outcome);
    assert_eq!(
        snapshot(&db).get("stand"),
        Some(&vec!["a".to_string(), "b".to_string()]),
        "a 404 is a measurement failure, not a disappearance"
    );
}

/// Contract 4 — an older result cannot reopen a route a newer one closed.
#[test]
fn stale_credential_result_cannot_reopen_route() {
    let db = Db::open_in_memory().unwrap();
    db.migrate().unwrap();
    observe(&db, "stand", "conn", 200, &[("a", true), ("b", true)]);
    observe(&db, "stand", "conn", 201, &[("a", true)]);
    observe(&db, "stand", "conn", 202, &[("a", true)]);
    assert!(!snapshot(&db)["stand"].contains(&"b".to_string()));

    // A late answer from an older measurement still lists the model.
    observe(&db, "stand", "conn", 199, &[("a", true), ("b", true)]);
    assert!(
        !snapshot(&db)["stand"].contains(&"b".to_string()),
        "an older result must not reopen the route"
    );
}

/// Admission is judged before the free filter: a paid model still counts as
/// listed for the miss counter, but never enters the snapshot.
#[test]
fn a_non_admitted_model_is_not_published_but_still_counted() {
    let db = Db::open_in_memory().unwrap();
    db.migrate().unwrap();
    observe(
        &db,
        "stand",
        "conn",
        100,
        &[("free", true), ("paid", false)],
    );
    assert_eq!(
        snapshot(&db).get("stand"),
        Some(&vec!["free".to_string()]),
        "a non-admitted model must not reach auto"
    );
    observe(&db, "stand", "conn", 101, &[("free", true)]);
    observe(&db, "stand", "conn", 102, &[("free", true)]);
    let guard = db.connection();
    let (misses, stale): (i64, Option<String>) = guard
        .query_row(
            "SELECT misses, stale_at FROM provider_catalog
              WHERE provider = 'stand' AND connection_id = 'conn' AND model_id = 'paid'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(misses, 2, "absence is counted on the full listing");
    assert!(stale.is_some(), "the second miss marks it stale");
}

/// The seven-day tail: old first observation and no real success leave the
/// snapshot; a fresh listing does not refresh the date, a real call does.
#[test]
fn the_tail_is_evicted_after_seven_days() {
    let db = Db::open_in_memory().unwrap();
    db.migrate().unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or(0);
    let eight_days = 8 * 24 * 60 * 60;
    observe(&db, "stand", "conn", now - eight_days, &[("old", true)]);
    // A fresh listing names the old model again and adds a new one: the
    // listing does not refresh the old model's first-seen date.
    observe(&db, "stand", "conn", now, &[("old", true), ("fresh", true)]);

    let guard = db.connection();
    assert_eq!(
        repos::catalog_snapshot_evicted(&guard, true, now).get("stand"),
        Some(&vec!["fresh".to_string()]),
        "the old model has no first-seen and no success inside the window"
    );
    assert!(
        repos::catalog_snapshot_evicted(&guard, false, now)
            .get("stand")
            .is_some_and(|models| models.contains(&"old".to_string())),
        "with eviction off the model stays"
    );

    // A real upstream success inside the window keeps it.
    guard
        .execute(
            "INSERT INTO call_logs (id, timestamp, status, provider, model)
             VALUES ('evict-test', datetime('now', '-1 day'), 200, 'stand', 'old')",
            [],
        )
        .unwrap();
    assert!(
        repos::catalog_snapshot_evicted(&guard, true, now)
            .get("stand")
            .is_some_and(|models| models.contains(&"old".to_string())),
        "a real success refreshes the eviction date"
    );
}

/// Contract 5 — a manual sync publishes a new snapshot without a restart.
#[tokio::test]
async fn manual_sync_updates_auto_without_restart() {
    let db = Arc::new(Db::open_in_memory().unwrap());
    db.migrate().unwrap();
    {
        let guard = db.connection();
        insert_full_api_key(
            &guard,
            &NewApiKey {
                id: "manage-key".to_string(),
                name: "manage".to_string(),
                key: "manage-secret".to_string(),
                key_prefix: "manage".to_string(),
                key_hash: api_key_hash("manage-secret"),
                allowed_models: json!(["*"]).to_string(),
                scopes: json!(["manage"]).to_string(),
            },
        )
        .unwrap();
    }
    // The provider is outside the registry on purpose: only the measured
    // catalogue can put it into the plan.
    observe(
        &db,
        "stand-sync",
        "conn-sync",
        heterion_router_gateway::provider_sync::unix_now() as i64,
        &[("sync-model", true)],
    );

    let state = Arc::new(CatalogState::new());
    let mut backends: HashMap<String, Arc<dyn ChatBackend>> = HashMap::new();
    backends.insert("stand-sync".to_string(), Arc::new(MockBackend::ok()));
    let routing = Arc::new(
        RoutingBackend::new(backends, Router::new(vec![], vec![]))
            .with_combo_source(db.clone(), Arc::new(ProviderRegistry::load()))
            .with_catalog_state(state.clone()),
    );
    assert!(
        !routing
            .auto_plan(&auto_request())
            .steps
            .iter()
            .any(|(provider, _)| provider == "stand-sync"),
        "before the publish the empty snapshot knows nothing"
    );

    let app = build_router_with_state(
        AppState::with_db(routing.clone(), db.clone())
            .with_require_auth(true)
            .with_catalog(
                Arc::new(ProviderRegistry::load()),
                vec!["stand-sync".to_string()],
            )
            .with_catalog_state(state.clone())
            .with_router(routing.clone()),
    );
    let response = app
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/api/providers/sync")
                .header("authorization", "Bearer manage-secret")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["generation"], 1, "the sync must publish generation 1");
    assert!(
        routing
            .auto_plan(&auto_request())
            .steps
            .iter()
            .any(|(provider, model)| provider == "stand-sync" && model == "sync-model"),
        "the running router must see the published snapshot without a restart"
    );
}
