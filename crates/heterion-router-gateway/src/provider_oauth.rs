//! Generic OAuth/PKCE connection login routes.
//!
//! Providers are advertised through GET /api/connections/oauth/providers and
//! share one Codex-compatible JSON shape for start, status and cancel. Codex
//! keeps its existing static routes; this module only registers the generic
//! /api/connections/oauth/{provider}/... routes and delegates Codex to the
//! existing admin handlers, so no Codex flow is duplicated here.
//!
//! OpenRouter is the second supported provider. Its flow is the public OAuth
//! PKCE flow documented at https://openrouter.ai/docs/guides/overview/auth/oauth.
//!
//! Authorization happens at https://openrouter.ai/auth with callback_url,
//! code_challenge, code_challenge_method=S256 and state (OpenRouter echoes
//! state back). The single-use, 10-minute code is exchanged at
//! https://openrouter.ai/api/v1/auth/keys for a user-controlled API key.
//!
//! Hosts are fixed constants (no environment override), the callback listener
//! is loopback only on an ephemeral port, the PKCE verifier never leaves the
//! process, state is checked in constant time, the callback is accepted once,
//! and the minted key is stored encrypted in a new connection row without
//! touching existing accounts.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use heterion_router_crypto::{FieldCrypto, load_secret};
use heterion_router_db::{Db, repos};
use heterion_router_http::{HttpClient, HttpTimeouts};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use crate::auth::ManageAuthenticated;
use crate::{AppState, GatewayState, JsonBody};

/// Fixed OpenRouter authorization endpoint (public OAuth PKCE documentation).
const OPENROUTER_AUTH_URL: &str = "https://openrouter.ai/auth";
/// Fixed OpenRouter code-for-key exchange endpoint.
const OPENROUTER_TOKEN_URL: &str = "https://openrouter.ai/api/v1/auth/keys";
/// Loopback callback path placed in callback_url.
const CALLBACK_PATH: &str = "/auth/callback";
/// Pending login lifetime; OpenRouter authorization codes expire after 10 minutes.
const LOGIN_TTL_SECS: u64 = 10 * 60;
/// HTTP budget for the token exchange and callback reads.
const HTTP_TIMEOUT_SECS: u64 = 30;
/// Bound on retained OpenRouter login records so repeated starts cannot grow memory.
const MAX_PENDING_LOGINS: usize = 16;
/// Priority a new connection row gets (matches POST /api/connections default).
const DEFAULT_CONNECTION_PRIORITY: i64 = 10;

/// OAuth login routes shared by all supported providers.
///
/// The static Codex routes registered in lib.rs take precedence when both
/// routers are merged; the generic handlers below still delegate Codex to the
/// existing admin handlers when this router is mounted on its own.
pub fn routes() -> Router<GatewayState> {
    Router::new()
        .route("/api/connections/oauth/providers", get(list_providers))
        .route("/api/connections/oauth/{provider}/start", post(start_login))
        .route(
            "/api/connections/oauth/{provider}/{login_id}",
            get(login_status),
        )
        .route(
            "/api/connections/oauth/{provider}/{login_id}/cancel",
            post(cancel_login),
        )
}

#[derive(Debug, Deserialize)]
struct StartOAuthBody {
    /// browser (default) for OpenRouter; browser or device_code for Codex.
    method: Option<String>,
    /// Operator label for the new connection.
    name: Option<String>,
    /// Pinned egress for this login and its exchange (Codex and OpenRouter).
    proxy_url: Option<String>,
    /// Documented OpenRouter workspace preselection (UUID).
    workspace_id: Option<String>,
    /// Documented OpenRouter required workspace (UUID).
    required_workspace_id: Option<String>,
}

async fn list_providers(_auth: ManageAuthenticated) -> Json<Value> {
    Json(json!({ "providers": ["codex", "openrouter"] }))
}

async fn start_login(
    State(state): State<AppState>,
    auth: ManageAuthenticated,
    Path(provider): Path<String>,
    JsonBody(body): JsonBody<StartOAuthBody>,
) -> Response {
    match provider.as_str() {
        "codex" => crate::admin::start_codex_login(
            State(state),
            auth,
            JsonBody(crate::admin::StartCodexLoginBody {
                method: body.method,
                name: body.name,
                proxy_url: body.proxy_url,
            }),
        )
        .await
        .into_response(),
        "openrouter" => start_openrouter_login(&state, body).await,
        other => error_response(
            StatusCode::NOT_FOUND,
            format!("unknown OAuth provider: {other}"),
        ),
    }
}

async fn login_status(
    State(state): State<AppState>,
    auth: ManageAuthenticated,
    Path((provider, login_id)): Path<(String, String)>,
) -> Response {
    match provider.as_str() {
        "codex" => crate::admin::codex_login_status(State(state), auth, Path(login_id))
            .await
            .into_response(),
        "openrouter" => openrouter_status(&state, &login_id),
        other => error_response(
            StatusCode::NOT_FOUND,
            format!("unknown OAuth provider: {other}"),
        ),
    }
}

async fn cancel_login(
    State(state): State<AppState>,
    auth: ManageAuthenticated,
    Path((provider, login_id)): Path<(String, String)>,
) -> Response {
    match provider.as_str() {
        "codex" => crate::admin::cancel_codex_login(State(state), auth, Path(login_id))
            .await
            .into_response(),
        "openrouter" => cancel_openrouter_login(&state, &login_id),
        other => error_response(
            StatusCode::NOT_FOUND,
            format!("unknown OAuth provider: {other}"),
        ),
    }
}

fn error_response(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({ "error": message.into() }))).into_response()
}

fn openrouter_configured(state: &AppState) -> bool {
    state.db.is_some() && storage_crypto(state).is_some()
}

/// Resolve the field crypto exactly like the existing connection storage:
/// the attached state key first, then STORAGE_ENCRYPTION_KEY / data-dir .env.
/// Without a key the login fails closed and stores nothing.
fn storage_crypto(state: &AppState) -> Option<Arc<FieldCrypto>> {
    if let Some(crypto) = state.crypto.as_ref() {
        return Some(Arc::clone(crypto));
    }
    load_secret(state.data_dir.as_deref())
        .and_then(|secret| FieldCrypto::from_secret(&secret))
        .map(Arc::new)
}

fn openrouter_status(state: &AppState, login_id: &str) -> Response {
    if !openrouter_configured(state) {
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "OpenRouter login is not configured",
        );
    }
    let Some(snapshot) = lookup_login(login_id).map(|login| login.snapshot()) else {
        return error_response(StatusCode::NOT_FOUND, "login not found");
    };
    let restart_required = snapshot.state == "connected";
    (
        StatusCode::OK,
        Json(json!({
            "login_id": snapshot.login_id,
            "method": "browser",
            "state": snapshot.state,
            "connection_id": snapshot.connection_id,
            "email": Value::Null,
            "plan_type": Value::Null,
            "error": snapshot.error,
            "expires_at": snapshot.expires_at,
            "restart_required": restart_required,
        })),
    )
        .into_response()
}

fn cancel_openrouter_login(state: &AppState, login_id: &str) -> Response {
    if !openrouter_configured(state) {
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "OpenRouter login is not configured",
        );
    }
    let Some(login) = lookup_login(login_id) else {
        return error_response(StatusCode::NOT_FOUND, "login not found");
    };
    login.cancel();
    (
        StatusCode::OK,
        Json(json!({ "status": "cancelled", "login_id": login_id })),
    )
        .into_response()
}

async fn start_openrouter_login(state: &AppState, body: StartOAuthBody) -> Response {
    start_openrouter_login_with_token_url(state, body, OPENROUTER_TOKEN_URL).await
}

/// Start an OpenRouter PKCE login. The token URL is a parameter only so tests
/// can point the exchange at a local mock; production always passes the fixed
/// OPENROUTER_TOKEN_URL above.
async fn start_openrouter_login_with_token_url(
    state: &AppState,
    body: StartOAuthBody,
    token_url: &str,
) -> Response {
    let method = body
        .method
        .as_deref()
        .map(str::trim)
        .filter(|method| !method.is_empty())
        .unwrap_or("browser");
    if method != "browser" {
        return error_response(
            StatusCode::BAD_REQUEST,
            format!("unknown login method: {method}"),
        );
    }
    let workspace_id = workspace_selector(body.workspace_id.as_deref(), "workspace_id");
    let required_workspace_id = workspace_selector(
        body.required_workspace_id.as_deref(),
        "required_workspace_id",
    );
    let (workspace_id, required_workspace_id) = match (workspace_id, required_workspace_id) {
        (Ok(workspace), Ok(required)) => (workspace, required),
        (Err(message), _) | (_, Err(message)) => {
            return error_response(StatusCode::BAD_REQUEST, message);
        }
    };
    let name = body
        .name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string);
    let proxy_url = body
        .proxy_url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .map(str::to_string);
    let Some(db) = state.db.as_ref().map(Arc::clone) else {
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "OpenRouter login is not configured: database unavailable",
        );
    };
    let Some(crypto) = storage_crypto(state) else {
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "storage encryption is not configured: set STORAGE_ENCRYPTION_KEY in the \
             environment or in the data directory .env file",
        );
    };
    let http = match HttpClient::with_proxy(
        HttpTimeouts::uniform(Duration::from_secs(HTTP_TIMEOUT_SECS)),
        proxy_url.as_deref(),
    ) {
        Ok(http) => http,
        Err(_) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "proxy_url is not a valid proxy URL",
            );
        }
    };
    let listener = match TcpListener::bind(("127.0.0.1", 0)).await {
        Ok(listener) => listener,
        Err(error) => {
            return error_response(
                StatusCode::CONFLICT,
                format!("OpenRouter OAuth callback port is unavailable: {error}"),
            );
        }
    };
    let port = match listener.local_addr() {
        Ok(addr) => addr.port(),
        Err(error) => {
            return error_response(
                StatusCode::CONFLICT,
                format!("OpenRouter OAuth callback port is unavailable: {error}"),
            );
        }
    };
    let redirect_uri = format!("http://localhost:{port}{CALLBACK_PATH}");
    let (verifier, challenge) = crate::codex::pkce_pair();
    let state_param = crate::codex::random_hex(16);
    let login_id = format!("orlogin-{}", crate::codex::random_hex(12));
    let auth_url = openrouter_authorize_url(
        &state_param,
        &challenge,
        &redirect_uri,
        workspace_id.as_deref(),
        required_workspace_id.as_deref(),
    );
    let created_unix = now_unix();
    let expires_unix = created_unix + LOGIN_TTL_SECS;
    let expires_at = epoch_rfc3339(expires_unix);
    let pending = Arc::new(OpenRouterLogin {
        id: login_id.clone(),
        state: state_param,
        verifier,
        name,
        proxy_url,
        created_unix,
        expires_unix,
        expires_at: expires_at.clone(),
        status: Mutex::new(OpenRouterStatus::default()),
        cancel: tokio::sync::Notify::new(),
        consumed: AtomicBool::new(false),
        http,
    });
    if !register_pending(Arc::clone(&pending)) {
        return error_response(StatusCode::CONFLICT, "too many pending OpenRouter logins");
    }
    let token_url = token_url.to_string();
    tokio::spawn(async move {
        run_openrouter_browser(pending, listener, db, crypto, token_url).await;
    });
    (
        StatusCode::OK,
        Json(json!({
            "login_id": login_id,
            "method": "browser",
            "auth_url": auth_url,
            "user_code": Value::Null,
            "verification_uri": Value::Null,
            "expires_at": expires_at,
        })),
    )
        .into_response()
}

fn workspace_selector(raw: Option<&str>, field: &str) -> Result<Option<String>, String> {
    let Some(value) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    if !is_uuid(value) {
        return Err(format!("{field} must be a UUID"));
    }
    Ok(Some(value.to_string()))
}

fn is_uuid(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (index, byte) in bytes.iter().enumerate() {
        let valid = if matches!(index, 8 | 13 | 18 | 23) {
            *byte == b'-'
        } else {
            byte.is_ascii_hexdigit()
        };
        if !valid {
            return false;
        }
    }
    true
}

fn openrouter_authorize_url(
    state: &str,
    challenge: &str,
    redirect_uri: &str,
    workspace_id: Option<&str>,
    required_workspace_id: Option<&str>,
) -> String {
    let mut url = format!(
        "{OPENROUTER_AUTH_URL}?callback_url={}&code_challenge={}&code_challenge_method=S256&state={}",
        urlencode(redirect_uri),
        urlencode(challenge),
        urlencode(state),
    );
    if let Some(workspace) = workspace_id {
        url.push_str("&workspace_id=");
        url.push_str(&urlencode(workspace));
    }
    if let Some(workspace) = required_workspace_id {
        url.push_str("&required_workspace_id=");
        url.push_str(&urlencode(workspace));
    }
    url
}

fn urlencode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

#[derive(Debug, Clone, PartialEq)]
enum OpenRouterState {
    Pending,
    Connected,
    Failed(String),
    Cancelled,
    Expired,
}

impl OpenRouterState {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Connected => "connected",
            Self::Failed(_) => "failed",
            Self::Cancelled => "cancelled",
            Self::Expired => "expired",
        }
    }
}

#[derive(Debug, Clone)]
struct OpenRouterStatus {
    state: OpenRouterState,
    connection_id: Option<String>,
}

impl Default for OpenRouterStatus {
    fn default() -> Self {
        Self {
            state: OpenRouterState::Pending,
            connection_id: None,
        }
    }
}

#[derive(Debug, Clone)]
struct OpenRouterSnapshot {
    login_id: String,
    state: String,
    connection_id: Option<String>,
    error: Option<String>,
    expires_at: String,
}

struct OpenRouterLogin {
    id: String,
    state: String,
    verifier: String,
    name: Option<String>,
    proxy_url: Option<String>,
    created_unix: u64,
    expires_unix: u64,
    expires_at: String,
    status: Mutex<OpenRouterStatus>,
    cancel: tokio::sync::Notify,
    consumed: AtomicBool,
    http: HttpClient,
}

impl OpenRouterLogin {
    fn snapshot(&self) -> OpenRouterSnapshot {
        let now = now_unix();
        let mut status = self
            .status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if matches!(status.state, OpenRouterState::Pending) && now >= self.expires_unix {
            status.state = OpenRouterState::Expired;
        }
        OpenRouterSnapshot {
            login_id: self.id.clone(),
            state: status.state.as_str().to_string(),
            connection_id: status.connection_id.clone(),
            error: match &status.state {
                OpenRouterState::Failed(reason) => Some(reason.clone()),
                _ => None,
            },
            expires_at: self.expires_at.clone(),
        }
    }

    fn is_pending(&self) -> bool {
        matches!(
            self.status
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .state,
            OpenRouterState::Pending
        )
    }

    fn is_expired_pending(&self, now: u64) -> bool {
        let status = self
            .status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        matches!(status.state, OpenRouterState::Pending) && now >= self.expires_unix
    }

    fn is_cancelled(&self) -> bool {
        matches!(
            self.status
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .state,
            OpenRouterState::Cancelled
        )
    }

    fn expire_if_pending(&self) {
        let mut status = self
            .status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if matches!(status.state, OpenRouterState::Pending) {
            status.state = OpenRouterState::Expired;
        }
    }

    fn fail_if_pending(&self, reason: String) {
        let mut status = self
            .status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if matches!(status.state, OpenRouterState::Pending) {
            status.state = OpenRouterState::Failed(reason);
        }
    }

    fn cancel(&self) {
        {
            let mut status = self
                .status
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if matches!(status.state, OpenRouterState::Pending) {
                status.state = OpenRouterState::Cancelled;
            }
        }
        self.cancel.notify_one();
    }

    /// Save the exchanged key and mark the login connected only while it is
    /// still pending. Holding the status lock across the synchronous save keeps
    /// a concurrent cancel from reporting a half-finished login.
    fn finish(&self, db: &Db, crypto: &FieldCrypto, api_key: &str) -> Result<String, String> {
        let mut status = self
            .status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !matches!(status.state, OpenRouterState::Pending) {
            return Err("login is no longer pending".to_string());
        }
        let connection_id = save_openrouter_connection(
            db,
            crypto,
            self.name.as_deref(),
            api_key,
            self.proxy_url.as_deref(),
        )?;
        status.state = OpenRouterState::Connected;
        status.connection_id = Some(connection_id.clone());
        Ok(connection_id)
    }
}

static LOGINS: LazyLock<Mutex<HashMap<String, Arc<OpenRouterLogin>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn lock_logins() -> std::sync::MutexGuard<'static, HashMap<String, Arc<OpenRouterLogin>>> {
    LOGINS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn lookup_login(login_id: &str) -> Option<Arc<OpenRouterLogin>> {
    lock_logins().get(login_id).cloned()
}

fn register_pending(pending: Arc<OpenRouterLogin>) -> bool {
    let mut entries = lock_logins();
    let now = now_unix();
    entries.retain(|_, login| !login.is_expired_pending(now));
    if entries.len() >= MAX_PENDING_LOGINS {
        let oldest_terminal = entries
            .iter()
            .filter(|(_, login)| !login.is_pending())
            .min_by_key(|(_, login)| login.created_unix)
            .map(|(id, _)| id.clone());
        let Some(id) = oldest_terminal else {
            return false;
        };
        entries.remove(&id);
    }
    entries.insert(pending.id.clone(), pending);
    true
}

async fn run_openrouter_browser(
    pending: Arc<OpenRouterLogin>,
    listener: TcpListener,
    db: Arc<Db>,
    crypto: Arc<FieldCrypto>,
    token_url: String,
) {
    let deadline = Instant::now() + Duration::from_secs(LOGIN_TTL_SECS);
    let work = async {
        loop {
            if pending.is_cancelled() {
                return;
            }
            if now_unix() >= pending.expires_unix {
                pending.expire_if_pending();
                return;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                pending.expire_if_pending();
                return;
            }
            let accepted = tokio::time::timeout(remaining, listener.accept()).await;
            let Ok(Ok((mut socket, _))) = accepted else {
                pending.expire_if_pending();
                return;
            };
            let request = tokio::time::timeout(Duration::from_secs(10), read_request(&mut socket))
                .await
                .unwrap_or(None);
            let Some(request) = request else {
                let _ = respond(&mut socket, 400, "bad request").await;
                continue;
            };
            if !request.starts_with("GET ") {
                let _ = respond(&mut socket, 400, "bad request").await;
                continue;
            }
            let (path, query) = split_target(&request);
            if path != CALLBACK_PATH {
                let _ = respond(&mut socket, 404, "not found").await;
                continue;
            }
            if pending.is_cancelled() {
                let _ = respond(&mut socket, 400, "login was cancelled").await;
                return;
            }
            if now_unix() >= pending.expires_unix {
                pending.expire_if_pending();
                let _ = respond(&mut socket, 400, "login has expired").await;
                return;
            }
            let got_state = query.get("state").map(String::as_str).unwrap_or_default();
            if !constant_time_eq(got_state.as_bytes(), pending.state.as_bytes()) {
                let _ = respond(&mut socket, 400, "invalid state").await;
                continue;
            }
            if let Some(error) = query
                .get("error")
                .map(String::as_str)
                .filter(|value| !value.is_empty())
            {
                pending.fail_if_pending(format!("OpenRouter authorization failed: {error}"));
                let _ = respond(&mut socket, 400, "authorization was not granted").await;
                return;
            }
            let Some(code) = query
                .get("code")
                .map(String::as_str)
                .filter(|value| !value.is_empty())
            else {
                let _ = respond(&mut socket, 400, "missing code").await;
                continue;
            };
            if pending.consumed.swap(true, Ordering::SeqCst) {
                let _ = respond(&mut socket, 400, "login already completed").await;
                return;
            }
            match exchange_openrouter_code(&token_url, &pending.http, code, &pending.verifier).await
            {
                Ok(api_key) => match pending.finish(&db, &crypto, &api_key) {
                    Ok(_) => {
                        let _ = respond(
                            &mut socket,
                            200,
                            "OpenRouter account connected. You can close this window.",
                        )
                        .await;
                    }
                    Err(reason) => {
                        pending.fail_if_pending(reason);
                        let _ = respond(&mut socket, 500, "could not store the account").await;
                    }
                },
                Err(reason) => {
                    pending.fail_if_pending(reason);
                    let _ = respond(&mut socket, 502, "token exchange failed").await;
                }
            }
            return;
        }
    };
    tokio::select! {
        biased;
        _ = pending.cancel.notified() => {}
        _ = tokio::time::sleep(Duration::from_secs(LOGIN_TTL_SECS)) => {
            pending.expire_if_pending();
        }
        _ = work => {}
    }
}

async fn exchange_openrouter_code(
    token_url: &str,
    http: &HttpClient,
    code: &str,
    verifier: &str,
) -> Result<String, String> {
    let payload: Value = http
        .post_json(
            token_url,
            None,
            &json!({
                "code": code,
                "code_verifier": verifier,
                "code_challenge_method": "S256",
            }),
        )
        .await
        .map_err(|error| error.to_string())?
        .json()
        .await
        .map_err(|error| error.to_string())?;
    payload
        .get("key")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|key| !key.is_empty())
        .map(str::to_string)
        .ok_or_else(|| "OpenRouter token exchange returned no key".to_string())
}

/// Store the OpenRouter OAuth result as a brand-new connection row.
///
/// The OAuth exchange returns only an API key, with no account identity, so
/// the router never guesses which existing row belongs to it: it allocates a
/// fresh id and leaves every existing connection untouched. The key (and an
/// optional pinned proxy URL) goes through the existing field encryption.
fn save_openrouter_connection(
    db: &Db,
    crypto: &FieldCrypto,
    name: Option<&str>,
    api_key: &str,
    proxy_url: Option<&str>,
) -> Result<String, String> {
    if api_key.trim().is_empty() {
        return Err("OpenRouter returned an empty API key".to_string());
    }
    let guard = db.connection();
    let row_id = allocate_openrouter_id(&guard)?;
    let suffix: String = row_id.chars().skip("openrouter-".len()).take(8).collect();
    let default_name = format!("OpenRouter {suffix}");
    let display_name = name
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .unwrap_or(default_name);
    let mut sidecar = Map::new();
    sidecar.insert("login_method".to_string(), json!("browser"));
    sidecar.insert("oauth_pkce".to_string(), json!(true));
    if let Some(proxy) = proxy_url {
        sidecar.insert(
            "proxy_summary".to_string(),
            crate::admin::masked_proxy_summary(proxy),
        );
    }
    let row = repos::ConnectionRow {
        id: row_id.clone(),
        provider: "openrouter".to_string(),
        auth_type: Some("apikey".to_string()),
        name: Some(display_name),
        email: None,
        priority: DEFAULT_CONNECTION_PRIORITY,
        is_active: true,
        access_token: None,
        refresh_token: None,
        expires_at: None,
        api_key: Some(crypto.encrypt(api_key)),
        proxy_url: proxy_url.map(|proxy| crypto.encrypt(proxy)),
        proxy_enabled: true,
        provider_specific_data: Some(Value::Object(sidecar).to_string()),
    };
    repos::upsert_connection(&guard, &row).map_err(|error| error.to_string())?;
    Ok(row_id)
}

fn allocate_openrouter_id(conn: &rusqlite::Connection) -> Result<String, String> {
    for _ in 0..3 {
        let candidate = format!("openrouter-{}", crate::codex::random_hex(16));
        let taken = repos::get_connection(conn, &candidate)
            .map_err(|error| error.to_string())?
            .is_some();
        if !taken {
            return Ok(candidate);
        }
    }
    Err("could not allocate a unique connection id".to_string())
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

fn epoch_rfc3339(epoch: u64) -> String {
    let days = (epoch / 86_400) as i64;
    let seconds = epoch % 86_400;
    let (year, month, day) = crate::codex::civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.000Z",
        seconds / 3600,
        (seconds % 3600) / 60,
        seconds % 60
    )
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut difference = 0u8;
    for (left, right) in left.iter().zip(right) {
        difference |= left ^ right;
    }
    difference == 0
}

async fn read_request(socket: &mut tokio::net::TcpStream) -> Option<String> {
    let mut buffer = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        let read = socket.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if buffer.windows(4).any(|window| window == b"\r\n\r\n") {
            return String::from_utf8(buffer).ok();
        }
        if buffer.len() > 16 * 1024 {
            return None;
        }
    }
}

fn split_target(request: &str) -> (String, HashMap<String, String>) {
    let line = request.lines().next().unwrap_or_default();
    let mut parts = line.split_whitespace();
    let _method = parts.next();
    let target = parts.next().unwrap_or("/");
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    (path.to_string(), parse_query(query))
}

fn parse_query(query: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for pair in query.split('&').filter(|pair| !pair.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        out.insert(percent_decode(key), percent_decode(value));
    }
    out
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let high = (bytes[index + 1] as char).to_digit(16);
            let low = (bytes[index + 2] as char).to_digit(16);
            if let (Some(high), Some(low)) = (high, low) {
                out.push((high * 16 + low) as u8);
                index += 3;
                continue;
            }
        }
        out.push(if bytes[index] == b'+' {
            b' '
        } else {
            bytes[index]
        });
        index += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

async fn respond(
    socket: &mut tokio::net::TcpStream,
    status: u16,
    message: &'static str,
) -> std::io::Result<()> {
    let body = format!(
        "<!doctype html><meta charset=\"utf-8\"><title>Heterion Router login</title>\
         <body style=\"font-family:system-ui;padding:2rem\"><p>{message}</p></body>"
    );
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        _ => "Error",
    };
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\ncontent-type: text/html; charset=utf-8\r\n\
         content-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    socket.write_all(response.as_bytes()).await?;
    socket.shutdown().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{Body, to_bytes};
    use axum::http::Request;
    use heterion_router_crypto::FieldCrypto;
    use tower::ServiceExt;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use crate::backend::EchoBackend;
    use crate::codex_login::CodexLoginManager;
    use crate::credentials;

    const TEST_SECRET: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const WORKSPACE: &str = "123e4567-e89b-12d3-a456-426614174000";

    fn test_state() -> (AppState, Arc<Db>, FieldCrypto) {
        let db = Arc::new(Db::open_in_memory().unwrap());
        db.migrate().unwrap();
        let crypto = FieldCrypto::from_secret(TEST_SECRET).unwrap();
        let state = AppState::with_db(Arc::new(EchoBackend), db.clone())
            .with_crypto(Some(Arc::new(crypto.clone())));
        (state, db, crypto)
    }

    fn test_router(state: AppState) -> Router {
        routes().with_state(state)
    }

    async fn request_json(
        app: &Router,
        method: &str,
        uri: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder().method(method).uri(uri);
        let body = match body {
            Some(value) => {
                builder = builder.header("content-type", "application/json");
                Body::from(value.to_string())
            }
            None => Body::empty(),
        };
        let response = app
            .clone()
            .oneshot(builder.body(body).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, json)
    }

    async fn json_body(response: Response) -> (StatusCode, Value) {
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    fn callback_port(callback_url: &str) -> u16 {
        let authority = callback_url
            .strip_prefix("http://localhost:")
            .expect("loopback callback URL");
        authority.split('/').next().unwrap().parse().unwrap()
    }

    async fn send_callback_maybe(port: u16, target: &str) -> Option<String> {
        let mut socket = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .ok()?;
        let request =
            format!("GET {target} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
        socket.write_all(request.as_bytes()).await.ok()?;
        let mut response = String::new();
        socket.read_to_string(&mut response).await.ok()?;
        Some(response)
    }

    async fn send_callback(port: u16, target: &str) -> String {
        send_callback_maybe(port, target).await.unwrap_or_default()
    }

    fn openrouter_body(name: &str, workspace_id: Option<&str>) -> StartOAuthBody {
        StartOAuthBody {
            method: Some("browser".to_string()),
            name: Some(name.to_string()),
            proxy_url: None,
            workspace_id: workspace_id.map(str::to_string),
            required_workspace_id: None,
        }
    }

    /// The advertised list is the Codex-compatible array the dashboard reads,
    /// and every OAuth route requires a manage-scoped caller.
    #[tokio::test]
    async fn oauth_routes_list_providers_and_require_manage_auth() {
        let (state, _db, _crypto) = test_state();
        let app = test_router(state.clone());
        let (status, body) =
            request_json(&app, "GET", "/api/connections/oauth/providers", None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let providers: Vec<&str> = body["providers"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(providers.contains(&"codex"), "{providers:?}");
        assert!(providers.contains(&"openrouter"), "{providers:?}");

        let locked = test_router(state.clone().with_require_auth(true));
        let (status, body) =
            request_json(&locked, "GET", "/api/connections/oauth/providers", None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        let (status, body) = request_json(
            &locked,
            "POST",
            "/api/connections/oauth/openrouter/start",
            Some(json!({"method": "browser"})),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    }

    /// OpenRouter endpoints are the documented fixed hosts, with PKCE S256,
    /// the loopback callback, echoed state and optional workspace selection.
    #[test]
    fn openrouter_authorize_url_uses_fixed_host_and_documented_parameters() {
        assert_eq!(OPENROUTER_AUTH_URL, "https://openrouter.ai/auth");
        assert_eq!(
            OPENROUTER_TOKEN_URL,
            "https://openrouter.ai/api/v1/auth/keys"
        );
        let url = openrouter_authorize_url(
            "abc123",
            "challenge_-1",
            "http://localhost:5000/auth/callback",
            Some(WORKSPACE),
            Some("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"),
        );
        assert!(url.starts_with("https://openrouter.ai/auth?"), "{url}");
        let (_, query) = url.split_once('?').unwrap();
        let params = parse_query(query);
        assert_eq!(
            params.get("callback_url").map(String::as_str),
            Some("http://localhost:5000/auth/callback")
        );
        assert_eq!(
            params.get("code_challenge").map(String::as_str),
            Some("challenge_-1")
        );
        assert_eq!(
            params.get("code_challenge_method").map(String::as_str),
            Some("S256")
        );
        assert_eq!(params.get("state").map(String::as_str), Some("abc123"));
        assert_eq!(
            params.get("workspace_id").map(String::as_str),
            Some(WORKSPACE)
        );
        assert_eq!(
            params.get("required_workspace_id").map(String::as_str),
            Some("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee")
        );
        assert!(!url.contains("code_verifier"));
        assert!(is_uuid(WORKSPACE));
        assert!(!is_uuid("not-a-uuid"));
        assert!(!is_uuid("../../etc/passwd"));
    }

    /// Invalid input is rejected before any login exists, and a gateway with
    /// no database fails closed with 503 instead of inventing storage.
    #[tokio::test]
    async fn openrouter_start_validates_input_and_fails_closed() {
        let (state, _db, _crypto) = test_state();
        let app = test_router(state);
        let (status, _) = request_json(
            &app,
            "POST",
            "/api/connections/oauth/unknown/start",
            Some(json!({"method": "browser"})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, body) = request_json(
            &app,
            "POST",
            "/api/connections/oauth/openrouter/start",
            Some(json!({"method": "device_code"})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        let (status, body) = request_json(
            &app,
            "POST",
            "/api/connections/oauth/openrouter/start",
            Some(json!({"method": "browser", "workspace_id": "not-a-uuid"})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        let (status, body) = request_json(
            &app,
            "POST",
            "/api/connections/oauth/openrouter/start",
            Some(json!({"method": "browser", "required_workspace_id": "../../evil"})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        let (status, body) = request_json(
            &app,
            "GET",
            "/api/connections/oauth/unknown/orlogin-missing",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

        let bare = test_router(AppState::new(Arc::new(EchoBackend)));
        let (status, body) = request_json(
            &bare,
            "POST",
            "/api/connections/oauth/openrouter/start",
            Some(json!({"method": "browser"})),
        )
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    }

    /// Full loopback PKCE flow against a mock OpenRouter token endpoint:
    /// wrong state is rejected without consuming the login, the valid callback
    /// exchanges once, stores the key encrypted in a new row, leaves existing
    /// accounts untouched, and cannot be replayed.
    #[tokio::test]
    async fn openrouter_callback_exchanges_once_and_stores_encrypted_key() {
        let (state, db, crypto) = test_state();
        {
            let guard = db.connection();
            repos::upsert_connection(
                &guard,
                &repos::ConnectionRow {
                    id: "existing-openrouter".to_string(),
                    provider: "openrouter".to_string(),
                    auth_type: Some("apikey".to_string()),
                    name: Some("Existing".to_string()),
                    email: None,
                    priority: 5,
                    is_active: true,
                    access_token: None,
                    refresh_token: None,
                    expires_at: None,
                    api_key: Some(crypto.encrypt("existing-key")),
                    proxy_url: None,
                    proxy_enabled: true,
                    provider_specific_data: None,
                },
            )
            .unwrap();
        }
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/v1/auth/keys"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "key": "sk-or-test-key"
            })))
            .expect(1)
            .mount(&server)
            .await;
        let token_url = format!("{}/api/v1/auth/keys", server.uri());
        let started = start_openrouter_login_with_token_url(
            &state,
            openrouter_body("OpenRouter Test", Some(WORKSPACE)),
            &token_url,
        )
        .await;
        let (status, start) = json_body(started).await;
        assert_eq!(status, StatusCode::OK, "{start}");
        for field in [
            "login_id",
            "method",
            "auth_url",
            "user_code",
            "verification_uri",
            "expires_at",
        ] {
            assert!(start.get(field).is_some(), "missing {field}: {start}");
        }
        let login_id = start["login_id"].as_str().unwrap().to_string();
        assert!(login_id.starts_with("orlogin-"), "{login_id}");
        assert_eq!(start["method"], "browser");
        assert!(start["user_code"].is_null());
        assert!(start["verification_uri"].is_null());
        let auth_url = start["auth_url"].as_str().unwrap();
        assert!(
            auth_url.starts_with("https://openrouter.ai/auth?"),
            "{auth_url}"
        );
        let (_, auth_query) = auth_url.split_once('?').unwrap();
        let params = parse_query(auth_query);
        let callback_url = params.get("callback_url").unwrap();
        assert!(
            callback_url.starts_with("http://localhost:"),
            "{callback_url}"
        );
        assert!(callback_url.ends_with("/auth/callback"), "{callback_url}");
        assert_eq!(
            params.get("code_challenge_method").map(String::as_str),
            Some("S256")
        );
        assert!(
            params
                .get("code_challenge")
                .is_some_and(|value| !value.is_empty())
        );
        let state_param = params.get("state").unwrap().clone();
        assert_eq!(
            params.get("workspace_id").map(String::as_str),
            Some(WORKSPACE)
        );
        assert!(!auth_url.contains("code_verifier"));

        let app = test_router(state.clone());
        let status_path = format!("/api/connections/oauth/openrouter/{login_id}");
        let (status, pending) = request_json(&app, "GET", &status_path, None).await;
        assert_eq!(status, StatusCode::OK, "{pending}");
        for field in [
            "login_id",
            "method",
            "state",
            "connection_id",
            "email",
            "plan_type",
            "error",
            "expires_at",
            "restart_required",
        ] {
            assert!(pending.get(field).is_some(), "missing {field}: {pending}");
        }
        assert_eq!(pending["state"], "pending");
        assert_eq!(pending["restart_required"], false);

        let port = callback_port(callback_url);
        let wrong = send_callback(port, "/auth/callback?code=stolen&state=wrong").await;
        assert!(wrong.starts_with("HTTP/1.1 400"), "{wrong}");
        let (_, still_pending) = request_json(&app, "GET", &status_path, None).await;
        assert_eq!(still_pending["state"], "pending");

        let ok = send_callback(
            port,
            &format!("/auth/callback?code=test-code&state={state_param}"),
        )
        .await;
        assert!(ok.starts_with("HTTP/1.1 200"), "{ok}");
        let (status, connected) = request_json(&app, "GET", &status_path, None).await;
        assert_eq!(status, StatusCode::OK, "{connected}");
        assert_eq!(connected["state"], "connected");
        assert_eq!(connected["restart_required"], true);
        assert!(connected["email"].is_null());
        let connection_id = connected["connection_id"].as_str().unwrap().to_string();
        assert!(connection_id.starts_with("openrouter-"), "{connection_id}");

        tokio::task::yield_now().await;
        let replay = send_callback_maybe(
            port,
            &format!("/auth/callback?code=test-code&state={state_param}"),
        )
        .await;
        assert!(
            !replay
                .as_deref()
                .unwrap_or_default()
                .starts_with("HTTP/1.1 200"),
            "replayed callback was accepted: {replay:?}"
        );

        let sent = server.received_requests().await.unwrap();
        assert_eq!(sent.len(), 1, "the code must be exchanged exactly once");
        let payload = sent[0].body_json::<Value>().unwrap();
        assert_eq!(payload["code"], "test-code");
        assert_eq!(payload["code_challenge_method"], "S256");
        let verifier = payload["code_verifier"].as_str().unwrap();
        assert_eq!(verifier.len(), 64);
        assert!(!auth_url.contains(verifier));

        let guard = db.connection();
        let row = repos::get_connection(&guard, &connection_id)
            .unwrap()
            .expect("stored connection");
        assert_eq!(row.provider, "openrouter");
        assert_eq!(row.auth_type.as_deref(), Some("apikey"));
        assert_eq!(row.name.as_deref(), Some("OpenRouter Test"));
        assert!(row.access_token.is_none());
        let stored_key = row.api_key.as_deref().expect("encrypted key");
        assert!(stored_key.starts_with("enc:v1:"), "{stored_key}");
        assert!(!stored_key.contains("sk-or-test-key"));
        assert_eq!(
            crypto.decrypt(stored_key).as_deref(),
            Some("sk-or-test-key")
        );
        let existing = repos::get_connection(&guard, "existing-openrouter")
            .unwrap()
            .expect("existing row");
        assert_eq!(
            crypto
                .decrypt(existing.api_key.as_deref().unwrap())
                .as_deref(),
            Some("existing-key")
        );
        let rows = repos::list_connections(&guard).unwrap();
        assert_eq!(rows.len(), 2, "new login must add one row, not replace one");
        let loaded = credentials::load_credentials(&guard, "openrouter", Some(&crypto)).unwrap();
        let tokens: Vec<&str> = loaded.iter().map(|entry| entry.token.as_str()).collect();
        assert!(tokens.contains(&"sk-or-test-key"), "{tokens:?}");
        assert!(tokens.contains(&"existing-key"), "{tokens:?}");
    }

    /// A failed exchange marks the login failed, stores nothing, and leaves
    /// no pending code that could be retried.
    #[tokio::test]
    async fn openrouter_failed_exchange_stores_nothing() {
        let (state, db, _crypto) = test_state();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/v1/auth/keys"))
            .respond_with(
                ResponseTemplate::new(403)
                    .set_body_json(json!({"error": "Invalid code or code_verifier"})),
            )
            .mount(&server)
            .await;
        let token_url = format!("{}/api/v1/auth/keys", server.uri());
        let started =
            start_openrouter_login_with_token_url(&state, openrouter_body("", None), &token_url)
                .await;
        let (status, start) = json_body(started).await;
        assert_eq!(status, StatusCode::OK, "{start}");
        let login_id = start["login_id"].as_str().unwrap().to_string();
        let auth_url = start["auth_url"].as_str().unwrap();
        let (_, auth_query) = auth_url.split_once('?').unwrap();
        let params = parse_query(auth_query);
        let callback_url = params.get("callback_url").unwrap();
        let state_param = params.get("state").unwrap();
        let port = callback_port(callback_url);
        let response = send_callback(
            port,
            &format!("/auth/callback?code=bad-code&state={state_param}"),
        )
        .await;
        assert!(response.starts_with("HTTP/1.1 502"), "{response}");
        let app = test_router(state);
        let (status, snapshot) = request_json(
            &app,
            "GET",
            &format!("/api/connections/oauth/openrouter/{login_id}"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{snapshot}");
        assert_eq!(snapshot["state"], "failed");
        assert_eq!(snapshot["restart_required"], false);
        assert!(
            snapshot["error"]
                .as_str()
                .is_some_and(|error| !error.is_empty()),
            "{snapshot}"
        );
        let guard = db.connection();
        assert!(repos::list_connections(&guard).unwrap().is_empty());
    }

    /// Cancelling is scoped to the OpenRouter login id, never touches another
    /// pending login, and unknown/cross-provider ids answer 404.
    #[tokio::test]
    async fn openrouter_cancel_is_provider_scoped_and_isolated() {
        let (state, db, _crypto) = test_state();
        let manager = Arc::new(CodexLoginManager::new(db, None));
        let app = test_router(state.with_codex_logins(manager));
        let (status, first) = request_json(
            &app,
            "POST",
            "/api/connections/oauth/openrouter/start",
            Some(json!({"method": "browser", "name": "First"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{first}");
        let (status, second) = request_json(
            &app,
            "POST",
            "/api/connections/oauth/openrouter/start",
            Some(json!({"method": "browser", "name": "Second"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{second}");
        let first_id = first["login_id"].as_str().unwrap().to_string();
        let second_id = second["login_id"].as_str().unwrap().to_string();
        assert_ne!(first_id, second_id);

        let (status, body) = request_json(
            &app,
            "GET",
            &format!("/api/connections/oauth/codex/{first_id}"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        let (status, body) = request_json(
            &app,
            "POST",
            &format!("/api/connections/oauth/codex/{first_id}/cancel"),
            Some(json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

        let (status, body) = request_json(
            &app,
            "POST",
            &format!("/api/connections/oauth/openrouter/{first_id}/cancel"),
            Some(json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], "cancelled");
        assert_eq!(body["login_id"], first_id.as_str());
        let (_, first_status) = request_json(
            &app,
            "GET",
            &format!("/api/connections/oauth/openrouter/{first_id}"),
            None,
        )
        .await;
        assert_eq!(first_status["state"], "cancelled");
        let (_, second_status) = request_json(
            &app,
            "GET",
            &format!("/api/connections/oauth/openrouter/{second_id}"),
            None,
        )
        .await;
        assert_eq!(second_status["state"], "pending");

        let (status, _) = request_json(
            &app,
            "POST",
            &format!("/api/connections/oauth/openrouter/{second_id}/cancel"),
            Some(json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = request_json(
            &app,
            "GET",
            "/api/connections/oauth/openrouter/orlogin-missing",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = request_json(
            &app,
            "POST",
            "/api/connections/oauth/openrouter/orlogin-missing/cancel",
            Some(json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    /// A pending login past its deadline reports expired even before the
    /// background timer wakes, and a late failure cannot overwrite that state.
    #[test]
    fn expired_login_reports_expired_and_keeps_terminal_state() {
        let http =
            HttpClient::with_timeouts(HttpTimeouts::uniform(Duration::from_secs(1))).unwrap();
        let login = OpenRouterLogin {
            id: "orlogin-expired".to_string(),
            state: "state".to_string(),
            verifier: "verifier".to_string(),
            name: None,
            proxy_url: None,
            created_unix: 100,
            expires_unix: 200,
            expires_at: epoch_rfc3339(200),
            status: Mutex::new(OpenRouterStatus::default()),
            cancel: tokio::sync::Notify::new(),
            consumed: AtomicBool::new(false),
            http,
        };
        let snapshot = login.snapshot();
        assert_eq!(snapshot.state, "expired");
        assert!(snapshot.error.is_none());
        assert!(snapshot.connection_id.is_none());
        login.fail_if_pending("late failure".to_string());
        let after = login.snapshot();
        assert_eq!(after.state, "expired");
        assert!(after.error.is_none());
    }

    /// The generic Codex branches delegate to the existing admin handlers,
    /// keeping their JSON shape without adding duplicate static routes.
    #[tokio::test]
    async fn codex_branches_delegate_to_the_existing_handlers() {
        let (state, db, _crypto) = test_state();
        let manager = Arc::new(CodexLoginManager::new(db, None).with_callback_port(0));
        let app = test_router(state.with_codex_logins(manager));
        let (status, start) = request_json(
            &app,
            "POST",
            "/api/connections/oauth/codex/start",
            Some(json!({"method": "browser", "name": "Delegated"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{start}");
        let login_id = start["login_id"].as_str().unwrap().to_string();
        let auth_url = start["auth_url"].as_str().unwrap();
        assert!(
            auth_url.contains("code_challenge_method=S256"),
            "{auth_url}"
        );
        for field in ["user_code", "verification_uri", "expires_at"] {
            assert!(start.get(field).is_some(), "missing {field}: {start}");
        }
        let (status, snapshot) = request_json(
            &app,
            "GET",
            &format!("/api/connections/oauth/codex/{login_id}"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{snapshot}");
        assert_eq!(snapshot["state"], "pending");
        assert_eq!(snapshot["restart_required"], false);
        let (status, cancelled) = request_json(
            &app,
            "POST",
            &format!("/api/connections/oauth/codex/{login_id}/cancel"),
            Some(json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{cancelled}");
        assert_eq!(cancelled["status"], "cancelled");
        assert_eq!(cancelled["login_id"], login_id.as_str());
        let (status, _) = request_json(
            &app,
            "GET",
            "/api/connections/oauth/codex/codexlogin-missing",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (state_without_manager, _db, _crypto) = test_state();
        let bare = test_router(state_without_manager);
        let (status, body) = request_json(
            &bare,
            "POST",
            "/api/connections/oauth/codex/start",
            Some(json!({"method": "browser"})),
        )
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    }
}
