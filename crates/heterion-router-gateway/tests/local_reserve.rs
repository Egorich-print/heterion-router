//! R0 — the local reserve contract (plan 2026-12, R0; activation in R4).
//!
//! Contracts:
//! 1. `auto_keeps_the_local_reserve_last` — the local reserve is the last
//!    group of the Auto plan, after every cloud candidate and whatever its
//!    priority (tier, soft cooldown).
//! 2. `auto_reserves_one_attempt_for_the_local_reserve` — when a callable
//!    reserve stands in the plan, the pool spends at most 23 of the 24
//!    attempts and the reserve one; the reserve still answers when the pool
//!    is dead.
//! 3. `auto_gives_every_attempt_to_the_pool_without_a_local_reserve` — with no
//!    reserve backend the pool keeps all 24 attempts.
//!
//! The stand is synthetic: loopback mock backends and an in-memory database
//! only. No real upstream, no production data dir.

use async_trait::async_trait;
use heterion_router_core::{
    ChatChoice, ChatCompletionRequest, ChatCompletionResponse, ChatMessage, GatewayError, Usage,
};
use heterion_router_db::Db;
use heterion_router_gateway::{
    backend::{ChatBackend, ChunkStream},
    routing::{AUTO_MAX_ATTEMPTS, RoutingBackend},
};
use heterion_router_providers::ProviderRegistry;
use heterion_router_routing::Router;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

struct MockBackend {
    calls: AtomicUsize,
    fail: bool,
}

impl MockBackend {
    fn ok() -> Self {
        Self {
            calls: AtomicUsize::new(0),
            fail: false,
        }
    }

    fn failing() -> Self {
        Self {
            calls: AtomicUsize::new(0),
            fail: true,
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::Relaxed)
    }
}

#[async_trait]
impl ChatBackend for MockBackend {
    fn name(&self) -> &'static str {
        "stand-mock"
    }

    async fn complete(
        &self,
        request: ChatCompletionRequest,
    ) -> Result<ChatCompletionResponse, GatewayError> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        if self.fail {
            return Err(GatewayError::Upstream(
                "upstream status 500: stand failure".to_string(),
            ));
        }
        Ok(ChatCompletionResponse {
            id: "resp-stand".into(),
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
                "upstream status 500: stand failure".into(),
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

/// A stand router: the cloud pool is a synthetic catalogue (`stand-00`…), the
/// only real registry row with a backend is the local reserve.
fn stand(
    clouds: &[(String, Arc<MockBackend>)],
    reserve: Option<Arc<MockBackend>>,
) -> RoutingBackend {
    let mut backends: HashMap<String, Arc<dyn ChatBackend>> = HashMap::new();
    let mut catalog: HashMap<String, Vec<String>> = HashMap::new();
    for (provider, mock) in clouds {
        backends.insert(provider.clone(), mock.clone() as Arc<dyn ChatBackend>);
        catalog.insert(provider.clone(), vec![format!("{provider}-model")]);
    }
    if let Some(mock) = reserve {
        backends.insert("heterion-local".to_string(), mock as Arc<dyn ChatBackend>);
    }
    let registry = ProviderRegistry::load();
    let db = Arc::new(Db::open_in_memory().unwrap());
    RoutingBackend::new(backends, Router::new(vec![], vec![]))
        .with_combo_source(db, Arc::new(registry))
        .with_catalog_cache(Arc::new(std::sync::RwLock::new(catalog)))
}

type CloudPool = Vec<(String, Arc<MockBackend>)>;
type CloudMocks = Vec<Arc<MockBackend>>;

fn dead_clouds(count: usize) -> (CloudPool, CloudMocks) {
    let mut clouds = Vec::new();
    let mut mocks = Vec::new();
    for index in 0..count {
        let mock = Arc::new(MockBackend::failing());
        mocks.push(mock.clone());
        clouds.push((format!("stand-{index:02}"), mock));
    }
    (clouds, mocks)
}

/// Contract 1 — the reserve is the last group of the plan.
#[tokio::test]
async fn auto_keeps_the_local_reserve_last() {
    let aa = Arc::new(MockBackend::ok());
    let zz = Arc::new(MockBackend::ok());
    let reserve = Arc::new(MockBackend::ok());
    let routing = stand(
        &[("aa-cloud".to_string(), aa), ("zz-cloud".to_string(), zz)],
        Some(reserve),
    );

    let plan = routing.auto_plan(&request());

    assert_eq!(
        plan.steps.last(),
        Some(&("heterion-local".to_string(), "default".to_string())),
        "the local reserve must be the last step of the plan, got {:?}",
        plan.steps
    );
    assert!(
        plan.steps
            .iter()
            .any(|(provider, _)| provider == "zz-cloud"),
        "the cloud pool must stand before the reserve: {:?}",
        plan.steps
    );
}

/// Contract 2 — the pool keeps 23 attempts, the reserve keeps one.
#[tokio::test]
async fn auto_reserves_one_attempt_for_the_local_reserve() {
    let (clouds, mocks) = dead_clouds(30);
    let reserve = Arc::new(MockBackend::ok());
    let routing = stand(&clouds, Some(reserve.clone()));

    let response = routing
        .complete(request())
        .await
        .expect("the reserve answers after the dead pool");

    assert_eq!(response.choices.len(), 1);
    assert_eq!(reserve.calls(), 1, "the reserve must be tried exactly once");
    let cloud_calls: usize = mocks.iter().map(|mock| mock.calls()).sum();
    assert_eq!(
        cloud_calls,
        AUTO_MAX_ATTEMPTS - 1,
        "the pool may spend at most 23 of the 24 attempts"
    );
    assert_eq!(cloud_calls + reserve.calls(), AUTO_MAX_ATTEMPTS);
}

/// Contract 3 — without a reserve the pool keeps the whole budget.
#[tokio::test]
async fn auto_gives_every_attempt_to_the_pool_without_a_local_reserve() {
    let (clouds, mocks) = dead_clouds(30);
    let routing = stand(&clouds, None);

    let plan = routing.auto_plan(&request());
    assert!(
        !plan
            .steps
            .iter()
            .any(|(provider, _)| provider == "heterion-local"),
        "without a reserve backend there is no reserve step: {:?}",
        plan.steps
    );

    let error = routing
        .complete(request())
        .await
        .expect_err("every cloud is dead");
    assert!(
        error.to_string().contains("500"),
        "the last upstream error is reported, got: {error}"
    );
    let total: usize = mocks.iter().map(|mock| mock.calls()).sum();
    assert_eq!(
        total, AUTO_MAX_ATTEMPTS,
        "without a reserve the pool keeps all 24 attempts"
    );
}
