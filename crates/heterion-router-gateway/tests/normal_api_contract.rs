//! D16 NORMAL — admin API contract as read by GPUI and Svelte.
//!
//! Everything here uses an isolated in-memory SQLite database, synthetic rows
//! and `Router::oneshot`: no network, no live gateway, no real keys or data.
//! Mirror structs copy the serde contract of `desktop/gpui/src/api.rs`; raw
//! JSON assertions cover the field names the Svelte views read.
//!
//! Two contracts are currently red:
//! - shared/keyless provider quota readings (`anonymous_provider_quota_reading_is_unscoped_for_clients`)
//! - keyless provider catalogue rows (`anonymous_keyless_catalog_model_is_unscoped_for_clients`)
//!
//! The gateway stores keyless sync targets under the sentinel
//! `provider_sync::ANONYMOUS_CONNECTION == "anonymous"`, while both clients
//! treat only an empty `connection_id` as "no connection". Admin serializes
//! the storage value verbatim (`admin.rs` provider_quota / provider_catalog).

use std::sync::Arc;

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use heterion_router_db::{Db, repos};
use heterion_router_gateway::{
    AppState,
    account_quota::{QuotaCache, Reading},
    backend::EchoBackend,
    build_router_with_state,
    provider_sync::ANONYMOUS_CONNECTION,
};
use heterion_router_providers::{ProviderRegistry, parse_wire_format};
use http_body_util::BodyExt;
use serde_json::Value;
use tower::ServiceExt;

const MANAGE_TOKEN: &str = "fixture-d16-manage";

const SEED: &str = r#"
INSERT INTO api_keys (id, name, key, scopes, created_at)
VALUES ('fixture-d16-operator', 'fixture', 'fixture-d16-manage', '["manage"]', datetime('now'));
INSERT INTO provider_connections (
    id, provider, auth_type, name, email, priority, is_active,
    access_token, api_key, expires_at, test_status, last_error,
    proxy_url, proxy_enabled, created_at, updated_at
) VALUES
    ('conn-codex-fresh', 'codex', 'oauth', 'Synthetic Fresh', 'synthetic@example.invalid', 10, 1,
     'synthetic-access-fresh', NULL, '2030-01-01 00:00:00', 'ok', NULL, NULL, 1, datetime('now'), datetime('now')),
    ('conn-codex-stale', 'codex', 'oauth', NULL, NULL, 0, 1,
     'synthetic-access-stale', NULL, NULL, NULL, NULL, NULL, 1, datetime('now'), datetime('now')),
    ('conn-groq-needs-key', 'groq', 'apikey', 'Synthetic Needs Key', NULL, 0, 1,
     NULL, NULL, NULL, NULL, NULL, NULL, 1, datetime('now'), datetime('now')),
    ('conn-groq-disabled', 'groq', 'apikey', 'Synthetic Disabled', NULL, 0, 0,
     NULL, 'synthetic-key-disabled', NULL, NULL, 'synthetic connection failure', NULL, 1, datetime('now'), datetime('now')),
    ('conn-other-unsupported', 'synthetic-other', 'apikey', 'Synthetic Other', NULL, 0, 1,
     NULL, 'synthetic-key-other', NULL, NULL, NULL, NULL, 1, datetime('now'), datetime('now')),
    ('conn-codex-unknown', 'codex', 'oauth', 'Synthetic Unknown', NULL, 0, 1,
     'synthetic-access-unknown', NULL, NULL, NULL, NULL, NULL, 1, datetime('now'), datetime('now'));
"#;

struct Fixture {
    router: Router,
    db: Arc<Db>,
    now: u64,
    probe_provider: String,
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock after epoch")
        .as_secs()
}

fn fixture() -> Fixture {
    let db = Arc::new(Db::open_in_memory().unwrap());
    db.migrate().unwrap();
    let now = unix_now();

    {
        let guard = db.connection();
        guard.execute_batch(SEED).unwrap();
    }

    let cache = QuotaCache::default();
    cache.put(
        "conn-codex-fresh",
        Reading {
            weekly_remaining_pct: Some(42.5),
            short_remaining_pct: Some(0.0),
            weekly_reset_at: Some(now + 500_000),
            short_reset_at: Some(now + 3_600),
            checked_at: now,
        },
    );
    cache.put(
        "conn-codex-stale",
        Reading {
            weekly_remaining_pct: None,
            short_remaining_pct: Some(12.5),
            weekly_reset_at: None,
            short_reset_at: Some(now + 1_000),
            checked_at: now.saturating_sub(700),
        },
    );

    let registry = ProviderRegistry::load();
    let probe_provider = registry
        .iter()
        .find(|entry| {
            entry.base_url.is_some()
                && !entry.models.is_empty()
                && entry.executor.as_deref() != Some("web")
                && entry
                    .format
                    .as_deref()
                    .is_some_and(|format| parse_wire_format(format).is_some())
        })
        .map(|entry| entry.id.clone())
        .expect("registry contains a modelled provider");

    let state = AppState::with_db(Arc::new(EchoBackend), db.clone())
        .with_account_quota(cache)
        .with_catalog(Arc::new(registry), Vec::new());
    let router = build_router_with_state(state);

    Fixture {
        router,
        db,
        now,
        probe_provider,
    }
}

async fn get_json(router: &Router, uri: &str) -> (StatusCode, Value) {
    let response = router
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
    let body: Value = serde_json::from_slice(&bytes)
        .unwrap_or_else(|error| panic!("response for {uri} is not JSON: {error}"));
    (status, body)
}

fn assert_keys(value: &Value, keys: &[&str]) {
    let object = value.as_object().expect("JSON object");
    for key in keys {
        assert!(
            object.contains_key(*key),
            "missing contract field {key} in {value}"
        );
    }
}

fn find_row<'a>(rows: &'a [Value], key: &str, value: &str) -> &'a Value {
    rows.iter()
        .find(|row| row[key].as_str() == Some(value))
        .unwrap_or_else(|| panic!("row {key}={value} not found"))
}

/// Mirror of the GPUI client's admin-API structs (`desktop/gpui/src/api.rs`).
mod gpui {
    #![allow(dead_code)]

    use serde::Deserialize;

    fn null_to_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
    where
        D: serde::Deserializer<'de>,
        T: Deserialize<'de> + Default,
    {
        Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
    }

    fn status_text<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = serde_json::Value::deserialize(deserializer)?;
        Ok(match value {
            serde_json::Value::Null => None,
            serde_json::Value::String(text) => Some(text),
            other => Some(other.to_string()),
        })
    }

    #[derive(Debug, Deserialize)]
    pub struct Overview {
        pub status: String,
        pub backend: String,
        #[serde(default)]
        pub backends: Vec<String>,
        pub counts: OverviewCounts,
    }

    #[derive(Debug, Deserialize)]
    pub struct OverviewCounts {
        #[serde(default)]
        pub combos: usize,
        #[serde(default)]
        pub connections_active: usize,
        #[serde(default)]
        pub connections_total: usize,
        #[serde(default)]
        pub api_keys: usize,
    }

    #[derive(Debug, Deserialize)]
    pub struct ConnectionsResponse {
        #[serde(default)]
        pub connections: Vec<Connection>,
        #[serde(default)]
        pub connection_error: Option<String>,
    }

    #[derive(Debug, Deserialize)]
    pub struct Connection {
        pub id: String,
        pub provider: String,
        #[serde(default, deserialize_with = "null_to_default")]
        pub name: String,
        #[serde(default, deserialize_with = "null_to_default")]
        pub auth_type: String,
        #[serde(default)]
        pub is_active: bool,
        #[serde(default)]
        pub priority: i64,
        #[serde(default)]
        pub expires_at: Option<String>,
        #[serde(default)]
        pub test_status: Option<String>,
        #[serde(default)]
        pub last_error: Option<String>,
        #[serde(default)]
        pub has_credential: bool,
        #[serde(default)]
        pub servable: bool,
    }

    #[derive(Debug, Deserialize)]
    pub struct ProviderCatalog {
        #[serde(default)]
        pub providers: Vec<ProviderInfo>,
        #[serde(default)]
        pub matrix: Vec<MatrixEntry>,
    }

    #[derive(Debug, Deserialize)]
    pub struct ProviderInfo {
        pub id: String,
        #[serde(default, deserialize_with = "null_to_default")]
        pub name: String,
        #[serde(default, deserialize_with = "null_to_default")]
        pub auth_type: String,
        #[serde(default, deserialize_with = "null_to_default")]
        pub format: String,
        #[serde(default)]
        pub needs_key: bool,
        #[serde(default)]
        pub base_url: String,
    }

    #[derive(Debug, Deserialize)]
    pub struct MatrixEntry {
        pub id: String,
        #[serde(default, deserialize_with = "null_to_default")]
        pub name: String,
        #[serde(default, deserialize_with = "null_to_default")]
        pub format: String,
        #[serde(default)]
        pub models: usize,
        #[serde(default)]
        pub served: bool,
        #[serde(default)]
        pub reason: String,
        #[serde(default)]
        pub last_probe: Option<ProbeInfo>,
    }

    #[derive(Debug, Deserialize)]
    pub struct ProbeInfo {
        #[serde(default)]
        pub url: String,
        #[serde(default)]
        pub status: Option<u16>,
        #[serde(default)]
        pub reason: String,
        #[serde(default)]
        pub body: String,
        #[serde(default)]
        pub at: String,
    }

    #[derive(Debug, Deserialize)]
    pub struct QuotaResponse {
        #[serde(default)]
        pub providers: Vec<QuotaReading>,
    }

    #[derive(Debug, Deserialize)]
    pub struct QuotaReading {
        pub provider: String,
        #[serde(default)]
        pub connection_id: String,
        #[serde(default)]
        pub window: String,
        #[serde(default)]
        pub state: String,
        #[serde(default)]
        pub remaining_percentage: Option<f64>,
        #[serde(default)]
        pub exhausted: bool,
        #[serde(default)]
        pub resets_at: Option<String>,
        #[serde(default)]
        pub detail: Option<String>,
        #[serde(default)]
        pub measured_at: Option<String>,
        #[serde(default)]
        pub stale: bool,
    }

    #[derive(Debug, Deserialize)]
    pub struct AccountQuotas {
        #[serde(default, deserialize_with = "null_to_default")]
        pub accounts: Vec<AccountQuota>,
        #[serde(default)]
        pub connection_error: Option<String>,
    }

    #[derive(Debug, Deserialize)]
    pub struct AccountQuota {
        #[serde(default, deserialize_with = "null_to_default")]
        pub connection_id: String,
        #[serde(default, deserialize_with = "null_to_default")]
        pub provider: String,
        #[serde(default)]
        pub is_active: bool,
        #[serde(default, deserialize_with = "null_to_default")]
        pub status: String,
        #[serde(default)]
        pub reading: Option<QuotaReadingAccount>,
    }

    #[derive(Debug, Deserialize)]
    pub struct QuotaReadingAccount {
        #[serde(default)]
        pub weekly_remaining_pct: Option<f64>,
        #[serde(default)]
        pub short_remaining_pct: Option<f64>,
        #[serde(default)]
        pub weekly_reset_at: Option<u64>,
        #[serde(default)]
        pub short_reset_at: Option<u64>,
        #[serde(default)]
        pub checked_at: u64,
    }

    #[derive(Debug, Deserialize)]
    pub struct CatalogResponse {
        #[serde(default)]
        pub providers: Vec<CatalogProvider>,
    }

    #[derive(Debug, Deserialize)]
    pub struct CatalogProvider {
        pub provider: String,
        #[serde(default)]
        pub count: usize,
        #[serde(default)]
        pub fetched_at: Option<String>,
        #[serde(default)]
        pub models: Vec<CatalogModel>,
    }

    #[derive(Debug, Deserialize)]
    pub struct CatalogModel {
        pub id: String,
        #[serde(default)]
        pub context_length: Option<i64>,
        #[serde(default)]
        pub connection_id: String,
    }

    #[derive(Debug, Deserialize)]
    pub struct UsageSeries {
        pub from: i64,
        pub to: i64,
        pub as_of: i64,
        pub bucket: u32,
        pub points: Vec<UsageSeriesPoint>,
        pub totals: UsageSeriesTotals,
        pub by_provider: Vec<UsageSeriesBreakdown>,
        pub by_model: Vec<UsageSeriesBreakdown>,
    }

    #[derive(Debug, Deserialize)]
    pub struct UsageSeriesPoint {
        pub start: i64,
        pub end: i64,
        pub requests: u64,
        pub successes: u64,
        pub failures: u64,
        pub input_tokens: Option<u64>,
        pub output_tokens: Option<u64>,
        pub cache_read_tokens: Option<u64>,
    }

    #[derive(Debug, Deserialize)]
    pub struct UsageSeriesTotals {
        pub requests: u64,
        pub successes: u64,
        pub failures: u64,
        pub input_tokens: Option<u64>,
        pub output_tokens: Option<u64>,
        pub cache_read_tokens: Option<u64>,
        pub latency: UsageSeriesLatency,
        pub coverage: UsageSeriesCoverage,
    }

    #[derive(Debug, Deserialize)]
    pub struct UsageSeriesLatency {
        pub p50_ms: Option<u64>,
        pub p95_ms: Option<u64>,
        pub samples: u64,
    }

    #[derive(Debug, Deserialize)]
    pub struct UsageSeriesCoverage {
        pub input_tokens: UsageFieldCoverage,
        pub output_tokens: UsageFieldCoverage,
        pub cache_read_tokens: UsageFieldCoverage,
    }

    #[derive(Debug, Deserialize)]
    pub struct UsageFieldCoverage {
        pub reported: u64,
        pub estimated: u64,
        pub historical: u64,
        pub unknown: u64,
    }

    #[derive(Debug, Deserialize)]
    pub struct UsageSeriesBreakdown {
        pub provider: Option<String>,
        pub model: Option<String>,
        pub other: bool,
        pub requests: u64,
        pub successes: u64,
        pub failures: u64,
        pub input_tokens: Option<u64>,
        pub output_tokens: Option<u64>,
        pub cache_read_tokens: Option<u64>,
    }

    #[derive(Debug, Deserialize)]
    pub struct LogsResponse {
        #[serde(default)]
        pub logs: Vec<CallLog>,
        #[serde(default)]
        pub error: Option<String>,
    }

    #[derive(Debug, Deserialize)]
    pub struct CallLog {
        #[serde(default)]
        pub timestamp: Option<String>,
        #[serde(default)]
        pub model: Option<String>,
        #[serde(default)]
        pub requested_model: Option<String>,
        #[serde(default)]
        pub provider: Option<String>,
        #[serde(default, deserialize_with = "status_text")]
        pub status: Option<String>,
        #[serde(default)]
        pub duration_ms: Option<i64>,
        #[serde(default)]
        pub tokens_input: Option<i64>,
        #[serde(default)]
        pub tokens_output: Option<i64>,
        #[serde(default)]
        pub combo_name: Option<String>,
        #[serde(default)]
        pub error_summary: Option<String>,
    }
}

#[tokio::test]
async fn overview_connections_and_providers_match_gpui_and_svelte() {
    let fixture = fixture();

    // GET /api/overview
    let (status, overview) = get_json(&fixture.router, "/api/overview").await;
    assert_eq!(status, StatusCode::OK);
    assert_keys(&overview, &["status", "backend", "backends", "counts"]);
    assert_eq!(overview["status"], "ok");
    assert!(overview["backend"].is_string());
    assert!(overview["backends"].is_array());
    assert_keys(
        &overview["counts"],
        &[
            "combos",
            "connections_active",
            "connections_total",
            "api_keys",
        ],
    );
    assert_eq!(overview["counts"]["combos"], 0);
    assert_eq!(overview["counts"]["connections_active"], 5);
    assert_eq!(overview["counts"]["connections_total"], 6);
    assert_eq!(overview["counts"]["api_keys"], 1);
    let overview_mirror: gpui::Overview =
        serde_json::from_value(overview.clone()).expect("GPUI Overview");
    assert_eq!(overview_mirror.counts.connections_total, 6);
    assert_eq!(overview_mirror.counts.api_keys, 1);

    // GET /api/connections
    let (status, connections_payload) = get_json(&fixture.router, "/api/connections").await;
    assert_eq!(status, StatusCode::OK);
    assert_keys(&connections_payload, &["connections"]);
    assert!(
        connections_payload
            .get("connection_error")
            .is_none_or(Value::is_null)
    );
    let connections: gpui::ConnectionsResponse =
        serde_json::from_value(connections_payload.clone()).expect("GPUI ConnectionsResponse");
    assert_eq!(connections.connections.len(), 6);
    let connection_rows = connections_payload["connections"]
        .as_array()
        .expect("connections array");
    let connection_keys = [
        "id",
        "provider",
        "name",
        "email",
        "auth_type",
        "is_active",
        "priority",
        "expires_at",
        "test_status",
        "last_error",
        "has_credential",
        "has_proxy",
        "proxy_enabled",
        "proxy",
        "servable",
    ];
    for row in connection_rows {
        assert_keys(row, &connection_keys);
    }
    let fresh = find_row(connection_rows, "id", "conn-codex-fresh");
    assert_eq!(fresh["provider"], "codex");
    assert_eq!(fresh["name"], "Synthetic Fresh");
    assert_eq!(fresh["email"], "synthetic@example.invalid");
    assert_eq!(fresh["auth_type"], "oauth");
    assert_eq!(fresh["is_active"], true);
    assert_eq!(fresh["priority"], 10);
    assert!(fresh["expires_at"].is_string());
    assert_eq!(fresh["test_status"], "ok");
    assert_eq!(fresh["has_credential"], true);
    assert_eq!(fresh["has_proxy"], false);
    assert_eq!(fresh["proxy_enabled"], true);
    assert_eq!(fresh["servable"], false);
    let stale = find_row(connection_rows, "id", "conn-codex-stale");
    assert!(stale["name"].is_null());
    assert!(stale["email"].is_null());
    assert_eq!(stale["auth_type"], "oauth");
    let stale_mirror = connections
        .connections
        .iter()
        .find(|row| row.id == "conn-codex-stale")
        .expect("stale connection mirror");
    assert_eq!(stale_mirror.name, "");
    assert_eq!(stale_mirror.auth_type, "oauth");
    assert!(stale_mirror.has_credential);
    let disabled = find_row(connection_rows, "id", "conn-groq-disabled");
    assert_eq!(disabled["is_active"], false);
    assert_eq!(disabled["last_error"], "synthetic connection failure");
    let needs_key = find_row(connection_rows, "id", "conn-groq-needs-key");
    assert_eq!(needs_key["has_credential"], false);
    let serialized = connections_payload.to_string();
    assert!(!serialized.contains("synthetic-access-fresh"));
    assert!(!serialized.contains("synthetic-key-disabled"));

    // GET /api/providers (providers list + matrix, with a stored probe)
    {
        let guard = fixture.db.connection();
        repos::upsert_provider_probe(
            &guard,
            &repos::ProviderProbeRow {
                provider: fixture.probe_provider.clone(),
                url: "http://127.0.0.1:9/synthetic-probe".to_string(),
                status: Some(401),
                reason: "needs_key".to_string(),
                body_excerpt: r#"{"error":"synthetic unauthorized"}"#.to_string(),
                probed_at: String::new(),
            },
        )
        .unwrap();
    }
    let (status, providers_payload) = get_json(&fixture.router, "/api/providers").await;
    assert_eq!(status, StatusCode::OK);
    assert_keys(&providers_payload, &["providers", "matrix"]);
    let provider_catalog: gpui::ProviderCatalog =
        serde_json::from_value(providers_payload.clone()).expect("GPUI ProviderCatalog");
    let matrix_rows = providers_payload["matrix"]
        .as_array()
        .expect("matrix array");
    let provider_rows = providers_payload["providers"]
        .as_array()
        .expect("providers array");
    assert!(!matrix_rows.is_empty());
    let entry_keys = [
        "id",
        "name",
        "auth_type",
        "format",
        "needs_key",
        "base_url",
        "models",
        "served",
        "reason",
        "can_add_key",
        "last_probe",
    ];
    for row in matrix_rows {
        assert_keys(row, &entry_keys);
    }
    for row in provider_rows {
        assert_keys(row, &entry_keys);
        assert_eq!(row["can_add_key"], true);
    }
    let target = find_row(matrix_rows, "id", &fixture.probe_provider);
    assert!(target["name"].is_string());
    assert!(target["format"].is_string());
    assert!(target["base_url"].is_string());
    assert!(target["models"].is_u64());
    assert_eq!(target["served"], false);
    assert_eq!(target["reason"], "needs_key");
    assert!(target["can_add_key"].is_boolean());
    let probe = &target["last_probe"];
    assert_keys(probe, &["url", "status", "reason", "body", "at"]);
    assert_eq!(probe["url"], "http://127.0.0.1:9/synthetic-probe");
    assert_eq!(probe["status"], 401);
    assert_eq!(probe["reason"], "needs_key");
    assert!(
        probe["body"]
            .as_str()
            .is_some_and(|body| body.contains("synthetic unauthorized"))
    );
    assert!(probe["at"].as_str().is_some_and(|at| !at.is_empty()));
    let target_mirror = provider_catalog
        .matrix
        .iter()
        .find(|entry| entry.id == fixture.probe_provider)
        .expect("matrix mirror target");
    assert_eq!(target_mirror.reason, "needs_key");
    assert!(target_mirror.models > 0);
    let probe_mirror = target_mirror.last_probe.as_ref().expect("probe mirror");
    assert_eq!(probe_mirror.status, Some(401));
    assert_eq!(probe_mirror.reason, "needs_key");
    assert!(!probe_mirror.url.is_empty());
    assert!(!probe_mirror.body.is_empty());
    assert!(!probe_mirror.at.is_empty());
}

#[tokio::test]
async fn catalog_quota_and_accounts_match_gpui_and_svelte() {
    let fixture = fixture();
    {
        let guard = fixture.db.connection();
        repos::replace_provider_catalog(
            &guard,
            "fixture-catalog",
            "conn-catalog-1",
            &[
                ("model-a".to_string(), Some(131_072)),
                ("model-b".to_string(), None),
            ],
        )
        .unwrap();
        guard
            .execute_batch(
                "UPDATE provider_catalog
                    SET fetched_at = datetime('now'), observed_unix = unixepoch('now'),
                        first_seen_unix = unixepoch('now'), misses = 0,
                        stale_at = NULL, admitted = 1
                  WHERE provider = 'fixture-catalog' AND model_id = 'model-a';
                 UPDATE provider_catalog
                    SET fetched_at = datetime('now'), observed_unix = unixepoch('now'),
                        first_seen_unix = unixepoch('now'), misses = 2,
                        stale_at = datetime('now'), admitted = 0
                  WHERE provider = 'fixture-catalog' AND model_id = 'model-b';",
            )
            .unwrap();
        repos::insert_quota_snapshot(
            &guard,
            &repos::QuotaSnapshotRow {
                provider: "fixture-provider".to_string(),
                connection_id: "conn-quota-1".to_string(),
                window_key: "rate_limit".to_string(),
                remaining_percentage: Some(73.5),
                is_exhausted: false,
                next_reset_at: Some("2030-01-01T00:00:00Z".to_string()),
                window_duration_ms: Some(3_600_000),
                raw_data: Some(r#"{"state":"available","detail":"synthetic detail"}"#.to_string()),
                created_at: String::new(),
            },
        )
        .unwrap();
        repos::insert_quota_snapshot(
            &guard,
            &repos::QuotaSnapshotRow {
                provider: "fixture-provider-old".to_string(),
                connection_id: "conn-quota-old".to_string(),
                window_key: "credits".to_string(),
                remaining_percentage: None,
                is_exhausted: true,
                next_reset_at: None,
                window_duration_ms: None,
                raw_data: Some(
                    r#"{"state":"exhausted","detail":"synthetic exhausted"}"#.to_string(),
                ),
                created_at: String::new(),
            },
        )
        .unwrap();
        guard
            .execute(
                "UPDATE quota_snapshots
                    SET created_at = datetime('now', '-2 days')
                  WHERE provider = 'fixture-provider-old'",
                [],
            )
            .unwrap();
    }

    // GET /api/providers/catalog
    let (status, catalog_payload) = get_json(&fixture.router, "/api/providers/catalog").await;
    assert_eq!(status, StatusCode::OK);
    assert_keys(&catalog_payload, &["providers"]);
    let catalog: gpui::CatalogResponse =
        serde_json::from_value(catalog_payload.clone()).expect("GPUI CatalogResponse");
    let provider_rows = catalog_payload["providers"]
        .as_array()
        .expect("catalog providers");
    assert_eq!(provider_rows.len(), 1);
    let provider_row = &provider_rows[0];
    assert_keys(provider_row, &["provider", "count", "fetched_at", "models"]);
    assert_eq!(provider_row["provider"], "fixture-catalog");
    assert_eq!(provider_row["count"], 2);
    assert!(provider_row["fetched_at"].is_string());
    let model_rows = provider_row["models"].as_array().expect("catalog models");
    let model_keys = [
        "id",
        "context_length",
        "connection_id",
        "support",
        "freshness",
        "source",
        "as_of",
        "last_seen",
        "stale_at",
        "misses",
        "admitted",
        "admission",
        "reason",
    ];
    for row in model_rows {
        assert_keys(row, &model_keys);
    }
    let model_a = find_row(model_rows, "id", "model-a");
    assert_eq!(model_a["context_length"], 131_072);
    assert_eq!(model_a["connection_id"], "conn-catalog-1");
    assert_eq!(model_a["support"], "supported");
    assert_eq!(model_a["freshness"], "fresh");
    assert!(model_a["source"].is_null());
    assert!(model_a["as_of"].is_string());
    assert!(model_a["last_seen"].is_u64());
    assert!(model_a["stale_at"].is_null());
    assert_eq!(model_a["misses"], 0);
    assert_eq!(model_a["admitted"], true);
    assert_eq!(model_a["admission"], "admitted_to_auto");
    assert!(model_a["reason"].is_null());
    let model_b = find_row(model_rows, "id", "model-b");
    assert!(model_b["context_length"].is_null());
    assert_eq!(model_b["connection_id"], "conn-catalog-1");
    assert_eq!(model_b["support"], "supported");
    assert_eq!(model_b["freshness"], "stale");
    assert!(model_b["source"].is_null());
    assert!(model_b["as_of"].is_string());
    assert!(model_b["last_seen"].is_u64());
    assert!(model_b["stale_at"].is_string());
    assert_eq!(model_b["misses"], 2);
    assert_eq!(model_b["admitted"], false);
    assert_eq!(model_b["admission"], "excluded_from_auto");
    assert_eq!(model_b["reason"], "two_consecutive_misses");
    let catalog_mirror_row = catalog
        .providers
        .iter()
        .find(|row| row.provider == "fixture-catalog")
        .expect("catalog mirror row");
    assert_eq!(catalog_mirror_row.count, 2);
    assert_eq!(catalog_mirror_row.models.len(), 2);
    assert_eq!(catalog_mirror_row.models[0].id, "model-a");
    assert_eq!(catalog_mirror_row.models[0].context_length, Some(131_072));
    assert_eq!(catalog_mirror_row.models[0].connection_id, "conn-catalog-1");
    assert_eq!(catalog_mirror_row.models[1].id, "model-b");
    assert_eq!(catalog_mirror_row.models[1].context_length, None);

    // GET /api/providers/quota
    let (status, quota_payload) = get_json(&fixture.router, "/api/providers/quota").await;
    assert_eq!(status, StatusCode::OK);
    assert_keys(&quota_payload, &["providers"]);
    let quota: gpui::QuotaResponse =
        serde_json::from_value(quota_payload.clone()).expect("GPUI QuotaResponse");
    let quota_rows = quota_payload["providers"]
        .as_array()
        .expect("quota providers");
    assert_eq!(quota_rows.len(), 2);
    let quota_keys = [
        "provider",
        "connection_id",
        "window",
        "state",
        "remaining_percentage",
        "exhausted",
        "resets_at",
        "detail",
        "measured_at",
        "stale",
    ];
    for row in quota_rows {
        assert_keys(row, &quota_keys);
    }
    let provider_quota = find_row(quota_rows, "provider", "fixture-provider");
    assert_eq!(provider_quota["connection_id"], "conn-quota-1");
    assert_eq!(provider_quota["window"], "rate_limit");
    assert_eq!(provider_quota["state"], "available");
    assert_eq!(provider_quota["remaining_percentage"], 73.5);
    assert_eq!(provider_quota["exhausted"], false);
    assert_eq!(provider_quota["resets_at"], "2030-01-01T00:00:00Z");
    assert!(
        provider_quota["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("synthetic detail"))
    );
    assert!(provider_quota["measured_at"].is_string());
    assert_eq!(provider_quota["stale"], false);
    let old_quota = find_row(quota_rows, "provider", "fixture-provider-old");
    assert_eq!(old_quota["connection_id"], "conn-quota-old");
    assert_eq!(old_quota["window"], "credits");
    assert_eq!(old_quota["state"], "exhausted");
    assert!(old_quota["remaining_percentage"].is_null());
    assert_eq!(old_quota["exhausted"], true);
    assert!(old_quota["resets_at"].is_null());
    assert!(old_quota["measured_at"].is_string());
    assert_eq!(old_quota["stale"], true);
    let quota_mirror = quota
        .providers
        .iter()
        .find(|row| row.provider == "fixture-provider")
        .expect("quota mirror row");
    assert_eq!(quota_mirror.window, "rate_limit");
    assert_eq!(quota_mirror.state, "available");
    assert_eq!(quota_mirror.remaining_percentage, Some(73.5));
    assert!(!quota_mirror.exhausted);
    assert!(!quota_mirror.stale);
    let old_mirror = quota
        .providers
        .iter()
        .find(|row| row.provider == "fixture-provider-old")
        .expect("old quota mirror row");
    assert_eq!(old_mirror.remaining_percentage, None);
    assert!(old_mirror.exhausted);
    assert!(old_mirror.stale);

    // GET /api/accounts/quota
    let (status, accounts_payload) = get_json(&fixture.router, "/api/accounts/quota").await;
    assert_eq!(status, StatusCode::OK);
    assert_keys(&accounts_payload, &["accounts", "connection_error"]);
    assert!(accounts_payload["connection_error"].is_null());
    let accounts: gpui::AccountQuotas =
        serde_json::from_value(accounts_payload.clone()).expect("GPUI AccountQuotas");
    assert_eq!(accounts.accounts.len(), 6);
    assert!(accounts.connection_error.is_none());
    let account_rows = accounts_payload["accounts"]
        .as_array()
        .expect("account rows");
    for row in account_rows {
        assert_keys(
            row,
            &[
                "connection_id",
                "provider",
                "is_active",
                "status",
                "reading",
            ],
        );
        if !row["reading"].is_null() {
            assert_keys(
                &row["reading"],
                &[
                    "weekly_remaining_pct",
                    "short_remaining_pct",
                    "weekly_reset_at",
                    "short_reset_at",
                    "checked_at",
                ],
            );
        }
    }
    let fresh = find_row(account_rows, "connection_id", "conn-codex-fresh");
    assert_eq!(fresh["provider"], "codex");
    assert_eq!(fresh["is_active"], true);
    assert_eq!(fresh["status"], "fresh");
    assert_eq!(fresh["reading"]["weekly_remaining_pct"], 42.5);
    assert_eq!(fresh["reading"]["short_remaining_pct"], 0.0);
    assert_eq!(fresh["reading"]["weekly_reset_at"], fixture.now + 500_000);
    assert_eq!(fresh["reading"]["short_reset_at"], fixture.now + 3_600);
    assert_eq!(fresh["reading"]["checked_at"], fixture.now);
    let stale = find_row(account_rows, "connection_id", "conn-codex-stale");
    assert_eq!(stale["status"], "stale");
    assert!(stale["reading"]["weekly_remaining_pct"].is_null());
    assert_eq!(stale["reading"]["short_remaining_pct"], 12.5);
    assert!(stale["reading"]["weekly_reset_at"].is_null());
    assert_eq!(stale["reading"]["short_reset_at"], fixture.now + 1_000);
    assert_eq!(stale["reading"]["checked_at"], fixture.now - 700);
    assert_eq!(
        find_row(account_rows, "connection_id", "conn-groq-needs-key")["status"],
        "needs_key"
    );
    assert!(find_row(account_rows, "connection_id", "conn-groq-needs-key")["reading"].is_null());
    assert_eq!(
        find_row(account_rows, "connection_id", "conn-groq-disabled")["status"],
        "disabled"
    );
    assert_eq!(
        find_row(account_rows, "connection_id", "conn-other-unsupported")["status"],
        "unsupported"
    );
    assert_eq!(
        find_row(account_rows, "connection_id", "conn-codex-unknown")["status"],
        "unknown"
    );
    let fresh_mirror = accounts
        .accounts
        .iter()
        .find(|row| row.connection_id == "conn-codex-fresh")
        .expect("fresh account mirror");
    assert_eq!(fresh_mirror.provider, "codex");
    assert_eq!(fresh_mirror.status, "fresh");
    let fresh_reading = fresh_mirror.reading.as_ref().expect("fresh reading");
    assert_eq!(fresh_reading.weekly_remaining_pct, Some(42.5));
    assert_eq!(fresh_reading.short_remaining_pct, Some(0.0));
    assert_eq!(fresh_reading.weekly_reset_at, Some(fixture.now + 500_000));
    assert_eq!(fresh_reading.short_reset_at, Some(fixture.now + 3_600));
    assert_eq!(fresh_reading.checked_at, fixture.now);
    let stale_mirror = accounts
        .accounts
        .iter()
        .find(|row| row.connection_id == "conn-codex-stale")
        .expect("stale account mirror");
    assert_eq!(stale_mirror.status, "stale");
    let stale_reading = stale_mirror.reading.as_ref().expect("stale reading");
    assert_eq!(stale_reading.weekly_remaining_pct, None);
    assert_eq!(stale_reading.short_remaining_pct, Some(12.5));
    assert_eq!(stale_reading.weekly_reset_at, None);
    assert_eq!(stale_reading.short_reset_at, Some(fixture.now + 1_000));
    assert_eq!(stale_reading.checked_at, fixture.now - 700);
}

#[tokio::test]
async fn usage_series_and_logs_match_gpui_and_svelte() {
    let fixture = fixture();
    {
        let guard = fixture.db.connection();
        guard
            .execute_batch(
                r#"
                INSERT INTO usage_history(
                    provider, model, success, latency_ms, tokens_input,
                    tokens_input_provenance, timestamp
                ) VALUES (
                    'synthetic-p', 'synthetic-m', 1, 120, 0,
                    'reported', datetime('now', '-1 hour')
                );
                INSERT INTO usage_history(provider, model, success, timestamp)
                VALUES ('synthetic-p', 'synthetic-m', 0, datetime('now', '-1 hour'));
                INSERT INTO call_logs(
                    id, timestamp, model, requested_model, provider, status,
                    duration, tokens_in, tokens_out, combo_name, error_summary
                ) VALUES
                    ('synthetic-call-1', datetime('now'), 'synthetic-model', 'synthetic-requested',
                     'synthetic-provider', 200, 123, 10, 5, 'synthetic-combo', NULL),
                    ('synthetic-call-2', datetime('now', '-1 minute'), NULL, 'synthetic-requested',
                     'synthetic-provider', 502, NULL, NULL, NULL, NULL, 'synthetic upstream failure');
                "#,
            )
            .unwrap();
    }

    // GET /api/usage/series?days=1&provider=...&model=...
    let uri = "/api/usage/series?days=1&provider=synthetic-p&model=synthetic-m";
    let (status, series_payload) = get_json(&fixture.router, uri).await;
    assert_eq!(status, StatusCode::OK);
    let series: gpui::UsageSeries =
        serde_json::from_value(series_payload.clone()).expect("GPUI UsageSeries");
    assert_keys(
        &series_payload,
        &[
            "from",
            "to",
            "as_of",
            "bucket",
            "points",
            "totals",
            "by_provider",
            "by_model",
        ],
    );
    assert_eq!(series_payload["bucket"], 3_600);
    assert!(series_payload["from"].is_i64());
    assert!(series_payload["to"].is_i64());
    assert!(series_payload["as_of"].is_i64());
    assert_eq!(series.bucket, 3_600);
    assert_eq!(series.points.len(), 24);
    assert_eq!(series.points.iter().map(|p| p.requests).sum::<u64>(), 2);
    for point in series_payload["points"].as_array().expect("points") {
        assert_keys(
            point,
            &[
                "start",
                "end",
                "requests",
                "successes",
                "failures",
                "input_tokens",
                "output_tokens",
                "cache_read_tokens",
            ],
        );
    }
    let point = &series_payload["points"][0];
    assert_eq!(
        point["end"].as_i64().unwrap() - point["start"].as_i64().unwrap(),
        3_600
    );
    assert_keys(
        &series_payload["totals"],
        &[
            "requests",
            "successes",
            "failures",
            "input_tokens",
            "output_tokens",
            "cache_read_tokens",
            "latency",
            "coverage",
        ],
    );
    assert_eq!(series.totals.requests, 2);
    assert_eq!(series.totals.successes, 1);
    assert_eq!(series.totals.failures, 1);
    assert_eq!(series.totals.input_tokens, Some(0));
    assert_eq!(series.totals.output_tokens, None);
    assert_eq!(series.totals.cache_read_tokens, None);
    assert_keys(
        &series_payload["totals"]["latency"],
        &["p50_ms", "p95_ms", "samples"],
    );
    assert_eq!(series.totals.latency.samples, 1);
    assert_eq!(series.totals.latency.p50_ms, Some(120));
    assert_eq!(series.totals.latency.p95_ms, Some(120));
    for field in ["input_tokens", "output_tokens", "cache_read_tokens"] {
        assert_keys(
            &series_payload["totals"]["coverage"][field],
            &["reported", "estimated", "historical", "unknown"],
        );
    }
    assert_eq!(series.totals.coverage.input_tokens.reported, 1);
    assert_eq!(series.totals.coverage.input_tokens.historical, 1);
    let breakdown_keys = [
        "provider",
        "model",
        "other",
        "requests",
        "successes",
        "failures",
        "input_tokens",
        "output_tokens",
        "cache_read_tokens",
    ];
    let by_provider = series_payload["by_provider"]
        .as_array()
        .expect("by_provider");
    let by_model = series_payload["by_model"].as_array().expect("by_model");
    assert_eq!(by_provider.len(), 1);
    assert_eq!(by_model.len(), 1);
    assert_keys(&by_provider[0], &breakdown_keys);
    assert_keys(&by_model[0], &breakdown_keys);
    assert_eq!(by_provider[0]["provider"], "synthetic-p");
    assert!(by_provider[0]["model"].is_null());
    assert_eq!(by_provider[0]["other"], false);
    assert_eq!(by_provider[0]["requests"], 2);
    assert_eq!(by_provider[0]["failures"], 1);
    assert_eq!(by_model[0]["provider"], "synthetic-p");
    assert_eq!(by_model[0]["model"], "synthetic-m");
    assert_eq!(by_model[0]["requests"], 2);
    assert_eq!(
        series.by_provider[0].provider.as_deref(),
        Some("synthetic-p")
    );
    assert_eq!(series.by_provider[0].model, None);
    assert_eq!(series.by_model[0].model.as_deref(), Some("synthetic-m"));

    let (bad_status, bad_payload) = get_json(&fixture.router, "/api/usage/series?days=2").await;
    assert_eq!(bad_status, StatusCode::BAD_REQUEST);
    assert_keys(&bad_payload, &["error"]);

    // GET /api/logs?limit=10
    let (status, logs_payload) = get_json(&fixture.router, "/api/logs?limit=10").await;
    assert_eq!(status, StatusCode::OK);
    assert_keys(&logs_payload, &["logs"]);
    assert!(logs_payload.get("error").is_none_or(Value::is_null));
    let logs: gpui::LogsResponse =
        serde_json::from_value(logs_payload.clone()).expect("GPUI LogsResponse");
    assert_eq!(logs.logs.len(), 2);
    let log_rows = logs_payload["logs"].as_array().expect("log rows");
    let log_keys = [
        "timestamp",
        "model",
        "requested_model",
        "provider",
        "status",
        "duration_ms",
        "tokens_input",
        "tokens_output",
        "combo_name",
        "error_summary",
    ];
    for row in log_rows {
        assert_keys(row, &log_keys);
        assert!(row["status"].is_i64());
    }
    let ok_row = log_rows
        .iter()
        .find(|row| row["status"] == 200)
        .expect("status 200 log row");
    assert!(ok_row["timestamp"].is_string());
    assert_eq!(ok_row["model"], "synthetic-model");
    assert_eq!(ok_row["requested_model"], "synthetic-requested");
    assert_eq!(ok_row["provider"], "synthetic-provider");
    assert_eq!(ok_row["duration_ms"], 123);
    assert_eq!(ok_row["tokens_input"], 10);
    assert_eq!(ok_row["tokens_output"], 5);
    assert_eq!(ok_row["combo_name"], "synthetic-combo");
    assert!(ok_row["error_summary"].is_null());
    let failed_row = log_rows
        .iter()
        .find(|row| row["status"] == 502)
        .expect("status 502 log row");
    assert!(failed_row["model"].is_null());
    assert_eq!(failed_row["error_summary"], "synthetic upstream failure");
    let ok_mirror = logs
        .logs
        .iter()
        .find(|row| row.status.as_deref() == Some("200"))
        .expect("log mirror row");
    assert_eq!(ok_mirror.model.as_deref(), Some("synthetic-model"));
    assert_eq!(ok_mirror.duration_ms, Some(123));
    assert_eq!(ok_mirror.tokens_input, Some(10));
    assert_eq!(ok_mirror.tokens_output, Some(5));
    assert_eq!(ok_mirror.combo_name.as_deref(), Some("synthetic-combo"));
    assert_eq!(ok_mirror.error_summary, None);
    let failed_mirror = logs
        .logs
        .iter()
        .find(|row| row.status.as_deref() == Some("502"))
        .expect("failed log mirror row");
    assert_eq!(failed_mirror.model, None);
    assert_eq!(
        failed_mirror.error_summary.as_deref(),
        Some("synthetic upstream failure")
    );
}

/// RED: a keyless-provider quota reading is stored under `anonymous`, but both
/// clients recognize an unscoped provider reading only when `connection_id`
/// is empty. `admin.rs` provider_quota serializes the storage sentinel as is.
#[tokio::test]
async fn anonymous_provider_quota_reading_is_unscoped_for_clients() {
    let fixture = fixture();
    {
        let guard = fixture.db.connection();
        repos::insert_quota_snapshot(
            &guard,
            &repos::QuotaSnapshotRow {
                provider: "fixture-keyless".to_string(),
                connection_id: ANONYMOUS_CONNECTION.to_string(),
                window_key: "rate_limit".to_string(),
                remaining_percentage: Some(100.0),
                is_exhausted: false,
                next_reset_at: None,
                window_duration_ms: None,
                raw_data: Some(r#"{"state":"available","detail":null}"#.to_string()),
                created_at: String::new(),
            },
        )
        .unwrap();
    }
    let (status, payload) = get_json(&fixture.router, "/api/providers/quota").await;
    assert_eq!(status, StatusCode::OK);
    let rows = payload["providers"].as_array().expect("quota providers");
    let row = find_row(rows, "provider", "fixture-keyless");
    assert_eq!(
        row["connection_id"].as_str(),
        Some(""),
        "keyless provider quota must be unscoped (empty connection_id) for Overview.svelte (!row.connection_id), ModelsLimits.svelte (linked/shared split) and GPUI auto.rs (row.connection_id.is_empty()); admin.rs provider_quota returns {ANONYMOUS_CONNECTION:?} (provider_sync.rs:30/1097)"
    );
}

/// RED: keyless provider catalogue rows also carry the `anonymous` sentinel.
/// Clients read any non-empty `connection_id` as a real connection id.
#[tokio::test]
async fn anonymous_keyless_catalog_model_is_unscoped_for_clients() {
    let fixture = fixture();
    {
        let guard = fixture.db.connection();
        repos::replace_provider_catalog(
            &guard,
            "fixture-keyless",
            ANONYMOUS_CONNECTION,
            &[("free-model".to_string(), Some(4_096))],
        )
        .unwrap();
        guard
            .execute(
                "UPDATE provider_catalog
                    SET observed_unix = unixepoch('now'), first_seen_unix = unixepoch('now'),
                        fetched_at = datetime('now'), admitted = 1
                  WHERE provider = 'fixture-keyless'",
                [],
            )
            .unwrap();
    }
    let (status, payload) = get_json(&fixture.router, "/api/providers/catalog").await;
    assert_eq!(status, StatusCode::OK);
    let providers = payload["providers"].as_array().expect("catalog providers");
    let provider = find_row(providers, "provider", "fixture-keyless");
    let models = provider["models"].as_array().expect("catalog models");
    let model = find_row(models, "id", "free-model");
    assert_eq!(
        model["connection_id"].as_str(),
        Some(""),
        "keyless provider catalogue models have no connection for the clients to open: ModelsLimits.svelte renders an ID/Open-connection button for truthy connection_id, GPUI models_limits.rs:2258/2332 treats non-empty as navigable; admin.rs provider_catalog returns {ANONYMOUS_CONNECTION:?} (provider_sync.rs:30/816/854/1097)"
    );
}
