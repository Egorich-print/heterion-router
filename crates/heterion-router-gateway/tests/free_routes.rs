//! R1 — Auto admits only routes with no-charge evidence (ADR-035).
//!
//! Contracts:
//! 1. `auto_only_calls_verified_free_routes` — an evidenced route answers, an
//!    unverified provider with a live backend receives zero calls.
//! 2. `auto_relay_cannot_call_unverified_route` — the vision relay is a child
//!    upstream of Auto: it cannot borrow eyes from an unverified provider.
//! 3. `unknown_or_expired_free_evidence_never_dispatches` — no evidence or an
//!    expired proof means an honest refusal, not a trial call.
//!
//! Plus the credential-scope rule: a mixed pool is excluded whole until the
//! proven connections are the only ones left.

use async_trait::async_trait;
use heterion_router_core::{
    ChatChoice, ChatCompletionRequest, ChatCompletionResponse, ChatMessage, GatewayError, Usage,
};
use heterion_router_db::{
    Db,
    repos::{ConnectionRow, upsert_connection},
};
use heterion_router_gateway::{
    backend::{ChatBackend, ChunkStream},
    free_routes::{ConnectionScope, FreeEvidence, FreeGate, ModelScope},
    routing::RoutingBackend,
};
use heterion_router_providers::ProviderRegistry;
use heterion_router_routing::Router;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

const FAR_FUTURE: u64 = 4_000_000_000;

struct MockBackend {
    calls: AtomicUsize,
}

impl MockBackend {
    fn ok() -> Self {
        Self {
            calls: AtomicUsize::new(0),
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::Relaxed)
    }
}

#[async_trait]
impl ChatBackend for MockBackend {
    fn name(&self) -> &'static str {
        "free-routes-mock"
    }

    async fn complete(
        &self,
        request: ChatCompletionRequest,
    ) -> Result<ChatCompletionResponse, GatewayError> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        Ok(ChatCompletionResponse {
            id: "resp-free-routes".into(),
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
                "upstream status 500: free-routes mock".into(),
            ))
        }))
    }
}

fn request() -> ChatCompletionRequest {
    ChatCompletionRequest {
        model: "heterion-router/auto".into(),
        messages: vec![ChatMessage::plain("user", "ping")],
        ..Default::default()
    }
}

fn evidence(provider: &'static str, models: ModelScope) -> FreeEvidence {
    FreeEvidence {
        provider,
        models,
        connections: ConnectionScope::FreePool,
        source: "free_routes test",
        expires_unix: Some(FAR_FUTURE),
    }
}

fn stand(
    backends: HashMap<String, Arc<dyn ChatBackend>>,
    db: Arc<Db>,
    gate: FreeGate,
) -> RoutingBackend {
    RoutingBackend::new(backends, Router::new(vec![], vec![]))
        .with_combo_source(db, Arc::new(ProviderRegistry::load()))
        .with_free_gate(gate)
}

fn backends(entries: &[(&str, Arc<MockBackend>)]) -> HashMap<String, Arc<dyn ChatBackend>> {
    entries
        .iter()
        .map(|(provider, mock)| {
            (
                (*provider).to_string(),
                mock.clone() as Arc<dyn ChatBackend>,
            )
        })
        .collect()
}

fn insert_connection(db: &Db, id: &str, provider: &str) {
    let guard = db.connection();
    upsert_connection(
        &guard,
        &ConnectionRow {
            id: id.to_string(),
            provider: provider.to_string(),
            auth_type: Some("apikey".to_string()),
            name: None,
            email: None,
            priority: 0,
            is_active: true,
            access_token: None,
            refresh_token: None,
            expires_at: None,
            api_key: Some("test".to_string()),
            proxy_url: None,
            proxy_enabled: true,
            provider_specific_data: None,
        },
    )
    .unwrap();
}

/// Contract 1 — only the evidenced route is called.
#[tokio::test]
async fn auto_only_calls_verified_free_routes() {
    let admitted = Arc::new(MockBackend::ok());
    let unverified = Arc::new(MockBackend::ok());
    let backends = backends(&[
        ("opencode-free", admitted.clone()),
        ("pollinations", unverified.clone()),
    ]);
    let db = Arc::new(Db::open_in_memory().unwrap());
    db.migrate().unwrap();
    let gate = FreeGate::with_evidence(vec![evidence(
        "opencode-free",
        ModelScope::FreeOnlyRegistry,
    )]);
    let routing = stand(backends, db, gate);

    routing
        .complete(request())
        .await
        .expect("the evidenced route answers");

    assert_eq!(admitted.calls(), 1);
    assert_eq!(
        unverified.calls(),
        0,
        "a provider without evidence must receive zero calls"
    );
    let plan = routing.auto_plan_debug(&request());
    let refused: Vec<&str> = plan
        .iter()
        .filter(|row| row.provider == "pollinations")
        .map(|row| row.excluded.as_str())
        .collect();
    assert!(
        !refused.is_empty() && refused.iter().all(|reason| *reason == "no_free_evidence"),
        "the unverified provider must be excluded by name, got {refused:?}"
    );
}

/// Contract 2 — the vision relay cannot borrow an unverified provider.
#[tokio::test]
async fn auto_relay_cannot_call_unverified_route() {
    let text = Arc::new(MockBackend::ok());
    let eyes = Arc::new(MockBackend::ok());
    let backends = backends(&[("groq", text.clone()), ("gemini", eyes.clone())]);
    let db = Arc::new(Db::open_in_memory().unwrap());
    db.migrate().unwrap();
    let gate = FreeGate::with_evidence(vec![evidence(
        "groq",
        ModelScope::Only(&["openai/gpt-oss-120b"]),
    )]);
    let routing = stand(backends, db, gate);

    let blind: ChatCompletionRequest = serde_json::from_value(serde_json::json!({
        "model": "groq/openai/gpt-oss-120b",
        "messages": [{
            "role": "user",
            "content": [
                { "type": "text", "text": "what is on the picture" },
                { "type": "image_url", "image_url": { "url": "data:image/png;base64,iVBORw0KGgo=" } }
            ]
        }]
    }))
    .unwrap();

    routing
        .complete(blind)
        .await
        .expect("the blind target still answers without a description");

    assert_eq!(text.calls(), 1);
    assert_eq!(
        eyes.calls(),
        0,
        "the relay must not borrow an unverified vision provider"
    );
}

/// Contract 3 — unknown or expired evidence never dispatches.
#[tokio::test]
async fn unknown_or_expired_free_evidence_never_dispatches() {
    let expired = Arc::new(MockBackend::ok());
    let unknown = Arc::new(MockBackend::ok());
    let backends = backends(&[
        ("opencode-free", expired.clone()),
        ("pollinations", unknown.clone()),
    ]);
    let db = Arc::new(Db::open_in_memory().unwrap());
    db.migrate().unwrap();
    let mut stale = evidence("opencode-free", ModelScope::FreeOnlyRegistry);
    stale.expires_unix = Some(1);
    let routing = stand(backends, db, FreeGate::with_evidence(vec![stale]));

    routing
        .complete(request())
        .await
        .expect_err("expired evidence must not dispatch");

    assert_eq!(expired.calls(), 0, "expired evidence must not be tried");
    assert_eq!(unknown.calls(), 0, "unknown evidence must not be tried");
    let plan = routing.auto_plan_debug(&request());
    assert!(
        plan.iter()
            .any(|row| row.provider == "opencode-free" && row.excluded == "free_evidence_expired"),
        "the expired proof must be named: {:?}",
        plan.iter()
            .map(|row| (row.provider.as_str(), row.excluded.as_str()))
            .collect::<Vec<_>>()
    );
    assert!(
        plan.iter()
            .any(|row| row.provider == "pollinations" && row.excluded == "no_free_evidence"),
        "the unknown proof must be named"
    );
}

/// The credential scope: a mixed pool is excluded whole until only the proven
/// connections remain.
#[tokio::test]
async fn a_mixed_credential_pool_is_not_admitted() {
    let proof = FreeEvidence {
        provider: "pollinations",
        models: ModelScope::AllRegistered,
        connections: ConnectionScope::Only(&["conn-free"]),
        source: "free_routes test",
        expires_unix: Some(FAR_FUTURE),
    };
    let gate = FreeGate::with_evidence(vec![proof]);

    let mixed = Arc::new(MockBackend::ok());
    let mixed_db = Arc::new(Db::open_in_memory().unwrap());
    mixed_db.migrate().unwrap();
    insert_connection(&mixed_db, "conn-free", "pollinations");
    insert_connection(&mixed_db, "conn-paid", "pollinations");
    let routing = stand(
        backends(&[("pollinations", mixed.clone())]),
        mixed_db,
        gate.clone(),
    );
    routing
        .complete(request())
        .await
        .expect_err("a mixed pool must not dispatch");
    assert_eq!(mixed.calls(), 0);
    let plan = routing.auto_plan_debug(&request());
    assert!(
        plan.iter()
            .any(|row| row.provider == "pollinations" && row.excluded == "mixed_credential_pool"),
        "the mixed pool must be named: {:?}",
        plan.iter()
            .map(|row| (row.provider.as_str(), row.excluded.as_str()))
            .collect::<Vec<_>>()
    );

    let proven = Arc::new(MockBackend::ok());
    let proven_db = Arc::new(Db::open_in_memory().unwrap());
    proven_db.migrate().unwrap();
    insert_connection(&proven_db, "conn-free", "pollinations");
    let routing = stand(
        backends(&[("pollinations", proven.clone())]),
        proven_db,
        gate,
    );
    routing
        .complete(request())
        .await
        .expect("the proven pool answers");
    assert_eq!(proven.calls(), 1);
}
