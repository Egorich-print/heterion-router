//! Periodic quota measurement for the Codex account pool.
//!
//! Ported from the operator script `codex_quota.py`: every active account
//! asks the read-only usage endpoint for its windows and the parsed reading
//! lands in the shared cache keyed by connection id. The watch never sends a
//! chat completion, never rotates the active account, and never falls back to
//! a direct connection for an account pinned to a proxy.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use futures::{StreamExt, stream};
use tokio::sync::Mutex;
use tokio::time::Instant;

use heterion_router_http::client::{HttpClient, HttpError};
use serde_json::Value;

use super::{
    CodexBackend, CodexCredential, DEFAULT_LIMIT_COOLDOWN_SECS, REFRESH_SKEW_SECS, Rotation,
    SHORT_PREFLIGHT_PCT, SHORT_RESERVE_PCT, expires_within, now_unix,
};

const PREFLIGHT_BUDGET: Duration = Duration::from_millis(1500);
const PROBE_RETRY_INTERVAL: Duration = Duration::from_secs(60);
const PREFLIGHT_CONCURRENCY: usize = 4;

pub(super) struct QuotaProbes {
    batch: Arc<Mutex<()>>,
    attempted: Vec<Mutex<Option<Instant>>>,
}

impl QuotaProbes {
    pub(super) fn new(count: usize) -> Self {
        Self {
            batch: Arc::default(),
            attempted: (0..count).map(|_| Mutex::default()).collect(),
        }
    }
}

/// Poll cadence: once immediately on spawn, then every five minutes.
pub(crate) const QUOTA_POLL_SECS: u64 = 300;
/// Upper bound for one usage request (answer headers plus body).
const QUOTA_REQUEST_TIMEOUT: Duration = Duration::from_secs(25);
/// Upper bound for the usage JSON body.
const QUOTA_BODY_LIMIT: usize = 256 * 1024;
/// The configured Responses endpoint shares origin and prefix with the usage
/// endpoint; only this suffix is rewritten.
const RESPONSES_SUFFIX: &str = "/codex/responses";
const USAGE_PATH: &str = "/wham/usage";
/// Client identity the usage endpoint was measured with (same as the operator
/// script's probe).
const USAGE_ORIGINATOR: &str = "codex_cli_rs";
const USAGE_USER_AGENT: &str = "codex_cli_rs/0.1";

#[derive(Debug)]
enum UsageError {
    Http(HttpError),
    Body(String),
}

impl From<HttpError> for UsageError {
    fn from(error: HttpError) -> Self {
        Self::Http(error)
    }
}

impl CodexBackend {
    /// Start the background quota watch (detached; no handle is returned).
    ///
    /// The first tick fires immediately; later ticks are every
    /// [`QUOTA_POLL_SECS`] seconds and missed ticks are skipped rather than
    /// replayed in a burst.
    pub fn spawn_quota_watch(&self) {
        if self.quota_usage_url().is_none() {
            tracing::warn!(
                endpoint = %self.endpoint_url,
                "codex quota watch: endpoint is not a codex responses URL; watch not started"
            );
            return;
        }
        let backend = self.clone();
        tokio::spawn(async move {
            let mut ticks = quota_ticks();
            loop {
                ticks.tick().await;
                backend.poll_quota_once().await;
            }
        });
    }

    /// Measure every account once and publish readable answers to the cache.
    pub async fn poll_quota_once(&self) {
        let Some(usage_url) = self.quota_usage_url() else {
            tracing::debug!(
                endpoint = %self.endpoint_url,
                "codex quota watch: endpoint is not a codex responses URL; skipping poll"
            );
            return;
        };
        let count = self.len();
        for index in 0..count {
            self.poll_account_quota(index, &usage_url, None).await;
        }
    }

    /// Fill gaps while the active account approaches its reserve, or before
    /// choosing a new pin from a mixture of measured and unmeasured accounts.
    pub(super) async fn preflight_quota(
        &self,
        excluded: &HashSet<usize>,
        budget: &mut Option<Instant>,
    ) {
        if self.rotation != Rotation::QuotaFailover || self.len() < 2 {
            return;
        }
        let now = now_unix();
        let active = self.active_index();
        let near_reserve = active.is_some_and(|index| {
            self.quota_windows(index)
                .short
                .is_some_and(|w| w.fresh(now) && w.remaining_pct <= SHORT_PREFLIGHT_PCT)
        });
        if !near_reserve
            && active.is_some_and(|index| {
                !excluded.contains(&index)
                    && self.health_at(index).usable(now)
                    && !self.quota_windows(index).blocks(now, SHORT_RESERVE_PCT)
            })
        {
            return;
        }
        let Some(usage_url) = self.quota_usage_url() else {
            return;
        };
        let mut measured_week = false;
        let mut candidates = Vec::new();
        for index in 0..self.len() {
            if excluded.contains(&index)
                || active == Some(index)
                || !self.health_at(index).usable(now)
            {
                continue;
            }
            let windows = self.quota_windows(index);
            if windows.blocks(now, SHORT_RESERVE_PCT) {
                continue;
            }
            let weekly_fresh = windows.weekly.is_some_and(|w| w.fresh(now));
            measured_week |= weekly_fresh;
            if !weekly_fresh || !windows.short.is_some_and(|w| w.fresh(now)) {
                candidates.push(index);
            }
        }
        if candidates.is_empty() || (!near_reserve && !measured_week && active.is_none()) {
            return;
        }
        let deadline = *budget.get_or_insert_with(|| Instant::now() + PREFLIGHT_BUDGET);
        if Instant::now() >= deadline {
            return;
        }
        if let Ok(guard) = self.quota_probes.batch.clone().try_lock_owned() {
            let backend = self.clone();
            // Do not cancel an in-progress OAuth refresh when a request's wait
            // budget expires. The same worker also coalesces parallel requests.
            tokio::spawn(async move {
                let _guard = guard;
                stream::iter(candidates)
                    .for_each_concurrent(PREFLIGHT_CONCURRENCY, |index| {
                        let backend = &backend;
                        let usage_url = &usage_url;
                        async move {
                            backend
                                .poll_account_quota(index, usage_url, Some(deadline))
                                .await;
                        }
                    })
                    .await;
            });
        }
        let _ = tokio::time::timeout_at(deadline, self.quota_probes.batch.lock()).await;
    }

    /// The usage endpoint shares the configured Responses origin and prefix,
    /// so the watch never targets an arbitrary address.
    fn quota_usage_url(&self) -> Option<String> {
        let base = self.endpoint_url.strip_suffix(RESPONSES_SUFFIX)?;
        Some(format!("{base}{USAGE_PATH}"))
    }

    async fn poll_account_quota(&self, index: usize, usage_url: &str, deadline: Option<Instant>) {
        let Some(mut credential) = self.credential_at(index) else {
            return;
        };
        let Some(connection_id) = credential.connection_id.clone() else {
            return;
        };
        let probe = &self.quota_probes.attempted[index];
        let mut attempted = if let Some(deadline) = deadline {
            let Ok(guard) = tokio::time::timeout_at(deadline, probe.lock()).await else {
                return;
            };
            if Instant::now() >= deadline {
                return;
            }
            guard
        } else {
            let Ok(guard) = probe.try_lock() else { return };
            guard
        };
        let now = now_unix();
        let windows = self.quota_windows(index);
        if !self.health_at(index).usable(now)
            || attempted.is_some_and(|at| at.elapsed() < PROBE_RETRY_INTERVAL)
            || (deadline.is_some()
                && (windows.blocks(now, SHORT_RESERVE_PCT)
                    || (windows.weekly.is_some_and(|w| w.fresh(now))
                        && windows.short.is_some_and(|w| w.fresh(now)))))
        {
            return;
        }
        *attempted = Some(Instant::now());
        if expires_within(credential.expires_at.as_deref(), REFRESH_SKEW_SECS)
            && credential.refresh_token.is_some()
        {
            match self.refresh_account(index, false, &credential).await {
                Ok(fresh) => credential = fresh,
                Err(error) => {
                    tracing::debug!(
                        account = %connection_id,
                        error = %error,
                        "codex quota watch: token refresh failed"
                    );
                    return;
                }
            }
        }
        let Some(http) = self.http.get(index) else {
            return;
        };
        let mut refreshed = false;
        loop {
            if !self.health_at(index).usable(now_unix()) {
                return;
            }
            let previous = self.quota_windows(index);
            let attempt = tokio::time::timeout(
                QUOTA_REQUEST_TIMEOUT,
                fetch_usage(http, usage_url, &credential),
            )
            .await;
            match attempt {
                Err(_elapsed) => {
                    tracing::debug!(
                        account = %connection_id,
                        "codex quota watch: usage request timed out"
                    );
                    return;
                }
                Ok(Ok(payload)) => {
                    if payload
                        .pointer("/rate_limit/allowed")
                        .and_then(Value::as_bool)
                        == Some(false)
                        || payload
                            .pointer("/rate_limit/limit_reached")
                            .and_then(Value::as_bool)
                            == Some(true)
                    {
                        self.mark_cooldown(index, DEFAULT_LIMIT_COOLDOWN_SECS);
                    }
                    match crate::account_quota::parse_usage(&payload, now_unix()) {
                        Some(reading) => {
                            self.quota_cache.put_if_unchanged(
                                connection_id.as_str(),
                                previous,
                                reading,
                            );
                        }
                        None => tracing::debug!(
                            account = %connection_id,
                            "codex quota watch: usage answer carried no readable windows"
                        ),
                    }
                    return;
                }
                Ok(Err(UsageError::Http(HttpError::Status { status: 401, .. })))
                    if !refreshed && credential.refresh_token.is_some() =>
                {
                    match self.refresh_account(index, true, &credential).await {
                        Ok(fresh) => {
                            credential = fresh;
                            refreshed = true;
                        }
                        Err(error) => {
                            tracing::debug!(
                                account = %connection_id,
                                error = %error,
                                "codex quota watch: token refresh after 401 failed"
                            );
                            return;
                        }
                    }
                }
                Ok(Err(UsageError::Http(
                    error @ (HttpError::Egress(_)
                    | HttpError::Status {
                        status: 401 | 402 | 403 | 429,
                        ..
                    }),
                ))) => {
                    // Apply the same account health policy as the serving path.
                    self.classify(index, error, false);
                    return;
                }
                Ok(Err(UsageError::Http(error))) => {
                    tracing::debug!(
                        account = %connection_id,
                        error = %error,
                        "codex quota watch: usage request failed"
                    );
                    return;
                }
                Ok(Err(UsageError::Body(reason))) => {
                    tracing::warn!(
                        account = %connection_id,
                        reason = %reason,
                        "codex quota watch: usage answer rejected"
                    );
                    return;
                }
            }
        }
    }
}

fn quota_ticks() -> tokio::time::Interval {
    let mut ticks = tokio::time::interval(Duration::from_secs(QUOTA_POLL_SECS));
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    ticks
}

async fn fetch_usage(
    http: &HttpClient,
    usage_url: &str,
    credential: &CodexCredential,
) -> Result<Value, UsageError> {
    let authorization = format!("Bearer {}", credential.token);
    let headers = [
        ("authorization", authorization.as_str()),
        ("chatgpt-account-id", credential.account_id.as_str()),
        ("originator", USAGE_ORIGINATOR),
        ("user-agent", USAGE_USER_AGENT),
        ("accept", "application/json"),
    ];
    let mut response = http.get_with_headers(usage_url, &headers).await?;
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(HttpError::from)? {
        if body.len().saturating_add(chunk.len()) > QUOTA_BODY_LIMIT {
            return Err(UsageError::Body(format!(
                "usage response exceeds {QUOTA_BODY_LIMIT} bytes"
            )));
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&body)
        .map_err(|error| UsageError::Body(format!("usage response is not JSON: {error}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codex::RefreshCallback;
    use serde_json::json;
    use std::sync::{Arc, Mutex};
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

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

    fn usage_payload() -> Value {
        json!({
            "plan_type": "plus",
            "rate_limit": {
                "allowed": true,
                "limit_reached": false,
                "primary_window": {
                    "used_percent": 42.0,
                    "reset_at": 1_700_000_300u64
                },
                "secondary_window": {
                    "used_percent": 10.0,
                    "reset_at": 1_700_500_000u64
                }
            },
            "credits": {"balance": 1}
        })
    }

    #[test]
    fn quota_url_is_derived_only_from_the_codex_endpoint() {
        let backend = CodexBackend::with_credentials(
            "https://chatgpt.com/backend-api/codex/responses".to_string(),
            vec![credential("acct-1")],
        )
        .unwrap();
        assert_eq!(
            backend.quota_usage_url().as_deref(),
            Some("https://chatgpt.com/backend-api/wham/usage")
        );

        let foreign = CodexBackend::with_credentials(
            "https://example.invalid/v1/chat/completions".to_string(),
            vec![credential("acct-1")],
        )
        .unwrap();
        assert_eq!(
            foreign.quota_usage_url(),
            None,
            "an endpoint that is not the Codex Responses surface must not yield a probe URL"
        );
    }

    #[test]
    fn quota_watch_bounds_are_explicit() {
        assert_eq!(QUOTA_POLL_SECS, 300);
        assert_eq!(QUOTA_REQUEST_TIMEOUT, Duration::from_secs(25));
        assert_eq!(QUOTA_BODY_LIMIT, 256 * 1024);
    }

    #[tokio::test]
    async fn poll_quota_once_gets_usage_without_sending_a_chat() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wham/usage"))
            .and(header("authorization", "Bearer tok-acct-1"))
            .and(header("chatgpt-account-id", "acct-1"))
            .and(header("originator", "codex_cli_rs"))
            .and(header("user-agent", "codex_cli_rs/0.1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(usage_payload()))
            .expect(1)
            .mount(&server)
            .await;

        let cache = crate::account_quota::QuotaCache::default();
        let backend = CodexBackend::with_credentials(
            format!("{}/codex/responses", server.uri()),
            vec![credential("acct-1")],
        )
        .unwrap()
        .with_quota_cache(cache.clone());
        backend.poll_quota_once().await;
        server.verify().await;

        let sent = server.received_requests().await.unwrap();
        assert_eq!(sent.len(), 1, "exactly one read-only usage probe");
        assert_eq!(sent[0].url.path(), "/wham/usage");

        let reading = cache
            .get("conn-acct-1")
            .expect("reading is cached by connection id");
        assert_eq!(reading.short_remaining_pct, Some(58.0));
        assert_eq!(reading.short_reset_at, Some(1_700_000_300));
        assert_eq!(reading.weekly_remaining_pct, Some(90.0));
        assert_eq!(reading.weekly_reset_at, Some(1_700_500_000));
        assert!(reading.checked_at > 0);
    }

    #[tokio::test]
    async fn an_expired_token_is_refreshed_before_the_usage_probe() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "fresh-tok",
                "refresh_token": "rotated",
                "expires_in": 3600,
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wham/usage"))
            .and(header("authorization", "Bearer fresh-tok"))
            .respond_with(ResponseTemplate::new(200).set_body_json(usage_payload()))
            .expect(1)
            .mount(&server)
            .await;

        type RefreshLog = Arc<Mutex<Vec<(String, String, Option<String>)>>>;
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
        let mut expired = credential("acct-1");
        expired.expires_at = Some("2000-01-01T00:00:00.000Z".to_string());
        expired.refresh_token = Some("refresh-1".to_string());
        let backend = CodexBackend::with_credentials(
            format!("{}/codex/responses", server.uri()),
            vec![expired],
        )
        .unwrap()
        .with_auth_url(server.uri())
        .with_refresh_callback(callback);

        backend.poll_quota_once().await;
        server.verify().await;

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1, "exactly one refresh");
        assert_eq!(seen[0].0, "conn-acct-1");
        assert_eq!(seen[0].1, "fresh-tok");
        assert_eq!(seen[0].2.as_deref(), Some("rotated"));
    }

    #[tokio::test]
    async fn a_401_usage_answer_refreshes_once_and_retries() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wham/usage"))
            .and(header("authorization", "Bearer tok-acct-1"))
            .respond_with(ResponseTemplate::new(401).set_body_string("token expired"))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wham/usage"))
            .and(header("authorization", "Bearer fresh-tok"))
            .respond_with(ResponseTemplate::new(200).set_body_json(usage_payload()))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "fresh-tok",
                "refresh_token": "rotated",
                "expires_in": 3600,
            })))
            .expect(1)
            .mount(&server)
            .await;

        let mut account = credential("acct-1");
        account.refresh_token = Some("refresh-1".to_string());
        let cache = crate::account_quota::QuotaCache::default();
        let backend = CodexBackend::with_credentials(
            format!("{}/codex/responses", server.uri()),
            vec![account],
        )
        .unwrap()
        .with_auth_url(server.uri())
        .with_quota_cache(cache.clone());

        backend.poll_quota_once().await;
        server.verify().await;
        assert!(
            cache.get("conn-acct-1").is_some(),
            "the retried probe publishes its reading"
        );

        let sent = server.received_requests().await.unwrap();
        let usage_gets = sent
            .iter()
            .filter(|request| request.url.path() == "/wham/usage")
            .count();
        assert_eq!(usage_gets, 2, "one rejected probe and one retry");
        let refreshes = sent
            .iter()
            .filter(|request| request.url.path() == "/oauth/token")
            .count();
        assert_eq!(refreshes, 1, "one refresh under the account lock");
    }

    #[tokio::test]
    async fn a_failed_pinned_egress_stays_fail_closed() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wham/usage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(usage_payload()))
            .mount(&server)
            .await;

        let mut proxied = credential("acct-1");
        proxied.proxy_url = Some("http://127.0.0.1:1".to_string());
        let backend = CodexBackend::with_credentials(
            format!("{}/codex/responses", server.uri()),
            vec![proxied],
        )
        .unwrap();

        backend.poll_quota_once().await;

        assert!(
            backend.health_at(0).proxy_down,
            "an egress failure must quarantine the account"
        );
        let sent = server.received_requests().await.unwrap();
        assert!(
            sent.is_empty(),
            "a proxied account must never fall back to a direct request"
        );
    }

    #[tokio::test]
    async fn an_oversized_usage_body_is_rejected() {
        let server = MockServer::start().await;
        let mut payload = usage_payload();
        payload["padding"] = json!("x".repeat(QUOTA_BODY_LIMIT + 1024));
        Mock::given(method("GET"))
            .and(path("/wham/usage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(payload))
            .mount(&server)
            .await;

        let http = heterion_router_http::HttpClient::new(10).unwrap();
        let error = fetch_usage(
            &http,
            &format!("{}/wham/usage", server.uri()),
            &credential("acct-1"),
        )
        .await
        .unwrap_err();
        match error {
            UsageError::Body(reason) => {
                assert!(reason.contains("exceeds"), "unexpected reason: {reason}")
            }
            UsageError::Http(other) => {
                panic!("expected a body-limit error, got {other:?}")
            }
        }
    }
}
