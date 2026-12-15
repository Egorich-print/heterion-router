//! ChatGPT / Codex OAuth executor.
//!
//! One account = one provider_connections row + one pinned HttpClient (proxy
//! or direct). The wallet of accounts is served sequentially by default: the
//! active account takes every request until its quota is spent, then the
//! cursor moves to the next eligible one. Parallel use of two accounts is
//! never attempted - that is both the owner's stated intent (each
//! subscription within its own quota) and the least surprising shape for the
//! upstream prompt cache.
//!
//! The OAuth protocol (PKCE, token exchange, refresh, device code) is measured
//! from three independent clients (Pi, MiniMax Code, Codex CLI) and lives in
//! one place; see docs/adr/ADR-037.

use async_trait::async_trait;
use heterion_router_core::{
    ChatChoice, ChatCompletionRequest, ChatCompletionResponse, ChatMessage, GatewayError,
    StreamChunk, Usage,
};
use heterion_router_http::{HttpClient, HttpTimeouts};
use heterion_router_translate::requests::openai_to_responses;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
use tokio_stream::wrappers::ReceiverStream;

use crate::backend::{Attribution, ChatBackend, ChunkStream, openai_request_body, request_token};
use crate::responses::{
    MissingTerminal, pump_sse_stream, pump_sse_stream_proxied, responses_event_handler,
};
use crate::sticky;

#[path = "codex_watch.rs"]
mod watch;

/// Default Responses endpoint of the Codex surface.
pub const DEFAULT_BASE_URL: &str = "https://chatgpt.com/backend-api/codex/responses";
/// OAuth issuer.
pub const DEFAULT_AUTH_URL: &str = "https://auth.openai.com";
/// Public client id the Codex clients ship with.
pub const DEFAULT_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
/// Scopes every measured client requests.
pub const SCOPES: &str = "openid profile email offline_access";
/// Loopback callback the browser flow binds.
pub const CALLBACK_PORT: u16 = 1455;
/// Fallback when 1455 is taken.
pub const CALLBACK_PORT_FALLBACK: u16 = 1457;
/// Default client identity on the wire.
pub const DEFAULT_ORIGINATOR: &str = "pi";
/// How many accounts one request may move through before surfacing a refusal.
/// Bounded so a pool of expired accounts cannot become a retry storm.
const MAX_ACCOUNT_ATTEMPTS: usize = 3;
/// Per-account in-flight cap (owner-visible hardening knob).
const DEFAULT_IN_FLIGHT: usize = 2;
/// Cooldown after a 402/403: the balance is shared by the account.
const AUTH_COOLDOWN_SECS: u64 = 15 * 60;
/// Default cooldown for a 429 without a usable Retry-After.
const DEFAULT_LIMIT_COOLDOWN_SECS: u64 = 60;
/// Refresh this long before expiry.
const REFRESH_SKEW_SECS: i64 = 60;

/// How accounts rotate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rotation {
    /// One active account until its quota is spent (default).
    QuotaFailover,
    /// Explicit opt-in: every request advances the cursor.
    RoundRobin,
}

impl Rotation {
    fn from_env() -> Self {
        match std::env::var("HETERION_ROUTER_CODEX_ROTATION")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "round_robin" | "round-robin" => Self::RoundRobin,
            _ => Self::QuotaFailover,
        }
    }
}

/// One OAuth account in the pool.
#[derive(Debug, Clone)]
pub struct CodexCredential {
    pub connection_id: Option<String>,
    pub token: String,
    pub refresh_token: Option<String>,
    pub expires_at: Option<String>,
    /// chatgpt_account_id claim; every request must carry it.
    pub account_id: String,
    /// Pinned egress, already decrypted.
    pub proxy_url: Option<String>,
}

/// Persist a refreshed token pair.
pub type RefreshCallback =
    Arc<dyn Fn(&str, &str, Option<&str>, Option<&str>) -> Result<(), String> + Send + Sync>;

/// Remember the account that last served a request.
///
/// Rotation is sticky across restarts: the cursor resumes with this account
/// instead of jumping back to the first row in priority DESC, id ASC order.
/// Called only when the serving account changes, so the write is rare.
pub type ActiveAccountCallback = Arc<dyn Fn(&str) + Send + Sync>;

#[derive(Debug, Clone, Default)]
struct Health {
    /// Unix second until which the account is cooling down.
    cooldown_until: Option<u64>,
    /// Refresh failed with invalid_grant: only a new login helps.
    needs_relogin: bool,
    /// The pinned proxy failed: do not use this account's egress.
    proxy_down: bool,
    /// Operator/global kill switch for this row.
    disabled: bool,
    /// Last observed x-codex-primary-used-percent.
    used_percent: Option<f64>,
}

impl Health {
    fn usable(&self, now: u64) -> bool {
        !self.disabled
            && !self.needs_relogin
            && !self.proxy_down
            && !self.cooldown_until.is_some_and(|until| until > now)
    }
}

/// Why one account attempt failed.
enum Failure {
    /// Account-level refusal: another account may still serve.
    Next {
        error: GatewayError,
        retry_after: Option<Duration>,
    },
    /// Provider-level refusal: surface it, the breaker decides.
    Fatal(GatewayError),
}

struct Attempt {
    response: reqwest::Response,
    _permit: OwnedSemaphorePermit,
}

/// Codex/Responses executor with an account pool.
pub struct CodexBackend {
    endpoint_url: String,
    auth_url: String,
    client_id: String,
    originator: String,
    user_agent: String,
    rotation: Rotation,
    http: Vec<HttpClient>,
    credentials: Arc<Mutex<Vec<CodexCredential>>>,
    health: Arc<Mutex<Vec<Health>>>,
    refresh_locks: Arc<tokio::sync::Mutex<HashMap<usize, Arc<tokio::sync::Mutex<()>>>>>,
    gates: Arc<Vec<Arc<Semaphore>>>,
    cursor: Arc<AtomicUsize>,
    attributed: Arc<Mutex<HashMap<String, String>>>,
    on_refresh: Option<RefreshCallback>,
    on_active: Option<ActiveAccountCallback>,
    /// The connection id last reported (or restored), so the callback fires on
    /// a change rather than on every request.
    last_active: Arc<Mutex<Option<String>>>,
    /// Shared cache of quota readings (connection id -> weekly/short windows).
    quota_cache: crate::account_quota::QuotaCache,
}

impl Clone for CodexBackend {
    fn clone(&self) -> Self {
        Self {
            endpoint_url: self.endpoint_url.clone(),
            auth_url: self.auth_url.clone(),
            client_id: self.client_id.clone(),
            originator: self.originator.clone(),
            user_agent: self.user_agent.clone(),
            rotation: self.rotation,
            http: self.http.clone(),
            credentials: Arc::clone(&self.credentials),
            health: Arc::clone(&self.health),
            refresh_locks: Arc::clone(&self.refresh_locks),
            gates: Arc::clone(&self.gates),
            cursor: Arc::clone(&self.cursor),
            attributed: Arc::clone(&self.attributed),
            on_refresh: self.on_refresh.clone(),
            on_active: self.on_active.clone(),
            last_active: Arc::clone(&self.last_active),
            quota_cache: self.quota_cache.clone(),
        }
    }
}

impl std::fmt::Debug for CodexBackend {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CodexBackend")
            .field("endpoint_url", &self.endpoint_url)
            .field("rotation", &self.rotation)
            .field("account_count", &self.len())
            .finish()
    }
}

impl CodexBackend {
    /// Build the pool. Accounts whose proxy cannot be parsed are skipped with a
    /// warning (fail closed: never silently go direct for a proxied account).
    pub fn with_credentials(
        endpoint_url: String,
        credentials: Vec<CodexCredential>,
    ) -> Result<Self, heterion_router_http::client::HttpError> {
        let require_proxy = flag("HETERION_ROUTER_CODEX_REQUIRE_PROXY");
        let timeouts = HttpTimeouts::uniform(Duration::from_secs(600));
        let mut http = Vec::new();
        let mut kept = Vec::new();
        let mut gates = Vec::new();
        for credential in credentials {
            if require_proxy && credential.proxy_url.is_none() {
                tracing::warn!(
                    connection = %credential.connection_id.as_deref().unwrap_or("-"),
                    "codex: account skipped: HETERION_ROUTER_CODEX_REQUIRE_PROXY is set and no proxy is configured"
                );
                continue;
            }
            match HttpClient::with_proxy(timeouts, credential.proxy_url.as_deref()) {
                Ok(client) => {
                    kept.push(credential);
                    http.push(client);
                    gates.push(Arc::new(Semaphore::new(DEFAULT_IN_FLIGHT)));
                }
                Err(error) => {
                    tracing::warn!(
                        connection = %credential.connection_id.as_deref().unwrap_or("-"),
                        "codex: account skipped: {error}"
                    );
                }
            }
        }
        if kept.is_empty() {
            return Err(heterion_router_http::client::HttpError::Status {
                status: 0,
                body: "codex: no usable accounts".to_string(),
                retry_after: None,
            });
        }
        let health = vec![Health::default(); kept.len()];
        tracing::info!(
            accounts = kept.len(),
            rotation = ?Rotation::from_env(),
            "backend available: codex"
        );
        Ok(Self {
            endpoint_url: endpoint_url.trim_end_matches('/').to_string(),
            auth_url: env_or("HETERION_ROUTER_CODEX_AUTH_URL", DEFAULT_AUTH_URL),
            client_id: env_or("HETERION_ROUTER_CODEX_CLIENT_ID", DEFAULT_CLIENT_ID),
            originator: env_or("HETERION_ROUTER_CODEX_ORIGINATOR", DEFAULT_ORIGINATOR),
            user_agent: env_or(
                "HETERION_ROUTER_CODEX_USER_AGENT",
                &format!(
                    "pi ({} {}; {})",
                    std::env::consts::OS,
                    std::env::consts::ARCH,
                    std::env::consts::ARCH
                ),
            ),
            rotation: Rotation::from_env(),
            http,
            credentials: Arc::new(Mutex::new(kept)),
            health: Arc::new(Mutex::new(health)),
            refresh_locks: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            gates: Arc::new(gates),
            cursor: Arc::new(AtomicUsize::new(0)),
            attributed: Arc::new(Mutex::new(HashMap::new())),
            on_refresh: None,
            on_active: None,
            last_active: Arc::new(Mutex::new(None)),
            quota_cache: crate::account_quota::QuotaCache::default(),
        })
    }

    pub fn with_refresh_callback(mut self, callback: RefreshCallback) -> Self {
        self.on_refresh = Some(callback);
        self
    }

    /// Use a shared quota reading cache (populated by live headers and the
    /// background watcher) to rank accounts by their remaining weekly quota.
    pub fn with_quota_cache(mut self, cache: crate::account_quota::QuotaCache) -> Self {
        self.quota_cache = cache;
        self
    }

    /// Override the OAuth issuer (tests, or a mirrored auth host).
    pub fn with_auth_url(mut self, auth_url: String) -> Self {
        self.auth_url = auth_url;
        self
    }

    /// Resume rotation from a previously persisted active account.
    ///
    /// The cursor is seeded to that account's position, so the first request
    /// after a restart goes to the account that served last, not to the first
    /// row in the database.
    pub fn with_initial_active(self, connection_id: Option<String>) -> Self {
        let Some(connection_id) = connection_id else {
            return self;
        };
        let index = self
            .credentials
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .position(|credential| {
                credential.connection_id.as_deref() == Some(connection_id.as_str())
            });
        match index {
            Some(index) => {
                self.cursor.store(index, Ordering::Relaxed);
                *self
                    .last_active
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(connection_id.clone());
                tracing::info!(
                    index,
                    connection = %connection_id,
                    "codex: sticky rotation resumes with the last serving account"
                );
            }
            None => tracing::info!(
                connection = %connection_id,
                "codex: persisted active account is not in the pool; starting from the head"
            ),
        }
        self
    }

    /// Persist the account that last served a request.
    pub fn with_active_callback(mut self, callback: ActiveAccountCallback) -> Self {
        self.on_active = Some(callback);
        self
    }

    /// Report the serving account when it differs from the last one reported.
    ///
    /// `last_active` is updated even without a persistence callback: the
    /// router strips its internal attribution token before dispatch, so the
    /// executor answers attribution with this last served account instead of
    /// leaving the router to guess the pool head.
    fn remember_active(&self, index: usize) {
        let Some(connection_id) = self
            .credential_at(index)
            .and_then(|credential| credential.connection_id)
        else {
            return;
        };
        let previous = {
            let mut last = self
                .last_active
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let previous = last.clone();
            if last.as_deref() == Some(connection_id.as_str()) {
                None
            } else {
                *last = Some(connection_id.clone());
                Some(previous)
            }
        };
        if let Some(previous) = previous {
            tracing::info!(
                account = %connection_id,
                previous = previous.as_deref().unwrap_or("-"),
                "codex active account switched"
            );
            if let Some(callback) = self.on_active.as_ref() {
                callback(&connection_id);
            }
        }
    }

    /// Pool size.
    pub fn len(&self) -> usize {
        self.credentials
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }

    /// Whether the pool has no accounts (it cannot be built that way, but a
    /// caller checking the pool should not have to compare with zero).
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The row id of one pool slot, for logs (never a secret).
    fn account_label(&self, index: usize) -> String {
        self.credential_at(index)
            .and_then(|credential| credential.connection_id)
            .unwrap_or_else(|| format!("index-{index}"))
    }

    fn credential_at(&self, index: usize) -> Option<CodexCredential> {
        self.credentials
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(index)
            .cloned()
    }

    fn update_credential(&self, index: usize, credential: CodexCredential) {
        let mut credentials = self
            .credentials
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(slot) = credentials.get_mut(index) {
            *slot = credential;
        }
    }

    fn health_at(&self, index: usize) -> Health {
        self.health
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(index)
            .cloned()
            .unwrap_or_default()
    }

    fn edit_health(&self, index: usize, edit: impl FnOnce(&mut Health)) {
        let mut health = self
            .health
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(slot) = health.get_mut(index) {
            edit(slot);
        }
    }

    fn mark_cooldown(&self, index: usize, seconds: u64) {
        let until = now_unix().saturating_add(seconds.max(1));
        self.edit_health(index, |health| health.cooldown_until = Some(until));
    }

    /// Fresh quota reading of one pool slot (stale readings count as unknown).
    fn quota_reading(&self, index: usize, now: u64) -> Option<crate::account_quota::Reading> {
        let reading = self.quota_cache.get(&self.account_label(index))?;
        reading.fresh(now).then_some(reading)
    }

    /// Pick the next eligible account, skipping excluded and unhealthy rows.
    ///
    /// Keep the serving account while eligible. Rank by weekly balance only
    /// on initial selection or failover, never to displace a healthy pin.
    fn pick(&self, excluded: &HashSet<usize>) -> Option<usize> {
        let len = self.len();
        if len == 0 {
            return None;
        }
        let start = match self.rotation {
            Rotation::QuotaFailover => self.cursor.load(Ordering::Relaxed),
            Rotation::RoundRobin => self.cursor.fetch_add(1, Ordering::Relaxed),
        } % len;
        let now = now_unix();
        let active = if self.rotation == Rotation::QuotaFailover {
            let id = self
                .last_active
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            id.and_then(|id| {
                self.credentials
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .iter()
                    .position(|c| c.connection_id.as_ref() == Some(&id))
            })
        } else {
            None
        };
        let mut best: Option<(usize, Option<f64>)> = None;
        for offset in 0..len {
            let index = (start + offset) % len;
            if excluded.contains(&index) {
                continue;
            }
            if !self.health_at(index).usable(now) {
                continue;
            }
            let reading = self.quota_reading(index, now);
            if reading.as_ref().is_some_and(|reading| {
                reading.weekly_remaining_pct.is_some_and(|pct| pct <= 0.0)
                    || reading.short_remaining_pct.is_some_and(|pct| pct <= 5.0)
            }) {
                continue;
            }
            if self.rotation == Rotation::RoundRobin || active == Some(index) {
                return Some(index);
            }
            let weekly = reading
                .as_ref()
                .and_then(|reading| reading.weekly_remaining_pct)
                .filter(|pct| pct.is_finite());
            let better = match best {
                None => true,
                Some((_, None)) => weekly.is_some(),
                Some((_, Some(best_weekly))) => weekly.is_some_and(|pct| pct > best_weekly),
            };
            if better {
                best = Some((index, weekly));
            }
        }
        let (index, _) = best?;
        if self.rotation == Rotation::QuotaFailover {
            self.cursor.store(index, Ordering::Relaxed);
        }
        Some(index)
    }

    fn record_attribution(&self, token: Option<String>, connection: Option<&str>) {
        let (Some(token), Some(connection)) = (token, connection) else {
            return;
        };
        let mut map = self
            .attributed
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if map.len() >= 4096 {
            map.clear();
        }
        map.insert(token, connection.to_string());
    }

    fn session_key(&self, request: &ChatCompletionRequest) -> String {
        sticky::conversation_key(request).unwrap_or_else(|| random_hex(16))
    }

    fn upstream_body(&self, request: &ChatCompletionRequest, stream: bool) -> Value {
        let mut body = openai_to_responses(&request.model, &openai_request_body(request));
        if let Some(input) = &request.responses_input {
            body["input"] = input.clone();
        }
        body["stream"] = json!(stream);
        // Codex rejects store:true outright; the client's preference is not
        // forwarded.
        body["store"] = json!(false);
        body["include"] = json!(["reasoning.encrypted_content"]);
        if let Some(object) = body.as_object_mut() {
            if let Some(reasoning) = object.get_mut("reasoning").and_then(Value::as_object_mut) {
                reasoning.entry("summary").or_insert_with(|| json!("auto"));
            }
            if object.contains_key("tools") {
                object.entry("tool_choice").or_insert_with(|| json!("auto"));
                object
                    .entry("parallel_tool_calls")
                    .or_insert_with(|| json!(true));
            }
        }
        body
    }

    fn headers(&self, credential: &CodexCredential, session: &str) -> Vec<(String, String)> {
        vec![
            ("accept".to_string(), "text/event-stream".to_string()),
            ("content-type".to_string(), "application/json".to_string()),
            (
                "chatgpt-account-id".to_string(),
                credential.account_id.clone(),
            ),
            ("originator".to_string(), self.originator.clone()),
            ("user-agent".to_string(), self.user_agent.clone()),
            (
                "openai-beta".to_string(),
                "responses=experimental".to_string(),
            ),
            ("session-id".to_string(), session.to_string()),
            ("x-client-request-id".to_string(), random_hex(16)),
        ]
    }

    async fn refresh_lock(&self, index: usize) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.refresh_locks.lock().await;
        Arc::clone(
            locks
                .entry(index)
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
        )
    }

    /// Refresh under a per-account lock, re-reading the credential once the
    /// lock is held so two concurrent 401s share one refresh.
    async fn refresh_account(
        &self,
        index: usize,
        force: bool,
        seen: &CodexCredential,
    ) -> Result<CodexCredential, GatewayError> {
        let lock = self.refresh_lock(index).await;
        let _guard = lock.lock().await;
        let current = self.credential_at(index).ok_or_else(|| {
            GatewayError::Upstream("codex: account disappeared during refresh".to_string())
        })?;
        // Somebody else refreshed while we waited.
        if current.token != seen.token {
            return Ok(current);
        }
        if !force && !expires_within(current.expires_at.as_deref(), REFRESH_SKEW_SECS) {
            return Ok(current);
        }
        let Some(refresh_token) = current.refresh_token.as_deref() else {
            self.edit_health(index, |health| health.needs_relogin = true);
            return Err(GatewayError::Upstream(
                "codex: access token expired and no refresh token is stored; re-login the account"
                    .to_string(),
            ));
        };
        let http = self.http.get(index).ok_or_else(|| {
            GatewayError::Upstream("codex: account has no HTTP client".to_string())
        })?;
        let fields = [
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
            ("client_id", self.client_id.as_str()),
        ];
        let response = match http
            .post_form(&format!("{}/oauth/token", self.auth_url), &fields)
            .await
        {
            Ok(response) => response,
            Err(heterion_router_http::client::HttpError::Status { status, body, .. }) => {
                // invalid_grant is terminal for this grant; anything else is
                // transient and gets a short cooldown instead of a re-login
                // verdict.
                let needs_relogin =
                    body.contains("invalid_grant") || status == 400 || status == 401;
                if needs_relogin {
                    self.edit_health(index, |health| health.needs_relogin = true);
                } else {
                    self.mark_cooldown(index, DEFAULT_LIMIT_COOLDOWN_SECS);
                }
                tracing::warn!(
                    account = %self.account_label(index),
                    status,
                    needs_relogin,
                    "codex token refresh failed"
                );
                return Err(GatewayError::Upstream(format!(
                    "upstream status {status}: codex token refresh failed"
                )));
            }
            Err(error) => {
                self.mark_cooldown(index, DEFAULT_LIMIT_COOLDOWN_SECS);
                tracing::warn!(
                    account = %self.account_label(index),
                    error = %error,
                    "codex token refresh failed in transport; short cooldown"
                );
                return Err(GatewayError::Upstream(error.to_string()));
            }
        };
        let payload: Value = response
            .json()
            .await
            .map_err(|error| GatewayError::Upstream(error.to_string()))?;
        let Some(token) = payload
            .get("access_token")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
        else {
            // A refresh that answers without a token is not retryable: the
            // grant is dead until a human logs in again.
            self.edit_health(index, |health| health.needs_relogin = true);
            tracing::warn!(
                account = %self.account_label(index),
                "codex refresh answered without an access token; the account needs a re-login"
            );
            return Err(GatewayError::Upstream(
                "codex: refresh response carried no access_token; re-login the account".to_string(),
            ));
        };
        let refreshed = CodexCredential {
            connection_id: current.connection_id.clone(),
            token: token.to_string(),
            refresh_token: Some(
                payload
                    .get("refresh_token")
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
                    .unwrap_or(refresh_token)
                    .to_string(),
            ),
            expires_at: expiry_from(&payload)
                .or_else(|| Some(rfc3339_from_epoch(now_unix() as i64 + 3600))),
            account_id: current.account_id.clone(),
            proxy_url: current.proxy_url.clone(),
        };
        if let (Some(connection_id), Some(callback)) =
            (refreshed.connection_id.as_deref(), &self.on_refresh)
            && let Err(error) = callback(
                connection_id,
                &refreshed.token,
                refreshed.refresh_token.as_deref(),
                refreshed.expires_at.as_deref(),
            )
        {
            tracing::warn!(
                "codex: refreshed tokens for connection {connection_id} were not persisted: {error}"
            );
        }
        self.update_credential(index, refreshed.clone());
        self.edit_health(index, |health| health.needs_relogin = false);
        tracing::info!(
            account = %self.account_label(index),
            expires = ?refreshed.expires_at,
            "codex access token refreshed"
        );
        Ok(refreshed)
    }

    /// POST the Responses request for index, refreshing once on a 401.
    async fn open_response(
        &self,
        index: usize,
        body: &Value,
        session: &str,
        tokenized: Option<String>,
    ) -> Result<Attempt, Failure> {
        let mut credential = self.credential_at(index).ok_or(Failure::Next {
            error: GatewayError::Upstream("codex: account vanished".to_string()),
            retry_after: None,
        })?;
        if expires_within(credential.expires_at.as_deref(), REFRESH_SKEW_SECS)
            && credential.refresh_token.is_some()
        {
            credential = self
                .refresh_account(index, false, &credential)
                .await
                .map_err(|error| Failure::Next {
                    error,
                    retry_after: None,
                })?;
        }
        self.record_attribution(tokenized.clone(), credential.connection_id.as_deref());
        let permit = Arc::clone(&self.gates[index])
            .acquire_owned()
            .await
            .map_err(|_| {
                Failure::Fatal(GatewayError::Upstream(
                    "codex: account gate closed".to_string(),
                ))
            })?;
        let http = &self.http[index];
        let mut refreshed = false;
        loop {
            let headers = self.headers(&credential, session);
            let borrowed: Vec<(&str, &str)> = headers
                .iter()
                .map(|(name, value)| (name.as_str(), value.as_str()))
                .collect();
            let result = http
                .post_json_with_headers(
                    &self.endpoint_url,
                    Some(&credential.token),
                    &borrowed,
                    body,
                )
                .await;
            match result {
                Ok(response) => {
                    self.note_quota(index, response.headers());
                    note_clock(response.headers());
                    self.remember_active(index);
                    tracing::debug!(
                        account = %self.account_label(index),
                        "codex account answered"
                    );
                    return Ok(Attempt {
                        response,
                        _permit: permit,
                    });
                }
                Err(heterion_router_http::client::HttpError::Status { status: 401, .. })
                    if !refreshed && credential.refresh_token.is_some() =>
                {
                    credential = self
                        .refresh_account(index, true, &credential)
                        .await
                        .map_err(|error| Failure::Next {
                            error,
                            retry_after: None,
                        })?;
                    refreshed = true;
                    continue;
                }
                Err(error) => return Err(self.classify(index, error)),
            }
        }
    }

    fn classify(&self, index: usize, error: heterion_router_http::client::HttpError) -> Failure {
        use heterion_router_http::client::HttpError;
        let account = self.account_label(index);
        let retry_after_secs = match &error {
            HttpError::Status { retry_after, .. } => {
                retry_after.map(|after| after.as_secs()).unwrap_or(0)
            }
            _ => 0,
        };
        match error {
            HttpError::Status {
                status,
                body,
                retry_after,
            } => match status {
                401 => {
                    self.mark_cooldown(index, AUTH_COOLDOWN_SECS);
                    tracing::warn!(
                        account = %account,
                        status,
                        cooldown_secs = AUTH_COOLDOWN_SECS,
                        "codex account refused its access token after a refresh; quarantined"
                    );
                    Failure::Next {
                        error: GatewayError::Upstream(error_text(status, retry_after, &body)),
                        retry_after,
                    }
                }
                429 => {
                    let cooldown = retry_after
                        .map(|after| after.as_secs())
                        .unwrap_or(DEFAULT_LIMIT_COOLDOWN_SECS);
                    self.mark_cooldown(index, cooldown);
                    tracing::warn!(
                        account = %account,
                        status,
                        retry_after_secs,
                        cooldown_secs = cooldown,
                        "codex account hit a rate limit or ran out of quota; cooling down"
                    );
                    Failure::Next {
                        error: GatewayError::Upstream(error_text(status, retry_after, &body)),
                        retry_after,
                    }
                }
                402 | 403 => {
                    self.mark_cooldown(index, AUTH_COOLDOWN_SECS);
                    tracing::warn!(
                        account = %account,
                        status,
                        cooldown_secs = AUTH_COOLDOWN_SECS,
                        "codex account refused by billing or authorization; cooling down"
                    );
                    Failure::Next {
                        error: GatewayError::Upstream(error_text(status, retry_after, &body)),
                        retry_after,
                    }
                }
                _ => {
                    tracing::warn!(
                        account = %account,
                        status,
                        "codex upstream refused the request (not an account fault)"
                    );
                    Failure::Fatal(GatewayError::Upstream(error_text(
                        status,
                        retry_after,
                        &body,
                    )))
                }
            },
            HttpError::Egress(reason) => {
                // Fail closed: this account's egress is unusable, the next
                // account keeps its own proxy. Never a direct fallback.
                self.edit_health(index, |health| health.proxy_down = true);
                tracing::warn!(
                    account = %account,
                    reason = %reason,
                    "codex account egress failed; account marked proxy_down, no direct fallback"
                );
                Failure::Next {
                    error: GatewayError::Egress(reason),
                    retry_after: None,
                }
            }
            other => {
                tracing::warn!(
                    account = %account,
                    error = %other,
                    "codex account failed before the upstream answered"
                );
                Failure::Fatal(GatewayError::Upstream(other.to_string()))
            }
        }
    }

    /// Reserve the last 5% of the short window, including on the active account.
    fn note_quota(&self, index: usize, headers: &reqwest::header::HeaderMap) {
        let now = now_unix();
        let Some(reading) = crate::account_quota::parse_headers(headers, now) else {
            return;
        };
        let short_remaining = reading.short_remaining_pct;
        let reset = reading.short_reset_at;
        self.quota_cache.put(&self.account_label(index), reading);
        let Some(remaining) = short_remaining else {
            return;
        };
        let percent = 100.0 - remaining;
        let paused = remaining <= 5.0;
        self.edit_health(index, |health| {
            health.used_percent = Some(percent);
            if paused {
                let until = reset.unwrap_or(now + 300);
                health.cooldown_until = Some(health.cooldown_until.unwrap_or_default().max(until));
            }
        });
        if paused {
            tracing::warn!(
                account = %self.account_label(index),
                used_percent = percent,
                short_remaining_pct = ?short_remaining,
                reset_at = ?reset,
                "codex account paused until the window resets"
            );
        } else {
            tracing::debug!(
                account = %self.account_label(index),
                used_percent = percent,
                short_remaining_pct = ?short_remaining,
                "codex account quota reading"
            );
        }
    }

    /// Fold the SSE deltas of one streamed response into a single completion.
    ///
    /// The upstream refuses a non-streaming request outright (measured
    /// 2026-12-11: 400 "Stream must be set to true"), so a client that asked
    /// for one answer gets the stream collected back into that answer.
    async fn collect_completion(
        &self,
        request: &ChatCompletionRequest,
        attempt: Attempt,
        proxied: bool,
    ) -> Result<ChatCompletionResponse, GatewayError> {
        let (tx, mut rx) = mpsc::channel::<Result<StreamChunk, GatewayError>>(64);
        // The handler is built inside the task: edition 2024 lets the opaque
        // return type capture the borrowed model, which a spawned future
        // cannot hold.
        let model = request.model.clone();
        let pump = tokio::spawn(async move {
            let handler = responses_event_handler(&model);
            let result = if proxied {
                pump_sse_stream_proxied(
                    attempt.response,
                    &tx,
                    handler,
                    MissingTerminal::SynthesizeStop,
                )
                .await
            } else {
                pump_sse_stream(
                    attempt.response,
                    &tx,
                    handler,
                    MissingTerminal::SynthesizeStop,
                )
                .await
            };
            if let Err(error) = &result {
                let _ = tx.send(Err(error.clone())).await;
            }
            result
        });

        let mut content = String::new();
        let mut reasoning = String::new();
        let mut calls: BTreeMap<usize, (String, String, String)> = BTreeMap::new();
        let mut finish_reason: Option<String> = None;
        let mut usage: Option<Usage> = None;
        let mut failure: Option<GatewayError> = None;
        while let Some(item) = rx.recv().await {
            match item {
                Ok(chunk) => {
                    if let Some(text) = chunk.content {
                        content.push_str(&text);
                    }
                    if let Some(text) = chunk.reasoning {
                        reasoning.push_str(&text);
                    }
                    if let Some(delta) = chunk.tool_calls {
                        merge_tool_call_deltas(&mut calls, &delta);
                    }
                    if let Some(reason) = chunk.finish_reason {
                        finish_reason = Some(reason);
                    }
                    if let Some(reported) = chunk.usage {
                        usage = Some(reported);
                    }
                }
                Err(error) => failure = Some(error),
            }
        }
        let _ = pump.await;
        if let Some(error) = failure {
            return Err(error);
        }

        let tool_calls: Vec<Value> = calls
            .into_values()
            .map(|(id, name, arguments)| {
                json!({
                    "id": id,
                    "type": "function",
                    "function": {"name": name, "arguments": arguments}
                })
            })
            .collect();
        let has_calls = !tool_calls.is_empty();
        let finish_reason = finish_reason.unwrap_or_else(|| {
            if has_calls {
                "tool_calls".to_string()
            } else {
                "stop".to_string()
            }
        });
        let message = ChatMessage {
            role: "assistant".to_string(),
            content: (!content.is_empty()).then(|| Value::from(content)),
            reasoning_content: (!reasoning.is_empty()).then_some(reasoning),
            tool_calls: has_calls.then_some(Value::Array(tool_calls)),
            tool_call_id: None,
            name: None,
        };
        Ok(ChatCompletionResponse {
            id: crate::ids::call_id(),
            object: "chat.completion",
            created: crate::ids::unix_seconds(),
            model: request.model.clone(),
            choices: vec![ChatChoice {
                index: 0,
                message,
                finish_reason,
            }],
            usage: usage.unwrap_or_default(),
            raw: None,
        })
    }

    /// Shared exhaustion result: the longest Retry-After wins, because it is
    /// the only one the client can act on.
    fn exhausted_error(
        &self,
        best_retry: Option<(u64, GatewayError)>,
        last: Option<GatewayError>,
    ) -> GatewayError {
        best_retry
            .map(|(_, error)| error)
            .or(last)
            .unwrap_or_else(|| {
                let len = self.len();
                if len > 0 && (0..len).all(|index| self.health_at(index).proxy_down) {
                    GatewayError::Egress("codex: all accounts have unavailable egress".to_string())
                } else {
                    GatewayError::Upstream(
                        "codex: every account is cooling down or needs a re-login".to_string(),
                    )
                }
            })
    }

    async fn run_stream(
        &self,
        request: ChatCompletionRequest,
        tx: mpsc::Sender<Result<StreamChunk, GatewayError>>,
    ) -> Result<(), GatewayError> {
        if request.messages.is_empty() {
            return Err(GatewayError::InvalidRequest("messages is empty".into()));
        }
        let body = self.upstream_body(&request, true);
        let session = self.session_key(&request);
        let tokenized = request_token(&request);
        let mut excluded = HashSet::new();
        let mut last: Option<GatewayError> = None;
        let mut best_retry: Option<(u64, GatewayError)> = None;
        for _ in 0..MAX_ACCOUNT_ATTEMPTS {
            let Some(index) = self.pick(&excluded) else {
                break;
            };
            excluded.insert(index);
            match self
                .open_response(index, &body, &session, tokenized.clone())
                .await
            {
                Ok(attempt) => {
                    let handler = responses_event_handler(&request.model);
                    let proxied = self
                        .http
                        .get(index)
                        .is_some_and(|client| client.is_proxied());
                    return if proxied {
                        pump_sse_stream_proxied(
                            attempt.response,
                            &tx,
                            handler,
                            MissingTerminal::SynthesizeStop,
                        )
                        .await
                    } else {
                        pump_sse_stream(
                            attempt.response,
                            &tx,
                            handler,
                            MissingTerminal::SynthesizeStop,
                        )
                        .await
                    };
                }
                Err(Failure::Next { error, retry_after }) => {
                    if let Some(after) = retry_after {
                        let seconds = after.as_secs();
                        if best_retry.as_ref().is_none_or(|(best, _)| seconds > *best) {
                            best_retry = Some((seconds, error.clone()));
                        }
                    }
                    last = Some(error);
                }
                Err(Failure::Fatal(error)) => return Err(error),
            }
        }
        Err(self.exhausted_error(best_retry, last))
    }
}

#[async_trait]
impl ChatBackend for CodexBackend {
    fn name(&self) -> &'static str {
        "codex"
    }

    fn attribution(&self, token: &str) -> Attribution {
        // The router removes its attribution token before the backend sees the
        // request, so the per-token map is only populated in tests. The last
        // served account is the honest answer: rotation is sequential, so it
        // is the account that answered this request.
        let connection_id = self
            .attributed
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(token)
            .cloned()
            .or_else(|| {
                self.last_active
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .clone()
            });
        Attribution {
            provider: Some("codex".to_string()),
            connection_id,
            combo_name: None,
            tokens_compressed: None,
            model: None,
        }
    }

    async fn complete(
        &self,
        request: ChatCompletionRequest,
    ) -> Result<ChatCompletionResponse, GatewayError> {
        if request.messages.is_empty() {
            return Err(GatewayError::InvalidRequest("messages is empty".into()));
        }
        let body = self.upstream_body(&request, true);
        let session = self.session_key(&request);
        let tokenized = request_token(&request);
        let mut excluded = HashSet::new();
        let mut last: Option<GatewayError> = None;
        let mut best_retry: Option<(u64, GatewayError)> = None;
        for _ in 0..MAX_ACCOUNT_ATTEMPTS {
            let Some(index) = self.pick(&excluded) else {
                break;
            };
            excluded.insert(index);
            match self
                .open_response(index, &body, &session, tokenized.clone())
                .await
            {
                Ok(attempt) => {
                    let proxied = self
                        .http
                        .get(index)
                        .is_some_and(|client| client.is_proxied());
                    // Measured 2026-12-11: the upstream answers a non-streaming
                    // request with 400 {"detail":"Stream must be set to true"}.
                    // The request is therefore always sent as a stream and the
                    // deltas are folded back into one completion here.
                    return self.collect_completion(&request, attempt, proxied).await;
                }
                Err(Failure::Next { error, retry_after }) => {
                    if let Some(after) = retry_after {
                        let seconds = after.as_secs();
                        if best_retry.as_ref().is_none_or(|(best, _)| seconds > *best) {
                            best_retry = Some((seconds, error.clone()));
                        }
                    }
                    last = Some(error);
                }
                Err(Failure::Fatal(error)) => return Err(error),
            }
        }
        Err(self.exhausted_error(best_retry, last))
    }

    fn stream(&self, request: ChatCompletionRequest) -> ChunkStream {
        let (tx, rx) = mpsc::channel(64);
        let backend = self.clone();
        tokio::spawn(async move {
            if let Err(error) = backend.run_stream(request, tx.clone()).await {
                let _ = tx.send(Err(error)).await;
            }
        });
        Box::pin(ReceiverStream::new(rx))
    }
}

/// The chatgpt_account_id claim of an access token.
///
/// A token without it cannot address the Codex surface at all, so a login
/// without the claim is a failed login, not a degraded one.
pub fn decode_account_id(token: &str) -> Option<String> {
    let payload = jwt_payload(token)?;
    payload
        .get("https://api.openai.com/auth")
        .and_then(|auth| auth.get("chatgpt_account_id"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

/// Email and plan type from an id_token, for the operator-facing label.
pub fn decode_id_token(token: &str) -> (Option<String>, Option<String>) {
    let Some(payload) = jwt_payload(token) else {
        return (None, None);
    };
    let email = payload
        .get("email")
        .and_then(Value::as_str)
        .map(str::to_string);
    let plan = payload
        .get("https://api.openai.com/auth")
        .and_then(|auth| auth.get("chatgpt_plan_type"))
        .and_then(Value::as_str)
        .map(str::to_string);
    (email, plan)
}

/// Merge OpenAI tool-call deltas into whole calls, keyed by their index.
fn merge_tool_call_deltas(calls: &mut BTreeMap<usize, (String, String, String)>, delta: &Value) {
    let Some(items) = delta.as_array() else {
        return;
    };
    for item in items {
        let index = item.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
        let entry = calls.entry(index).or_default();
        if let Some(id) = item.get("id").and_then(Value::as_str)
            && !id.is_empty()
        {
            entry.0 = id.to_string();
        }
        if let Some(function) = item.get("function") {
            if let Some(name) = function.get("name").and_then(Value::as_str) {
                entry.1.push_str(name);
            }
            if let Some(arguments) = function.get("arguments").and_then(Value::as_str) {
                entry.2.push_str(arguments);
            }
        }
    }
}

fn jwt_payload(token: &str) -> Option<Value> {
    let payload = token.split('.').nth(1)?;
    let bytes = base64url_decode(payload)?;
    serde_json::from_slice(&bytes).ok()
}

/// PKCE pair (verifier, S256 challenge).
pub fn pkce_pair() -> (String, String) {
    let verifier = random_hex(32);
    let digest = Sha256::digest(verifier.as_bytes());
    let challenge = base64url_encode(&digest);
    (verifier, challenge)
}

/// The URL the browser has to open.
pub fn authorize_url(state: &str, challenge: &str, redirect_uri: &str, originator: &str) -> String {
    let auth_url = env_or("HETERION_ROUTER_CODEX_AUTH_URL", DEFAULT_AUTH_URL);
    let client_id = env_or("HETERION_ROUTER_CODEX_CLIENT_ID", DEFAULT_CLIENT_ID);
    format!(
        "{auth_url}/oauth/authorize?response_type=code&client_id={client_id}\
         &redirect_uri={redirect}&scope={scope}&code_challenge={challenge}\
         &code_challenge_method=S256&state={state}&id_token_add_organizations=true\
         &codex_cli_simplified_flow=true&prompt=select_account&originator={originator}",
        redirect = urlencode(redirect_uri),
        scope = urlencode(SCOPES),
    )
}

fn urlencode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn base64url_encode(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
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

fn base64url_decode(input: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buffer = 0u32;
    let mut bits = 0u32;
    for byte in input.bytes() {
        let value = match byte {
            b'A'..=b'Z' => u32::from(byte - b'A'),
            b'a'..=b'z' => u32::from(byte - b'a') + 26,
            b'0'..=b'9' => u32::from(byte - b'0') + 52,
            b'-' => 62,
            b'_' => 63,
            b'=' => continue,
            _ => return None,
        };
        buffer = (buffer << 6) | value;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
        }
    }
    Some(out)
}

fn flag(name: &str) -> bool {
    std::env::var(name).is_ok_and(|value| matches!(value.as_str(), "1" | "true" | "yes"))
}

fn env_or(name: &str, default: &str) -> String {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| default.to_string())
}

fn error_text(status: u16, retry_after: Option<Duration>, body: &str) -> String {
    // Keep the shape the router parses: status first, Retry-After before the
    // body so a trailing JSON payload still parses.
    match retry_after {
        Some(after) => format!(
            "upstream status {status}: retry-after: {}s {}",
            after.as_secs(),
            body
        ),
        None => format!("upstream status {status}: {body}"),
    }
}

pub(crate) fn random_hex(bytes: usize) -> String {
    let mut buffer = vec![0u8; bytes];
    if getrandom::fill(&mut buffer).is_err() {
        return format!("{:016x}", now_unix());
    }
    hex::encode(buffer)
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

/// Whether a stored RFC3339 expiry is within skew seconds (or already past).
fn expires_within(expires_at: Option<&str>, skew: i64) -> bool {
    let Some(expires_at) = expires_at else {
        return false;
    };
    let Some(expiry) = parse_epochish(expires_at) else {
        return false;
    };
    expiry as i64 <= now_unix() as i64 + skew
}

/// Warn when the local clock is far enough from the upstream Date header to
/// make refresh timestamps and quota reset times unreliable.
///
/// Log-only on purpose: refusing to serve over a skewed clock would turn a
/// monitoring fix into an outage, and every request re-checks it.
fn note_clock(headers: &reqwest::header::HeaderMap) {
    let Some(value) = headers
        .get(reqwest::header::DATE)
        .and_then(|value| value.to_str().ok())
    else {
        return;
    };
    let Some(remote) = parse_rfc1123(value) else {
        return;
    };
    let local = now_unix() as i64;
    let skew = (local - remote).abs();
    if skew > 60 {
        tracing::warn!(
            skew_seconds = skew,
            "codex: local clock differs from the upstream by more than 60 s; \
             token expiry and quota resets may be misread"
        );
    }
}

/// Epoch seconds from an RFC1123 date ("Sun, 06 Nov 1994 08:49:37 GMT").
fn parse_rfc1123(value: &str) -> Option<i64> {
    let mut parts = value.split_whitespace();
    let _weekday = parts.next()?;
    let day: i64 = parts.next()?.parse().ok()?;
    let month = match parts.next()? {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    let year: i64 = parts.next()?.parse().ok()?;
    let time = parts.next()?;
    let mut time_parts = time.split(':');
    let hour: i64 = time_parts.next()?.parse().ok()?;
    let minute: i64 = time_parts.next()?.parse().ok()?;
    let second: i64 = time_parts.next()?.parse().ok()?;
    Some(days_from_civil(year, month, day) * 86_400 + hour * 3600 + minute * 60 + second)
}

/// Epoch seconds from a bare integer or an RFC3339 timestamp.
fn parse_epochish(value: &str) -> Option<u64> {
    let value = value.trim();
    if let Ok(epoch) = value.parse::<u64>() {
        return Some(epoch);
    }
    let (date, rest) = value.split_once('T')?;
    let mut date_parts = date.split('-');
    let year: i64 = date_parts.next()?.parse().ok()?;
    let month: i64 = date_parts.next()?.parse().ok()?;
    let day: i64 = date_parts.next()?.parse().ok()?;
    let time = rest.trim_end_matches('Z').split('.').next()?;
    let mut time_parts = time.split(':');
    let hour: i64 = time_parts.next()?.parse().ok()?;
    let minute: i64 = time_parts.next()?.parse().ok()?;
    let second: i64 = time_parts.next().unwrap_or("0").parse().ok()?;
    let seconds = days_from_civil(year, month, day) * 86_400 + hour * 3600 + minute * 60 + second;
    u64::try_from(seconds).ok()
}

fn expiry_from(payload: &Value) -> Option<String> {
    if let Some(value) = payload.get("expires_in") {
        let seconds = value
            .as_u64()
            .or_else(|| value.as_str().and_then(|text| text.parse().ok()))?;
        return Some(rfc3339_from_epoch(now_unix() as i64 + seconds as i64));
    }
    payload
        .get("expires_at")
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn rfc3339_from_epoch(epoch: i64) -> String {
    let days = epoch.div_euclid(86_400);
    let seconds = epoch.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.000Z",
        seconds / 3600,
        (seconds % 3600) / 60,
        seconds % 60
    )
}

pub(crate) fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    };
    (if month <= 2 { year + 1 } else { year }, month, day)
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month_adjusted = if month > 2 { month - 3 } else { month + 9 };
    let day_of_year = (153 * month_adjusted + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;
    use heterion_router_core::ChatCompletionRequest;
    use wiremock::matchers::{header, method};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// Connection id, access token, refresh token of one persisted refresh.
    type RefreshLog = Arc<Mutex<Vec<(String, String, Option<String>)>>>;

    fn credential(account: &str) -> CodexCredential {
        CodexCredential {
            connection_id: Some(format!("conn-{account}")),
            token: format!("tok-{account}"),
            refresh_token: None,
            expires_at: Some("2999-01-01T00:00:00.000Z".to_string()),
            account_id: account.to_string(),
            proxy_url: None,
        }
    }

    fn request() -> ChatCompletionRequest {
        serde_json::from_value(json!({
            "model": "gpt-5.6-sol",
            "messages": [{"role": "user", "content": "hello"}]
        }))
        .unwrap()
    }

    /// One SSE answer: a text delta and the sentinel the pump turns into the
    /// terminal chunk. The upstream only speaks streams, so every 200 in these
    /// tests is one.
    fn sse_completion(text: &str) -> String {
        format!(
            "data: {{\"type\":\"response.output_text.delta\",\"delta\":{}}}\n\ndata: [DONE]\n\n",
            json!(text)
        )
    }

    fn jwt(payload: Value) -> String {
        let header = base64url_encode(b"{\"alg\":\"none\"}");
        let body = base64url_encode(payload.to_string().as_bytes());
        format!("{header}.{body}.signature")
    }

    fn answer_text(response: &ChatCompletionResponse) -> String {
        response.choices[0]
            .message
            .content
            .as_ref()
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    }

    #[test]
    fn account_id_is_read_from_the_access_token_claim() {
        let token = jwt(json!({
            "https://api.openai.com/auth": {"chatgpt_account_id": "acct-42"}
        }));
        assert_eq!(decode_account_id(&token).as_deref(), Some("acct-42"));

        let without = jwt(json!({"sub": "nobody"}));
        assert_eq!(decode_account_id(&without), None);
    }

    #[test]
    fn id_token_carries_email_and_plan() {
        let token = jwt(json!({
            "email": "owner@example.com",
            "https://api.openai.com/auth": {"chatgpt_plan_type": "plus"}
        }));
        let (email, plan) = decode_id_token(&token);
        assert_eq!(email.as_deref(), Some("owner@example.com"));
        assert_eq!(plan.as_deref(), Some("plus"));
    }

    #[test]
    fn authorize_url_carries_pkce_and_codex_params() {
        let (verifier, challenge) = pkce_pair();
        assert!(!verifier.is_empty());
        let url = authorize_url(
            "state-1",
            &challenge,
            "http://localhost:1455/auth/callback",
            "pi",
        );
        for needle in [
            "code_challenge_method=S256",
            "id_token_add_organizations=true",
            "codex_cli_simplified_flow=true",
            "prompt=select_account",
            "originator=pi",
            "state=state-1",
            "redirect_uri=http%3A%2F%2Flocalhost%3A1455%2Fauth%2Fcallback",
            DEFAULT_CLIENT_ID,
        ] {
            assert!(url.contains(needle), "missing {needle} in {url}");
        }
    }

    #[tokio::test]
    async fn store_is_forced_to_false_and_headers_are_complete() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_string(sse_completion("ok")))
            .mount(&server)
            .await;
        let backend = CodexBackend::with_credentials(
            format!("{}/codex/responses", server.uri()),
            vec![credential("acct-1")],
        )
        .unwrap();
        let _ = backend.complete(request()).await.unwrap();

        let sent = server.received_requests().await.unwrap();
        assert_eq!(sent.len(), 1);
        let body = sent[0].body_json::<Value>().unwrap();
        assert_eq!(body["store"], json!(false));
        assert_eq!(body["stream"], json!(true));
        assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
        assert_eq!(sent[0].headers["chatgpt-account-id"], "acct-1");
        assert_eq!(sent[0].headers["originator"], "pi");
        assert!(sent[0].headers.contains_key("session-id"));
        assert!(sent[0].headers.contains_key("x-client-request-id"));
    }

    #[test]
    fn session_keys_are_stable_for_the_same_prefix() {
        let same = request();
        assert_eq!(
            sticky::conversation_key(&same),
            sticky::conversation_key(&same)
        );
        let mut other = request();
        other.messages[0].content = Some(json!("different"));
        assert_ne!(
            sticky::conversation_key(&same),
            sticky::conversation_key(&other)
        );
    }

    /// One account serves while healthy; after a 429 the cursor moves and
    /// never comes back to the cooling account.
    #[tokio::test]
    async fn one_account_serves_until_quota_exhaustion_then_the_next_takes_over() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(header("chatgpt-account-id", "acct-a"))
            .respond_with(ResponseTemplate::new(200).set_body_string(sse_completion("from-a")))
            .up_to_n_times(2)
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(header("chatgpt-account-id", "acct-a"))
            .respond_with(
                ResponseTemplate::new(429)
                    .insert_header("retry-after", "30")
                    .set_body_string("quota spent"),
            )
            .with_priority(2)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(header("chatgpt-account-id", "acct-b"))
            .respond_with(ResponseTemplate::new(200).set_body_string(sse_completion("from-b")))
            .mount(&server)
            .await;

        let backend = CodexBackend::with_credentials(
            format!("{}/codex/responses", server.uri()),
            vec![credential("acct-a"), credential("acct-b")],
        )
        .unwrap();

        let first = backend.complete(request()).await.unwrap();
        let second = backend.complete(request()).await.unwrap();
        assert_eq!(answer_text(&first), "from-a");
        assert_eq!(answer_text(&second), "from-a");

        let third = backend.complete(request()).await.unwrap();
        let fourth = backend.complete(request()).await.unwrap();
        assert_eq!(answer_text(&third), "from-b");
        assert_eq!(answer_text(&fourth), "from-b", "the cursor must stay on B");

        let sent = server.received_requests().await.unwrap();
        let to_a = sent
            .iter()
            .filter(|request| request.headers["chatgpt-account-id"] == "acct-a")
            .count();
        let to_b = sent
            .iter()
            .filter(|request| request.headers["chatgpt-account-id"] == "acct-b")
            .count();
        assert_eq!(to_a, 3, "two healthy calls plus the one refusal");
        assert_eq!(to_b, 2, "A must not be retried after its cooldown started");
    }

    #[tokio::test]
    async fn all_accounts_limited_surface_the_longest_retry_after() {
        let server = MockServer::start().await;
        for (account, after) in [("acct-a", "30"), ("acct-b", "120")] {
            Mock::given(method("POST"))
                .and(header("chatgpt-account-id", account))
                .respond_with(
                    ResponseTemplate::new(429)
                        .insert_header("retry-after", after)
                        .set_body_string("quota spent"),
                )
                .mount(&server)
                .await;
        }
        let backend = CodexBackend::with_credentials(
            format!("{}/codex/responses", server.uri()),
            vec![credential("acct-a"), credential("acct-b")],
        )
        .unwrap();
        let error = backend.complete(request()).await.unwrap_err();
        let text = error.to_string();
        assert!(
            text.contains("120"),
            "expected the longest retry-after: {text}"
        );
    }

    /// The serving account is persisted; a new process resumes with it even
    /// when it is not the first row in the pool.
    #[tokio::test]
    async fn a_persisted_active_account_is_resumed_on_start() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(header("chatgpt-account-id", "acct-a"))
            .respond_with(ResponseTemplate::new(200).set_body_string(sse_completion("from-a")))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(header("chatgpt-account-id", "acct-b"))
            .respond_with(ResponseTemplate::new(200).set_body_string(sse_completion("from-b")))
            .mount(&server)
            .await;

        let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&seen);
        let callback: ActiveAccountCallback = Arc::new(move |connection_id| {
            captured.lock().unwrap().push(connection_id.to_string());
        });
        // B comes first in the pool; the persisted choice is A.
        let backend = CodexBackend::with_credentials(
            format!("{}/codex/responses", server.uri()),
            vec![credential("acct-b"), credential("acct-a")],
        )
        .unwrap()
        .with_initial_active(Some("conn-acct-a".to_string()))
        .with_active_callback(callback);

        let response = backend.complete(request()).await.unwrap();
        assert_eq!(
            answer_text(&response),
            "from-a",
            "rotation must resume with the persisted account"
        );
        assert!(
            seen.lock().unwrap().is_empty(),
            "resuming the already-persisted account must not rewrite it"
        );
    }

    /// A switch driven by a rate limit persists the account that actually
    /// served the next request.
    #[tokio::test]
    async fn a_switch_persists_the_account_that_served_last() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(header("chatgpt-account-id", "acct-a"))
            .respond_with(ResponseTemplate::new(200).set_body_string(sse_completion("from-a")))
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(header("chatgpt-account-id", "acct-a"))
            .respond_with(
                ResponseTemplate::new(429)
                    .insert_header("retry-after", "30")
                    .set_body_string("quota spent"),
            )
            .with_priority(2)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(header("chatgpt-account-id", "acct-b"))
            .respond_with(ResponseTemplate::new(200).set_body_string(sse_completion("from-b")))
            .mount(&server)
            .await;

        let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&seen);
        let callback: ActiveAccountCallback = Arc::new(move |connection_id| {
            captured.lock().unwrap().push(connection_id.to_string());
        });
        let backend = CodexBackend::with_credentials(
            format!("{}/codex/responses", server.uri()),
            vec![credential("acct-a"), credential("acct-b")],
        )
        .unwrap()
        .with_active_callback(callback);

        let first = backend.complete(request()).await.unwrap();
        let second = backend.complete(request()).await.unwrap();
        assert_eq!(answer_text(&first), "from-a");
        assert_eq!(answer_text(&second), "from-b");

        let seen = seen.lock().unwrap().clone();
        assert_eq!(
            seen,
            vec!["conn-acct-a".to_string(), "conn-acct-b".to_string()],
            "each serving account must be reported once, in order"
        );
    }

    /// A 401 is refreshed once under the account's lock, the rotated refresh
    /// token reaches the persistence callback, and the request is retried with
    /// the fresh access token.
    #[tokio::test]
    async fn a_rejected_access_token_is_refreshed_once_and_retried() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(header("chatgpt-account-id", "acct-a"))
            .respond_with(ResponseTemplate::new(401).set_body_string("token expired"))
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(header("chatgpt-account-id", "acct-a"))
            .respond_with(
                ResponseTemplate::new(200).set_body_string(sse_completion("fresh-answer")),
            )
            .with_priority(2)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(wiremock::matchers::path("/oauth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "fresh",
                "refresh_token": "rotated",
                "expires_in": 3600,
            })))
            .mount(&server)
            .await;

        let mut dead = credential("acct-a");
        dead.refresh_token = Some("r1".to_string());
        let seen: RefreshLog = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&seen);
        let callback: RefreshCallback = Arc::new(move |connection_id, token, refresh, _expires| {
            captured.lock().unwrap().push((
                connection_id.to_string(),
                token.to_string(),
                refresh.map(str::to_string),
            ));
            Ok(())
        });
        let cache = quota_cache(vec![("conn-acct-a", fresh(Some(80.0), Some(80.0)))]);
        let backend =
            CodexBackend::with_credentials(format!("{}/codex/responses", server.uri()), vec![dead])
                .unwrap()
                .with_quota_cache(cache)
                .with_auth_url(server.uri())
                .with_refresh_callback(callback);

        let response = backend.complete(request()).await.unwrap();
        assert_eq!(answer_text(&response), "fresh-answer");

        {
            let seen = seen.lock().unwrap();
            assert_eq!(seen.len(), 1, "exactly one refresh");
            assert_eq!(seen[0].1, "fresh");
            assert_eq!(seen[0].2.as_deref(), Some("rotated"));
        }

        let sent = server.received_requests().await.unwrap();
        let with_fresh = sent
            .iter()
            .filter(|request| {
                request
                    .headers
                    .get("authorization")
                    .and_then(|value| value.to_str().ok())
                    == Some("Bearer fresh")
            })
            .count();
        assert_eq!(with_fresh, 1, "the retry carries the refreshed token");
    }

    /// A dead grant is quarantined; the account next to it keeps serving.
    #[tokio::test]
    async fn an_invalid_grant_disables_only_that_account() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(header("chatgpt-account-id", "acct-a"))
            .respond_with(ResponseTemplate::new(401).set_body_string("token expired"))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(header("chatgpt-account-id", "acct-b"))
            .respond_with(ResponseTemplate::new(200).set_body_string(sse_completion("from-b")))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(wiremock::matchers::path("/oauth/token"))
            .respond_with(
                ResponseTemplate::new(400).set_body_json(
                    json!({"error": "invalid_grant", "error_description": "revoked"}),
                ),
            )
            .mount(&server)
            .await;

        let mut dead = credential("acct-a");
        dead.refresh_token = Some("dead-refresh".to_string());
        let backend = CodexBackend::with_credentials(
            format!("{}/codex/responses", server.uri()),
            vec![dead, credential("acct-b")],
        )
        .unwrap()
        .with_auth_url(server.uri());

        let served = backend.complete(request()).await.unwrap();
        assert_eq!(answer_text(&served), "from-b");
        let again = backend.complete(request()).await.unwrap();
        assert_eq!(answer_text(&again), "from-b");

        let sent = server.received_requests().await.unwrap();
        let to_a = sent
            .iter()
            .filter(|request| {
                request
                    .headers
                    .get("chatgpt-account-id")
                    .and_then(|value| value.to_str().ok())
                    == Some("acct-a")
            })
            .count();
        assert_eq!(to_a, 1, "a quarantined account must not be retried");
    }

    /// A dead proxy moves to the next account (with its own egress); there is
    /// no direct fallback for the proxied account.
    #[tokio::test]
    async fn an_egress_failure_moves_to_the_next_account() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(header("chatgpt-account-id", "acct-b"))
            .respond_with(ResponseTemplate::new(200).set_body_string(sse_completion("from-b")))
            .mount(&server)
            .await;

        let mut proxied = credential("acct-a");
        proxied.proxy_url = Some("http://127.0.0.1:1".to_string());
        let backend = CodexBackend::with_credentials(
            format!("{}/codex/responses", server.uri()),
            vec![proxied, credential("acct-b")],
        )
        .unwrap();

        let served = backend.complete(request()).await.unwrap();
        assert_eq!(answer_text(&served), "from-b");
        let sent = server.received_requests().await.unwrap();
        assert_eq!(
            sent.len(),
            1,
            "A must not reach the provider over a dead proxy"
        );
    }

    #[test]
    fn tool_call_deltas_are_folded_into_one_call() {
        let mut calls = BTreeMap::new();
        merge_tool_call_deltas(
            &mut calls,
            &json!([{
                "index": 0,
                "id": "call_1",
                "function": {"name": "read_", "arguments": "{\"pa"}
            }]),
        );
        merge_tool_call_deltas(
            &mut calls,
            &json!([{
                "index": 0,
                "function": {"name": "file", "arguments": "th\":\"/x\"}"}
            }]),
        );
        let (id, name, arguments) = calls.get(&0).unwrap();
        assert_eq!(id, "call_1");
        assert_eq!(name, "read_file");
        assert_eq!(arguments, "{\"path\":\"/x\"}");
    }

    /// The router strips its attribution token, so the backend must name the
    /// account that actually served rather than let the router report the
    /// head of the pool.
    #[tokio::test]
    async fn attribution_names_the_last_served_account() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(header("chatgpt-account-id", "acct-a"))
            .respond_with(ResponseTemplate::new(200).set_body_string(sse_completion("from-a")))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(header("chatgpt-account-id", "acct-b"))
            .respond_with(ResponseTemplate::new(200).set_body_string(sse_completion("from-b")))
            .mount(&server)
            .await;
        let backend = CodexBackend::with_credentials(
            format!("{}/codex/responses", server.uri()),
            vec![credential("acct-a"), credential("acct-b")],
        )
        .unwrap();

        let _ = backend.complete(request()).await.unwrap();
        let reported = backend.attribution("router-token");
        assert_eq!(
            reported.connection_id.as_deref(),
            Some("conn-acct-a"),
            "attribution must name the serving account, not the pool head"
        );
    }

    #[test]
    fn rfc1123_dates_are_parsed() {
        assert_eq!(parse_rfc1123("Thu, 01 Jan 1970 00:00:00 GMT"), Some(0));
        assert_eq!(
            parse_rfc1123("Sun, 06 Nov 1994 08:49:37 GMT"),
            Some(784_111_777)
        );
        assert_eq!(parse_rfc1123("not a date"), None);
    }

    fn reading(
        weekly: Option<f64>,
        short: Option<f64>,
        checked_at: u64,
    ) -> crate::account_quota::Reading {
        crate::account_quota::Reading {
            weekly_remaining_pct: weekly,
            short_remaining_pct: short,
            checked_at,
            ..Default::default()
        }
    }

    fn fresh(weekly: Option<f64>, short: Option<f64>) -> crate::account_quota::Reading {
        reading(weekly, short, now_unix())
    }

    fn quota_cache(
        entries: Vec<(&str, crate::account_quota::Reading)>,
    ) -> crate::account_quota::QuotaCache {
        let cache = crate::account_quota::QuotaCache::default();
        for (key, reading) in entries {
            cache.put(key, reading);
        }
        cache
    }

    #[test]
    fn authorize_url_requests_account_selection() {
        let url = authorize_url(
            "state-1",
            "challenge",
            "http://localhost:1455/auth/callback",
            "pi",
        );
        assert!(
            url.split('&').any(|part| part == "prompt=select_account"),
            "authorize_url must force the account picker: {url}"
        );
    }

    /// A fresh weekly reading outranks the pool order: the account with the
    /// most weekly quota left serves even when it is not the cursor.
    #[tokio::test]
    async fn ranking_prefers_the_highest_fresh_weekly_remaining() {
        let server = MockServer::start().await;
        for (account, text) in [("acct-a", "from-a"), ("acct-b", "from-b")] {
            Mock::given(method("POST"))
                .and(header("chatgpt-account-id", account))
                .respond_with(ResponseTemplate::new(200).set_body_string(sse_completion(text)))
                .mount(&server)
                .await;
        }
        let cache = quota_cache(vec![
            ("conn-acct-a", fresh(Some(20.0), Some(80.0))),
            ("conn-acct-b", fresh(Some(85.0), Some(40.0))),
        ]);
        let backend = CodexBackend::with_credentials(
            format!("{}/codex/responses", server.uri()),
            vec![credential("acct-a"), credential("acct-b")],
        )
        .unwrap()
        .with_quota_cache(cache);

        let response = backend.complete(request()).await.unwrap();
        assert_eq!(answer_text(&response), "from-b");
    }

    /// After a failure the fallback is ranked again among the remaining
    /// accounts instead of blindly taking the next cursor slot.
    #[tokio::test]
    async fn fallback_ranks_the_remaining_accounts_by_weekly_remaining() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(header("chatgpt-account-id", "acct-a"))
            .respond_with(
                ResponseTemplate::new(429)
                    .insert_header("retry-after", "30")
                    .set_body_string("quota spent"),
            )
            .mount(&server)
            .await;
        for (account, text) in [("acct-b", "from-b"), ("acct-c", "from-c")] {
            Mock::given(method("POST"))
                .and(header("chatgpt-account-id", account))
                .respond_with(ResponseTemplate::new(200).set_body_string(sse_completion(text)))
                .mount(&server)
                .await;
        }
        let cache = quota_cache(vec![
            ("conn-acct-a", fresh(Some(90.0), Some(80.0))),
            ("conn-acct-b", fresh(Some(70.0), Some(80.0))),
            ("conn-acct-c", fresh(Some(40.0), Some(80.0))),
        ]);
        let backend = CodexBackend::with_credentials(
            format!("{}/codex/responses", server.uri()),
            vec![
                credential("acct-a"),
                credential("acct-b"),
                credential("acct-c"),
            ],
        )
        .unwrap()
        .with_quota_cache(cache);

        let response = backend.complete(request()).await.unwrap();
        assert_eq!(answer_text(&response), "from-b");
        let sent = server.received_requests().await.unwrap();
        let to_c = sent
            .iter()
            .filter(|request| request.headers["chatgpt-account-id"] == "acct-c")
            .count();
        assert_eq!(to_c, 0, "C has less weekly quota than B");
    }

    /// Known fresh readings rank before unknown ones, and a stale reading is
    /// treated as unknown rather than trusted forever.
    #[tokio::test]
    async fn unknown_and_stale_weekly_readings_rank_after_known_ones() {
        let server = MockServer::start().await;
        for (account, text) in [
            ("acct-a", "from-a"),
            ("acct-b", "from-b"),
            ("acct-c", "from-c"),
        ] {
            Mock::given(method("POST"))
                .and(header("chatgpt-account-id", account))
                .respond_with(ResponseTemplate::new(200).set_body_string(sse_completion(text)))
                .mount(&server)
                .await;
        }
        let cache = quota_cache(vec![
            ("conn-acct-b", reading(Some(100.0), Some(80.0), 0)),
            ("conn-acct-c", fresh(Some(5.0), Some(50.0))),
        ]);
        let backend = CodexBackend::with_credentials(
            format!("{}/codex/responses", server.uri()),
            vec![
                credential("acct-a"),
                credential("acct-b"),
                credential("acct-c"),
            ],
        )
        .unwrap()
        .with_quota_cache(cache);

        let response = backend.complete(request()).await.unwrap();
        assert_eq!(answer_text(&response), "from-c");
    }

    /// A stale exhausted reading must not remove an account from the pool.
    #[tokio::test]
    async fn stale_exhaustion_does_not_exclude_an_account() {
        let server = MockServer::start().await;
        for (account, text) in [("acct-a", "from-a"), ("acct-b", "from-b")] {
            Mock::given(method("POST"))
                .and(header("chatgpt-account-id", account))
                .respond_with(ResponseTemplate::new(200).set_body_string(sse_completion(text)))
                .mount(&server)
                .await;
        }
        let cache = quota_cache(vec![("conn-acct-a", reading(Some(0.0), Some(0.0), 0))]);
        let backend = CodexBackend::with_credentials(
            format!("{}/codex/responses", server.uri()),
            vec![credential("acct-a"), credential("acct-b")],
        )
        .unwrap()
        .with_quota_cache(cache);

        let response = backend.complete(request()).await.unwrap();
        assert_eq!(answer_text(&response), "from-a");
    }

    /// Equal weekly readings keep the persisted active account.
    #[tokio::test]
    async fn equal_weekly_readings_keep_the_persisted_active_account() {
        let server = MockServer::start().await;
        for (account, text) in [("acct-a", "from-a"), ("acct-b", "from-b")] {
            Mock::given(method("POST"))
                .and(header("chatgpt-account-id", account))
                .respond_with(ResponseTemplate::new(200).set_body_string(sse_completion(text)))
                .mount(&server)
                .await;
        }
        let cache = quota_cache(vec![
            ("conn-acct-a", fresh(Some(50.0), Some(80.0))),
            ("conn-acct-b", fresh(Some(50.0), Some(80.0))),
        ]);
        let backend = CodexBackend::with_credentials(
            format!("{}/codex/responses", server.uri()),
            vec![credential("acct-a"), credential("acct-b")],
        )
        .unwrap()
        .with_initial_active(Some("conn-acct-b".to_string()))
        .with_quota_cache(cache);

        let response = backend.complete(request()).await.unwrap();
        assert_eq!(answer_text(&response), "from-b");
    }

    #[test]
    fn explicit_round_robin_ignores_weekly_rank_but_keeps_reserve() {
        let mut backend = CodexBackend::with_credentials(
            "http://127.0.0.1:1/responses".to_string(),
            vec![
                credential("acct-a"),
                credential("acct-b"),
                credential("acct-c"),
            ],
        )
        .unwrap()
        .with_quota_cache(quota_cache(vec![
            ("conn-acct-a", fresh(Some(20.0), Some(70.0))),
            ("conn-acct-b", fresh(Some(90.0), Some(70.0))),
            ("conn-acct-c", fresh(Some(99.0), Some(5.0))),
        ]));
        backend.rotation = Rotation::RoundRobin;
        let excluded = HashSet::new();
        assert_eq!(backend.pick(&excluded), Some(0));
        assert_eq!(backend.pick(&excluded), Some(1));
        assert_eq!(backend.pick(&excluded), Some(0));
    }

    #[tokio::test]
    async fn active_account_stays_until_five_percent_despite_weekly_changes() {
        let server = MockServer::start().await;
        for (account, text) in [("acct-a", "from-a"), ("acct-b", "from-b")] {
            Mock::given(method("POST"))
                .and(header("chatgpt-account-id", account))
                .respond_with(ResponseTemplate::new(200).set_body_string(sse_completion(text)))
                .mount(&server)
                .await;
        }
        let cache = quota_cache(vec![
            ("conn-acct-a", fresh(Some(40.0), Some(70.0))),
            ("conn-acct-b", fresh(Some(90.0), Some(70.0))),
        ]);
        let mut backend = CodexBackend::with_credentials(
            format!("{}/codex/responses", server.uri()),
            vec![credential("acct-a"), credential("acct-b")],
        )
        .unwrap()
        .with_initial_active(Some("conn-acct-a".to_string()))
        .with_quota_cache(cache);

        backend.rotation = Rotation::QuotaFailover;
        let response = backend.complete(request()).await.unwrap();
        assert_eq!(answer_text(&response), "from-a");
        for left in [69.0, 60.0, 5.1] {
            backend
                .quota_cache
                .put("conn-acct-a", fresh(Some(1.0), Some(left)));
            assert_eq!(
                answer_text(&backend.complete(request()).await.unwrap()),
                "from-a"
            );
        }
        for (week, short) in [(0.0, 70.0), (40.0, 5.0), (40.0, 0.0)] {
            backend
                .quota_cache
                .put("conn-acct-a", fresh(Some(week), Some(short)));
            assert_eq!(backend.pick(&HashSet::new()), Some(1));
        }
    }

    /// Equal readings are stable: without an active preference the pool order
    /// decides, and the chosen account stays active across requests.
    #[tokio::test]
    async fn equal_weekly_readings_are_stable_without_an_active_account() {
        let server = MockServer::start().await;
        for (account, text) in [("acct-a", "from-a"), ("acct-b", "from-b")] {
            Mock::given(method("POST"))
                .and(header("chatgpt-account-id", account))
                .respond_with(ResponseTemplate::new(200).set_body_string(sse_completion(text)))
                .mount(&server)
                .await;
        }
        let cache = quota_cache(vec![
            ("conn-acct-a", fresh(Some(50.0), Some(80.0))),
            ("conn-acct-b", fresh(Some(50.0), Some(80.0))),
        ]);
        let backend = CodexBackend::with_credentials(
            format!("{}/codex/responses", server.uri()),
            vec![credential("acct-a"), credential("acct-b")],
        )
        .unwrap()
        .with_quota_cache(cache);

        let first = backend.complete(request()).await.unwrap();
        let second = backend.complete(request()).await.unwrap();
        assert_eq!(answer_text(&first), "from-a");
        assert_eq!(answer_text(&second), "from-a");
    }

    /// A fresh zero weekly reading excludes the account even though another
    /// account has no reading at all.
    #[tokio::test]
    async fn exhausted_weekly_accounts_are_excluded() {
        let server = MockServer::start().await;
        for (account, text) in [("acct-a", "from-a"), ("acct-b", "from-b")] {
            Mock::given(method("POST"))
                .and(header("chatgpt-account-id", account))
                .respond_with(ResponseTemplate::new(200).set_body_string(sse_completion(text)))
                .mount(&server)
                .await;
        }
        let cache = quota_cache(vec![("conn-acct-a", fresh(Some(0.0), Some(80.0)))]);
        let backend = CodexBackend::with_credentials(
            format!("{}/codex/responses", server.uri()),
            vec![credential("acct-a"), credential("acct-b")],
        )
        .unwrap()
        .with_quota_cache(cache);

        let response = backend.complete(request()).await.unwrap();
        assert_eq!(answer_text(&response), "from-b");
        let sent = server.received_requests().await.unwrap();
        assert!(
            sent.iter()
                .all(|request| request.headers["chatgpt-account-id"] != "acct-a"),
            "an exhausted account must not be called"
        );
    }

    /// A fresh reading below 5% on the short window is a soft-stop even when
    /// the weekly window is untouched.
    #[tokio::test]
    async fn short_window_soft_stop_excludes_an_account() {
        let server = MockServer::start().await;
        for (account, text) in [("acct-a", "from-a"), ("acct-b", "from-b")] {
            Mock::given(method("POST"))
                .and(header("chatgpt-account-id", account))
                .respond_with(ResponseTemplate::new(200).set_body_string(sse_completion(text)))
                .mount(&server)
                .await;
        }
        let cache = quota_cache(vec![
            ("conn-acct-a", fresh(Some(95.0), Some(4.0))),
            ("conn-acct-b", fresh(Some(10.0), Some(50.0))),
        ]);
        let backend = CodexBackend::with_credentials(
            format!("{}/codex/responses", server.uri()),
            vec![credential("acct-a"), credential("acct-b")],
        )
        .unwrap()
        .with_quota_cache(cache);

        let response = backend.complete(request()).await.unwrap();
        assert_eq!(answer_text(&response), "from-b");
    }

    /// The serving account also reserves the last 5%.
    #[tokio::test]
    async fn active_account_pauses_at_95_percent_used() {
        let server = MockServer::start().await;
        let reset = (now_unix() + 3600).to_string();
        Mock::given(method("POST"))
            .and(header("chatgpt-account-id", "acct-a"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("x-codex-primary-used-percent", "95")
                    .insert_header("x-codex-primary-reset-at", reset.as_str())
                    .set_body_string(sse_completion("from-a")),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(header("chatgpt-account-id", "acct-b"))
            .respond_with(ResponseTemplate::new(200).set_body_string(sse_completion("from-b")))
            .mount(&server)
            .await;
        let backend = CodexBackend::with_credentials(
            format!("{}/codex/responses", server.uri()),
            vec![credential("acct-a"), credential("acct-b")],
        )
        .unwrap();

        let first = backend.complete(request()).await.unwrap();
        let second = backend.complete(request()).await.unwrap();
        assert_eq!(answer_text(&first), "from-a");
        assert_eq!(answer_text(&second), "from-b");
    }

    /// Cooldown, re-login quarantine and fail-closed egress stay ahead of the
    /// quota ranking.
    #[tokio::test]
    async fn health_gates_override_even_the_best_quota() {
        let server = MockServer::start().await;
        for (account, text) in [("acct-a", "from-a"), ("acct-b", "from-b")] {
            Mock::given(method("POST"))
                .and(header("chatgpt-account-id", account))
                .respond_with(ResponseTemplate::new(200).set_body_string(sse_completion(text)))
                .mount(&server)
                .await;
        }
        let make = |guard: fn(&CodexBackend)| {
            let cache = quota_cache(vec![
                ("conn-acct-a", fresh(Some(100.0), Some(80.0))),
                ("conn-acct-b", fresh(Some(10.0), Some(80.0))),
            ]);
            let backend = CodexBackend::with_credentials(
                format!("{}/codex/responses", server.uri()),
                vec![credential("acct-a"), credential("acct-b")],
            )
            .unwrap()
            .with_quota_cache(cache);
            guard(&backend);
            backend
        };

        let cooling = make(|backend| backend.mark_cooldown(0, 600));
        assert_eq!(
            answer_text(&cooling.complete(request()).await.unwrap()),
            "from-b"
        );

        let relogin = make(|backend| backend.edit_health(0, |health| health.needs_relogin = true));
        assert_eq!(
            answer_text(&relogin.complete(request()).await.unwrap()),
            "from-b"
        );

        let egress = make(|backend| backend.edit_health(0, |health| health.proxy_down = true));
        assert_eq!(
            answer_text(&egress.complete(request()).await.unwrap()),
            "from-b"
        );

        let sent = server.received_requests().await.unwrap();
        let to_a = sent
            .iter()
            .filter(|request| request.headers["chatgpt-account-id"] == "acct-a")
            .count();
        assert_eq!(to_a, 0, "a gated account must not be called");
    }
}
