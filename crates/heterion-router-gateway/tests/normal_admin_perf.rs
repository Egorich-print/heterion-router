//! D07 — in-process admin GET baseline on deterministic Models & Limits fixtures.
//!
//! Isolated in-memory SQLite + Router::oneshot. No network, no live data, no GUI.
//! Fixtures come from desktop/shared-fixtures/normal-catalog.mjs (seed 20261214)
//! and their pinned hashes are verified on every run.
//!
//! The large benchmark is #[ignore]; run explicitly:
//!   target/normal-1214/cargo.sh test --release --frozen -q \
//!     -p heterion-router-gateway --test normal_admin_perf -j 1 -- \
//!     --ignored --nocapture --test-threads=1
//!
//! How fixture fields map into the isolated DB (documented limitations):
//! - /api/providers/catalog -> provider_catalog. The DB row has one connection_id;
//!   fixture models with a missing connection_id are stored as "" because the
//!   column is NOT NULL. observed_unix comes from last_seen (0 when null), so the
//!   admin handler derives support/freshness from observation rather than copying
//!   the fixture's literal support string. fetched_at is the provider's fetched_at,
//!   falling back to model.as_of (fixture omits one provider fetched_at).
//! - /api/providers/quota -> quota_snapshots. Missing measured_at is stored as the
//!   fixed "2026-12-14 10:00:00". Missing detail is stored as NULL, which makes the
//!   admin handler report state "unknown" (store_outcome always writes a payload).
//!   latest_quota_snapshots groups by (provider, connection_id), so two-window
//!   fixture connections collapse to the newest window row. The handler computes
//!   "stale" against real SQLite datetime('now','-1 day').
//! - /api/accounts/quota -> provider_connections + QuotaCache seeded from the
//!   fixture account readings with their fixed checked_at values. The handler
//!   computes fresh/stale against the real wall clock, so at the pinned fixture
//!   time (2026-12-14) readings are already stale.
//! - /api/connections -> provider_connections rows; synthetic placeholders are
//!   used only where the fixture says has_credential/has_proxy is true.
//! - /api/providers is not measured here: it answers from the gateway registry,
//!   which is not the synthetic fixture provider set.

use std::ffi::c_void;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use heterion_router_db::Db;
use heterion_router_gateway::{
    AppState,
    account_quota::{QuotaCache, Reading},
    backend::EchoBackend,
    build_router_with_state,
};
use http_body_util::BodyExt;
use rusqlite::{Connection, params};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tower::ServiceExt;

const MANAGE_TOKEN: &str = "fixture-normal-admin-perf-manage";
const FIXTURE_SEED: u32 = 20261214;
const SIZES: [u32; 3] = [250, 2414, 10000];
const ENDPOINTS: [&str; 4] = [
    "/api/providers/catalog",
    "/api/providers/quota",
    "/api/accounts/quota",
    "/api/connections",
];
const WARMUP_SAMPLES: usize = 10;
const MEASURED_SAMPLES: usize = 120;
const TRACE_SAMPLES: usize = 5;
const CONCURRENT_READERS: usize = 4;
const REQUESTS_PER_READER: usize = 25;

static SQL_STMT_COUNT: AtomicU64 = AtomicU64::new(0);
static SQL_PROFILE_NS: AtomicU64 = AtomicU64::new(0);

unsafe extern "C" fn sql_trace(
    mask: u32,
    _context: *mut c_void,
    _argument: *mut c_void,
    extra: *mut c_void,
) -> std::ffi::c_int {
    if mask & rusqlite::ffi::SQLITE_TRACE_STMT != 0 {
        SQL_STMT_COUNT.fetch_add(1, Ordering::Relaxed);
    } else if mask & rusqlite::ffi::SQLITE_TRACE_PROFILE != 0 && !extra.is_null() {
        let elapsed = unsafe { *extra.cast::<rusqlite::ffi::sqlite3_int64>() };
        SQL_PROFILE_NS.fetch_add(elapsed.max(0) as u64, Ordering::Relaxed);
    }
    0
}

fn install_sql_trace(db: &Db) {
    let guard = db.connection();
    let handle = unsafe { guard.handle() };
    let rc = unsafe {
        rusqlite::ffi::sqlite3_trace_v2(
            handle,
            rusqlite::ffi::SQLITE_TRACE_STMT | rusqlite::ffi::SQLITE_TRACE_PROFILE,
            Some(sql_trace),
            std::ptr::null_mut(),
        )
    };
    assert_eq!(rc, 0, "sqlite3_trace_v2 install");
}

fn uninstall_sql_trace(db: &Db) {
    let guard = db.connection();
    let handle = unsafe { guard.handle() };
    let rc = unsafe { rusqlite::ffi::sqlite3_trace_v2(handle, 0, None, std::ptr::null_mut()) };
    assert_eq!(rc, 0, "sqlite3_trace_v2 uninstall");
}

fn pinned_hash(size: u32, generation: u8) -> &'static str {
    match (size, generation) {
        (250, 1) => "6b71bf890c0aa80c2fc4a76d69edbb56042ff3dada3a23ab431d79c2a525b811",
        (250, 2) => "07c9300b1ece468062f505f5d5df144bc5e17b205f0e2b9630978dcc1cf2387f",
        (2414, 1) => "0faf1bc44a7130aa5496617c106af3e5aa9c236a34850cf836adc0430c0fc5f9",
        (2414, 2) => "22d9b2525c4a68b69a0354ab353108cdfa0bb2343d481fd5d1c20fa5a8a86cf6",
        (10000, 1) => "855fb645096e10f4f6a864b991bae1c78ad088fa73e642dc5962aebd5f6061de",
        (10000, 2) => "0d9f87d7ce8be8ed889860c91b3f63912dc9ff73fdd09cd34eb4617bf3e78c9c",
        _ => panic!("no pinned hash for {size}/{generation}"),
    }
}

fn load_fixture(size: u32, generation: u8) -> Value {
    let script = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../desktop/shared-fixtures/normal-catalog.mjs");
    let output = Command::new("node")
        .arg(&script)
        .args([
            "--size",
            &size.to_string(),
            "--generation",
            &generation.to_string(),
            "--seed",
            &FIXTURE_SEED.to_string(),
        ])
        .output()
        .expect("run node for normal-catalog.mjs");
    assert!(
        output.status.success(),
        "fixture {size}/{generation} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).expect("fixture stdout is UTF-8");
    let text = stdout.trim();
    let hash = hex::encode(Sha256::digest(text.as_bytes()));
    assert_eq!(
        hash,
        pinned_hash(size, generation),
        "fixture hash mismatch for {size}/{generation}"
    );
    serde_json::from_str(text).expect("fixture JSON")
}

fn field_str(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(Value::as_str).map(str::to_string)
}

#[derive(Clone, Debug)]
struct CatalogSeedRow {
    provider: String,
    connection_id: String,
    model_id: String,
    context_length: Option<i64>,
    fetched_at: String,
    misses: i64,
    stale_at: Option<String>,
    admitted: i64,
    observed_unix: i64,
    first_seen_unix: i64,
}

fn catalog_rows(snapshot: &Value, size: u32) -> Vec<CatalogSeedRow> {
    let mut rows = Vec::new();
    let providers = snapshot["/api/providers/catalog"]["providers"]
        .as_array()
        .expect("fixture catalog providers");
    for provider in providers {
        let provider_id = provider["provider"].as_str().expect("catalog provider id");
        let provider_fetched_at = field_str(provider, "fetched_at");
        for model in provider["models"].as_array().expect("catalog models") {
            let model_id = model["id"].as_str().expect("model id").to_string();
            let connection_id = field_str(model, "connection_id").unwrap_or_default();
            let fetched_at = provider_fetched_at
                .clone()
                .or_else(|| field_str(model, "as_of"))
                .unwrap_or_else(|| "2026-12-14T10:00:00Z".to_string());
            let observed_unix = model.get("last_seen").and_then(Value::as_i64).unwrap_or(0);
            rows.push(CatalogSeedRow {
                provider: provider_id.to_string(),
                connection_id,
                model_id,
                context_length: model.get("context_length").and_then(Value::as_i64),
                fetched_at,
                misses: model.get("misses").and_then(Value::as_i64).unwrap_or(0),
                stale_at: field_str(model, "stale_at"),
                admitted: i64::from(
                    model
                        .get("admitted")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                ),
                observed_unix,
                first_seen_unix: observed_unix,
            });
        }
    }
    assert_eq!(rows.len(), size as usize, "fixture catalog row count");
    rows
}

fn insert_catalog_rows(conn: &Connection, rows: &[CatalogSeedRow]) {
    let mut statement = conn
        .prepare(
            "INSERT INTO provider_catalog (
                 provider, connection_id, model_id, context_length, fetched_at,
                 misses, stale_at, admitted, observed_unix, first_seen_unix
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        )
        .unwrap();
    for row in rows {
        statement
            .execute(params![
                row.provider,
                row.connection_id,
                row.model_id,
                row.context_length,
                row.fetched_at,
                row.misses,
                row.stale_at,
                row.admitted,
                row.observed_unix,
                row.first_seen_unix,
            ])
            .unwrap();
    }
}

fn replace_catalog_all(db: &Db, rows: &[CatalogSeedRow]) {
    let guard = db.connection();
    guard.execute_batch("BEGIN IMMEDIATE").unwrap();
    guard.execute("DELETE FROM provider_catalog", []).unwrap();
    insert_catalog_rows(&guard, rows);
    guard.execute_batch("COMMIT").unwrap();
}

fn seed_database(snapshot: &Value, rows: &[CatalogSeedRow]) -> (Arc<Db>, QuotaCache) {
    let db = Arc::new(Db::open_in_memory().unwrap());
    db.migrate().unwrap();
    let guard = db.connection();

    guard
        .execute_batch(&format!(
            "INSERT INTO api_keys (id, name, key, scopes, created_at) \
             VALUES ('fixture-normal-admin-perf', 'fixture', '{MANAGE_TOKEN}', '[\"manage\"]', datetime('now'));"
        ))
        .unwrap();

    guard.execute_batch("BEGIN").unwrap();
    {
        let mut statement = guard
            .prepare(
                "INSERT INTO provider_connections (
                     id, provider, auth_type, name, email, priority, is_active,
                     access_token, api_key, expires_at, test_status, last_error,
                     proxy_url, proxy_enabled, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
            )
            .unwrap();
        for connection in snapshot["/api/connections"]["connections"]
            .as_array()
            .expect("fixture connections")
        {
            let id = connection["id"].as_str().expect("connection id");
            let auth_type = field_str(connection, "auth_type");
            let has_credential = connection
                .get("has_credential")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let (access_token, api_key) = if !has_credential {
                (None, None)
            } else if auth_type.as_deref() == Some("oauth") {
                (Some(format!("fixture-access-{id}")), None)
            } else {
                (None, Some(format!("fixture-key-{id}")))
            };
            let proxy_url = connection
                .get("has_proxy")
                .and_then(Value::as_bool)
                .unwrap_or(false)
                .then(|| format!("http://127.0.0.1:9/{id}"));
            let proxy_enabled = connection
                .get("proxy_enabled")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            statement
                .execute(params![
                    id,
                    connection["provider"]
                        .as_str()
                        .expect("connection provider"),
                    auth_type,
                    field_str(connection, "name"),
                    field_str(connection, "email"),
                    connection["priority"].as_i64().unwrap_or(0),
                    i64::from(
                        connection
                            .get("is_active")
                            .and_then(Value::as_bool)
                            .unwrap_or(false)
                    ),
                    access_token,
                    api_key,
                    field_str(connection, "expires_at"),
                    field_str(connection, "test_status"),
                    field_str(connection, "last_error"),
                    proxy_url,
                    i64::from(proxy_enabled),
                    "2026-12-14 10:00:00",
                    "2026-12-14 10:00:00",
                ])
                .unwrap();
        }
    }
    guard.execute_batch("COMMIT").unwrap();

    guard.execute_batch("BEGIN").unwrap();
    insert_catalog_rows(&guard, rows);
    guard.execute_batch("COMMIT").unwrap();

    guard.execute_batch("BEGIN").unwrap();
    {
        let mut statement = guard
            .prepare(
                "INSERT INTO quota_snapshots (
                     provider, connection_id, window_key, remaining_percentage,
                     is_exhausted, next_reset_at, window_duration_ms, raw_data, created_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, ?7, ?8)",
            )
            .unwrap();
        for reading in snapshot["/api/providers/quota"]["providers"]
            .as_array()
            .expect("fixture provider quota")
        {
            let measured_at = field_str(reading, "measured_at")
                .unwrap_or_else(|| "2026-12-14 10:00:00".to_string());
            statement
                .execute(params![
                    reading["provider"].as_str().expect("quota provider"),
                    reading["connection_id"].as_str().expect("quota connection"),
                    field_str(reading, "window").unwrap_or_else(|| "unknown".to_string()),
                    reading.get("remaining_percentage").and_then(Value::as_f64),
                    i64::from(
                        reading
                            .get("exhausted")
                            .and_then(Value::as_bool)
                            .unwrap_or(false)
                    ),
                    field_str(reading, "resets_at"),
                    field_str(reading, "detail"),
                    measured_at,
                ])
                .unwrap();
        }
    }
    guard.execute_batch("COMMIT").unwrap();

    drop(guard);

    let cache = QuotaCache::default();
    for account in snapshot["/api/accounts/quota"]["accounts"]
        .as_array()
        .expect("fixture accounts quota")
    {
        let Some(reading) = account.get("reading").filter(|value| value.is_object()) else {
            continue;
        };
        cache.put(
            account["connection_id"]
                .as_str()
                .expect("account connection id"),
            Reading {
                weekly_remaining_pct: reading.get("weekly_remaining_pct").and_then(Value::as_f64),
                short_remaining_pct: reading.get("short_remaining_pct").and_then(Value::as_f64),
                weekly_reset_at: reading.get("weekly_reset_at").and_then(Value::as_u64),
                short_reset_at: reading.get("short_reset_at").and_then(Value::as_u64),
                checked_at: reading
                    .get("checked_at")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
            },
        );
    }

    (db, cache)
}

fn app_router(db: Arc<Db>, cache: QuotaCache) -> Router {
    let state = AppState::with_db(Arc::new(EchoBackend), db).with_account_quota(cache);
    build_router_with_state(state)
}

async fn get_response(app: &Router, uri: &str) -> (StatusCode, Vec<u8>) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(uri)
                .header("authorization", format!("Bearer {MANAGE_TOKEN}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, bytes.to_vec())
}

#[derive(Clone, Copy)]
struct Stats {
    n: usize,
    p50_ms: f64,
    p95_ms: f64,
    p99_ms: f64,
    max_ms: f64,
    mean_ms: f64,
}

fn percentile_ms(sorted_ms: &[f64], percent: f64) -> f64 {
    let rank = ((percent / 100.0) * sorted_ms.len() as f64).ceil() as usize;
    let index = rank.saturating_sub(1).min(sorted_ms.len() - 1);
    sorted_ms[index]
}

fn summarize(durations: &[Duration]) -> Stats {
    let mut values: Vec<f64> = durations
        .iter()
        .map(|duration| duration.as_secs_f64() * 1000.0)
        .collect();
    values.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let mean_ms = values.iter().sum::<f64>() / values.len() as f64;
    Stats {
        n: values.len(),
        p50_ms: percentile_ms(&values, 50.0),
        p95_ms: percentile_ms(&values, 95.0),
        p99_ms: percentile_ms(&values, 99.0),
        max_ms: *values.last().unwrap(),
        mean_ms,
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn normalized_json_hash(bytes: &[u8]) -> String {
    fn strip(value: &mut Value) {
        match value {
            Value::Object(map) => {
                map.remove("stale");
                map.remove("measured_at");
                for nested in map.values_mut() {
                    strip(nested);
                }
            }
            Value::Array(items) => {
                for item in items {
                    strip(item);
                }
            }
            _ => {}
        }
    }
    let mut value: Value = serde_json::from_slice(bytes).expect("JSON response");
    strip(&mut value);
    sha256_hex(serde_json::to_vec(&value).unwrap().as_slice())
}

async fn measure_endpoint(app: &Router, uri: &str) -> (Stats, Vec<u8>) {
    for _ in 0..WARMUP_SAMPLES {
        let (status, _) = get_response(app, uri).await;
        assert_eq!(status, StatusCode::OK, "warmup {uri}");
    }
    let mut durations = Vec::with_capacity(MEASURED_SAMPLES);
    let mut first_body: Option<Vec<u8>> = None;
    for _ in 0..MEASURED_SAMPLES {
        let started = Instant::now();
        let (status, bytes) = get_response(app, uri).await;
        let elapsed = started.elapsed();
        assert_eq!(status, StatusCode::OK, "measured {uri}");
        if let Some(first) = first_body.as_ref() {
            assert_eq!(bytes.len(), first.len(), "body size stable for {uri}");
        } else {
            first_body = Some(bytes);
        }
        durations.push(elapsed);
    }
    (summarize(&durations), first_body.unwrap())
}

async fn trace_endpoint(app: &Router, uri: &str) -> (u64, f64) {
    let mut statements = Vec::new();
    let mut sql_ns = Vec::new();
    for _ in 0..TRACE_SAMPLES {
        SQL_STMT_COUNT.store(0, Ordering::SeqCst);
        SQL_PROFILE_NS.store(0, Ordering::SeqCst);
        let (status, _) = get_response(app, uri).await;
        assert_eq!(status, StatusCode::OK, "trace {uri}");
        statements.push(SQL_STMT_COUNT.load(Ordering::SeqCst));
        sql_ns.push(SQL_PROFILE_NS.load(Ordering::SeqCst));
    }
    assert!(
        statements.windows(2).all(|pair| pair[0] == pair[1]),
        "statement count varies for {uri}: {statements:?}"
    );
    let avg_sql_us = sql_ns.iter().sum::<u64>() as f64 / sql_ns.len() as f64 / 1000.0;
    (statements[0], avg_sql_us)
}

struct ConcurrencyReport {
    stats: Stats,
    gen1_hits: usize,
    gen2_hits: usize,
    mismatches: usize,
    writer_switches: usize,
    writer_stats: Stats,
    writer_total_ms: f64,
}

async fn concurrent_catalog_benchmark(
    app: &Router,
    db: Arc<Db>,
    gen1_rows: Arc<Vec<CatalogSeedRow>>,
    gen2_rows: Arc<Vec<CatalogSeedRow>>,
    expected_gen1: Arc<Vec<u8>>,
    expected_gen2: Arc<Vec<u8>>,
) -> ConcurrencyReport {
    let stop = Arc::new(AtomicBool::new(false));
    let writer_started = Arc::new(AtomicBool::new(false));
    let writer_stop = stop.clone();
    let writer_started_flag = writer_started.clone();
    let writer_db = db.clone();
    let writer = tokio::task::spawn_blocking(move || {
        let mut durations: Vec<Duration> = Vec::new();
        let started_at = Instant::now();
        let mut write_gen2 = true;
        writer_started_flag.store(true, Ordering::Release);
        while !writer_stop.load(Ordering::Relaxed) && durations.len() < 20_000 {
            let target = if write_gen2 { &gen2_rows } else { &gen1_rows };
            let began = Instant::now();
            replace_catalog_all(&writer_db, target.as_slice());
            durations.push(began.elapsed());
            write_gen2 = !write_gen2;
            // Leave a short gap between store passes so readers can acquire the
            // single Db mutex and observe both whole generations.
            std::thread::sleep(Duration::from_micros(150));
        }
        (durations, started_at.elapsed())
    });

    while !writer_started.load(Ordering::Acquire) {
        tokio::task::yield_now().await;
    }

    let mut readers = Vec::new();
    for _ in 0..CONCURRENT_READERS {
        let app_clone = app.clone();
        let gen1 = expected_gen1.clone();
        let gen2 = expected_gen2.clone();
        readers.push(tokio::spawn(async move {
            let mut durations = Vec::with_capacity(REQUESTS_PER_READER);
            let mut gen1_hits = 0usize;
            let mut gen2_hits = 0usize;
            let mut mismatches = 0usize;
            for _ in 0..REQUESTS_PER_READER {
                let began = Instant::now();
                let (status, bytes) = get_response(&app_clone, "/api/providers/catalog").await;
                durations.push(began.elapsed());
                assert_eq!(status, StatusCode::OK, "concurrent catalog GET");
                if bytes.as_slice() == gen1.as_slice() {
                    gen1_hits += 1;
                } else if bytes.as_slice() == gen2.as_slice() {
                    gen2_hits += 1;
                } else {
                    mismatches += 1;
                }
            }
            (durations, gen1_hits, gen2_hits, mismatches)
        }));
    }

    let mut all_durations = Vec::with_capacity(CONCURRENT_READERS * REQUESTS_PER_READER);
    let mut gen1_hits = 0usize;
    let mut gen2_hits = 0usize;
    let mut mismatches = 0usize;
    for reader in readers {
        let (durations, g1, g2, other) = reader.await.unwrap();
        all_durations.extend(durations);
        gen1_hits += g1;
        gen2_hits += g2;
        mismatches += other;
    }

    stop.store(true, Ordering::Release);
    let (writer_durations, writer_total) = writer.await.unwrap();
    let writer_stats = if writer_durations.is_empty() {
        summarize(&[Duration::ZERO])
    } else {
        summarize(&writer_durations)
    };

    ConcurrencyReport {
        stats: summarize(&all_durations),
        gen1_hits,
        gen2_hits,
        mismatches,
        writer_switches: writer_durations.len(),
        writer_stats,
        writer_total_ms: writer_total.as_secs_f64() * 1000.0,
    }
}

async fn run_size(size: u32) {
    let gen1_snapshot = load_fixture(size, 1);
    let gen2_snapshot = load_fixture(size, 2);
    let gen1_hash = pinned_hash(size, 1);
    let gen2_hash = pinned_hash(size, 2);

    let gen1_rows = Arc::new(catalog_rows(&gen1_snapshot, size));
    let gen2_rows = Arc::new(catalog_rows(&gen2_snapshot, size));

    let (db, cache) = seed_database(&gen1_snapshot, gen1_rows.as_slice());
    let app = app_router(db.clone(), cache);

    println!("=== SIZE {size} ===");
    println!("fixture hash gen1={gen1_hash} gen2={gen2_hash}");

    let mut bodies: Vec<(&str, Vec<u8>)> = Vec::new();
    for uri in ENDPOINTS {
        let (stats, body) = measure_endpoint(&app, uri).await;
        println!(
            "latency endpoint={uri} n={} p50_ms={:.3} p95_ms={:.3} p99_ms={:.3} max_ms={:.3} mean_ms={:.3}",
            stats.n, stats.p50_ms, stats.p95_ms, stats.p99_ms, stats.max_ms, stats.mean_ms
        );
        println!(
            "body endpoint={uri} bytes={} sha256={} normalized_sha256={}",
            body.len(),
            sha256_hex(&body),
            normalized_json_hash(&body)
        );
        let parsed: Value = serde_json::from_slice(&body).expect("response JSON");
        match uri {
            "/api/providers/catalog" => {
                let providers = parsed["providers"].as_array().expect("catalog providers");
                let models: usize = providers
                    .iter()
                    .map(|provider| provider["models"].as_array().expect("catalog models").len())
                    .sum();
                let declared: i64 = providers
                    .iter()
                    .map(|provider| provider["count"].as_i64().unwrap_or(0))
                    .sum();
                assert_eq!(models, size as usize, "catalog response model count");
                assert_eq!(declared, size as i64, "catalog response declared count");
                println!(
                    "catalog providers={} models={} declared={}",
                    providers.len(),
                    models,
                    declared
                );
            }
            "/api/providers/quota" => {
                let readings = parsed["providers"].as_array().expect("quota providers");
                println!("quota readings_in_response={}", readings.len());
            }
            "/api/accounts/quota" => {
                let accounts = parsed["accounts"].as_array().expect("quota accounts");
                println!("accounts rows_in_response={}", accounts.len());
            }
            "/api/connections" => {
                let connections = parsed["connections"].as_array().expect("connections");
                println!("connections rows_in_response={}", connections.len());
            }
            _ => {}
        }
        bodies.push((uri, body));
    }

    install_sql_trace(&db);
    for uri in ENDPOINTS {
        let (statements, profile_us) = trace_endpoint(&app, uri).await;
        println!(
            "sql endpoint={uri} statements_per_get={statements} sql_profile_us_per_get={profile_us:.1}"
        );
    }
    uninstall_sql_trace(&db);

    let expected_gen1 = Arc::new(
        bodies
            .iter()
            .find(|(uri, _)| *uri == "/api/providers/catalog")
            .expect("catalog gen1 body")
            .1
            .clone(),
    );
    replace_catalog_all(&db, gen2_rows.as_slice());
    let (status, gen2_body) = get_response(&app, "/api/providers/catalog").await;
    assert_eq!(status, StatusCode::OK);
    let expected_gen2 = Arc::new(gen2_body);
    assert_ne!(
        expected_gen1.as_slice(),
        expected_gen2.as_slice(),
        "gen2 catalog body must differ from gen1"
    );
    replace_catalog_all(&db, gen1_rows.as_slice());
    let (status, gen1_again) = get_response(&app, "/api/providers/catalog").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        gen1_again.as_slice(),
        expected_gen1.as_slice(),
        "gen1 body restored exactly"
    );

    let report = concurrent_catalog_benchmark(
        &app,
        db.clone(),
        gen1_rows.clone(),
        gen2_rows.clone(),
        expected_gen1,
        expected_gen2,
    )
    .await;
    println!(
        "concurrency endpoint=/api/providers/catalog n={} p50_ms={:.3} p95_ms={:.3} p99_ms={:.3} max_ms={:.3} gen1_hits={} gen2_hits={} mismatches={} writer_switches={} writer_p50_ms={:.3} writer_p95_ms={:.3} writer_max_ms={:.3} writer_total_ms={:.1}",
        report.stats.n,
        report.stats.p50_ms,
        report.stats.p95_ms,
        report.stats.p99_ms,
        report.stats.max_ms,
        report.gen1_hits,
        report.gen2_hits,
        report.mismatches,
        report.writer_switches,
        report.writer_stats.p50_ms,
        report.writer_stats.p95_ms,
        report.writer_stats.max_ms,
        report.writer_total_ms
    );
    assert_eq!(report.mismatches, 0, "readers must see a whole generation");
    assert!(report.writer_switches > 0, "writer must switch generations");
    assert_eq!(
        report.gen1_hits + report.gen2_hits,
        CONCURRENT_READERS * REQUESTS_PER_READER
    );
    println!();
}

/// Deterministic fixture selftest (fast) — not required to be ignored.
#[test]
fn fixtures_load_and_match_pinned_hashes() {
    for size in [250u32, 2414u32] {
        for generation in [1u8, 2u8] {
            let snapshot = load_fixture(size, generation);
            let rows = catalog_rows(&snapshot, size);
            assert_eq!(rows.len(), size as usize);
        }
    }
}

/// Large benchmark — explicit run only (release, single test thread).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "D07 admin GET benchmark; run explicitly with --ignored --nocapture"]
async fn normal_admin_perf_benchmark() {
    for size in SIZES {
        run_size(size).await;
    }
}
