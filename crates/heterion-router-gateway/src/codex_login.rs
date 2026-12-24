//! Codex OAuth login: browser (loopback) and device-code flows.
//!
//! One pending login per process. The callback server binds loopback only,
//! checks the CSRF state and never exposes a token: the operator sees an HTML
//! "you can close this window" page and the admin API sees only the status.
//!
//! Secrets reach the database through the same field crypto the gateway uses
//! for its own tokens; without a storage key the login fails closed (503) and
//! writes nothing.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use heterion_router_crypto::{FieldCrypto, load_secret};
use heterion_router_db::{Db, repos};
use heterion_router_http::{HttpClient, HttpTimeouts};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use crate::admin;
use crate::codex;

/// How long a pending login may sit before it expires.
const LOGIN_TTL_SECS: u64 = 15 * 60;
/// Default device-code poll interval.
const DEVICE_INTERVAL_SECS: u64 = 5;
/// Verification page the operator opens for a device login.
pub const DEVICE_VERIFICATION_URI: &str = "https://auth.openai.com/codex/device";
/// The redirect a device-code exchange must quote.
const DEVICE_REDIRECT_URI: &str = "https://auth.openai.com/deviceauth/callback";

/// Why a login could not be started or finished.
#[derive(Debug)]
pub enum LoginError {
    /// Another login is still pending.
    Busy,
    /// Neither loopback port could be bound.
    PortsBusy(String),
    /// The gateway is not configured for this (no storage key, no database).
    Config(String),
    /// The identity provider refused or failed.
    Upstream(String),
}

impl std::fmt::Display for LoginError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Busy => write!(formatter, "another Codex login is already pending"),
            Self::PortsBusy(reason) => write!(formatter, "callback ports are busy: {reason}"),
            Self::Config(reason) => write!(formatter, "{reason}"),
            Self::Upstream(reason) => write!(formatter, "{reason}"),
        }
    }
}

/// State of one login attempt.
#[derive(Debug, Clone, PartialEq)]
pub enum LoginState {
    Pending,
    Connected,
    Failed(String),
    Cancelled,
    Expired,
}

impl LoginState {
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
struct Status {
    state: LoginState,
    connection_id: Option<String>,
    email: Option<String>,
    plan_type: Option<String>,
}

impl Default for Status {
    fn default() -> Self {
        Self {
            state: LoginState::Pending,
            connection_id: None,
            email: None,
            plan_type: None,
        }
    }
}

/// What the admin API may report about a login.
#[derive(Debug, Clone)]
pub struct LoginSnapshot {
    pub login_id: String,
    pub method: String,
    pub state: String,
    pub connection_id: Option<String>,
    pub email: Option<String>,
    pub plan_type: Option<String>,
    pub error: Option<String>,
    pub expires_at: String,
}

struct Pending {
    id: String,
    method: String,
    state: String,
    verifier: String,
    redirect_uri: String,
    proxy_url: Option<String>,
    name: Option<String>,
    expires_at: String,
    cancel: tokio::sync::Notify,
    status: Mutex<Status>,
}

impl Pending {
    fn set(&self, state: LoginState) {
        let mut status = self
            .status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if status.state == LoginState::Pending {
            status.state = state;
        }
    }

    fn connected(
        &self,
        connection_id: String,
        email: Option<String>,
        plan: Option<String>,
    ) -> bool {
        let mut status = self
            .status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if status.state != LoginState::Pending {
            return false;
        }
        status.state = LoginState::Connected;
        status.connection_id = Some(connection_id);
        status.email = email;
        status.plan_type = plan;
        true
    }

    fn snapshot(&self) -> LoginSnapshot {
        let status = self
            .status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        LoginSnapshot {
            login_id: self.id.clone(),
            method: self.method.clone(),
            state: status.state.as_str().to_string(),
            connection_id: status.connection_id.clone(),
            email: status.email.clone(),
            plan_type: status.plan_type.clone(),
            error: match &status.state {
                LoginState::Failed(reason) => Some(reason.clone()),
                _ => None,
            },
            expires_at: self.expires_at.clone(),
        }
    }

    fn cancelled(&self) -> bool {
        matches!(
            self.status
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .state,
            LoginState::Cancelled
        )
    }
}

/// Response of start.
#[derive(Debug, Clone)]
pub struct StartResponse {
    pub login_id: String,
    pub method: String,
    pub auth_url: Option<String>,
    pub user_code: Option<String>,
    pub verification_uri: Option<String>,
    pub expires_at: String,
}

/// One pending login per process.
pub struct CodexLoginManager {
    db: Arc<Db>,
    data_dir: Option<PathBuf>,
    /// Fixed callback port (tests); production follows the env/default rule.
    callback_port: Option<u16>,
    pending: Arc<tokio::sync::Mutex<Option<Arc<Pending>>>>,
    /// Background callback/device task, aborted and awaited on cancel.
    task: Arc<tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>>,
}

impl Clone for CodexLoginManager {
    fn clone(&self) -> Self {
        Self {
            db: Arc::clone(&self.db),
            data_dir: self.data_dir.clone(),
            callback_port: self.callback_port,
            pending: Arc::clone(&self.pending),
            task: Arc::clone(&self.task),
        }
    }
}

impl CodexLoginManager {
    pub fn new(db: Arc<Db>, data_dir: Option<PathBuf>) -> Self {
        Self {
            db,
            data_dir,
            callback_port: None,
            pending: Arc::new(tokio::sync::Mutex::new(None)),
            task: Arc::new(tokio::sync::Mutex::new(None)),
        }
    }

    /// Pin the loopback callback port (tests cannot rely on 1455 being free).
    pub fn with_callback_port(mut self, port: u16) -> Self {
        self.callback_port = Some(port);
        self
    }

    /// Start the loopback browser flow.
    pub async fn start_browser(
        self: &Arc<Self>,
        name: Option<String>,
        proxy_url: Option<String>,
    ) -> Result<StartResponse, LoginError> {
        self.ensure_free().await?;
        let listener = bind_callback(self.callback_port).await?;
        let port = listener
            .local_addr()
            .map_err(|error| LoginError::PortsBusy(error.to_string()))?
            .port();
        let redirect_uri = format!("http://localhost:{port}/auth/callback");
        let (verifier, challenge) = codex::pkce_pair();
        let state = codex::random_hex(16);
        let originator = std::env::var("HETERION_ROUTER_CODEX_ORIGINATOR")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| codex::DEFAULT_ORIGINATOR.to_string());
        let auth_url = codex::authorize_url(&state, &challenge, &redirect_uri, &originator);
        let pending = Arc::new(Pending {
            id: format!("codexlogin-{}", codex::random_hex(12)),
            method: "browser".to_string(),
            state,
            verifier,
            redirect_uri,
            proxy_url,
            name,
            expires_at: expiry_now(LOGIN_TTL_SECS),
            cancel: tokio::sync::Notify::new(),
            status: Mutex::new(Status::default()),
        });
        *self.pending.lock().await = Some(Arc::clone(&pending));
        let manager = Arc::clone(self);
        let handle = tokio::spawn(async move {
            manager.run_browser(pending, listener).await;
        });
        *self.task.lock().await = Some(handle);
        Ok(StartResponse {
            login_id: self.current_id().await,
            method: "browser".to_string(),
            auth_url: Some(auth_url),
            user_code: None,
            verification_uri: None,
            expires_at: expiry_now(LOGIN_TTL_SECS),
        })
    }

    /// Start the device-code flow and poll in the background.
    pub async fn start_device(
        self: &Arc<Self>,
        name: Option<String>,
        proxy_url: Option<String>,
    ) -> Result<StartResponse, LoginError> {
        self.ensure_free().await?;
        let http = client(proxy_url.as_deref()).map_err(LoginError::Config)?;
        let client_id = codex_client_id();
        let auth_url = codex_auth_url();
        let payload: Value = http
            .post_json(
                &format!("{auth_url}/api/accounts/deviceauth/usercode"),
                None,
                &json!({ "client_id": client_id }),
            )
            .await
            .map_err(|error| LoginError::Upstream(error.to_string()))?
            .json()
            .await
            .map_err(|error| LoginError::Upstream(error.to_string()))?;
        let device_auth_id = payload
            .get("device_auth_id")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| {
                LoginError::Upstream("device login response has no device_auth_id".to_string())
            })?;
        let user_code = payload
            .get("user_code")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| {
                LoginError::Upstream("device login response has no user_code".to_string())
            })?;
        let interval = payload
            .get("interval")
            .and_then(Value::as_u64)
            .unwrap_or(DEVICE_INTERVAL_SECS);
        let pending = Arc::new(Pending {
            id: format!("codexlogin-{}", codex::random_hex(12)),
            method: "device_code".to_string(),
            state: String::new(),
            verifier: String::new(),
            redirect_uri: DEVICE_REDIRECT_URI.to_string(),
            proxy_url,
            name,
            expires_at: expiry_now(LOGIN_TTL_SECS),
            cancel: tokio::sync::Notify::new(),
            status: Mutex::new(Status::default()),
        });
        *self.pending.lock().await = Some(Arc::clone(&pending));
        let manager = Arc::clone(self);
        let login_id = Arc::clone(&pending);
        let poll_code = user_code.clone();
        let handle = tokio::spawn(async move {
            manager
                .run_device(pending, device_auth_id, poll_code, interval)
                .await;
        });
        *self.task.lock().await = Some(handle);
        Ok(StartResponse {
            login_id: login_id.id.clone(),
            method: "device_code".to_string(),
            auth_url: None,
            user_code: Some(user_code),
            verification_uri: Some(DEVICE_VERIFICATION_URI.to_string()),
            expires_at: expiry_now(LOGIN_TTL_SECS),
        })
    }

    /// Status of a login, when the id matches the pending one.
    pub async fn status(&self, login_id: &str) -> Option<LoginSnapshot> {
        let pending = self.pending.lock().await.clone()?;
        if pending.id != login_id {
            return None;
        }
        Some(pending.snapshot())
    }

    /// Cancel a pending login.
    pub async fn cancel(&self, login_id: &str) -> bool {
        let pending = self.pending.lock().await.clone();
        let Some(pending) = pending else {
            return false;
        };
        if pending.id != login_id {
            return false;
        }
        pending.set(LoginState::Cancelled);
        pending.cancel.notify_waiters();
        let handle = self.task.lock().await.take();
        if let Some(handle) = handle {
            handle.abort();
            let _ = handle.await;
        }
        true
    }

    async fn ensure_free(&self) -> Result<(), LoginError> {
        let pending = self.pending.lock().await.clone();
        if let Some(pending) = pending {
            let status = pending
                .status
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .state
                .clone();
            if status == LoginState::Pending {
                return Err(LoginError::Busy);
            }
            // A terminal login must not leave its callback listener or device
            // poll running while the next attempt uses the same manager.
            let handle = self.task.lock().await.take();
            if let Some(handle) = handle {
                handle.abort();
                let _ = handle.await;
            }
        }
        Ok(())
    }

    async fn current_id(&self) -> String {
        self.pending
            .lock()
            .await
            .as_ref()
            .map(|pending| pending.id.clone())
            .unwrap_or_default()
    }

    async fn run_browser(self: Arc<Self>, pending: Arc<Pending>, listener: TcpListener) {
        let work = async {
            loop {
                let accept =
                    tokio::time::timeout(Duration::from_secs(LOGIN_TTL_SECS), listener.accept())
                        .await;
                let Ok(Ok((mut socket, _))) = accept else {
                    pending.set(LoginState::Expired);
                    return;
                };
                let request =
                    tokio::time::timeout(Duration::from_secs(10), read_request(&mut socket))
                        .await
                        .unwrap_or(None);
                let Some(request) = request else {
                    let _ = respond(&mut socket, 400, "bad request").await;
                    continue;
                };
                let (path, query) = split_target(&request);
                if path != "/auth/callback" {
                    let _ = respond(&mut socket, 404, "not found").await;
                    continue;
                }
                let state = query.get("state").cloned().unwrap_or_default();
                if state != pending.state {
                    // Someone (or a stale tab) hit the callback with the wrong
                    // state. Reject this request but keep waiting for the real
                    // one.
                    let _ = respond(&mut socket, 400, "invalid state").await;
                    continue;
                }
                let Some(code) = query.get("code").filter(|code| !code.is_empty()) else {
                    let _ = respond(&mut socket, 400, "missing code").await;
                    continue;
                };
                match self
                    .exchange(
                        code,
                        &pending.verifier,
                        &pending.redirect_uri,
                        pending.proxy_url.as_deref(),
                    )
                    .await
                {
                    Ok(_) if pending.cancelled() => return,
                    Ok(exchanged) => match self.finish(&pending, exchanged, "browser").await {
                        Ok((connection_id, email, plan)) => {
                            pending.connected(connection_id, email, plan);
                            let _ = respond(
                                &mut socket,
                                200,
                                "Codex account connected. You can close this window.",
                            )
                            .await;
                        }
                        Err(reason) => {
                            pending.set(LoginState::Failed(reason));
                            let _ = respond(&mut socket, 500, "could not store the account").await;
                        }
                    },
                    Err(reason) => {
                        pending.set(LoginState::Failed(reason));
                        let _ = respond(&mut socket, 502, "token exchange failed").await;
                    }
                }
                return;
            }
        };
        tokio::select! {
            _ = pending.cancel.notified() => {}
            _ = tokio::time::sleep(Duration::from_secs(LOGIN_TTL_SECS)) => {
                pending.set(LoginState::Expired);
            }
            _ = work => {}
        }
    }

    async fn run_device(
        self: Arc<Self>,
        pending: Arc<Pending>,
        device_auth_id: String,
        user_code: String,
        interval: u64,
    ) {
        let deadline = std::time::Instant::now() + Duration::from_secs(LOGIN_TTL_SECS);
        let mut interval = interval.clamp(2, 30);
        let auth_url = codex_auth_url();
        let http = match client(pending.proxy_url.as_deref()) {
            Ok(http) => http,
            Err(reason) => {
                pending.set(LoginState::Failed(reason));
                return;
            }
        };
        loop {
            if pending.cancelled() {
                return;
            }
            if std::time::Instant::now() >= deadline {
                pending.set(LoginState::Expired);
                return;
            }
            let response = http
                .post_json(
                    &format!("{auth_url}/api/accounts/deviceauth/token"),
                    None,
                    &json!({ "device_auth_id": device_auth_id, "user_code": user_code }),
                )
                .await;
            match response {
                Ok(response) => {
                    let payload: Value = match response.json().await {
                        Ok(payload) => payload,
                        Err(error) => {
                            pending.set(LoginState::Failed(error.to_string()));
                            return;
                        }
                    };
                    let code = payload
                        .get("authorization_code")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    let verifier = payload
                        .get("code_verifier")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .unwrap_or_default();
                    if let Some(code) = code {
                        match self
                            .exchange(
                                &code,
                                &verifier,
                                DEVICE_REDIRECT_URI,
                                pending.proxy_url.as_deref(),
                            )
                            .await
                        {
                            Ok(_) if pending.cancelled() => return,
                            Ok(exchanged) => {
                                match self.finish(&pending, exchanged, "device_code").await {
                                    Ok((connection_id, email, plan)) => {
                                        pending.connected(connection_id, email, plan);
                                    }
                                    Err(reason) => pending.set(LoginState::Failed(reason)),
                                }
                            }
                            Err(reason) => pending.set(LoginState::Failed(reason)),
                        }
                        return;
                    }
                    // A 200 without a code is still pending.
                }
                Err(heterion_router_http::client::HttpError::Status {
                    status: 403 | 404, ..
                }) => {}
                Err(error) => {
                    let text = error.to_string();
                    if text.contains("slow_down") {
                        interval = (interval + 5).min(30);
                    } else if !text.contains("pending") {
                        pending.set(LoginState::Failed(text));
                        return;
                    }
                }
            }
            tokio::select! {
                _ = pending.cancel.notified() => return,
                _ = tokio::time::sleep(Duration::from_secs(interval)) => {}
            }
        }
    }

    async fn exchange(
        &self,
        code: &str,
        verifier: &str,
        redirect_uri: &str,
        proxy_url: Option<&str>,
    ) -> Result<Value, String> {
        let http = client(proxy_url)?;
        let auth_url = codex_auth_url();
        let client_id = codex_client_id();
        let payload: Value = http
            .post_form(
                &format!("{auth_url}/oauth/token"),
                &[
                    ("grant_type", "authorization_code"),
                    ("client_id", &client_id),
                    ("code", code),
                    ("code_verifier", verifier),
                    ("redirect_uri", redirect_uri),
                ],
            )
            .await
            .map_err(|error| error.to_string())?
            .json()
            .await
            .map_err(|error| error.to_string())?;
        if payload
            .get("access_token")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
        {
            return Err("token exchange returned no access_token".to_string());
        }
        Ok(payload)
    }

    /// Store the exchanged tokens as a connection, deduplicating by account id.
    async fn finish(
        &self,
        pending: &Pending,
        payload: Value,
        method: &str,
    ) -> Result<(String, Option<String>, Option<String>), String> {
        let access_token = payload
            .get("access_token")
            .and_then(Value::as_str)
            .ok_or_else(|| "token exchange returned no access_token".to_string())?
            .to_string();
        let refresh_token = payload
            .get("refresh_token")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .ok_or_else(|| "token exchange returned no refresh_token".to_string())?;
        let account_id = codex::decode_account_id(&access_token)
            .ok_or_else(|| "access token carries no chatgpt_account_id claim".to_string())?;
        let (email, plan) = payload
            .get("id_token")
            .and_then(Value::as_str)
            .map(codex::decode_id_token)
            .unwrap_or((None, None));

        if pending.cancelled() {
            return Err("login was cancelled".to_string());
        }
        let crypto = load_secret(self.data_dir.as_deref())
            .and_then(|secret| FieldCrypto::from_secret(&secret))
            .ok_or_else(|| {
                "storage encryption is not configured: set STORAGE_ENCRYPTION_KEY in the \
                 environment or in the data directory .env file"
                    .to_string()
            })?;

        // The desktop and launchd gateways can both finish OAuth logins.
        // Serialize account lookup, alias allocation and save across processes.
        let mut connection = self.db.connection();
        let guard = connection
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let existing = {
            codex_rows(&guard)
                .into_iter()
                .find(|(_, data)| data.as_deref() == Some(account_id.as_str()))
                .map(|(id, _)| id)
        };
        let row_id = existing
            .clone()
            .unwrap_or_else(|| format!("codex-{}", codex::random_hex(16)));
        let current = if existing.is_some() {
            repos::get_connection(&guard, &row_id).map_err(|error| error.to_string())?
        } else {
            None
        };

        let mut data = Map::new();
        data.insert("account_id".to_string(), json!(account_id));
        data.insert("login_method".to_string(), json!(method));
        if let Some(plan) = plan.as_deref() {
            data.insert("plan_type".to_string(), json!(plan));
        }
        if let Some(proxy) = pending.proxy_url.as_deref() {
            data.insert(
                "proxy_summary".to_string(),
                admin::masked_proxy_summary(proxy),
            );
        }

        let name = pending
            .name
            .clone()
            .filter(|name| !name.trim().is_empty())
            .or_else(|| current.as_ref().and_then(|row| row.name.clone()))
            .map(Ok)
            .unwrap_or_else(|| next_codex_name(&guard))
            .map_err(|error| error.to_string())?;

        let row = repos::ConnectionRow {
            id: row_id.clone(),
            provider: "codex".to_string(),
            auth_type: Some("oauth".to_string()),
            name: Some(name),
            email: email.clone(),
            priority: current.as_ref().map(|row| row.priority).unwrap_or(10),
            is_active: current.as_ref().map(|row| row.is_active).unwrap_or(true),
            access_token: Some(crypto.encrypt(&access_token)),
            refresh_token: Some(crypto.encrypt(&refresh_token)),
            expires_at: Some(expires_at_from(&payload)),
            api_key: None,
            proxy_url: pending
                .proxy_url
                .as_deref()
                .map(|proxy| crypto.encrypt(proxy)),
            proxy_enabled: true,
            provider_specific_data: Some(Value::Object(data).to_string()),
        };
        {
            if pending.cancelled() {
                return Err("login was cancelled".to_string());
            }
            repos::upsert_connection(&guard, &row).map_err(|error| error.to_string())?;
            guard.commit().map_err(|error| error.to_string())?;
        }
        Ok((row_id, email, plan))
    }
}

fn next_codex_name(conn: &rusqlite::Connection) -> rusqlite::Result<String> {
    let mut stmt = conn.prepare("SELECT name FROM provider_connections WHERE provider='codex'")?;
    let mut count = 0u64;
    let mut highest = 0u64;
    for name in stmt.query_map([], |row| row.get::<_, Option<String>>(0))? {
        count += 1;
        if let Some(n) = name?
            .as_deref()
            .and_then(|v| v.strip_prefix("chatgpt-"))
            .and_then(|s| s.parse::<u32>().ok())
        {
            highest = highest.max(u64::from(n));
        }
    }
    Ok(format!("chatgpt-{}", count.max(highest) + 1))
}

fn codex_rows(conn: &rusqlite::Connection) -> Vec<(String, Option<String>)> {
    let mut rows = Vec::new();
    let Ok(mut statement) = conn.prepare(
        "SELECT id, provider_specific_data FROM provider_connections WHERE provider = 'codex'",
    ) else {
        return rows;
    };
    let Ok(iter) = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
    }) else {
        return rows;
    };
    for row in iter.flatten() {
        let account_id = row
            .1
            .as_deref()
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
            .and_then(|data| {
                data.get("account_id")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            });
        rows.push((row.0, account_id));
    }
    rows
}

fn expires_at_from(payload: &Value) -> String {
    let seconds = payload
        .get("expires_in")
        .and_then(Value::as_u64)
        .unwrap_or(3600);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0);
    epoch_rfc3339(now + seconds)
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

fn expiry_now(seconds: u64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0);
    epoch_rfc3339(now + seconds)
}

fn client(proxy_url: Option<&str>) -> Result<HttpClient, String> {
    HttpClient::with_proxy(HttpTimeouts::uniform(Duration::from_secs(30)), proxy_url)
        .map_err(|error| error.to_string())
}

fn codex_client_id() -> String {
    std::env::var("HETERION_ROUTER_CODEX_CLIENT_ID")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| codex::DEFAULT_CLIENT_ID.to_string())
}

fn codex_auth_url() -> String {
    std::env::var("HETERION_ROUTER_CODEX_AUTH_URL")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| codex::DEFAULT_AUTH_URL.to_string())
}

/// Bind the loopback callback port (1455, then 1457).
async fn bind_callback(preferred: Option<u16>) -> Result<TcpListener, LoginError> {
    if let Some(port) = preferred {
        return TcpListener::bind(("127.0.0.1", port))
            .await
            .map_err(|error| LoginError::PortsBusy(format!("127.0.0.1:{port}: {error}")));
    }
    if let Ok(raw) = std::env::var("HETERION_ROUTER_CODEX_REDIRECT_PORT")
        && let Ok(port) = raw.trim().parse::<u16>()
    {
        return TcpListener::bind(("127.0.0.1", port))
            .await
            .map_err(|error| LoginError::PortsBusy(format!("127.0.0.1:{port}: {error}")));
    }
    match TcpListener::bind(("127.0.0.1", codex::CALLBACK_PORT)).await {
        Ok(listener) => Ok(listener),
        Err(first) => TcpListener::bind(("127.0.0.1", codex::CALLBACK_PORT_FALLBACK))
            .await
            .map_err(|second| {
                LoginError::PortsBusy(format!(
                    "{}: {first}; {}: {second}",
                    codex::CALLBACK_PORT,
                    codex::CALLBACK_PORT_FALLBACK
                ))
            }),
    }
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
    message: &str,
) -> std::io::Result<()> {
    let body = format!(
        "<!doctype html><meta charset=\"utf-8\"><title>Codex login</title>\
         <body style=\"font-family:system-ui;padding:2rem\"><p>{message}</p></body>"
    );
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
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

    #[test]
    fn codex_ordinal_after_twenty_ignores_other_providers() {
        let db = Db::open_in_memory().unwrap();
        db.migrate().unwrap();
        let conn = db.connection();
        for n in 1..=20 {
            conn.execute("INSERT INTO provider_connections(id,provider,name,created_at,updated_at) VALUES(?1,'codex',?2,datetime('now'),datetime('now'))", rusqlite::params![format!("id{n}"),format!("chatgpt-{n}")]).unwrap();
        }
        conn.execute("INSERT INTO provider_connections(id,provider,name,created_at,updated_at) VALUES('other','other','chatgpt-99',datetime('now'),datetime('now'))", []).unwrap();
        assert_eq!(next_codex_name(&conn).unwrap(), "chatgpt-21");
        conn.execute("DELETE FROM provider_connections WHERE id='id6'", [])
            .unwrap();
        assert_eq!(next_codex_name(&conn).unwrap(), "chatgpt-21");
    }

    /// A callback port that is already taken must be reported, not silently
    /// swapped for another one the operator's browser was not told about.
    #[tokio::test]
    async fn login_rejects_a_busy_callback_port() {
        let occupied = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let port = occupied.local_addr().unwrap().port();
        let db = Arc::new(Db::open_in_memory().unwrap());
        db.migrate().unwrap();
        let manager = Arc::new(CodexLoginManager::new(db, None).with_callback_port(port));
        let error = manager
            .start_browser(None, None)
            .await
            .expect_err("a busy callback port must be refused");
        assert!(matches!(error, LoginError::PortsBusy(_)), "{error:?}");
        drop(occupied);
    }

    /// A callback with the wrong CSRF state is rejected and the login stays
    /// pending: a stray browser tab must not kill a real login.
    #[tokio::test]
    async fn login_rejects_a_state_mismatch() {
        let probe = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);

        let db = Arc::new(Db::open_in_memory().unwrap());
        db.migrate().unwrap();
        let manager = Arc::new(CodexLoginManager::new(db, None).with_callback_port(port));
        let start = manager.start_browser(None, None).await.unwrap();

        let mut socket = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        socket
            .write_all(
                b"GET /auth/callback?code=stolen&state=wrong HTTP/1.1\r\n\
                  Host: localhost\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
        let mut response = String::new();
        socket.read_to_string(&mut response).await.unwrap();
        assert!(
            response.starts_with("HTTP/1.1 400"),
            "wrong state must be refused: {response}"
        );

        let snapshot = manager.status(&start.login_id).await.unwrap();
        assert_eq!(snapshot.state, "pending");
        assert!(manager.cancel(&start.login_id).await);
        assert_eq!(
            manager.status(&start.login_id).await.unwrap().state,
            "cancelled"
        );
    }
}
