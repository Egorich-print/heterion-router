//! Timer, due schedule, failure backoff and shared sync-coordination tests.
//!
//! Every test drives the real `ProbeSchedule` / `SyncCoordinator` code paths
//! with synthetic targets, an in-memory database and a loopback HTTP stub on a
//! random port. No live gateway (20128), real credential, upstream or paid
//! call is touched; every stub target is asserted loopback before the first
//! request is made.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use heterion_router_db::Db;
use heterion_router_gateway::provider_sync::{
    ANONYMOUS_CONNECTION, EXTERNAL_PROBE_INTERVAL_SECS, LOCAL_PROBE_INTERVAL_SECS, ProbeSchedule,
    SyncCoordinator, SyncTarget, catalog_eviction_enabled_from, periodic_probe_enabled_from,
    probe_interval_override, unix_now,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

fn database() -> Db {
    let db = Db::open_in_memory().expect("in-memory database");
    db.migrate().expect("database schema");
    db
}

/// The loopback target shape used throughout: `heterion-local` is a local,
/// keyless provider, so a measurement is listing-only (one GET /v1/models, no
/// quota probe) and its base interval is the local one.
fn target(connection_id: &str, base_url: &str) -> SyncTarget {
    SyncTarget {
        provider: "heterion-local".to_string(),
        format: "openai".to_string(),
        base_url: base_url.to_string(),
        model: Some("default".to_string()),
        connection_id: connection_id.to_string(),
        token: String::new(),
        proxy_url: None,
        free_only: false,
    }
}

fn loopback_client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap()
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

/// Guard required before any test calls the coordinator or the stub.
fn assert_all_targets_loopback(targets: &[SyncTarget]) {
    assert!(!targets.is_empty());
    for target in targets {
        assert_loopback_url(&target.base_url);
    }
}

struct StubCounters {
    in_flight: AtomicUsize,
    peak: AtomicUsize,
    total: AtomicUsize,
}

/// A synchronous-response-free loopback HTTP stub: each accepted connection
/// runs as its own task, so `delay` lets several requests genuinely overlap and
/// the counters observe the real peak concurrency.
struct LoopbackStub {
    addr: SocketAddr,
    counters: Arc<StubCounters>,
    task: tokio::task::JoinHandle<()>,
}

impl LoopbackStub {
    async fn start(status: u16, delay: Duration) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind an ephemeral loopback port");
        let addr = listener.local_addr().expect("stub local address");
        assert!(
            addr.ip().is_loopback(),
            "stub bound outside loopback: {addr}"
        );
        let counters = Arc::new(StubCounters {
            in_flight: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
            total: AtomicUsize::new(0),
        });
        let accept_counters = counters.clone();
        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let counters = accept_counters.clone();
                tokio::spawn(serve_stub_connection(stream, status, delay, counters));
            }
        });
        Self {
            addr,
            counters,
            task,
        }
    }

    fn base_url(&self) -> String {
        format!("http://{}/v1", self.addr)
    }

    fn total(&self) -> usize {
        self.counters.total.load(Ordering::SeqCst)
    }

    fn peak(&self) -> usize {
        self.counters.peak.load(Ordering::SeqCst)
    }
}

impl Drop for LoopbackStub {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn serve_stub_connection(
    mut stream: TcpStream,
    status: u16,
    delay: Duration,
    counters: Arc<StubCounters>,
) {
    let mut request = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        match stream.read(&mut chunk).await {
            Ok(0) => return,
            Ok(read) => {
                request.extend_from_slice(&chunk[..read]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
                if request.len() > 64 * 1024 {
                    return;
                }
            }
            Err(_) => return,
        }
    }

    let in_flight = counters.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
    counters.peak.fetch_max(in_flight, Ordering::SeqCst);
    counters.total.fetch_add(1, Ordering::SeqCst);
    tokio::time::sleep(delay).await;

    let (reason, body) = match status {
        200 => ("OK", r#"{"data":[{"id":"default"}]}"#),
        500 => ("Internal Server Error", r#"{"error":"fixture failure"}"#),
        _ => ("Error", r#"{"error":"fixture status"}"#),
    };
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
    counters.in_flight.fetch_sub(1, Ordering::SeqCst);
}

/// The timer switches accept the documented off spellings and ignore others.
#[test]
fn timer_switches_disable_only_on_the_documented_off_spellings() {
    for value in ["0", "false", "no", "off", " off ", "\tfalse\n"] {
        assert!(
            !periodic_probe_enabled_from(Some(value)),
            "periodic probe must be off for {value:?}"
        );
        assert!(
            !catalog_eviction_enabled_from(Some(value)),
            "catalog eviction must be off for {value:?}"
        );
    }
    assert!(periodic_probe_enabled_from(None));
    assert!(catalog_eviction_enabled_from(None));
    for value in ["1", "true", "yes", "on", "enabled"] {
        assert!(periodic_probe_enabled_from(Some(value)));
        assert!(catalog_eviction_enabled_from(Some(value)));
    }
}

/// Base intervals come from the real `SyncTarget::base_interval_secs`: local
/// providers (including the `heterion-qwen4*` reserve) use 15 min, remote ones
/// 30 min unless the environment override is set.
#[test]
fn target_base_interval_separates_local_and_external_providers() {
    let base = "http://127.0.0.1:9/v1";
    let local = target(ANONYMOUS_CONNECTION, base);
    assert_eq!(local.base_interval_secs(), LOCAL_PROBE_INTERVAL_SECS);
    assert_eq!(LOCAL_PROBE_INTERVAL_SECS, 15 * 60);

    let mut qwen = local.clone();
    qwen.provider = "heterion-qwen4-fixture".to_string();
    assert_eq!(qwen.base_interval_secs(), LOCAL_PROBE_INTERVAL_SECS);

    let mut external = local.clone();
    external.provider = "fixture-external".to_string();
    let expected = probe_interval_override().unwrap_or(EXTERNAL_PROBE_INTERVAL_SECS);
    assert_eq!(external.base_interval_secs(), expected);
    assert_eq!(EXTERNAL_PROBE_INTERVAL_SECS, 30 * 60);
}

/// Successful scheduling: deterministic per-key jitter inside ±20 %, exact
/// next-due arithmetic and the 2×base freshness boundary.
#[test]
fn successful_schedule_uses_deterministic_jitter_and_freshness_ttl() {
    let key = "fixture-external|conn-1";
    let base = EXTERNAL_PROBE_INTERVAL_SECS;
    let mut schedule = ProbeSchedule::new(base);
    assert_eq!(schedule.backoff_secs(), 0);

    let first = schedule.interval_secs(key);
    assert_eq!(
        first,
        ProbeSchedule::new(base).interval_secs(key),
        "jitter must be deterministic per key"
    );
    let min = ((base as f64) * 0.8).round() as u64;
    let max = ((base as f64) * 1.2).round() as u64;
    assert!(
        (min..=max).contains(&first),
        "interval {first} outside [{min}, {max}]"
    );

    schedule.record_success(100_000);
    assert_eq!(schedule.next_due_unix(key), 100_000 + first);
    let ttl = schedule.freshness_ttl_secs();
    assert_eq!(ttl, base * 2);
    assert!(schedule.is_fresh(100_000 + ttl - 1));
    assert!(!schedule.is_fresh(100_000 + ttl));
}

/// Failure backoff: 2, 5, 10, then 30 minutes capped, no jitter; success
/// restores the base interval and the following failure starts over.
#[test]
fn failure_backoff_sequence_is_two_five_ten_thirty_minutes_and_resets_on_success() {
    let key = "fixture-external|conn-1";
    let mut schedule = ProbeSchedule::new(EXTERNAL_PROBE_INTERVAL_SECS);
    let mut stamp = 1_700_000_000u64;
    for (attempt, expected) in [
        (1u32, 120u64),
        (2, 300),
        (3, 600),
        (4, 1_800),
        (5, 1_800),
        (6, 1_800),
    ] {
        schedule.record_failure(stamp);
        assert_eq!(schedule.backoff_secs(), expected, "failure #{attempt}");
        assert_eq!(
            schedule.interval_secs(key),
            expected,
            "failure #{attempt} must not apply jitter"
        );
        assert_eq!(schedule.next_due_unix(key), stamp + expected);
        stamp += 60;
    }

    schedule.record_success(stamp);
    assert_eq!(schedule.backoff_secs(), 0);
    let jittered = ProbeSchedule::new(EXTERNAL_PROBE_INTERVAL_SECS).interval_secs(key);
    assert_eq!(schedule.interval_secs(key), jittered);
    assert_eq!(schedule.next_due_unix(key), stamp + jittered);

    schedule.record_failure(stamp + 10);
    assert_eq!(schedule.backoff_secs(), 120);
    assert_eq!(schedule.next_due_unix(key), stamp + 10 + 120);
}

/// Virtual time through `due_targets(now_unix)`: after a successful
/// measurement the target is not due just before its jittered interval and is
/// due at it; a never-seen target is due immediately.
#[tokio::test]
async fn due_targets_follows_success_interval_and_admits_never_seen_targets() {
    let stub = LoopbackStub::start(200, Duration::ZERO).await;
    let client = loopback_client();
    let measured = target("conn-success", &stub.base_url());
    let unseen = target("conn-unseen", &stub.base_url());
    assert_all_targets_loopback(&[measured.clone(), unseen.clone()]);

    let coordinator = SyncCoordinator::new(2).with_dedup_window(0);
    let before = unix_now();
    let outcome = coordinator.measure(&client, measured.clone()).await;
    let after = unix_now();
    assert!(
        outcome.error.is_none(),
        "unexpected error: {:?}",
        outcome.error
    );

    let interval = ProbeSchedule::new(LOCAL_PROBE_INTERVAL_SECS).interval_secs(&measured.key());
    let not_due_at = before + interval - 1;
    let due_at = after + interval;
    assert!(not_due_at < due_at);
    assert!(
        coordinator
            .due_targets(vec![measured.clone()], not_due_at)
            .is_empty(),
        "a fresh target must not be due at {not_due_at}"
    );
    assert_eq!(
        coordinator
            .due_targets(vec![measured.clone()], due_at)
            .len(),
        1,
        "a fresh target must be due at {due_at}"
    );
    assert_eq!(
        coordinator.due_targets(vec![unseen.clone()], 0).len(),
        1,
        "a target with no schedule is due immediately"
    );
    assert_eq!(stub.total(), 1);
}

/// Virtual time after real failures: the coordinator schedule records the
/// backoff delay observed through `due_targets` (120 s, then 300 s).
#[tokio::test]
async fn due_targets_backs_off_after_failed_measurements() {
    let stub = LoopbackStub::start(500, Duration::ZERO).await;
    let client = loopback_client();
    let failing = target("conn-failing", &stub.base_url());
    assert_all_targets_loopback(std::slice::from_ref(&failing));

    let coordinator = SyncCoordinator::new(1).with_dedup_window(0);

    let first_before = unix_now();
    let first = coordinator.measure(&client, failing.clone()).await;
    let first_after = unix_now();
    assert!(
        first
            .error
            .as_deref()
            .is_some_and(|error| error.contains("500")),
        "expected a catalogue failure, got {:?}",
        first.error
    );
    assert!(
        coordinator
            .due_targets(vec![failing.clone()], first_before + 119)
            .is_empty(),
        "the first failure must wait 120 s"
    );
    assert_eq!(
        coordinator
            .due_targets(vec![failing.clone()], first_after + 120)
            .len(),
        1,
        "the first failure is due after 120 s"
    );

    let second_before = unix_now();
    let second = coordinator.measure(&client, failing.clone()).await;
    let second_after = unix_now();
    assert!(second.error.is_some());
    assert!(
        coordinator
            .due_targets(vec![failing.clone()], second_before + 299)
            .is_empty(),
        "the second failure must wait 300 s"
    );
    assert_eq!(
        coordinator
            .due_targets(vec![failing.clone()], second_after + 300)
            .len(),
        1,
        "the second failure is due after 300 s"
    );
    assert_eq!(
        stub.total(),
        2,
        "dedup window 0 lets the backoff test observe two real attempts"
    );
}

/// Simultaneous manual and background passes on the shared coordinator
/// coalesce one slow measurement into a single upstream request.
#[tokio::test]
async fn simultaneous_manual_and_background_measure_of_one_target_share_one_request() {
    let stub = LoopbackStub::start(200, Duration::from_millis(150)).await;
    let client = loopback_client();
    let shared = target("conn-shared", &stub.base_url());
    assert_all_targets_loopback(std::slice::from_ref(&shared));

    let db = Arc::new(database());
    let coordinator = Arc::new(SyncCoordinator::new(2));

    let manual = {
        let coordinator = coordinator.clone();
        let db = db.clone();
        let client = client.clone();
        let target = shared.clone();
        tokio::spawn(async move {
            coordinator
                .measure_targets(&db, vec![target], &client)
                .await
        })
    };
    let background = {
        let coordinator = coordinator.clone();
        let db = db.clone();
        let client = client.clone();
        let target = shared.clone();
        tokio::spawn(async move {
            coordinator
                .measure_targets(&db, vec![target], &client)
                .await
        })
    };
    let (manual, background) = tokio::join!(manual, background);
    let manual = manual.expect("manual task");
    let background = background.expect("background task");

    assert_eq!(manual.len(), 1);
    assert_eq!(background.len(), 1);
    assert!(manual[0].error.is_none(), "{:?}", manual[0].error);
    assert!(background[0].error.is_none(), "{:?}", background[0].error);
    assert_eq!(manual[0].catalog.len(), 1);
    assert_eq!(background[0].catalog.len(), 1);
    assert_eq!(
        stub.total(),
        1,
        "simultaneous manual and background passes must share one measurement"
    );
}

/// The dedup window reuses a recent result and expires after its duration.
#[tokio::test]
async fn dedup_window_reuses_a_result_then_expires() {
    let stub = LoopbackStub::start(200, Duration::ZERO).await;
    let client = loopback_client();
    let target = target("conn-window", &stub.base_url());
    assert_all_targets_loopback(std::slice::from_ref(&target));

    let coordinator = SyncCoordinator::new(1).with_dedup_window(1);
    coordinator.measure(&client, target.clone()).await;
    assert_eq!(stub.total(), 1);
    coordinator.measure(&client, target.clone()).await;
    assert_eq!(
        stub.total(),
        1,
        "a burst inside the dedup window reuses the stored measurement"
    );
    tokio::time::sleep(Duration::from_millis(1_200)).await;
    coordinator.measure(&client, target.clone()).await;
    assert_eq!(stub.total(), 2, "after the window a fresh measurement runs");
}

/// One shared concurrency limit bounds both passes against the slow stub, and
/// overlapping targets are measured once even when each pass lists duplicates.
#[tokio::test]
async fn shared_limit_bounds_concurrent_passes_and_merges_overlapping_targets() {
    let stub = LoopbackStub::start(200, Duration::from_millis(250)).await;
    let client = loopback_client();
    let base = stub.base_url();
    let t1 = target("conn-1", &base);
    let t2 = target("conn-2", &base);
    let t3 = target("conn-3", &base);
    let t4 = target("conn-4", &base);
    assert_all_targets_loopback(&[t1.clone(), t2.clone(), t3.clone(), t4.clone()]);

    let db = Arc::new(database());
    let coordinator = Arc::new(SyncCoordinator::new(2));
    assert_eq!(coordinator.limit(), 2);

    let manual = {
        let coordinator = coordinator.clone();
        let db = db.clone();
        let client = client.clone();
        let targets = vec![t1.clone(), t2.clone(), t3.clone(), t1.clone()];
        tokio::spawn(async move { coordinator.measure_targets(&db, targets, &client).await })
    };
    let background = {
        let coordinator = coordinator.clone();
        let db = db.clone();
        let client = client.clone();
        let targets = vec![t1.clone(), t2.clone(), t4.clone(), t2.clone()];
        tokio::spawn(async move { coordinator.measure_targets(&db, targets, &client).await })
    };
    let (manual, background) = tokio::join!(manual, background);
    let manual = manual.expect("manual task");
    let background = background.expect("background task");

    let keys = |outcomes: &[Arc<heterion_router_gateway::provider_sync::SyncOutcome>]| {
        let mut keys: Vec<String> = outcomes
            .iter()
            .map(|outcome| format!("{}|{}", outcome.provider, outcome.connection_id))
            .collect();
        keys.sort();
        keys
    };
    assert_eq!(
        keys(&manual),
        vec![
            "heterion-local|conn-1",
            "heterion-local|conn-2",
            "heterion-local|conn-3",
        ],
        "a pass measures each (provider, connection) once"
    );
    assert_eq!(
        keys(&background),
        vec![
            "heterion-local|conn-1",
            "heterion-local|conn-2",
            "heterion-local|conn-4",
        ],
        "a pass measures each (provider, connection) once"
    );
    for outcome in manual.iter().chain(background.iter()) {
        assert!(outcome.error.is_none(), "{:?}", outcome.error);
    }
    assert_eq!(
        stub.total(),
        4,
        "overlapping targets must coalesce across simultaneous passes"
    );
    assert!(
        stub.peak() <= coordinator.limit(),
        "peak concurrency {} exceeded the shared limit {}",
        stub.peak(),
        coordinator.limit()
    );
    assert_eq!(
        stub.peak(),
        2,
        "the slow stub must observe the limit being used, not serialized"
    );
}
