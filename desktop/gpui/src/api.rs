//! Dead-code warnings are expected here: this module is the typed
//! mirror of the gateway's admin contract, not a call site list.
#![allow(dead_code)]

//! Typed client for the router's admin HTTP API.
//!
//! The native shell speaks exactly the same endpoints as the Svelte dashboard
//! (`desktop/ui/src/api.js`), so both frontends stay pinned to one gateway
//! contract. Every response type below mirrors the JSON the gateway actually
//! produces (`crates/heterion-router-gateway/src/admin.rs`).

use std::fmt;
use std::sync::LazyLock;
use std::time::Duration;

use gpui::Global;
use serde::Deserialize;
use serde::Serialize;
use serde::de::DeserializeOwned;

/// Shared HTTP client. One pool for the whole process: the dashboard fires
/// several requests in parallel when it opens.
static HTTP: LazyLock<reqwest::blocking::Client> = LazyLock::new(|| {
    reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()
        .unwrap_or_default()
});

#[cfg(test)]
#[test]
#[ignore = "uses a real 21-second delay to exceed the ordinary client timeout"]
fn full_sync_accepts_slow_gateway() {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let client = ApiClient::new(format!("http://{}", listener.local_addr().unwrap()), "");
    let server = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let mut buf = [0; 1024];
        assert!(socket.read(&mut buf).unwrap() > 0);
        std::thread::sleep(Duration::from_secs(21));
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
            .unwrap();
    });
    client
        .post_empty::<serde_json::Value>("/api/providers/sync")
        .unwrap();
    server.join().unwrap();
}

/// A failed API call.
#[derive(Debug, Clone)]
pub struct ApiError {
    /// HTTP status code, or `0` when the request never reached the gateway.
    pub status: u16,
    /// Human-readable detail — the gateway's `error` field when it sent one.
    pub message: String,
}

impl ApiError {
    /// A failure that never reached the gateway (connection refused, timeout).
    pub fn transport(message: impl Into<String>) -> Self {
        Self {
            status: 0,
            message: message.into(),
        }
    }
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.status == 0 {
            write!(f, "{}", self.message)
        } else {
            write!(f, "HTTP {}: {}", self.status, self.message)
        }
    }
}

impl std::error::Error for ApiError {}

/// A client bound to one gateway base URL and one operator key.
#[derive(Clone, Debug)]
pub struct ApiClient {
    base: String,
    key: String,
}

impl ApiClient {
    /// Build a client. The base URL keeps its scheme; a trailing slash is
    /// dropped so paths can be appended directly.
    pub fn new(base: impl Into<String>, key: impl Into<String>) -> Self {
        Self {
            base: base.into().trim_end_matches('/').to_string(),
            key: key.into(),
        }
    }

    /// The gateway base URL this client talks to.
    pub fn base(&self) -> &str {
        &self.base
    }

    /// `GET {path}` decoded into `T`.
    pub fn get_json<T: DeserializeOwned>(&self, path: &str) -> Result<T, ApiError> {
        self.request(reqwest::Method::GET, path, None)
    }

    /// `POST {path}` with a JSON body, decoded into `T`.
    pub fn post_json<T: DeserializeOwned, B: Serialize>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<T, ApiError> {
        let body = serde_json::to_value(body).map_err(|error| ApiError {
            status: 0,
            message: format!("could not encode the request: {error}"),
        })?;
        self.request(reqwest::Method::POST, path, Some(body))
    }

    /// `PATCH {path}` with a JSON body, decoded into `T`.
    pub fn patch_json<T: DeserializeOwned, B: Serialize>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<T, ApiError> {
        let body = serde_json::to_value(body).map_err(|error| ApiError {
            status: 0,
            message: format!("could not encode the request: {error}"),
        })?;
        self.request(reqwest::Method::PATCH, path, Some(body))
    }

    /// `POST {path}` without a body, decoded into `T`.
    pub fn post_empty<T: DeserializeOwned>(&self, path: &str) -> Result<T, ApiError> {
        self.request(reqwest::Method::POST, path, None)
    }

    fn request<T: DeserializeOwned>(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<serde_json::Value>,
    ) -> Result<T, ApiError> {
        let url = format!("{}{}", self.base, path);
        let mut request = HTTP
            .request(method, &url)
            .bearer_auth(self.key.clone())
            .header(reqwest::header::ACCEPT, "application/json");

        // Full sync waits for several batches of upstream requests.
        if path == "/api/providers/sync" {
            request = request.timeout(Duration::from_secs(300));
        }
        if let Some(body) = body {
            request = request.json(&body);
        }

        let response = request.send().map_err(|error| {
            if error.is_timeout() {
                ApiError::transport("timeout")
            } else {
                ApiError::transport(error.to_string())
            }
        })?;
        let status = response.status().as_u16();
        let text = response
            .text()
            .map_err(|error| ApiError::transport(error.to_string()))?;

        if !(200..300).contains(&status) {
            return Err(ApiError {
                status,
                message: error_message(&text).unwrap_or_else(|| {
                    if text.trim().is_empty() {
                        format!("HTTP {status}")
                    } else {
                        text.chars().take(240).collect()
                    }
                }),
            });
        }

        serde_json::from_str::<T>(&text).map_err(|error| ApiError {
            status,
            message: format!("unexpected response: {error}"),
        })
    }
}

/// Pull the gateway's `error` field out of a failed response body.
fn error_message(body: &str) -> Option<String> {
    let value = serde_json::from_str::<serde_json::Value>(body).ok()?;
    value
        .get("error")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
        .filter(|message| !message.trim().is_empty())
}

/// The process-wide session: which gateway we talk to and which operator key
/// we present.
///
/// Views read the client from this global instead of caching it, so a key
/// change (or a sign-out) takes effect on the very next request.
pub struct Session {
    /// This shell starts its own child instead of attaching to a service.
    pub bundled: bool,
    base: String,
    key: Option<String>,
}

impl Session {
    /// A session pointing at `base` with no key yet.
    pub fn new(base: impl Into<String>) -> Self {
        Self {
            base: base.into().trim_end_matches('/').to_string(),
            bundled: false,
            key: None,
        }
    }

    /// The gateway base URL.
    pub fn base(&self) -> &str {
        &self.base
    }

    /// The operator key, when the operator has signed in.
    pub fn key(&self) -> Option<&str> {
        self.key.as_deref()
    }

    /// `true` when a key is present.
    pub fn is_authenticated(&self) -> bool {
        self.key.is_some()
    }

    /// Remember an operator key.
    pub fn sign_in(&mut self, key: impl Into<String>) {
        let key = key.into().trim().to_string();
        if !key.is_empty() {
            self.key = Some(key);
        }
    }

    /// Forget the operator key.
    pub fn sign_out(&mut self) {
        self.key = None;
    }

    /// A client for the current session, or `None` when nobody signed in.
    pub fn client(&self) -> Option<ApiClient> {
        self.key
            .as_ref()
            .map(|key| ApiClient::new(self.base.clone(), key.clone()))
    }
}

impl Global for Session {}

/// The client of the current session, or `None` when nobody signed in.
///
/// Views read the client through this helper instead of caching one: a key
/// change or a sign-out then takes effect on the very next request.
pub fn session_client<T>(cx: &mut gpui::Context<'_, T>) -> Option<ApiClient> {
    app_mut(cx).global::<Session>().client()
}

/// The `&mut App` behind a view context.
///
/// `Context` implements `BorrowMut<App>`, but `&mut Context` also implements
/// `BorrowMut<Context>`, so the plain `borrow_mut()` call is ambiguous — this
/// names the impl explicitly.
pub fn app_mut<'a, T>(cx: &'a mut gpui::Context<'_, T>) -> &'a mut gpui::App {
    <gpui::Context<'_, T> as std::borrow::BorrowMut<gpui::App>>::borrow_mut(cx)
}

/// Run a blocking request on a worker thread and deliver its outcome to the
/// view on the UI thread.
///
/// The gateway is a local process, so the request is cheap; doing it inline
/// would stall the frame, and gpui's foreground executor has no HTTP client of
/// its own worth using here.
pub fn spawn_request<T, V, F>(
    cx: &mut gpui::Context<V>,
    work: F,
    done: impl FnOnce(Result<T, ApiError>, &mut V, &mut gpui::Context<V>) + 'static,
) where
    T: Send + 'static,
    V: 'static,
    F: FnOnce() -> Result<T, ApiError> + Send + 'static,
{
    let (tx, rx) = async_channel::bounded(1);
    std::thread::spawn(move || {
        let _ = tx.send_blocking(work());
    });

    cx.spawn(async move |this, cx| {
        if let Ok(result) = rx.recv().await {
            let _ = this.update(cx, |view, cx| done(result, view, cx));
        }
    })
    .detach();
}

/// `GET /healthz` — gateway identity, no authentication required.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct Health {
    /// `ok` when the gateway is serving.
    pub status: String,
    /// Backend name the gateway runs.
    #[serde(default)]
    pub backend: String,
}

/// `GET /api/overview` — gateway identity, live backends and row counts.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct Overview {
    /// Always `ok` when the request was authorized.
    pub status: String,
    /// Backend name the gateway runs.
    pub backend: String,
    /// Every backend the gateway knows about.
    #[serde(default)]
    pub backends: Vec<String>,
    /// Row counts of the dashboard entities.
    pub counts: OverviewCounts,
}

/// Row counts shown on the overview cards.
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct OverviewCounts {
    /// Active combos.
    #[serde(default)]
    pub combos: usize,
    /// Active provider connections.
    #[serde(default)]
    pub connections_active: usize,
    /// All provider connections.
    #[serde(default)]
    pub connections_total: usize,
    /// Active API keys.
    #[serde(default)]
    pub api_keys: usize,
}

/// `GET /api/combos` — every combo with each entry's dispatch verdict.
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct CombosResponse {
    /// The combos, in sort order.
    #[serde(default)]
    pub combos: Vec<Combo>,
}

/// One combo.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct Combo {
    /// Stable combo id.
    pub id: String,
    /// Display name.
    pub name: String,
    /// `priority` or `auto`.
    #[serde(default)]
    pub strategy: String,
    /// Ordering weight.
    #[serde(default)]
    pub sort_order: i64,
    /// Hidden combos are not offered to clients.
    #[serde(default)]
    pub is_hidden: bool,
    /// Whether the combo is active.
    #[serde(default)]
    pub active: bool,
    /// How many entries the gateway can actually dispatch to.
    #[serde(default)]
    pub servable_entries: usize,
    /// How many entries the combo has in total.
    #[serde(default)]
    pub total_entries: usize,
    /// The entries themselves.
    #[serde(default)]
    pub entries: Vec<ComboEntry>,
}

/// One model entry of a combo.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct ComboEntry {
    /// Entry id.
    #[serde(default)]
    pub id: String,
    /// Provider id the entry dispatches to.
    pub provider: String,
    /// Bare model id.
    pub model: String,
    /// Routing weight.
    #[serde(default)]
    pub weight: i64,
    /// Backend the router would use, when it found one.
    #[serde(default)]
    pub backend: Option<String>,
    /// Whether the gateway can serve this entry at all.
    #[serde(default)]
    pub servable: bool,
}

/// `GET /api/connections` — providers and their connections, secrets masked.
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct ConnectionsResponse {
    /// The connections.
    #[serde(default)]
    pub connections: Vec<Connection>,
    /// Set when the connections could not be read at all.
    #[serde(default)]
    pub connection_error: Option<String>,
}

/// Read a value the gateway may send as `null` as its default.
///
/// The gateway serializes nullable database columns as they are, so a `NULL`
/// column arrives as `null` and not as an empty string — `provider_connections`
/// has nullable `name` and `auth_type`, `api_keys` a nullable `key_prefix`.
/// `#[serde(default)]` only covers a *missing* field, so without this helper a
/// single null column fails the whole response. The web dashboard guards the
/// same fields with `?? "—"`; the desktop client turns them into the default
/// and lets the view render its own placeholder.
fn null_to_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

/// Read an upstream status the gateway sends as a number, but that may also
/// arrive as a string.
///
/// The `call_logs.status` column is an integer, so the real answer is a
/// number. A decoder that only accepts a string would fail on the very
/// response it documents — and the view would have to keep a private copy of
/// the row type to work around it.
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

/// One provider connection.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct Connection {
    /// Stable connection id.
    pub id: String,
    /// Provider id.
    pub provider: String,
    /// Display name.
    #[serde(default, deserialize_with = "null_to_default")]
    pub name: String,
    /// How the credential is obtained (`api_key`, `none`, …).
    #[serde(default, deserialize_with = "null_to_default")]
    pub auth_type: String,
    /// Whether the connection is active.
    #[serde(default)]
    pub is_active: bool,
    /// Dispatch priority.
    #[serde(default)]
    pub priority: i64,
    /// Credential expiry, when it has one.
    #[serde(default)]
    pub expires_at: Option<String>,
    /// Result of the last credential test.
    #[serde(default)]
    pub test_status: Option<String>,
    /// Last error the gateway recorded for this connection.
    #[serde(default)]
    pub last_error: Option<String>,
    /// Whether a credential is stored — never the credential itself.
    #[serde(default)]
    pub has_credential: bool,
    /// Whether the gateway knows this provider.
    #[serde(default)]
    pub servable: bool,
}

/// `GET /api/connections/oauth/providers` — provider ids that support OAuth.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct OAuthProviders {
    /// Registry provider ids with an OAuth login flow.
    #[serde(default, deserialize_with = "null_to_default")]
    pub providers: Vec<String>,
}

/// `GET /api/keys` — every API key, secrets masked to their prefix.
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct KeysResponse {
    /// The keys.
    #[serde(default)]
    pub keys: Vec<ApiKey>,
    /// Set when the keys could not be read at all.
    #[serde(default)]
    pub error: Option<String>,
}

/// One API key row. Carries metadata only — never the secret.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct ApiKey {
    /// Stable key id.
    pub id: String,
    /// Display name.
    #[serde(default)]
    pub name: String,
    /// Display prefix of the key.
    #[serde(default, deserialize_with = "null_to_default")]
    pub prefix: String,
    /// Whether the stored key is encrypted at rest.
    #[serde(default)]
    pub encrypted: bool,
    /// Creation timestamp.
    #[serde(default)]
    pub created_at: Option<String>,
    /// Revocation timestamp.
    #[serde(default)]
    pub revoked_at: Option<String>,
    /// Expiry timestamp.
    #[serde(default)]
    pub expires_at: Option<String>,
    /// Last use timestamp.
    #[serde(default)]
    pub last_used_at: Option<String>,
    /// Whether the key may still authenticate.
    #[serde(default)]
    pub is_active: bool,
    /// Convenience mirror of `revoked_at`.
    #[serde(default)]
    pub revoked: bool,
}

/// `POST /api/keys` — the one and only response that carries a secret.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct CreatedKey {
    /// `ok`.
    pub status: String,
    /// Id of the new key.
    pub id: String,
    /// Name of the new key.
    #[serde(default)]
    pub name: String,
    /// The secret — shown once, never stored by the gateway.
    pub key: String,
    /// Display prefix of the secret.
    #[serde(default)]
    pub prefix: String,
    /// Warning the gateway attaches to the response.
    #[serde(default)]
    pub warning: String,
}

/// `GET /api/usage` — totals, latency percentiles and the top buckets.
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct Usage {
    /// Size of the reporting window in days.
    #[serde(default)]
    pub window_days: i64,
    /// Total requests.
    #[serde(default)]
    pub requests: i64,
    /// Successful requests.
    #[serde(default)]
    pub successes: i64,
    /// Input tokens.
    #[serde(default)]
    pub tokens_input: i64,
    /// Output tokens.
    #[serde(default)]
    pub tokens_output: i64,
    /// Tokens served from the prompt cache.
    #[serde(default)]
    pub tokens_cache_read: i64,
    /// Latency percentiles.
    #[serde(default)]
    pub latency: Latency,
    /// Buckets per provider.
    #[serde(default)]
    pub by_provider: Vec<UsageBucket>,
    /// Buckets per model.
    #[serde(default)]
    pub by_model: Vec<UsageBucket>,
}

/// Latency percentiles of the reporting window.
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct Latency {
    /// Median latency in milliseconds.
    #[serde(default)]
    pub p50_ms: Option<f64>,
    /// 95th percentile latency in milliseconds.
    #[serde(default)]
    pub p95_ms: Option<f64>,
    /// 99th percentile latency in milliseconds.
    #[serde(default)]
    pub p99_ms: Option<f64>,
}

/// One usage bucket — a provider or a model.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct UsageBucket {
    /// Provider id or model id.
    #[serde(default, deserialize_with = "null_to_default")]
    pub key: String,
    /// Requests in this bucket.
    #[serde(default)]
    pub requests: i64,
    /// Input tokens in this bucket.
    #[serde(default)]
    pub tokens_input: i64,
    /// Output tokens in this bucket.
    #[serde(default)]
    pub tokens_output: i64,
}

/// UTC Unix seconds; from inclusive, to exclusive. Bucket size is in seconds.
#[derive(Debug, Clone, Default, Deserialize)]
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

#[derive(Debug, Clone, Default, Deserialize)]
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

#[derive(Debug, Clone, Default, Deserialize)]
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

#[derive(Debug, Clone, Default, Deserialize)]
pub struct UsageSeriesLatency {
    pub p50_ms: Option<u64>,
    pub p95_ms: Option<u64>,
    pub samples: u64,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct UsageSeriesCoverage {
    pub input_tokens: UsageFieldCoverage,
    pub output_tokens: UsageFieldCoverage,
    pub cache_read_tokens: UsageFieldCoverage,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct UsageFieldCoverage {
    pub reported: u64,
    pub estimated: u64,
    pub historical: u64,
    pub unknown: u64,
}

#[derive(Debug, Clone, Default, Deserialize)]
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

pub fn usage_series_path(days: u32, provider: Option<&str>, model: Option<&str>) -> String {
    let mut path = format!("/api/usage/series?days={days}");
    for (name, value) in [("provider", provider), ("model", model)] {
        if let Some(value) = value {
            use std::fmt::Write as _;
            path.push('&');
            path.push_str(name);
            path.push('=');
            for b in value.bytes() {
                if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
                    path.push(char::from(b));
                } else {
                    let _ = write!(path, "%{b:02X}");
                }
            }
        }
    }
    path
}

/// `GET /api/logs` — recent calls, newest first.
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct LogsResponse {
    /// The call log rows.
    #[serde(default)]
    pub logs: Vec<CallLog>,
    /// The failure the gateway reports in the payload itself: a read error
    /// comes back with `200` and an empty list plus this field.
    #[serde(default)]
    pub error: Option<String>,
}

/// One call log row.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct CallLog {
    /// Timestamp of the call.
    #[serde(default)]
    pub timestamp: Option<String>,
    /// Model the gateway served.
    #[serde(default)]
    pub model: Option<String>,
    /// Model the client asked for.
    #[serde(default)]
    pub requested_model: Option<String>,
    /// Provider that served the call.
    #[serde(default)]
    pub provider: Option<String>,
    /// Upstream status.
    ///
    /// The gateway sends the HTTP status of the call as a **number** (the
    /// column is an integer), so the decoder accepts a number as well as a
    /// string: a contract type that only took a string would fail to decode
    /// the real answer.
    #[serde(default, deserialize_with = "status_text")]
    pub status: Option<String>,
    /// Duration in milliseconds.
    #[serde(default)]
    pub duration_ms: Option<i64>,
    /// Input tokens.
    #[serde(default)]
    pub tokens_input: Option<i64>,
    /// Output tokens.
    #[serde(default)]
    pub tokens_output: Option<i64>,
    /// Combo the call was routed through.
    #[serde(default)]
    pub combo_name: Option<String>,
    /// Error summary, when the call failed.
    #[serde(default)]
    pub error_summary: Option<String>,
}

/// `GET /api/logs/app` — recent application log lines.
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct AppLogsResponse {
    /// Log lines, oldest first.
    #[serde(default)]
    pub lines: Vec<String>,
}

/// `GET /api/routing/plan?model=auto` — the ladder of the `auto` combo.
///
/// The plan is what the router would try next, in order, and why a model of
/// the registry is *not* in it.
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct RoutingPlan {
    /// The model the plan belongs to.
    #[serde(default)]
    pub model: String,
    /// Whether the plan was built for a request with tools.
    #[serde(default)]
    pub tools: bool,
    /// Whether the plan was built for a request with an image.
    #[serde(default)]
    pub images: bool,
    /// The candidates, best first.
    #[serde(default)]
    pub candidates: Vec<PlanCandidate>,
}

/// One candidate of the `auto` plan.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct PlanCandidate {
    /// Provider id the candidate dispatches to.
    pub provider: String,
    /// Bare model id.
    pub model: String,
    /// The priority the registry gives the model.
    #[serde(default)]
    pub base_priority: f64,
    /// The quality score the router keeps for the model.
    #[serde(default)]
    pub quality_score: f64,
    /// How available the model is, `0.0`–`1.0`.
    #[serde(default)]
    pub availability: f64,
    /// The soft cooldown factor.
    #[serde(default)]
    pub soft_cooldown: f64,
    /// The score the router sorts by — the current priority.
    #[serde(default)]
    pub effective: f64,
    /// Why the candidate is not selectable (`no_backend`, `cooldown`, …).
    ///
    /// Empty when the candidate is selectable.
    #[serde(default)]
    pub excluded: String,
}

/// `GET /api/providers/quota` — how much of each platform's budget is left.
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct QuotaResponse {
    /// One row per connection that has a reading.
    #[serde(default)]
    pub providers: Vec<QuotaReading>,
}

/// One quota reading of one connection.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct QuotaReading {
    /// Provider id.
    pub provider: String,
    /// Connection the reading was taken with.
    #[serde(default)]
    pub connection_id: String,
    /// The window the reading describes (`credits`, `rate_limit`, `daily`, …).
    #[serde(default)]
    pub window: String,
    /// The state the reading was taken in: `available`, `exhausted`,
    /// `credits_required`, `needs_key` or `unknown`.
    #[serde(default)]
    pub state: String,
    /// How much of the window is left, in percent, when the platform says.
    #[serde(default)]
    pub remaining_percentage: Option<f64>,
    /// Whether the platform refused for want of budget.
    #[serde(default)]
    pub exhausted: bool,
    /// When the window resets, when the platform says.
    #[serde(default)]
    pub resets_at: Option<String>,
    /// The platform's own words, when it refused.
    #[serde(default)]
    pub detail: Option<String>,
    /// When the reading was taken.
    #[serde(default)]
    pub measured_at: Option<String>,
    /// A reading older than a day is history, not a measurement.
    #[serde(default)]
    pub stale: bool,
}

/// `GET /api/accounts/quota` — per-account quota readings and reset windows.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct AccountQuotas {
    /// One row per account connection.
    #[serde(default, deserialize_with = "null_to_default")]
    pub accounts: Vec<AccountQuota>,
    /// Set when the accounts could not be read at all.
    #[serde(default)]
    pub connection_error: Option<String>,
}

/// One account connection and its latest quota reading.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct AccountQuota {
    /// Stable connection id.
    #[serde(default, deserialize_with = "null_to_default")]
    pub connection_id: String,
    /// Provider id.
    #[serde(default, deserialize_with = "null_to_default")]
    pub provider: String,
    /// Whether the connection is active.
    #[serde(default)]
    pub is_active: bool,
    /// Quota state reported for the account.
    #[serde(default, deserialize_with = "null_to_default")]
    pub status: String,
    /// The latest reading, when one was measured.
    #[serde(default)]
    pub reading: Option<QuotaReadingAccount>,
}

/// The quota snapshot of one account: weekly and short (5-hour) windows.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct QuotaReadingAccount {
    /// Remaining share of the weekly window, in percent.
    #[serde(default)]
    pub weekly_remaining_pct: Option<f64>,
    /// Remaining share of the short window, in percent.
    #[serde(default)]
    pub short_remaining_pct: Option<f64>,
    /// Unix timestamp when the weekly window resets.
    #[serde(default)]
    pub weekly_reset_at: Option<u64>,
    /// Unix timestamp when the short window resets.
    #[serde(default)]
    pub short_reset_at: Option<u64>,
    /// Unix timestamp when the reading was checked.
    #[serde(default)]
    pub checked_at: u64,
}

/// `GET /api/providers/catalog` — the models the platforms serve today.
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct CatalogResponse {
    /// One entry per platform that published a catalogue.
    #[serde(default)]
    pub providers: Vec<CatalogProvider>,
}

/// The catalogue of one platform.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct CatalogProvider {
    /// Provider id.
    pub provider: String,
    /// How many models the platform lists.
    #[serde(default)]
    pub count: usize,
    /// When the catalogue was fetched.
    #[serde(default)]
    pub fetched_at: Option<String>,
    /// The models themselves.
    #[serde(default)]
    pub models: Vec<CatalogModel>,
}

/// One model of a platform's catalogue.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct CatalogModel {
    /// The model id, as the platform writes it.
    pub id: String,
    /// The context window, when the platform publishes one.
    #[serde(default)]
    pub context_length: Option<i64>,
    /// The connection the catalogue was fetched with.
    #[serde(default)]
    pub connection_id: String,
    /// When this model was last recorded (per-model time, not the provider's).
    #[serde(default)]
    pub as_of: Option<String>,
    /// Gateway freshness: `fresh`, `stale` or `unknown`.
    #[serde(default)]
    pub freshness: String,
    /// When the gateway marked this model stale.
    #[serde(default)]
    pub stale_at: Option<String>,
    /// Optional explicit stale flag carried by some payloads.
    #[serde(default)]
    pub stale: Option<bool>,
}

/// Body of `POST /api/keys`.
#[derive(Debug, Clone, Serialize)]
pub struct CreateKeyBody {
    /// Name of the new key.
    pub name: String,
}

/// Body of `PATCH /api/combos/{id}` — every field is optional.
#[derive(Debug, Clone, Default, Serialize)]
pub struct UpdateComboBody {
    /// New display name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// New ordering weight.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sort_order: Option<i64>,
    /// Whether the combo is hidden from clients.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_hidden: Option<bool>,
    /// Whether the combo is active.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_active: Option<bool>,
    /// `priority` or `auto`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strategy: Option<String>,
    /// The full entry list — sent when the entries change.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub models: Option<Vec<ComboModelSpec>>,
}

/// One entry of a combo rewrite.
#[derive(Debug, Clone, Default, Serialize)]
pub struct ComboModelSpec {
    /// Entry id — the dashboard round-trips it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Provider id.
    pub provider: String,
    /// Bare model id.
    pub model: String,
    /// Routing weight; the gateway defaults it to 50.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub weight: Option<i64>,
}

/// Body of `PATCH /api/connections/{id}` — every field is optional.
#[derive(Debug, Clone, Default, Serialize)]
pub struct UpdateConnectionBody {
    /// New display name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Whether the connection is active.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_active: Option<bool>,
    /// New dispatch priority.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub priority: Option<i64>,
}

/// `POST /api/keys/{id}/revoke` and `.../restore` — the same response shape.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct KeyStateResponse {
    /// `ok`.
    pub status: String,
    /// The key id.
    pub id: String,
    /// Whether the key is revoked now.
    #[serde(default)]
    pub revoked: bool,
    /// Revocation timestamp.
    #[serde(default)]
    pub revoked_at: Option<String>,
}

/// `POST /api/restart` — restarts the supervised gateway.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct RestartResponse {
    /// `restarting`.
    pub status: String,
    /// The launchd label that was restarted.
    #[serde(default)]
    pub label: String,
}

/// One provider the gateway can serve — an entry of the catalogue the
/// operator picks from when adding a key.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct ProviderInfo {
    /// Provider id, as the registry knows it.
    pub id: String,
    /// Human-readable name.
    #[serde(default, deserialize_with = "null_to_default")]
    pub name: String,
    /// How the credential is obtained (`apikey`, `none`, `oauth`, …).
    #[serde(default, deserialize_with = "null_to_default")]
    pub auth_type: String,
    /// Wire format the provider speaks (`openai`, `claude`, `gemini`, …).
    #[serde(default, deserialize_with = "null_to_default")]
    pub format: String,
    /// Whether the provider needs a credential from the operator.
    #[serde(default)]
    pub needs_key: bool,
    /// Base URL the gateway calls.
    #[serde(default)]
    pub base_url: String,
}

/// `GET /api/providers` — the catalogue of providers a key can be added for.
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct ProviderCatalog {
    /// The providers.
    #[serde(default)]
    pub providers: Vec<ProviderInfo>,
    /// The whole registry with the *measured* reason for each provider
    /// (ADR-032) — the platform's own answer, not the registry's claim.
    #[serde(default)]
    pub matrix: Vec<MatrixEntry>,
}

/// One row of the provider matrix.
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct MatrixEntry {
    /// Provider id, as the registry knows it.
    pub id: String,
    /// Human-readable name.
    #[serde(default, deserialize_with = "null_to_default")]
    pub name: String,
    /// Wire format the provider speaks.
    #[serde(default, deserialize_with = "null_to_default")]
    pub format: String,
    /// How many models the registry lists for it.
    #[serde(default)]
    pub models: usize,
    /// Whether the gateway serves it right now.
    #[serde(default)]
    pub served: bool,
    /// The measured reason: `served`, `needs_key`, `credits_required`,
    /// `not_served`, `no_connection_row`, `no_web_adapter`,
    /// `unsupported_format`, `not_a_chat_api`, `dead_endpoint`, `unknown`.
    #[serde(default)]
    pub reason: String,
    /// The last probe of this provider (possibly marked `stale`), if ever probed.
    #[serde(default)]
    pub last_probe: Option<ProbeInfo>,
    /// Live account connections and last successful call for this provider.
    #[serde(default)]
    pub accounts: AccountSummary,
}

/// Live account summary shown separately from the catalog probe (T24).
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct AccountSummary {
    /// Number of active connections for the provider.
    #[serde(default)]
    pub active: i64,
    /// Total connection rows for the provider.
    #[serde(default)]
    pub total: i64,
    /// Timestamp of the last 2xx call in `call_logs`, if any.
    #[serde(default)]
    pub last_success_at: Option<String>,
}

/// The last probe of one provider.
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct ProbeInfo {
    /// The URL that was called.
    #[serde(default)]
    pub url: String,
    /// The HTTP status the platform answered with.
    #[serde(default)]
    pub status: Option<u16>,
    /// The reason that status was classified into.
    #[serde(default)]
    pub reason: String,
    /// A short excerpt of the answer.
    #[serde(default)]
    pub body: String,
    /// When the probe ran.
    #[serde(default)]
    pub at: String,
    /// Whether this probe is older than 24h and ignored by the status reason.
    #[serde(default)]
    pub stale: bool,
    /// Expiry timestamp of the probe verdict, if known.
    #[serde(default)]
    pub stale_at: Option<String>,
}

/// Body of `POST /api/connections` — add a provider key.
#[derive(Debug, Clone, Default, Serialize)]
pub struct CreateConnectionBody {
    /// Provider id, taken from the catalogue.
    pub provider: String,
    /// Display name of the connection.
    pub name: String,
    /// The credential; omitted when the provider needs none.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub api_key: String,
    /// Dispatch priority; the gateway's default applies when omitted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub priority: Option<i64>,
    /// Whether the connection starts active.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_active: Option<bool>,
}

/// `POST /api/connections` — the connection that was created.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct CreateConnectionResponse {
    /// `ok`.
    #[serde(default)]
    pub status: String,
    /// The new connection id.
    #[serde(default)]
    pub id: String,
    /// The provider it belongs to.
    #[serde(default)]
    pub provider: String,
    /// `true` when the gateway must be restarted for the connection to serve
    /// requests: the backends are built at startup.
    #[serde(default)]
    pub restart_required: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_message_prefers_the_gateway_error_field() {
        assert_eq!(
            error_message(r#"{"error":"name must not be empty"}"#).as_deref(),
            Some("name must not be empty")
        );
        assert_eq!(error_message("not json"), None);
        assert_eq!(error_message(r#"{"error":""}"#), None);
    }

    #[test]
    fn overview_deserializes_the_gateway_payload() {
        let payload = r#"{
            "status": "ok",
            "backend": "sqlite",
            "backends": ["sqlite", "postgres"],
            "counts": {
                "combos": 2,
                "connections_active": 1,
                "connections_total": 3,
                "api_keys": 4
            }
        }"#;
        let overview: Overview = serde_json::from_str(payload).expect("overview");
        assert_eq!(overview.counts.combos, 2);
        assert_eq!(overview.counts.connections_total, 3);
        assert_eq!(overview.backends.len(), 2);
    }

    #[test]
    fn nullable_log_fields_stay_optional() {
        let payload = r#"{
            "timestamp": "2026-10-28 12:00:00",
            "model": null,
            "duration_ms": null,
            "tokens_input": 12
        }"#;
        let row: CallLog = serde_json::from_str(payload).expect("log row");
        assert!(row.model.is_none());
        assert!(row.duration_ms.is_none());
        assert_eq!(row.tokens_input, Some(12));
    }

    #[test]
    fn empty_responses_do_not_fail_to_parse() {
        let combos: CombosResponse = serde_json::from_str(r#"{"combos":[]}"#).expect("combos");
        assert!(combos.combos.is_empty());
        let logs: LogsResponse = serde_json::from_str(r#"{"logs":[]}"#).expect("logs");
        assert!(logs.logs.is_empty());
        let usage: Usage = serde_json::from_str(r#"{"requests":0}"#).expect("usage");
        assert_eq!(usage.requests, 0);
        assert!(usage.latency.p50_ms.is_none());
    }

    #[test]
    fn account_quotas_tolerate_null_and_empty_payloads() {
        let empty: AccountQuotas =
            serde_json::from_str(r#"{"accounts":[],"connection_error":null}"#)
                .expect("empty quotas");
        assert!(empty.accounts.is_empty());
        assert!(empty.connection_error.is_none());

        let nulls: AccountQuotas =
            serde_json::from_str(r#"{"accounts":null}"#).expect("null accounts");
        assert!(nulls.accounts.is_empty());

        let missing: AccountQuotas = serde_json::from_str(r#"{}"#).expect("missing fields");
        assert!(missing.accounts.is_empty());
        assert!(missing.connection_error.is_none());

        let failed: AccountQuotas =
            serde_json::from_str(r#"{"accounts":[],"connection_error":"connections unavailable"}"#)
                .expect("connection error");
        assert_eq!(
            failed.connection_error.as_deref(),
            Some("connections unavailable")
        );

        let payload = r#"{
            "accounts": [
                {
                    "connection_id": "conn-1",
                    "provider": "codex",
                    "is_active": true,
                    "status": "ok",
                    "reading": null
                },
                {
                    "connection_id": "conn-2",
                    "provider": "codex",
                    "is_active": false,
                    "status": "ok",
                    "reading": {
                        "weekly_remaining_pct": null,
                        "short_remaining_pct": 37.5,
                        "weekly_reset_at": null,
                        "short_reset_at": 1760000000,
                        "checked_at": 1759996400
                    }
                }
            ],
            "connection_error": null
        }"#;
        let quotas: AccountQuotas = serde_json::from_str(payload).expect("quotas payload");
        assert_eq!(quotas.accounts.len(), 2);
        assert!(quotas.connection_error.is_none());
        assert_eq!(quotas.accounts[0].connection_id, "conn-1");
        assert_eq!(quotas.accounts[0].provider, "codex");
        assert!(quotas.accounts[0].is_active);
        assert_eq!(quotas.accounts[0].status, "ok");
        assert!(quotas.accounts[0].reading.is_none());
        let reading = quotas.accounts[1].reading.as_ref().expect("reading");
        assert!(reading.weekly_remaining_pct.is_none());
        assert_eq!(reading.short_remaining_pct, Some(37.5));
        assert!(reading.weekly_reset_at.is_none());
        assert_eq!(reading.short_reset_at, Some(1_760_000_000));
        assert_eq!(reading.checked_at, 1_759_996_400);
        assert!(!quotas.accounts[1].is_active);
    }

    #[test]
    fn oauth_providers_tolerate_null_and_empty_payloads() {
        let empty: OAuthProviders =
            serde_json::from_str(r#"{"providers":[]}"#).expect("empty providers");
        assert!(empty.providers.is_empty());

        let nulls: OAuthProviders =
            serde_json::from_str(r#"{"providers":null}"#).expect("null providers");
        assert!(nulls.providers.is_empty());

        let providers: OAuthProviders =
            serde_json::from_str(r#"{"providers":["codex","grok-cli"]}"#)
                .expect("providers payload");
        assert_eq!(providers.providers.len(), 2);
        assert_eq!(providers.providers[0], "codex");
        assert_eq!(providers.providers[1], "grok-cli");
    }

    #[test]
    fn patch_bodies_omit_absent_fields() {
        let body = UpdateComboBody {
            name: Some("renamed".into()),
            ..Default::default()
        };
        let json = serde_json::to_value(&body).expect("body");
        assert_eq!(json.get("name").and_then(|v| v.as_str()), Some("renamed"));
        assert!(json.get("strategy").is_none());
        assert!(json.get("models").is_none());
    }

    #[test]
    fn session_signs_in_and_out() {
        let mut session = Session::new("http://127.0.0.1:20128/");
        assert!(!session.is_authenticated());
        assert!(session.client().is_none());
        session.sign_in("  sk-test  ");
        assert!(session.is_authenticated());
        assert_eq!(session.base(), "http://127.0.0.1:20128");
        let client = session.client().expect("client");
        assert_eq!(client.base(), "http://127.0.0.1:20128");
        session.sign_out();
        assert!(!session.is_authenticated());
    }
}
