//! D15 — catalogue publication race: whole generations, no snapshot mixing,
//! plan update without restart, and late old-generation results.
//!
//! Synthetic in-memory database, loopback-only wiremock stubs on random ports
//! and a no-proxy reqwest client. No live gateway (20128), real credential,
//! upstream or network is touched.
//!
//! Contract under test:
//! 1. concurrent readers and one writer observe a whole generation: the
//!    generation number and every provider/model list come from one snapshot;
//! 2. a successful sync publishes a new generation the already-running plan
//!    sees without a restart;
//! 3. concurrent plan reads never observe a mixed or partial snapshot;
//! 4. a late outcome of the old credential generation does not enter or
//!    replace the newer published snapshot (currently red: `store_outcome`
//!    timestamps the observation at store time, not measurement start).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use heterion_router_core::{
    ChatChoice, ChatCompletionRequest, ChatCompletionResponse, ChatMessage, GatewayError, Usage,
};
use heterion_router_db::Db;
use heterion_router_gateway::backend::{ChatBackend, ChunkStream};
use heterion_router_gateway::catalog::CatalogState;
use heterion_router_gateway::provider_sync::{SyncCoordinator, SyncTarget, live_catalog};
use heterion_router_gateway::routing::RoutingBackend;
use heterion_router_providers::ProviderRegistry;
use heterion_router_routing::Router;
use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const PROVIDER: &str = "stand-publication";
const CONNECTION: &str = "conn-publication";
const MIX_PROVIDER: &str = "stand-mix";
const MIX_GENERATIONS: u64 = 200;

struct MockBackend;

impl MockBackend {
    fn ok() -> Self {
        Self
    }
}

#[async_trait]
impl ChatBackend for MockBackend {
    fn name(&self) -> &'static str {
        "publication-mock"
    }

    async fn complete(
        &self,
        request: ChatCompletionRequest,
    ) -> Result<ChatCompletionResponse, GatewayError> {
        Ok(ChatCompletionResponse {
            id: "resp-publication".into(),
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
                "upstream status 500: publication mock".into(),
            ))
        }))
    }
}

fn database() -> Db {
    let db = Db::open_in_memory().expect("in-memory database");
    db.migrate().expect("database schema");
    db
}

fn loopback_client(timeout: Duration) -> reqwest::Client {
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

fn target(
    provider: &str,
    connection: &str,
    base_url: &str,
    model: &str,
    token: &str,
) -> SyncTarget {
    SyncTarget {
        provider: provider.to_string(),
        format: "openai".to_string(),
        base_url: base_url.to_string(),
        model: Some(model.to_string()),
        connection_id: connection.to_string(),
        token: token.to_string(),
        proxy_url: None,
        free_only: false,
    }
}

async fn mount_models(server: &MockServer, models: &[&str], delay: Option<Duration>) {
    let entries: Vec<serde_json::Value> =
        models.iter().map(|model| json!({"id": *model})).collect();
    let mut listing = ResponseTemplate::new(200).set_body_json(json!({"data": entries}));
    if let Some(delay) = delay {
        listing = listing.set_delay(delay);
    }
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(listing)
        .mount(server)
        .await;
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

async fn models_server(models: &[&str]) -> MockServer {
    let server = MockServer::start().await;
    assert_loopback(&server);
    mount_models(&server, models, None).await;
    server
}

fn models_of(
    models: &std::collections::HashMap<String, Vec<String>>,
    provider: &str,
) -> Vec<String> {
    models.get(provider).cloned().unwrap_or_default()
}

fn auto_request() -> ChatCompletionRequest {
    ChatCompletionRequest {
        model: "heterion-router/auto".into(),
        messages: vec![ChatMessage::plain("user", "ping")],
        ..Default::default()
    }
}

fn auto_routing(db: Arc<Db>, state: Arc<CatalogState>) -> Arc<RoutingBackend> {
    let mut backends: HashMap<String, Arc<dyn ChatBackend>> = HashMap::new();
    backends.insert(PROVIDER.to_string(), Arc::new(MockBackend::ok()));
    backends.insert(MIX_PROVIDER.to_string(), Arc::new(MockBackend::ok()));
    Arc::new(
        RoutingBackend::new(backends, Router::new(vec![], vec![]))
            .with_combo_source(db, Arc::new(ProviderRegistry::load()))
            .with_catalog_state(state),
    )
}

/// Contract 1 — concurrent readers and one writer always see a whole
/// generation: generation number and every provider list agree.
#[test]
fn concurrent_readers_observe_whole_generations() {
    const READERS: usize = 4;
    const GENERATIONS: u64 = 200;

    let state = CatalogState::new();
    let ack = AtomicUsize::new(0);
    let done = AtomicBool::new(false);
    let failed = AtomicBool::new(false);
    let failure: Mutex<Option<String>> = Mutex::new(None);

    let writer_result = std::thread::scope(|scope| {
        let mut readers = Vec::new();
        for _ in 0..READERS {
            let state = &state;
            let ack = &ack;
            let done = &done;
            let failed = &failed;
            let failure = &failure;
            readers.push(scope.spawn(move || {
                let mut observed = 0usize;
                let mut acked = false;
                let mut last_generation = 0u64;
                let mut result: Result<(), String> = Ok(());
                while !done.load(Ordering::Acquire) && result.is_ok() {
                    let snapshot = state.snapshot();
                    let generation = snapshot.generation;
                    if generation == 0 {
                        if !snapshot.models.is_empty() {
                            result = Err("empty generation carried models".to_string());
                            break;
                        }
                        std::thread::yield_now();
                        continue;
                    }
                    if generation < last_generation {
                        result = Err(format!(
                            "snapshot generation moved backwards: {last_generation} -> {generation}"
                        ));
                        break;
                    }
                    let expected_provider =
                        vec![format!("g{generation}-a"), format!("g{generation}-b")];
                    let provider_models =
                        snapshot.models.get(PROVIDER).cloned().unwrap_or_default();
                    if provider_models != expected_provider {
                        result = Err(format!(
                            "generation {generation} exposed mixed or partial models: {provider_models:?}"
                        ));
                        break;
                    }
                    let expected_other = vec![format!("g{generation}-c")];
                    let other_models =
                        snapshot.models.get(MIX_PROVIDER).cloned().unwrap_or_default();
                    if other_models != expected_other {
                        result = Err(format!(
                            "generation {generation} mixed providers: {other_models:?}"
                        ));
                        break;
                    }
                    last_generation = generation;
                    observed += 1;
                    if !acked {
                        acked = true;
                        ack.fetch_add(1, Ordering::AcqRel);
                    }
                }
                if result.is_ok() && observed == 0 {
                    result = Err("reader observed no published snapshot".to_string());
                }
                if let Err(error) = result {
                    failed.store(true, Ordering::Release);
                    if let Ok(mut slot) = failure.lock() {
                        slot.get_or_insert(error);
                    }
                }
                if !acked {
                    ack.fetch_add(1, Ordering::AcqRel);
                }
            }));
        }

        let mut writer_result: Result<(), String> = Ok(());
        for generation in 1..=GENERATIONS {
            if failed.load(Ordering::Acquire) {
                break;
            }
            let mut models = HashMap::new();
            models.insert(
                PROVIDER.to_string(),
                vec![format!("g{generation}-a"), format!("g{generation}-b")],
            );
            models.insert(MIX_PROVIDER.to_string(), vec![format!("g{generation}-c")]);
            let published = state.publish(models);
            if published != generation {
                writer_result = Err(format!("generation did not advance by one: {published}"));
                break;
            }
            if generation == 1 {
                while ack.load(Ordering::Acquire) < READERS && !failed.load(Ordering::Acquire) {
                    std::thread::yield_now();
                }
            }
        }
        done.store(true, Ordering::Release);
        for reader in readers {
            reader.join().expect("reader thread must not panic");
        }
        writer_result
    });
    if let Err(error) = writer_result {
        panic!("{error}");
    }
    if let Some(error) = failure.into_inner().expect("reader failure slot") {
        panic!("{error}");
    }
    let final_snapshot = state.snapshot();
    assert_eq!(final_snapshot.generation, GENERATIONS);
    assert_eq!(
        models_of(&final_snapshot.models, PROVIDER),
        vec![format!("g{GENERATIONS}-a"), format!("g{GENERATIONS}-b")]
    );
    assert_eq!(
        models_of(&final_snapshot.models, MIX_PROVIDER),
        vec![format!("g{GENERATIONS}-c")]
    );
}

/// Contract 2 — a successful sync publishes a new generation the already
/// running plan sees without a restart.
#[tokio::test]
async fn a_successful_sync_updates_the_plan_without_a_restart() {
    let db = Arc::new(database());
    let http = loopback_client(Duration::from_secs(5));
    let coordinator = SyncCoordinator::new(4).with_dedup_window(0);
    let state = Arc::new(CatalogState::new());

    let first = models_server(&["fixture-model-v1"]).await;
    let first_outcomes = coordinator
        .measure_targets(
            db.as_ref(),
            vec![target(
                PROVIDER,
                CONNECTION,
                &format!("{}/v1", first.uri()),
                "fixture-model-v1",
                "fixture-token-v1",
            )],
            &http,
        )
        .await;
    assert_eq!(first_outcomes.len(), 1);
    assert!(
        first_outcomes[0].error.is_none(),
        "first sync must succeed: {:?}",
        first_outcomes[0].error
    );
    let first_models = live_catalog(db.as_ref(), &coordinator.health());
    assert_eq!(state.publish(first_models), 1);

    let routing = auto_routing(db.clone(), state.clone());
    let plan_before = routing.auto_plan(&auto_request());
    assert!(
        plan_before
            .steps
            .iter()
            .any(|(provider, model)| provider == PROVIDER && model == "fixture-model-v1"),
        "the first published generation must be in the plan: {:?}",
        plan_before
            .steps
            .iter()
            .filter(|(provider, _)| provider == PROVIDER)
            .collect::<Vec<_>>()
    );
    assert!(
        !plan_before
            .steps
            .iter()
            .any(|(_, model)| model == "fixture-model-v2"),
        "the second model is not published yet"
    );

    let second = models_server(&["fixture-model-v2"]).await;
    let second_outcomes = coordinator
        .measure_targets(
            db.as_ref(),
            vec![target(
                PROVIDER,
                CONNECTION,
                &format!("{}/v1", second.uri()),
                "fixture-model-v2",
                "fixture-token-v2",
            )],
            &http,
        )
        .await;
    assert_eq!(second_outcomes.len(), 1);
    assert!(
        second_outcomes[0].error.is_none(),
        "second sync must succeed: {:?}",
        second_outcomes[0].error
    );
    let second_models = live_catalog(db.as_ref(), &coordinator.health());
    assert_eq!(state.publish(second_models), 2);
    assert_eq!(state.snapshot().generation, 2);

    let plan_after = routing.auto_plan(&auto_request());
    assert!(
        plan_after
            .steps
            .iter()
            .any(|(provider, model)| provider == PROVIDER && model == "fixture-model-v2"),
        "a successful sync must reach the live plan without a restart: {:?}",
        plan_after
            .steps
            .iter()
            .filter(|(provider, _)| provider == PROVIDER)
            .collect::<Vec<_>>()
    );
}

/// Contract 3 — concurrent plan reads never mix two published generations.
#[test]
fn concurrent_plan_reads_never_mix_snapshots() {
    const READERS: usize = 4;

    let db = Arc::new(database());
    let state = Arc::new(CatalogState::new());
    let routing = auto_routing(db, state.clone());
    let ack = AtomicUsize::new(0);
    let done = AtomicBool::new(false);
    let failed = AtomicBool::new(false);
    let failure: Mutex<Option<String>> = Mutex::new(None);

    let writer_result = std::thread::scope(|scope| {
        let mut readers = Vec::new();
        for _ in 0..READERS {
            let routing = &routing;
            let ack = &ack;
            let done = &done;
            let failed = &failed;
            let failure = &failure;
            readers.push(scope.spawn(move || {
                let mut observed = 0usize;
                let mut acked = false;
                let mut result: Result<(), String> = Ok(());
                while !done.load(Ordering::Acquire) && result.is_ok() {
                    let plan = routing.auto_plan(&auto_request());
                    let models: Vec<String> = plan
                        .steps
                        .iter()
                        .filter(|(provider, _)| provider == MIX_PROVIDER)
                        .map(|(_, model)| model.clone())
                        .collect();
                    if models.is_empty() {
                        std::thread::yield_now();
                        continue;
                    }
                    if models.len() != 3 {
                        result = Err(format!(
                            "plan saw a partial generation for {MIX_PROVIDER}: {models:?}"
                        ));
                        break;
                    }
                    let mut tags = Vec::new();
                    let mut suffixes = Vec::new();
                    for model in &models {
                        match model.split_once('-') {
                            Some((tag, suffix)) => {
                                tags.push(tag.to_string());
                                suffixes.push(suffix.to_string());
                            }
                            None => {
                                result = Err(format!("malformed synthetic model id: {model}"));
                                break;
                            }
                        }
                    }
                    if result.is_err() {
                        break;
                    }
                    suffixes.sort();
                    if tags.windows(2).any(|pair| pair[0] != pair[1])
                        || suffixes
                            != vec!["alpha".to_string(), "beta".to_string(), "gamma".to_string()]
                    {
                        result = Err(format!(
                            "plan mixed two generations for {MIX_PROVIDER}: {models:?}"
                        ));
                        break;
                    }
                    observed += 1;
                    if !acked {
                        acked = true;
                        ack.fetch_add(1, Ordering::AcqRel);
                    }
                }
                if result.is_ok() && observed == 0 {
                    result = Err("plan reader observed no published snapshot".to_string());
                }
                if let Err(error) = result {
                    failed.store(true, Ordering::Release);
                    if let Ok(mut slot) = failure.lock() {
                        slot.get_or_insert(error);
                    }
                }
                if !acked {
                    ack.fetch_add(1, Ordering::AcqRel);
                }
            }));
        }

        let mut writer_result: Result<(), String> = Ok(());
        for generation in 1..=MIX_GENERATIONS {
            if failed.load(Ordering::Acquire) {
                break;
            }
            let mut models = HashMap::new();
            models.insert(
                MIX_PROVIDER.to_string(),
                vec![
                    format!("g{generation}-alpha"),
                    format!("g{generation}-beta"),
                    format!("g{generation}-gamma"),
                ],
            );
            let published = state.publish(models);
            if published != generation {
                writer_result = Err(format!("generation did not advance by one: {published}"));
                break;
            }
            if generation == 1 {
                while ack.load(Ordering::Acquire) < READERS && !failed.load(Ordering::Acquire) {
                    std::thread::yield_now();
                }
            }
        }
        done.store(true, Ordering::Release);
        for reader in readers {
            reader.join().expect("plan reader thread must not panic");
        }
        writer_result
    });
    if let Err(error) = writer_result {
        panic!("{error}");
    }
    if let Some(error) = failure.into_inner().expect("reader failure slot") {
        panic!("{error}");
    }
    let final_snapshot = state.snapshot();
    assert_eq!(final_snapshot.generation, MIX_GENERATIONS);
    assert_eq!(
        models_of(&final_snapshot.models, MIX_PROVIDER),
        vec![
            format!("g{MIX_GENERATIONS}-alpha"),
            format!("g{MIX_GENERATIONS}-beta"),
            format!("g{MIX_GENERATIONS}-gamma")
        ]
    );
}

async fn wait_for_requests(server: &MockServer, count: usize) {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let received = server
            .received_requests()
            .await
            .map(|requests| requests.len())
            .unwrap_or(0);
        if received >= count {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "stub did not receive {count} request(s) in time"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Contract 4 — a late result of the old credential generation must not enter
/// or replace the newer published snapshot.
///
/// Current defect: an old pass with several targets stores its outcomes only
/// after all targets finish, and `store_outcome` stamps `observed_unix` with
/// the store time, not the measurement start. The old listing therefore looks
/// newer than the listing that replaced it and is accepted into the snapshot.
#[test]
fn publish_from_serialises_read_and_publish_against_a_newer_snapshot() {
    let state = std::sync::Arc::new(CatalogState::new());
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (proceed_tx, proceed_rx) = std::sync::mpsc::channel();
    let first = {
        let state = state.clone();
        std::thread::spawn(move || {
            state.publish_from(|| {
                started_tx.send(()).unwrap();
                proceed_rx.recv().unwrap();
                HashMap::from([("p".to_string(), vec!["old".to_string()])])
            })
        })
    };
    started_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("first publisher entered its locked read");
    let second = {
        let state = state.clone();
        std::thread::spawn(move || {
            state.publish_from(|| HashMap::from([("p".to_string(), vec!["new".to_string()])]))
        })
    };
    std::thread::sleep(Duration::from_millis(50));
    proceed_tx.send(()).unwrap();
    let (first_generation, second_generation) = (
        first.join().expect("first publisher"),
        second.join().expect("second publisher"),
    );
    assert_eq!((first_generation, second_generation), (1, 2));
    let snapshot = state.snapshot();
    assert_eq!(snapshot.generation, 2);
    assert_eq!(snapshot.models["p"], vec!["new".to_string()]);
}

#[tokio::test]
async fn late_outcome_of_an_old_generation_does_not_enter_the_newer_snapshot() {
    let db = Arc::new(database());
    let http = loopback_client(Duration::from_secs(5));
    let coordinator = Arc::new(SyncCoordinator::new(4).with_dedup_window(0));

    let old_stub = models_server(&["old-model"]).await;
    let new_stub = models_server(&["new-model"]).await;
    let slow_stub = MockServer::start().await;
    assert_loopback(&slow_stub);
    mount_models(
        &slow_stub,
        &["sibling-model"],
        Some(Duration::from_millis(1500)),
    )
    .await;

    let old_target = target(
        PROVIDER,
        CONNECTION,
        &format!("{}/v1", old_stub.uri()),
        "old-model",
        "fixture-token-old",
    );
    let sibling_target = target(
        "stand-publication-sibling",
        "conn-sibling",
        &format!("{}/v1", slow_stub.uri()),
        "sibling-model",
        "fixture-token-sibling",
    );
    let new_target = target(
        PROVIDER,
        CONNECTION,
        &format!("{}/v1", new_stub.uri()),
        "new-model",
        "fixture-token-new",
    );

    let old_pass = {
        let db = db.clone();
        let coordinator = coordinator.clone();
        let http = http.clone();
        let targets = vec![old_target, sibling_target];
        tokio::spawn(async move {
            coordinator
                .measure_targets(db.as_ref(), targets, &http)
                .await
                .len()
        })
    };

    // Wait until the old pass has started both listings; its slow sibling
    // keeps the completed old-provider outcome buffered until the whole pass
    // finishes.
    wait_for_requests(&old_stub, 1).await;
    wait_for_requests(&slow_stub, 1).await;

    // The credential changed while the old measurement was in flight.
    coordinator.invalidate_credential(PROVIDER, Some(CONNECTION));

    let new_outcomes = coordinator
        .measure_targets(db.as_ref(), vec![new_target], &http)
        .await;
    assert_eq!(new_outcomes.len(), 1);
    assert!(
        new_outcomes[0].error.is_none(),
        "new generation must measure cleanly: {:?}",
        new_outcomes[0].error
    );

    let state = CatalogState::new();
    let fresh = live_catalog(db.as_ref(), &coordinator.health());
    assert_eq!(
        models_of(&fresh, PROVIDER),
        vec!["new-model".to_string()],
        "the newer listing must be the published state before the late old result lands"
    );
    assert_eq!(state.publish(fresh), 1);

    let old_count = tokio::time::timeout(Duration::from_secs(10), old_pass)
        .await
        .expect("the old pass must finish")
        .expect("the old pass task must join");
    assert_eq!(old_count, 2);

    let after_late = live_catalog(db.as_ref(), &coordinator.health());
    assert_eq!(state.publish(after_late), 2);
    let snapshot = state.snapshot();
    let published = models_of(&snapshot.models, PROVIDER);
    assert!(
        published.contains(&"new-model".to_string()),
        "the newer model must stay published: {published:?}"
    );
    assert!(
        !published.contains(&"old-model".to_string()),
        "a late outcome of the old generation must not enter or replace the newer snapshot: {published:?}"
    );
}
