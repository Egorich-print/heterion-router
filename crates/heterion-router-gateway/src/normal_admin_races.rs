//! Race tests for the admin manual-sync handlers: one provider, all providers
//! and the connection PATCH, driven through the real handlers on a throwaway
//! in-memory database and a loopback stub.
//!
//! `hook(db, stage)` is the synchronous test-only sync point production calls
//! at three stages:
//!
//! * `"before_store"` — in `provider_sync::store_outcome`, before it takes
//!   `db.connection()`;
//! * `"before_publish"` — in `admin::trigger_measurement`, before the
//!   publication (after the fix: before `CatalogState::publish_from`);
//! * `"after_targets"` — in `admin::sync_provider`, after the credentials
//!   have been read.
//!
//! Registered fixture targets use an isolated loopback stub; other targets
//! must be filtered before HTTP. All credentials and models are synthetic.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{HeaderName, HeaderValue};
use axum::response::Response;
use heterion_router_db::Db;
use heterion_router_providers::ProviderRegistry;

use super::*;
use crate::backend::EchoBackend;
use crate::catalog::CatalogState;
use crate::provider_status::FailureClass;
use crate::provider_sync::SyncCoordinator;

// Use a quota-capable registry entry; override_target redirects to loopback.
const PROVIDER: &str = "groq";
const CONNECTION: &str = "fixture-admin-race-connection";
const TOKEN: &str = "fixture-admin-race-token";
const NEW_TOKEN: &str = "fixture-admin-race-new-token";
const HOOK_TIMEOUT: Duration = Duration::from_secs(10);
const WAIT_TIMEOUT: Duration = Duration::from_secs(5);
const OLD_MODEL: &str = "fixture-old-model";
const NEW_MODEL: &str = "fixture-new-model";

// --- test sync point -------------------------------------------------------

#[derive(Default)]
struct Gate {
    blocked: bool,
    reached: bool,
    released: bool,
}

struct HubState {
    gates: HashMap<&'static str, Gate>,
}

struct RaceHub {
    state: Mutex<HubState>,
    cv: Condvar,
    base_url: String,
}

static HOOKS: OnceLock<Mutex<HashMap<usize, Arc<RaceHub>>>> = OnceLock::new();

/// Filter full-sync targets for registered fixtures before any HTTP work.
pub(crate) fn retain_target(db: &Db, target: &crate::provider_sync::SyncTarget) -> bool {
    let registered = HOOKS.get().is_some_and(|map| {
        map.lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains_key(&(db as *const Db as usize))
    });
    !registered || (target.provider == PROVIDER && target.connection_id == CONNECTION)
}

/// Redirect only the synthetic target belonging to a registered fixture.
pub(crate) fn override_target(db: &Db, target: &mut crate::provider_sync::SyncTarget) {
    if target.provider != PROVIDER || target.connection_id != CONNECTION {
        return;
    }
    if let Some(hub) = HOOKS.get().and_then(|map| {
        map.lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&(db as *const Db as usize))
            .cloned()
    }) {
        target.base_url.clone_from(&hub.base_url);
    }
}

/// Called synchronously from production code under `cfg(test)`.
///
/// The key is the database address, so one fixture cannot steer another
/// test's database. A stage with no armed gate (or a hub that is gone)
/// returns immediately; the first arrival on an armed stage blocks on a
/// condition variable with a timeout, later arrivals pass through.
#[allow(dead_code)]
pub(crate) fn hook(db: &Db, stage: &'static str) {
    let key = db as *const Db as usize;
    let Some(hub) = HOOKS.get().and_then(|map| {
        map.lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&key)
            .cloned()
    }) else {
        return;
    };
    let mut state = hub
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    {
        let Some(gate) = state.gates.get_mut(stage) else {
            return;
        };
        if gate.blocked {
            return;
        }
        gate.blocked = true;
        gate.reached = true;
    }
    hub.cv.notify_all();
    tokio::task::block_in_place(|| {
        let (_guard, timeout) = hub
            .cv
            .wait_timeout_while(state, HOOK_TIMEOUT, |state| {
                state.gates.get(stage).is_some_and(|gate| !gate.released)
            })
            .expect("barrier");
        assert!(!timeout.timed_out(), "barrier timed out: {stage}");
    });
}

struct HubGuard {
    key: usize,
    hub: Arc<RaceHub>,
}

impl HubGuard {
    fn install(db: &Arc<Db>, port: u16) -> Self {
        let key = Arc::as_ptr(db) as usize;
        let hub = Arc::new(RaceHub {
            state: Mutex::new(HubState {
                gates: HashMap::new(),
            }),
            cv: Condvar::new(),
            base_url: format!("http://127.0.0.1:{port}/v1"),
        });
        let map = HOOKS.get_or_init(|| Mutex::new(HashMap::new()));
        let previous = map
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(key, hub.clone());
        assert!(previous.is_none(), "one race hub per database fixture");
        Self { key, hub }
    }

    fn arm(&self, stage: &'static str) {
        self.hub
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .gates
            .insert(stage, Gate::default());
    }

    async fn wait_reached(&self, stage: &'static str) {
        let what = format!("hook stage {stage}");
        wait_until(&what, || {
            self.hub
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .gates
                .get(stage)
                .is_some_and(|gate| gate.reached)
        })
        .await;
    }

    fn release(&self, stage: &'static str) {
        let mut state = self
            .hub
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(gate) = state.gates.get_mut(stage) {
            gate.released = true;
        }
        drop(state);
        self.hub.cv.notify_all();
    }
}

impl Drop for HubGuard {
    fn drop(&mut self) {
        if let Some(map) = HOOKS.get() {
            map.lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(&self.key);
        }
        let mut state = self
            .hub
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for gate in state.gates.values_mut() {
            gate.released = true;
        }
        drop(state);
        self.hub.cv.notify_all();
    }
}

async fn wait_until(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT_TIMEOUT;
    loop {
        if ready() {
            return;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::task::yield_now().await;
    }
}

async fn wait_flag(mut rx: tokio::sync::watch::Receiver<bool>, what: &str) {
    let reached = tokio::time::timeout(WAIT_TIMEOUT, rx.wait_for(|ready| *ready))
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
        .unwrap_or_else(|_| panic!("fixture signal closed before {what}"));
    assert!(*reached, "fixture signal did not arrive for {what}");
}

// --- fixture state and handlers -------------------------------------------

struct Fixture {
    state: AppState,
    db: Arc<Db>,
    coordinator: Arc<SyncCoordinator>,
    catalog: Arc<CatalogState>,
}

fn fixture() -> Fixture {
    let db = Arc::new(Db::open_in_memory().expect("fixture database"));
    db.migrate().expect("fixture schema");
    {
        let guard = db.connection();
        repos::upsert_connection(
            &guard,
            &repos::ConnectionRow {
                id: CONNECTION.to_string(),
                provider: PROVIDER.to_string(),
                auth_type: Some("apikey".to_string()),
                name: Some("fixture".to_string()),
                email: None,
                priority: 0,
                is_active: true,
                access_token: None,
                refresh_token: None,
                expires_at: None,
                api_key: Some(TOKEN.to_string()),
                proxy_url: None,
                proxy_enabled: true,
                provider_specific_data: None,
            },
        )
        .expect("fixture connection");
    }
    let coordinator = Arc::new(SyncCoordinator::new(2).with_dedup_window(0));
    let catalog = Arc::new(CatalogState::new());
    let state = AppState::with_db(Arc::new(EchoBackend), db.clone())
        .with_catalog(Arc::new(ProviderRegistry::load()), Vec::new())
        .with_sync_coordinator(coordinator.clone())
        .with_catalog_state(catalog.clone());
    Fixture {
        state,
        db,
        coordinator,
        catalog,
    }
}

async fn patch_connection(state: &AppState, priority: i64) -> Response {
    // PATCH cannot update api_key: replace the synthetic DB value first, then
    // exercise the real handler solely for its invalidation and trigger.
    {
        let db = state.db.as_ref().expect("fixture database");
        let guard = db.connection();
        let mut row = repos::get_connection(&guard, CONNECTION)
            .expect("read connection")
            .expect("fixture connection");
        assert_eq!(row.api_key.as_deref(), Some(TOKEN));
        row.api_key = Some(NEW_TOKEN.to_string());
        repos::upsert_connection(&guard, &row).expect("replace synthetic credential");
        assert_eq!(
            repos::get_connection(&guard, CONNECTION)
                .unwrap()
                .unwrap()
                .api_key
                .as_deref(),
            Some(NEW_TOKEN)
        );
    }
    update_connection(
        State(state.clone()),
        ManageAuthenticated,
        Path(CONNECTION.to_string()),
        JsonBody(UpdateConnectionBody {
            name: None,
            is_active: None,
            priority: Some(priority),
            proxy_url: None,
            clear_proxy: None,
            proxy_enabled: None,
        }),
    )
    .await
    .into_response()
}

fn catalog_models(db: &Db) -> Vec<String> {
    let guard = db.connection();
    repos::list_provider_catalog(&guard)
        .into_iter()
        .filter(|row| row.provider == PROVIDER && row.connection_id == CONNECTION)
        .map(|row| row.model_id)
        .collect()
}

fn catalog_row(db: &Db, model: &str) -> Option<repos::ProviderCatalogRow> {
    let guard = db.connection();
    repos::list_provider_catalog(&guard)
        .into_iter()
        .find(|row| {
            row.provider == PROVIDER && row.connection_id == CONNECTION && row.model_id == model
        })
}

fn quota_readings(db: &Db) -> Vec<Option<f64>> {
    let guard = db.connection();
    let mut statement = guard
        .prepare(
            "SELECT remaining_percentage FROM quota_snapshots
              WHERE provider = ?1 AND connection_id = ?2
              ORDER BY id",
        )
        .expect("quota query prepares");
    let rows = statement
        .query_map(rusqlite::params![PROVIDER, CONNECTION], |row| {
            row.get::<_, Option<f64>>(0)
        })
        .expect("quota rows read");
    rows.map(|row| row.expect("quota value reads")).collect()
}

fn latest_quota(db: &Db) -> Option<f64> {
    let guard = db.connection();
    repos::latest_quota_snapshots(&guard)
        .into_iter()
        .find(|row| row.provider == PROVIDER && row.connection_id == CONNECTION)
        .and_then(|row| row.remaining_percentage)
}

fn assert_tokens(stub: &Stub, expected: &[&str]) {
    let tokens = stub.tokens.lock().unwrap_or_else(|p| p.into_inner());
    let expected: Vec<_> = expected
        .iter()
        .map(|token| format!("Bearer {token}"))
        .collect();
    assert_eq!(*tokens, expected);
}

fn snapshot_models(catalog: &CatalogState) -> Vec<String> {
    catalog
        .snapshot()
        .models
        .get(PROVIDER)
        .cloned()
        .unwrap_or_default()
}

// --- loopback stub ---------------------------------------------------------

#[derive(Clone)]
enum ListingOutcome {
    Ok { model: String, remaining: u32 },
    Fail { status: u16 },
}

#[derive(Clone)]
struct Hold {
    started: tokio::sync::watch::Sender<bool>,
    release: tokio::sync::watch::Receiver<bool>,
}

struct Listing {
    outcome: ListingOutcome,
    hold: Option<Hold>,
}

fn listing_ok(model: &str, remaining: u32) -> Listing {
    Listing {
        outcome: ListingOutcome::Ok {
            model: model.to_string(),
            remaining,
        },
        hold: None,
    }
}

fn listing_fail(status: u16) -> Listing {
    Listing {
        outcome: ListingOutcome::Fail { status },
        hold: None,
    }
}

fn listing_held(
    model: &str,
    remaining: u32,
) -> (
    Listing,
    tokio::sync::watch::Receiver<bool>,
    tokio::sync::watch::Sender<bool>,
) {
    let (started_tx, started_rx) = tokio::sync::watch::channel(false);
    let (release_tx, release_rx) = tokio::sync::watch::channel(false);
    (
        Listing {
            outcome: ListingOutcome::Ok {
                model: model.to_string(),
                remaining,
            },
            hold: Some(Hold {
                started: started_tx,
                release: release_rx,
            }),
        },
        started_rx,
        release_tx,
    )
}

struct Stub {
    script: Mutex<VecDeque<Listing>>,
    quota: Mutex<Option<ListingOutcome>>,
    tokens: Mutex<Vec<String>>,
}

impl Stub {
    fn new(listings: Vec<Listing>) -> Arc<Self> {
        Arc::new(Self {
            script: Mutex::new(listings.into()),
            quota: Mutex::new(None),
            tokens: Mutex::new(Vec::new()),
        })
    }
}

async fn stub_models(State(stub): State<Arc<Stub>>, headers: axum::http::HeaderMap) -> Response {
    let token = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    stub.tokens
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .push(token);
    let Some(entry) = stub
        .script
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .pop_front()
    else {
        return stub_message(
            StatusCode::INTERNAL_SERVER_ERROR,
            "fixture script exhausted",
        );
    };
    *stub
        .quota
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(entry.outcome.clone());
    if let Some(hold) = entry.hold {
        let _ = hold.started.send(true);
        let mut release = hold.release;
        let _ = release.wait_for(|ready| *ready).await;
    }
    match entry.outcome {
        ListingOutcome::Ok { model, .. } => stub_json(
            StatusCode::OK,
            &serde_json::json!({ "data": [{ "id": model }] }).to_string(),
        ),
        ListingOutcome::Fail { status } => stub_message(
            StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY),
            "fixture upstream failure",
        ),
    }
}

async fn stub_quota(State(stub): State<Arc<Stub>>) -> Response {
    let outcome = stub
        .quota
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    match outcome {
        Some(ListingOutcome::Ok { remaining, .. }) => {
            let mut response = stub_json(StatusCode::OK, r#"{"id":"fixture-probe","choices":[]}"#);
            let headers = response.headers_mut();
            headers.insert(
                HeaderName::from_static("x-ratelimit-remaining-requests"),
                HeaderValue::from_str(&remaining.to_string()).expect("fixture header"),
            );
            headers.insert(
                HeaderName::from_static("x-ratelimit-limit-requests"),
                HeaderValue::from_static("5"),
            );
            response
        }
        Some(ListingOutcome::Fail { status }) => stub_message(
            StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY),
            "fixture upstream failure",
        ),
        None => stub_message(
            StatusCode::INTERNAL_SERVER_ERROR,
            "fixture quota without a listing",
        ),
    }
}

fn stub_json(status: StatusCode, body: &str) -> Response {
    let mut response = stub_message(status, body);
    response.headers_mut().insert(
        axum::http::header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    response
}

fn stub_message(status: StatusCode, body: &str) -> Response {
    let mut response = Response::new(Body::from(body.to_string()));
    *response.status_mut() = status;
    response
}

struct StubServer {
    task: tokio::task::JoinHandle<()>,
    port: u16,
}

impl Drop for StubServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn start_stub(listings: Vec<Listing>) -> (Arc<Stub>, StubServer) {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("fixture listener");
    let port = listener.local_addr().expect("fixture address").port();
    let stub = Stub::new(listings);
    let app = axum::Router::new()
        .route("/v1/models", axum::routing::get(stub_models))
        .route("/v1/chat/completions", axum::routing::post(stub_quota))
        .with_state(stub.clone());
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (stub, StubServer { task, port })
}

// --- races ----------------------------------------------------------------

/// A manual sync started under the old credential generation finishes after
/// PATCH invalidated that generation: its late success must not be stored,
/// must not appear in the snapshot, and must not revive a dead route.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_late_old_generation_manual_response_is_not_stored_or_revived() {
    let (first, started, release_first) = listing_held(OLD_MODEL, 4);
    let (_stub, _server) = start_stub(vec![first, listing_fail(402)]).await;
    let fixture = fixture();
    let hub = HubGuard::install(&fixture.db, _server.port);
    hub.arm("before_publish");
    hub.arm("after_publish");

    let health = fixture.coordinator.health();
    for _ in 0..3 {
        health.record_failure(PROVIDER, Some(CONNECTION), FailureClass::Credits);
    }
    assert!(health.is_dead(PROVIDER, Some(CONNECTION)));

    let state = fixture.state.clone();
    let manual = tokio::spawn(async move {
        sync_provider(
            State(state),
            Path(PROVIDER.to_string()),
            ManageAuthenticated,
        )
        .await
        .into_response()
        .status()
    });

    wait_flag(started, "the held old-generation listing").await;
    let patch = patch_connection(&fixture.state, 1).await;
    assert_eq!(patch.status(), StatusCode::OK);
    let _ = release_first.send(true);

    hub.wait_reached("before_publish").await;
    let status = manual.await.expect("manual handler joins");
    assert_eq!(status, StatusCode::OK);

    hub.release("before_publish");
    hub.wait_reached("after_publish").await;
    hub.release("after_publish");

    assert!(
        health.is_dead(PROVIDER, Some(CONNECTION)),
        "a late old-generation success must not revive the route"
    );
    assert!(
        catalog_models(&fixture.db).is_empty(),
        "the old-generation catalogue must not be stored"
    );
    assert!(
        quota_readings(&fixture.db)
            .iter()
            .all(|reading| *reading != Some(80.0)),
        "the old-generation quota must not be stored"
    );
    assert!(snapshot_models(&fixture.catalog).is_empty());
    assert_tokens(&_stub, &[TOKEN, NEW_TOKEN]);
}

/// The manual sync already read its targets, then PATCH invalidated the
/// generation before the measurement captured it: the queued old target must
/// not be stored, must not revive health and must not enter the snapshot.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stale_target_queued_before_the_generation_capture_is_rejected() {
    let (_stub, _server) = start_stub(vec![
        listing_fail(402),
        listing_ok("fixture-stale-model", 4),
    ])
    .await;
    let fixture = fixture();
    let hub = HubGuard::install(&fixture.db, _server.port);
    hub.arm("after_targets");
    hub.arm("before_publish");
    hub.arm("after_publish");

    let health = fixture.coordinator.health();
    for _ in 0..3 {
        health.record_failure(PROVIDER, Some(CONNECTION), FailureClass::Credits);
    }
    assert!(health.is_dead(PROVIDER, Some(CONNECTION)));

    let state = fixture.state.clone();
    let manual = tokio::spawn(async move {
        sync_provider(
            State(state),
            Path(PROVIDER.to_string()),
            ManageAuthenticated,
        )
        .await
        .into_response()
        .status()
    });
    hub.wait_reached("after_targets").await;

    let patch = patch_connection(&fixture.state, 1).await;
    assert_eq!(patch.status(), StatusCode::OK);
    hub.wait_reached("before_publish").await;
    hub.release("before_publish");
    hub.wait_reached("after_publish").await;
    hub.release("after_publish");

    hub.release("after_targets");
    let status = manual.await.expect("manual handler joins");
    assert_eq!(status, StatusCode::OK);

    assert!(
        health.is_dead(PROVIDER, Some(CONNECTION)),
        "a stale queued target must not revive the route"
    );
    assert!(
        catalog_models(&fixture.db).is_empty(),
        "the stale target's catalogue must not be stored"
    );
    assert!(
        quota_readings(&fixture.db)
            .iter()
            .all(|reading| *reading != Some(80.0)),
        "the stale target's quota must not be stored"
    );
    assert!(snapshot_models(&fixture.catalog).is_empty());
    assert_tokens(&_stub, &[NEW_TOKEN]);
}

/// The generation check happened before `store_outcome`; PATCH invalidated
/// the credential while the old outcome was paused before the database lock.
/// The write must re-check after that gap and leave the newer generation
/// alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_invalidation_inside_the_check_to_store_window_keeps_the_old_outcome_out() {
    let (_stub, _server) =
        start_stub(vec![listing_ok(OLD_MODEL, 4), listing_ok(NEW_MODEL, 2)]).await;
    let fixture = fixture();
    let hub = HubGuard::install(&fixture.db, _server.port);
    hub.arm("before_store");
    hub.arm("after_publish");

    let state = fixture.state.clone();
    let manual = tokio::spawn(async move {
        sync_providers(State(state), ManageAuthenticated)
            .await
            .into_response()
            .status()
    });
    hub.wait_reached("before_store").await;

    let patch = patch_connection(&fixture.state, 1).await;
    assert_eq!(patch.status(), StatusCode::OK);
    hub.wait_reached("after_publish").await;
    hub.release("after_publish");

    hub.release("before_store");
    let status = manual.await.expect("manual handler joins");
    assert_eq!(status, StatusCode::OK);

    assert_eq!(
        catalog_models(&fixture.db),
        vec![NEW_MODEL.to_string()],
        "the old outcome must not be written after the invalidation"
    );
    assert_eq!(latest_quota(&fixture.db), Some(40.0));
    assert!(
        quota_readings(&fixture.db)
            .iter()
            .all(|reading| *reading != Some(80.0)),
        "the old quota row must not be appended"
    );
    assert!(
        !fixture
            .coordinator
            .health()
            .is_dead(PROVIDER, Some(CONNECTION))
    );
    assert_eq!(
        snapshot_models(&fixture.catalog),
        vec![NEW_MODEL.to_string()]
    );
    assert_tokens(&_stub, &[TOKEN, NEW_TOKEN]);
}

/// The credential trigger read its catalogue before PATCH spawned it and then
/// paused before publication; a manual sync published a newer state in the
/// meantime. The trigger must publish the current state, not its pre-read one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_trigger_publication_after_a_concurrent_update_keeps_the_newer_snapshot() {
    let (_stub, _server) = start_stub(vec![
        listing_ok(OLD_MODEL, 4),
        listing_ok(NEW_MODEL, 2),
        listing_ok(NEW_MODEL, 2),
    ])
    .await;
    let fixture = fixture();
    let hub = HubGuard::install(&fixture.db, _server.port);
    hub.arm("before_publish");
    hub.arm("after_publish");

    let patch = patch_connection(&fixture.state, 1).await;
    assert_eq!(patch.status(), StatusCode::OK);
    hub.wait_reached("before_publish").await;

    for _ in 0..2 {
        let response = sync_providers(State(fixture.state.clone()), ManageAuthenticated)
            .await
            .into_response();
        assert_eq!(response.status(), StatusCode::OK);
    }
    assert_eq!(
        snapshot_models(&fixture.catalog),
        vec![NEW_MODEL.to_string()]
    );
    let old_row = catalog_row(&fixture.db, OLD_MODEL).expect("old listing is stored");
    assert!(
        old_row.stale_at.is_some(),
        "two missing listings mark the old model stale"
    );
    let new_row = catalog_row(&fixture.db, NEW_MODEL).expect("new listing is stored");
    assert!(new_row.stale_at.is_none());

    let generation_before = fixture.catalog.snapshot().generation;
    hub.release("before_publish");
    hub.wait_reached("after_publish").await;
    hub.release("after_publish");

    let snapshot = fixture.catalog.snapshot();
    assert_eq!(snapshot.generation, generation_before + 1);
    assert_eq!(
        snapshot.models.get(PROVIDER).cloned().unwrap_or_default(),
        vec![NEW_MODEL.to_string()],
        "the trigger must not replace the newer snapshot with its pre-read state"
    );
    assert_eq!(latest_quota(&fixture.db), Some(40.0));
    assert!(
        !fixture
            .coordinator
            .health()
            .is_dead(PROVIDER, Some(CONNECTION))
    );
    assert_tokens(&_stub, &[NEW_TOKEN, NEW_TOKEN, NEW_TOKEN]);
}
