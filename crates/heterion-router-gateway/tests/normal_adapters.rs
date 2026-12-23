//! D12 registry-wide adapter selection and real adapter-path checks on a stub.
//!
//! Every test uses an in-memory database, synthetic fixture credentials and
//! loopback-only endpoints on a random wiremock port. Before any request the
//! base URL of every selected target is rewritten to 127.0.0.1:<wiremock port>
//! and asserted to be loopback. No live gateway, port 20128, real provider
//! data, real keys or external network are used.
//!
//! The full-registry matrix test also writes a deterministic CSV when the
//! explicit opt-in variable `HETERION_ROUTER_D12_CSV` is set to a path:
//!
//!   HETERION_ROUTER_D12_CSV=$PWD/target/normal-1214/D12.csv \
//!     cargo test -p heterion-router-gateway --test normal_adapters -- --nocapture --test-threads=1

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Duration;

use heterion_router_db::{Db, repos};
use heterion_router_gateway::catalog::{self, CatalogState};
use heterion_router_gateway::codex::decode_account_id;
use heterion_router_gateway::provider_status::{ProviderReason, probe_url};
use heterion_router_gateway::provider_sync::{
    ANONYMOUS_CONNECTION, SyncCoordinator, SyncOutcome, SyncTarget, live_catalog, store_outcome,
    sync_targets,
};
use heterion_router_gateway::quota::QuotaState;
use heterion_router_providers::{ProviderEntry, ProviderRegistry};
use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

const CSV_HEADER: &str = "provider,adapter,auth_mode,eligible,skip_reason,startup,periodic,manual,quota_scope,fixture,result,family,free_only,requests,models_offered";
const CODEX_ACCOUNT: &str = "fixture-account-d12";

// Do not mutate process-wide environment variables from test threads.
fn prepare_fixture_env() {
    for name in [
        "HETERION_ROUTER_CLOUDFLARE_ACCOUNT_ID",
        "HETERION_ROUTER_CODEX_REQUIRE_PROXY",
        "HETERION_ROUTER_CODEX_ORIGINATOR",
        "HETERION_LOCAL_BASE_URL",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
    ] {
        let set = std::env::var(name)
            .ok()
            .is_some_and(|value| !value.trim().is_empty());
        assert!(!set, "{name} must be unset for loopback-only tests");
    }
}

fn database() -> Db {
    let db = Db::open_in_memory().unwrap();
    db.migrate().unwrap();
    db
}

fn loopback_client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap()
}

fn connection_row(
    id: &str,
    provider: &str,
    priority: i64,
    is_active: bool,
    auth_type: &str,
    api_key: Option<&str>,
    access_token: Option<&str>,
) -> repos::ConnectionRow {
    repos::ConnectionRow {
        id: id.to_string(),
        provider: provider.to_string(),
        auth_type: Some(auth_type.to_string()),
        name: Some(format!("D12 fixture {id}")),
        email: Some(format!("fixture-{id}@example.test")),
        priority,
        is_active,
        access_token: access_token.map(str::to_string),
        refresh_token: None,
        expires_at: None,
        api_key: api_key.map(str::to_string),
        proxy_url: None,
        proxy_enabled: true,
        provider_specific_data: None,
    }
}

fn upsert_connection(db: &Db, row: &repos::ConnectionRow) {
    let guard = db.connection();
    repos::upsert_connection(&guard, row).unwrap();
}

fn seed_probe(db: &Db, provider: &str, reason: ProviderReason, url: String) {
    let guard = db.connection();
    repos::upsert_provider_probe(
        &guard,
        &repos::ProviderProbeRow {
            provider: provider.to_string(),
            url,
            status: Some(if reason == ProviderReason::Served {
                200
            } else {
                401
            }),
            reason: reason.as_str().to_string(),
            body_excerpt: String::new(),
            probed_at: String::new(),
        },
    )
    .unwrap();
}

fn base64url_encode(input: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALPHABET[((triple >> 18) & 0x3f) as usize] as char);
        out.push(ALPHABET[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(ALPHABET[((triple >> 6) & 0x3f) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[(triple & 0x3f) as usize] as char);
        }
    }
    out
}

fn fixture_codex_token() -> String {
    let payload = json!({
        "sub": "fixture-user",
        "https://api.openai.com/auth": {
            "chatgpt_account_id": CODEX_ACCOUNT
        }
    })
    .to_string();
    let encoded = base64url_encode(payload.as_bytes());
    let token = format!("fixture.{encoded}.signature");
    assert_eq!(decode_account_id(&token).as_deref(), Some(CODEX_ACCOUNT));
    token
}

/// Seed the same synthetic configuration as D02:
/// - env empty (Cloudflare placeholder unresolved, Codex proxy not required);
/// - one active synthetic connection per non-keyless provider;
/// - one `served` keyless probe per keyless provider;
/// - explicit overrides openrouter (no row), anthropic (inactive), deepseek
///   (active without a usable token), g4f-ollama (needs_key),
///   g4f-pollinations (unknown).
///
/// Tokens are unique per provider so the stub can attribute each request.
fn synthetic_db(registry: &ProviderRegistry) -> Db {
    let db = database();
    for entry in registry.iter() {
        let auth_type = entry.auth_type.as_deref().unwrap_or("apikey");
        if matches!(auth_type, "none" | "optional") {
            let reason = match entry.id.as_str() {
                "g4f-ollama" => ProviderReason::NeedsKey,
                "g4f-pollinations" => ProviderReason::Unknown,
                _ => ProviderReason::Served,
            };
            // Local admission binds the synthetic verdict to the registry chat URL.
            let url = if entry.id == "heterion-local" {
                probe_url(
                    entry.format.as_deref(),
                    entry.base_url.as_deref().unwrap(),
                    None,
                )
                .expect("heterion-local has a probeable chat URL")
            } else {
                "http://127.0.0.1:9/v1/chat/completions".to_string()
            };
            seed_probe(&db, &entry.id, reason, url);
            continue;
        }
        match entry.id.as_str() {
            "openrouter" => {
                // no provider_connections rows at all
            }
            "anthropic" => {
                upsert_connection(
                    &db,
                    &connection_row(
                        "fixture-conn-anthropic",
                        &entry.id,
                        0,
                        false,
                        auth_type,
                        Some("fixture-token-anthropic"),
                        None,
                    ),
                );
            }
            "deepseek" => {
                upsert_connection(
                    &db,
                    &connection_row(
                        "fixture-conn-deepseek",
                        &entry.id,
                        0,
                        true,
                        auth_type,
                        None,
                        None,
                    ),
                );
            }
            _ => {
                let provider = entry.id.as_str();
                let connection_id = format!("fixture-conn-{provider}");
                if provider == "codex" {
                    let token = fixture_codex_token();
                    upsert_connection(
                        &db,
                        &connection_row(
                            &connection_id,
                            &entry.id,
                            0,
                            true,
                            "oauth",
                            None,
                            Some(&token),
                        ),
                    );
                } else if auth_type == "oauth" {
                    let token = format!("fixture-oauth-{provider}");
                    upsert_connection(
                        &db,
                        &connection_row(
                            &connection_id,
                            &entry.id,
                            0,
                            true,
                            "oauth",
                            None,
                            Some(&token),
                        ),
                    );
                } else {
                    let token = format!("fixture-key-{provider}");
                    upsert_connection(
                        &db,
                        &connection_row(
                            &connection_id,
                            &entry.id,
                            0,
                            true,
                            auth_type,
                            Some(&token),
                            None,
                        ),
                    );
                }
            }
        }
    }
    db
}

fn is_local_provider(provider: &str) -> bool {
    provider == "heterion-local" || provider.starts_with("heterion-qwen4")
}

fn is_listing_only(provider: &str) -> bool {
    provider == "codex" || is_local_provider(provider)
}

fn assert_loopback_url(url: &str, port: u16) {
    let parsed = reqwest::Url::parse(url).unwrap_or_else(|error| {
        panic!("rewritten target URL must parse ({error}) for fixture target")
    });
    assert_eq!(parsed.scheme(), "http", "target must use http loopback");
    assert_eq!(
        parsed.host_str(),
        Some("127.0.0.1"),
        "target must use 127.0.0.1"
    );
    assert_eq!(parsed.port(), Some(port), "target must use the stub port");
    assert!(
        parsed.username().is_empty() && parsed.password().is_none(),
        "target URL must not carry userinfo"
    );
}

/// Replace the origin of a target URL with the random loopback stub port,
/// preserving path and query so each family builds the same endpoint shape.
fn rewrite_origin_to_loopback(base_url: &str, port: u16) -> String {
    let trimmed = base_url.trim();
    let (scheme, rest) = trimmed
        .split_once("://")
        .unwrap_or_else(|| panic!("target URL has no scheme for fixture"));
    assert!(
        matches!(scheme, "http" | "https"),
        "target URL scheme must be http(s) for fixture"
    );
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    assert!(
        !authority.contains('@'),
        "target URL must not carry userinfo"
    );
    let remainder = &rest[authority_end..];
    let rewritten = format!("http://127.0.0.1:{port}{remainder}");
    assert_loopback_url(&rewritten, port);
    rewritten
}

fn assert_all_targets_loopback(targets: &[SyncTarget], port: u16) {
    assert_ne!(port, 20128, "tests must never point at the live gateway");
    assert_ne!(port, 20129, "tests must never point at the live sidecar");
    assert!(!targets.is_empty(), "expected at least one target");
    for target in targets {
        let provider = target.provider.as_str();
        assert!(
            target.proxy_url.is_none(),
            "fixture target {provider} must not use a proxy"
        );
        assert_loopback_url(&target.base_url, port);
    }
}

fn rewrite_targets_to_stub(targets: Vec<SyncTarget>, stub_uri: &str) -> Vec<SyncTarget> {
    let stub = reqwest::Url::parse(stub_uri).expect("stub URI is a valid URL");
    assert_eq!(stub.host_str(), Some("127.0.0.1"));
    let port = stub
        .port()
        .expect("wiremock always exposes an explicit port");
    targets
        .into_iter()
        .map(|mut target| {
            let provider = target.provider.as_str();
            assert!(
                target.proxy_url.is_none(),
                "fixture target {provider} must not configure a proxy"
            );
            target.base_url = rewrite_origin_to_loopback(&target.base_url, port);
            assert_loopback_url(&target.base_url, port);
            target
        })
        .collect()
}

async fn start_fixture_stub() -> MockServer {
    let stub = MockServer::start().await;
    let address = stub.address();
    assert_eq!(address.ip().to_string(), "127.0.0.1");
    assert_ne!(address.port(), 20128);
    assert_ne!(address.port(), 20129);
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [
                {"id": "free-model", "cost": {"text": {"input": {"price": 0}}}},
                {"id": "paid-model", "cost": {"text": {"input": {"price": 0.5}}}},
                {"id": "unknown-price"}
            ]
        })))
        .mount(&stub)
        .await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("x-ratelimit-remaining-requests", "4")
                .insert_header("x-ratelimit-limit-requests", "5")
                .set_body_string(r#"{"id":"probe","choices":[]}"#),
        )
        .mount(&stub)
        .await;
    stub
}

fn expected_models_url(target: &SyncTarget) -> Option<String> {
    if target.provider == "codex" {
        let base = target.base_url.trim().trim_end_matches('/');
        let root = base.strip_suffix("/responses").unwrap_or(base);
        Some(format!("{root}/models?client_version=0.200.0"))
    } else {
        catalog::models_url(Some(target.format.as_str()), &target.base_url)
    }
}

fn expected_quota_url(target: &SyncTarget) -> Option<String> {
    if is_listing_only(&target.provider) {
        return None;
    }
    let candidate = target
        .model
        .clone()
        .unwrap_or_else(|| "free-model".to_string());
    probe_url(
        Some(target.format.as_str()),
        &target.base_url,
        Some(&candidate),
    )
}

fn header_value<'a>(request: &'a Request, name: &str) -> Option<&'a str> {
    request
        .headers
        .get(name)
        .and_then(|value| value.to_str().ok())
}

fn assert_request_auth(request: &Request, target: &SyncTarget) {
    let authorization = header_value(request, "authorization");
    let goog_key = header_value(request, "x-goog-api-key");
    let provider = target.provider.as_str();
    let token = target.token.as_str();
    if target.provider == "codex" {
        let expected = format!("Bearer {token}");
        assert!(
            authorization == Some(expected.as_str()),
            "codex request must carry the oauth access token"
        );
        let account =
            decode_account_id(&target.token).expect("codex fixture token carries account");
        assert!(
            header_value(request, "chatgpt-account-id") == Some(account.as_str()),
            "codex request must carry the decoded account id"
        );
        assert!(
            header_value(request, "originator").is_some_and(|value| !value.trim().is_empty()),
            "codex request must carry an originator"
        );
    } else if target.token.is_empty() {
        assert!(
            authorization.is_none(),
            "keyless target {provider} sent an Authorization header"
        );
        assert!(
            goog_key.is_none(),
            "keyless target {provider} sent x-goog-api-key"
        );
    } else if target.format == "gemini" {
        assert!(
            authorization.is_none(),
            "gemini target {provider} must not send Authorization"
        );
        assert!(
            goog_key == Some(token),
            "gemini target {provider} must send the key in x-goog-api-key"
        );
    } else {
        let expected = format!("Bearer {token}");
        assert!(
            authorization == Some(expected.as_str()),
            "target {provider} must send its own credential as bearer"
        );
    }
    if provider.starts_with("opencode") {
        assert!(
            request.headers.contains_key("x-opencode-session"),
            "opencode target {provider} must carry x-opencode-session"
        );
    }
}

fn assert_request_matches(
    request: &Request,
    expected: &reqwest::Url,
    target: &SyncTarget,
    stub: &MockServer,
    method_name: &str,
) {
    let provider = target.provider.as_str();
    assert_eq!(
        request.method.as_str(),
        method_name,
        "unexpected method for {provider}"
    );
    assert_eq!(
        request.url.path(),
        expected.path(),
        "unexpected path for {provider}"
    );
    assert_eq!(
        request.url.query(),
        expected.query(),
        "unexpected query for {provider}"
    );
    let expected_host = stub.address().to_string();
    assert!(
        header_value(request, "host") == Some(expected_host.as_str()),
        "request for {provider} did not target the loopback stub host"
    );
    assert_request_auth(request, target);
}

struct TargetRun {
    outcome: Arc<SyncOutcome>,
    fixture: String,
    result: String,
    requests: usize,
    models_offered: usize,
}

async fn measure_target_on_stub(
    target: &SyncTarget,
    stub: &MockServer,
    client: &reqwest::Client,
    coordinator: &SyncCoordinator,
) -> TargetRun {
    let provider = target.provider.as_str();
    let before = stub.received_requests().await.unwrap_or_default().len();
    let outcome = coordinator.measure(client, target.clone()).await;
    let all_requests = stub.received_requests().await.unwrap_or_default();
    assert!(
        all_requests.len() >= before,
        "wiremock request history shrank for {provider}"
    );
    let requests = &all_requests[before..];
    let expected_models = expected_models_url(target);
    let expected_quota = expected_quota_url(target);
    match expected_models {
        None => {
            assert!(
                expected_quota.is_none(),
                "unexpected quota endpoint without models endpoint for {provider}"
            );
            assert!(
                requests.is_empty(),
                "target {provider} with unsupported format made network calls"
            );
            assert_eq!(outcome.provider, target.provider);
            assert_eq!(outcome.connection_id, target.connection_id);
            assert_eq!(outcome.free_only, target.free_only);
            assert!(outcome.catalog.is_empty());
            assert!(outcome.observed_catalog.is_empty());
            assert!(outcome.quota.is_none());
            assert!(
                outcome
                    .error
                    .as_deref()
                    .is_some_and(|error| error.contains("no models endpoint")),
                "target {provider} must report the missing models endpoint"
            );
            TargetRun {
                outcome,
                fixture: "стаб: по формату нет /models-эндпоинта".to_string(),
                result: "нет вызова: формат не поддержан адаптером".to_string(),
                requests: 0,
                models_offered: 0,
            }
        }
        Some(models_url) => {
            let expected_get = reqwest::Url::parse(&models_url)
                .unwrap_or_else(|_| panic!("fixture models URL must parse for {provider}"));
            assert_loopback_url(expected_get.as_str(), stub.address().port());
            let gets: Vec<&Request> = requests
                .iter()
                .filter(|request| request.method.as_str() == "GET")
                .collect();
            let posts: Vec<&Request> = requests
                .iter()
                .filter(|request| request.method.as_str() == "POST")
                .collect();
            assert_eq!(
                gets.len(),
                1,
                "target {provider} must make exactly one models GET"
            );
            let mut expected_get = expected_get;
            if target.format == "gemini" {
                expected_get
                    .query_pairs_mut()
                    .append_pair("pageSize", "1000");
            }
            assert_request_matches(gets[0], &expected_get, target, stub, "GET");
            if let Some(quota_url) = expected_quota.as_deref() {
                let expected_post = reqwest::Url::parse(quota_url)
                    .unwrap_or_else(|_| panic!("fixture quota URL must parse for {provider}"));
                assert_loopback_url(expected_post.as_str(), stub.address().port());
                assert_eq!(
                    posts.len(),
                    1,
                    "target {provider} must make exactly one quota POST"
                );
                assert_request_matches(posts[0], &expected_post, target, stub, "POST");
            } else {
                assert!(
                    posts.is_empty(),
                    "listing-only target {provider} must not send a quota probe"
                );
            }
            assert_eq!(
                gets.len() + posts.len(),
                requests.len(),
                "target {provider} made unexpected requests"
            );
            assert_eq!(outcome.provider, target.provider);
            assert_eq!(outcome.connection_id, target.connection_id);
            assert_eq!(outcome.free_only, target.free_only);
            assert!(
                outcome.error.is_none(),
                "unexpected adapter error for {provider}: {:?}",
                outcome.error
            );
            let expected_catalog = if target.free_only {
                vec!["free-model"]
            } else {
                vec!["free-model", "paid-model", "unknown-price"]
            };
            let actual_catalog: Vec<&str> = outcome
                .catalog
                .iter()
                .map(|model| model.id.as_str())
                .collect();
            assert_eq!(
                actual_catalog, expected_catalog,
                "catalogue mismatch for {provider}"
            );
            let observed: Vec<&str> = outcome
                .observed_catalog
                .iter()
                .map(|model| model.id.as_str())
                .collect();
            assert_eq!(
                observed,
                vec!["free-model", "paid-model", "unknown-price"],
                "observed catalogue mismatch for {provider}"
            );
            if is_listing_only(&target.provider) {
                assert!(
                    outcome.quota.is_none(),
                    "listing-only target {provider} must not report a quota reading"
                );
            } else {
                let quota = outcome
                    .quota
                    .as_ref()
                    .unwrap_or_else(|| panic!("stub quota reading expected for {provider}"));
                assert_eq!(
                    quota.state,
                    QuotaState::Available,
                    "quota state mismatch for {provider}"
                );
                let remaining = quota
                    .remaining_percentage
                    .expect("stub publishes both quota headers");
                assert!(
                    (remaining - 80.0).abs() < 0.01,
                    "quota percentage mismatch for {provider}"
                );
            }
            TargetRun {
                fixture: "стаб: адаптер вызван, ответ 200".to_string(),
                result: if expected_quota.is_some() {
                    "ok (stub 200; GET+POST)".to_string()
                } else {
                    "ok (stub 200; GET only)".to_string()
                },
                requests: requests.len(),
                models_offered: outcome.catalog.len(),
                outcome,
            }
        }
    }
}

fn family_for(entry: &ProviderEntry) -> String {
    if entry.id == "codex" {
        "codex".to_string()
    } else {
        entry.format.clone().unwrap_or_default()
    }
}

fn skip_reason_for(entry: &ProviderEntry, eligible: bool) -> String {
    if eligible {
        return String::new();
    }
    let keyless = matches!(entry.auth_type.as_deref(), Some("none" | "optional"));
    if keyless {
        return match entry.id.as_str() {
            "g4f-ollama" => "нет ключа (keyless проба needs_key)".to_string(),
            "g4f-pollinations" => "не проверено (keyless проба unknown)".to_string(),
            _ => match catalog::measurability(
                entry.format.as_deref(),
                entry.executor.as_deref(),
                entry.base_url.as_deref(),
            ) {
                catalog::Measurability::Http => {
                    "ошибка (keyless цель не создана sync_targets)".to_string()
                }
                catalog::Measurability::Codex => {
                    "нет адаптера (keyless executor codex вне keyless-ветки)".to_string()
                }
                catalog::Measurability::NotMeasurable => {
                    "нет адаптера (keyless measurability != Http)".to_string()
                }
            },
        };
    }
    match entry.id.as_str() {
        "openrouter" => "нет подключения (нет строки provider_connections)".to_string(),
        "anthropic" => "выключено (строка is_active=0)".to_string(),
        "deepseek" => "нет ключа (активная строка без пригодного токена)".to_string(),
        _ if entry.base_url.is_none() => "ошибка (нет base_url)".to_string(),
        _ => match entry
            .base_url
            .as_deref()
            .and_then(heterion_router_gateway::placeholders::expand_placeholders)
        {
            None => "ошибка (не раскрыт {env:...} плейсхолдер)".to_string(),
            Some(url) if url.contains('{') => "ошибка (не раскрыт параметр адреса)".to_string(),
            Some(url)
                if catalog::measurability(
                    entry.format.as_deref(),
                    entry.executor.as_deref(),
                    Some(&url),
                ) == catalog::Measurability::NotMeasurable =>
            {
                "нет адаптера каталога".to_string()
            }
            Some(_) => panic!("unexplained skip for {}", entry.id),
        },
    }
}

fn quota_scope_for(entry: &ProviderEntry, target: Option<&SyncTarget>) -> String {
    if target.is_none() {
        "не измерено".to_string()
    } else if entry.id == "codex" {
        "listing_only:codex (квота не меряется)".to_string()
    } else if is_local_provider(&entry.id) {
        "listing_only:local (квота не меряется)".to_string()
    } else if target.is_some_and(|target| target.connection_id == ANONYMOUS_CONNECTION) {
        "общий анонимный замер".to_string()
    } else {
        "замер по подключению".to_string()
    }
}

struct MatrixRow {
    provider: String,
    adapter: String,
    auth_mode: String,
    eligible: bool,
    skip_reason: String,
    quota_scope: String,
    fixture: String,
    result: String,
    family: String,
    free_only: bool,
    requests: usize,
    models_offered: usize,
}

fn csv_cell(value: &str) -> String {
    if value.contains(['"', ',', '\n', '\r']) {
        let mut quoted = String::with_capacity(value.len() + 2);
        quoted.push('"');
        for character in value.chars() {
            if character == '"' {
                quoted.push('"');
            }
            quoted.push(character);
        }
        quoted.push('"');
        quoted
    } else {
        value.to_string()
    }
}

fn render_csv(rows: &[MatrixRow]) -> String {
    let mut out = String::new();
    out.push_str(CSV_HEADER);
    out.push('\n');
    for row in rows {
        let eligible = if row.eligible { "да" } else { "нет" };
        let free_only = if row.free_only { "да" } else { "нет" };
        let requests = row.requests.to_string();
        let models_offered = row.models_offered.to_string();
        let fields = [
            row.provider.as_str(),
            row.adapter.as_str(),
            row.auth_mode.as_str(),
            eligible,
            row.skip_reason.as_str(),
            "не проверено",
            "не проверено",
            "не проверено",
            row.quota_scope.as_str(),
            row.fixture.as_str(),
            row.result.as_str(),
            row.family.as_str(),
            free_only,
            requests.as_str(),
            models_offered.as_str(),
        ];
        let line: Vec<String> = fields.iter().map(|field| csv_cell(field)).collect();
        out.push_str(&line.join(","));
        out.push('\n');
    }
    out
}

#[test]
fn listing_paths_do_not_duplicate_segments_or_append_to_queries() {
    assert_eq!(
        catalog::models_url(
            Some("claude"),
            "https://example.test/coding/v1/messages?beta=true"
        )
        .as_deref(),
        Some("https://example.test/coding/v1/models?beta=true")
    );
    assert_eq!(
        catalog::models_url(Some("gemini"), "https://example.test/v1beta/models/").as_deref(),
        Some("https://example.test/v1beta/models")
    );
}

#[tokio::test]
async fn registry_matrix_measures_every_eligible_target_on_loopback_stub() {
    prepare_fixture_env();
    let registry = ProviderRegistry::load();
    assert_eq!(
        registry.len(),
        275,
        "registry size changed; reconcile the D12 matrix explicitly"
    );
    let registry_ids: BTreeSet<&str> = registry.ids().collect();
    assert_eq!(
        registry_ids.len(),
        registry.len(),
        "registry ids must be unique"
    );

    let db = synthetic_db(&registry);
    let raw_targets = sync_targets(&db, &registry, None);
    let raw_providers: BTreeSet<&str> = raw_targets
        .iter()
        .map(|target| target.provider.as_str())
        .collect();
    assert_eq!(
        raw_providers.len(),
        raw_targets.len(),
        "the D02 fixture expects one target per eligible provider"
    );
    let expected: BTreeSet<&str> = registry
        .iter()
        .filter(|entry| {
            !matches!(
                entry.id.as_str(),
                "openrouter" | "anthropic" | "deepseek" | "g4f-ollama" | "g4f-pollinations"
            ) && matches!(
                entry.executor.as_deref(),
                None | Some("default" | "opencode" | "codex")
            ) && matches!(
                entry.format.as_deref(),
                Some("openai" | "openai-responses" | "claude" | "gemini")
            ) && entry.base_url.as_deref().is_some_and(|url| {
                !url.contains('{') && (url.starts_with("https://") || url.starts_with("http://"))
            })
        })
        .map(|entry| entry.id.as_str())
        .collect();
    assert_eq!(raw_providers.len(), expected.len());
    assert_eq!(raw_providers, expected);
    let eligible_count = expected.len();
    let stub = start_fixture_stub().await;
    let stub_port = stub.address().port();
    let targets = rewrite_targets_to_stub(raw_targets, &stub.uri());
    assert_eq!(targets.len(), eligible_count);
    assert_all_targets_loopback(&targets, stub_port);

    let client = loopback_client();
    let coordinator = SyncCoordinator::new(4).with_dedup_window(0);
    let mut runs: HashMap<String, TargetRun> = HashMap::new();
    for target in &targets {
        assert_loopback_url(&target.base_url, stub_port);
        let run = measure_target_on_stub(target, &stub, &client, &coordinator).await;
        let provider = target.provider.as_str();
        assert!(
            runs.insert(target.provider.clone(), run).is_none(),
            "duplicate measured target for {provider}"
        );
    }

    let target_by_provider: HashMap<&str, &SyncTarget> = targets
        .iter()
        .map(|target| (target.provider.as_str(), target))
        .collect();
    let keyless_eligible: BTreeSet<&str> = [
        "g4f-gemini",
        "g4f-groq",
        "g4f-nvidia",
        "heterion-local",
        "kilo-gateway",
        "naga-ac",
        "opencode-free",
        "ovhcloud",
    ]
    .into_iter()
    .collect();
    for provider in &keyless_eligible {
        assert!(
            runs.contains_key(*provider),
            "keyless provider {provider} must be selected"
        );
    }
    for provider in [
        "openrouter",
        "anthropic",
        "deepseek",
        "bedrock",
        "muse-code",
        "cloudflare-ai",
        "g4f-ollama",
        "g4f-pollinations",
    ] {
        assert!(
            !runs.contains_key(provider),
            "ineligible provider {provider} must not have a measured target"
        );
    }

    let mut rows = Vec::with_capacity(registry.len());
    for entry in registry.iter() {
        let provider = entry.id.as_str();
        let run = runs.get(&entry.id);
        let eligible = run.is_some();
        let skip_reason = skip_reason_for(entry, eligible);
        if eligible {
            assert!(
                skip_reason.is_empty(),
                "eligible provider {provider} must not have a skip reason"
            );
        } else {
            assert!(
                !skip_reason.is_empty(),
                "ineligible provider {provider} must carry a skip reason"
            );
        }
        let (fixture, result, requests, models_offered) = match run {
            Some(run) => (
                run.fixture.clone(),
                run.result.clone(),
                run.requests,
                run.models_offered,
            ),
            None => (
                "не проверено (цель не выбрана sync_targets)".to_string(),
                "не проверено (цель не выбрана sync_targets)".to_string(),
                0,
                0,
            ),
        };
        rows.push(MatrixRow {
            provider: entry.id.clone(),
            adapter: entry.executor.clone().unwrap_or_else(|| "default".into()),
            auth_mode: entry.auth_type.clone().unwrap_or_default(),
            eligible,
            skip_reason,
            quota_scope: quota_scope_for(entry, target_by_provider.get(entry.id.as_str()).copied()),
            fixture,
            result,
            family: family_for(entry),
            free_only: entry.free_only.unwrap_or(false),
            requests,
            models_offered,
        });
    }

    assert_eq!(rows.len(), 275);
    assert_eq!(
        rows.iter().filter(|row| row.eligible).count(),
        eligible_count
    );
    assert_eq!(
        rows.iter().filter(|row| !row.eligible).count(),
        registry.len() - eligible_count
    );
    let row_ids: BTreeSet<&str> = rows.iter().map(|row| row.provider.as_str()).collect();
    assert_eq!(
        row_ids, registry_ids,
        "matrix rows must cover exactly the registry ids"
    );

    let csv_opt_in = std::env::var("HETERION_ROUTER_D12_CSV")
        .ok()
        .map(|path| path.trim().to_string())
        .filter(|path| !path.is_empty());
    if let Some(path) = csv_opt_in.as_deref() {
        let csv = render_csv(&rows);
        std::fs::write(path, csv.as_bytes())
            .unwrap_or_else(|error| panic!("failed to write D12 CSV to {path}: {error}"));
        let written = std::fs::read(path).expect("read back written D12 CSV");
        assert_eq!(
            written,
            csv.as_bytes(),
            "D12 CSV must round-trip deterministically"
        );
        let row_count = rows.len();
        let byte_count = csv.len();
        println!("D12 CSV written: {path} rows={row_count} bytes={byte_count}");
    }
    let csv_written = csv_opt_in.is_some();
    println!(
        "D12 matrix: registry=275 unique_ids=275 eligible={eligible_count} csv_opt_in={csv_written}"
    );
}

#[tokio::test]
async fn keyless_optional_and_free_only_targets_use_anonymous_adapter_path() {
    prepare_fixture_env();
    let registry = ProviderRegistry::load();
    let db = synthetic_db(&registry);
    let keyless: Vec<SyncTarget> = sync_targets(&db, &registry, None)
        .into_iter()
        .filter(|target| {
            matches!(
                registry
                    .get(&target.provider)
                    .and_then(|entry| entry.auth_type.as_deref()),
                Some("none" | "optional")
            )
        })
        .collect();
    let keyless_ids: BTreeSet<&str> = keyless
        .iter()
        .map(|target| target.provider.as_str())
        .collect();
    assert_eq!(
        keyless_ids,
        BTreeSet::from([
            "g4f-gemini",
            "g4f-groq",
            "g4f-nvidia",
            "heterion-local",
            "kilo-gateway",
            "naga-ac",
            "opencode-free",
            "ovhcloud",
        ])
    );
    for target in &keyless {
        assert!(target.token.is_empty(), "keyless target carries no token");
        assert_eq!(target.connection_id, ANONYMOUS_CONNECTION);
    }

    let stub = start_fixture_stub().await;
    let stub_port = stub.address().port();
    let targets = rewrite_targets_to_stub(keyless, &stub.uri());
    assert_all_targets_loopback(&targets, stub_port);
    let client = loopback_client();
    let coordinator = SyncCoordinator::new(2).with_dedup_window(0);
    for target in &targets {
        assert_loopback_url(&target.base_url, stub_port);
        let run = measure_target_on_stub(target, &stub, &client, &coordinator).await;
        assert_eq!(run.outcome.connection_id, ANONYMOUS_CONNECTION);
        if target.provider == "opencode-free" {
            assert!(
                target.free_only,
                "opencode-free is free_only in the registry"
            );
            assert_eq!(
                run.outcome
                    .catalog
                    .iter()
                    .map(|model| model.id.as_str())
                    .collect::<Vec<_>>(),
                vec!["free-model"],
                "free_only keeps only zero-priced models in the offered catalogue"
            );
            assert_eq!(
                run.outcome
                    .observed_catalog
                    .iter()
                    .map(|model| model.id.as_str())
                    .collect::<Vec<_>>(),
                vec!["free-model", "paid-model", "unknown-price"],
                "observed catalogue keeps the full listing"
            );
            assert_eq!(
                run.outcome.quota.as_ref().map(|reading| reading.state),
                Some(QuotaState::Available)
            );
            store_outcome(&db, &run.outcome);
            let live = live_catalog(&db, &coordinator.health());
            assert_eq!(
                live.get("opencode-free").cloned().unwrap_or_default(),
                vec!["free-model".to_string()]
            );
            let state = CatalogState::new();
            assert_eq!(state.publish(live), 1);
            assert_eq!(
                state
                    .snapshot()
                    .models
                    .get("opencode-free")
                    .cloned()
                    .unwrap_or_default(),
                vec!["free-model".to_string()]
            );
        } else if target.provider == "heterion-local" {
            assert_eq!(run.requests, 1, "local listing must not send a quota probe");
            assert!(run.outcome.quota.is_none());
        }
    }

    let requests = stub.received_requests().await.unwrap_or_default();
    assert!(!requests.is_empty());
    let expected_host = stub.address().to_string();
    for request in &requests {
        assert!(
            request.headers.get("authorization").is_none(),
            "keyless/optional target sent Authorization"
        );
        assert!(
            header_value(request, "host") == Some(expected_host.as_str()),
            "keyless request did not target loopback stub"
        );
    }
}

#[tokio::test]
async fn codex_adapter_uses_account_header_visibility_filter_and_no_quota_probe() {
    prepare_fixture_env();
    let registry = ProviderRegistry::load();
    let db = synthetic_db(&registry);
    let codex = sync_targets(&db, &registry, None)
        .into_iter()
        .find(|target| target.provider == "codex")
        .expect("codex must be selected through its oauth connection");
    assert_eq!(codex.connection_id, "fixture-conn-codex");
    assert_eq!(codex.format, "openai-responses");
    assert!(!codex.free_only);
    assert!(codex.proxy_url.is_none());
    assert_eq!(
        decode_account_id(&codex.token).as_deref(),
        Some(CODEX_ACCOUNT)
    );

    let stub = MockServer::start().await;
    let stub_port = stub.address().port();
    assert_ne!(stub_port, 20128);
    let targets = rewrite_targets_to_stub(vec![codex], &stub.uri());
    assert_all_targets_loopback(&targets, stub_port);
    let target = &targets[0];

    Mock::given(method("GET"))
        .and(path("/backend-api/codex/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [
                {"slug": "visible-a", "visibility": "list"},
                {"slug": "hidden-b", "visibility": "hide"},
                {"id": "visible-c"}
            ]
        })))
        .expect(1)
        .mount(&stub)
        .await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&stub)
        .await;

    let client = loopback_client();
    let coordinator = SyncCoordinator::new(1).with_dedup_window(0);
    assert_loopback_url(&target.base_url, stub_port);
    let outcome = coordinator.measure(&client, target.clone()).await;
    assert!(
        outcome.error.is_none(),
        "unexpected codex adapter error: {:?}",
        outcome.error
    );
    assert_eq!(outcome.provider, "codex");
    assert_eq!(outcome.connection_id, target.connection_id);
    assert_eq!(
        outcome
            .catalog
            .iter()
            .map(|model| model.id.as_str())
            .collect::<Vec<_>>(),
        vec!["visible-a", "visible-c"],
        "codex catalogue keeps only visible entries"
    );
    assert_eq!(
        outcome
            .observed_catalog
            .iter()
            .map(|model| model.id.as_str())
            .collect::<Vec<_>>(),
        vec!["visible-a", "visible-c"]
    );
    assert!(
        outcome.quota.is_none(),
        "codex measurement is listing-only and must not probe quota"
    );

    let requests = stub.received_requests().await.unwrap_or_default();
    assert_eq!(requests.len(), 1, "codex must make one catalog GET");
    let request = &requests[0];
    assert_eq!(request.method.as_str(), "GET");
    assert_eq!(request.url.path(), "/backend-api/codex/models");
    assert_eq!(request.url.query(), Some("client_version=0.200.0"));
    let expected_host = stub.address().to_string();
    assert!(
        header_value(request, "host") == Some(expected_host.as_str()),
        "codex request did not target loopback stub"
    );
    let token = target.token.as_str();
    let expected_auth = format!("Bearer {token}");
    assert!(
        header_value(request, "authorization") == Some(expected_auth.as_str()),
        "codex must send its oauth access token"
    );
    assert!(
        header_value(request, "chatgpt-account-id") == Some(CODEX_ACCOUNT),
        "codex must send the account id decoded from the token"
    );
    assert!(
        header_value(request, "originator").is_some_and(|value| !value.trim().is_empty()),
        "codex must send an originator"
    );
    stub.verify().await;
}

#[tokio::test]
async fn oauth_claude_and_gemini_targets_use_their_family_paths_and_headers() {
    prepare_fixture_env();
    let registry = ProviderRegistry::load();
    let db = synthetic_db(&registry);
    let selected: Vec<SyncTarget> = sync_targets(&db, &registry, None)
        .into_iter()
        .filter(|target| matches!(target.provider.as_str(), "claude" | "gemini"))
        .collect();
    assert_eq!(selected.len(), 2, "claude and gemini must both be selected");
    let claude = selected
        .iter()
        .find(|target| target.provider == "claude")
        .expect("claude target");
    assert_eq!(claude.format, "claude");
    assert_eq!(
        registry
            .get("claude")
            .and_then(|entry| entry.auth_type.as_deref()),
        Some("oauth")
    );
    assert_eq!(claude.token, "fixture-oauth-claude");
    let gemini = selected
        .iter()
        .find(|target| target.provider == "gemini")
        .expect("gemini target");
    assert_eq!(gemini.format, "gemini");
    assert_eq!(gemini.token, "fixture-key-gemini");

    let stub = start_fixture_stub().await;
    let stub_port = stub.address().port();
    let targets = rewrite_targets_to_stub(selected, &stub.uri());
    assert_all_targets_loopback(&targets, stub_port);
    let client = loopback_client();
    let coordinator = SyncCoordinator::new(2).with_dedup_window(0);
    for target in &targets {
        let provider = target.provider.as_str();
        assert_loopback_url(&target.base_url, stub_port);
        let run = measure_target_on_stub(target, &stub, &client, &coordinator).await;
        assert!(run.outcome.error.is_none());
        assert_eq!(run.outcome.catalog.len(), 3);
        assert_eq!(
            run.outcome.connection_id,
            format!("fixture-conn-{provider}")
        );
    }

    let requests = stub.received_requests().await.unwrap_or_default();
    assert!(
        requests.iter().any(|request| {
            request.method.as_str() == "GET"
                && request.url.path() == "/v1/models"
                && header_value(request, "authorization") == Some("Bearer fixture-oauth-claude")
        }),
        "claude OAuth connection must call the claude models path with its bearer"
    );
    assert!(
        requests.iter().any(|request| {
            request.method.as_str() == "POST"
                && request.url.path() == "/v1/messages"
                && header_value(request, "authorization") == Some("Bearer fixture-oauth-claude")
        }),
        "claude quota probe must call the claude messages endpoint"
    );
    assert!(
        requests.iter().any(|request| {
            request.method.as_str() == "GET"
                && request.url.path() == "/v1beta/models"
                && header_value(request, "x-goog-api-key") == Some("fixture-key-gemini")
                && request.headers.get("authorization").is_none()
        }),
        "gemini models path must use x-goog-api-key, not Authorization"
    );
    assert!(
        requests.iter().any(|request| {
            request.method.as_str() == "POST"
                && request.url.path().ends_with(":generateContent")
                && header_value(request, "x-goog-api-key") == Some("fixture-key-gemini")
                && request.headers.get("authorization").is_none()
        }),
        "gemini quota probe must use its generateContent path and key header"
    );
}

#[tokio::test]
async fn multiple_connections_and_rotated_credentials_use_their_own_key_through_adapter() {
    prepare_fixture_env();
    let registry = ProviderRegistry::load();
    let db = database();
    for (id, priority, active, key) in [
        ("conn-gemma-high", 10_i64, true, "fixture-key-high"),
        ("conn-gemma-low", 5, true, "fixture-key-low"),
        ("conn-gemma-off", 1, false, "fixture-key-off"),
    ] {
        upsert_connection(
            &db,
            &connection_row(id, "mlx-gemma", priority, active, "apikey", Some(key), None),
        );
    }
    let initial: Vec<SyncTarget> = sync_targets(&db, &registry, None)
        .into_iter()
        .filter(|target| target.provider == "mlx-gemma")
        .collect();
    assert_eq!(initial.len(), 2, "only active connections become targets");
    let initial_high = initial
        .iter()
        .find(|target| target.connection_id == "conn-gemma-high")
        .expect("high priority target");
    assert_eq!(initial_high.token, "fixture-key-high");
    let initial_low = initial
        .iter()
        .find(|target| target.connection_id == "conn-gemma-low")
        .expect("low priority target");
    assert_eq!(initial_low.token, "fixture-key-low");

    let stub = start_fixture_stub().await;
    let stub_port = stub.address().port();
    let targets = rewrite_targets_to_stub(initial, &stub.uri());
    assert_all_targets_loopback(&targets, stub_port);
    let client = loopback_client();
    let coordinator = SyncCoordinator::new(2).with_dedup_window(0);
    for target in &targets {
        assert_loopback_url(&target.base_url, stub_port);
        let run = measure_target_on_stub(target, &stub, &client, &coordinator).await;
        assert!(run.outcome.error.is_none());
        assert_eq!(run.requests, 2);
    }
    let initial_requests = stub.received_requests().await.unwrap_or_default();
    assert_eq!(initial_requests.len(), 4, "two targets, GET+POST each");
    let seen_keys: BTreeSet<String> = initial_requests
        .iter()
        .filter_map(|request| header_value(request, "authorization"))
        .map(str::to_string)
        .collect();
    assert_eq!(
        seen_keys,
        BTreeSet::from([
            "Bearer fixture-key-high".to_string(),
            "Bearer fixture-key-low".to_string(),
        ]),
        "each connection must use its own key"
    );

    let before_rotation = initial_requests.len();
    upsert_connection(
        &db,
        &connection_row(
            "conn-gemma-high",
            "mlx-gemma",
            10,
            true,
            "apikey",
            Some("fixture-key-high-rotated"),
            None,
        ),
    );
    let rotated: Vec<SyncTarget> = sync_targets(&db, &registry, None)
        .into_iter()
        .filter(|target| target.provider == "mlx-gemma")
        .collect();
    assert_eq!(rotated.len(), 2);
    let rotated_high = rotated
        .iter()
        .find(|target| target.connection_id == "conn-gemma-high")
        .expect("rotated high target");
    assert_eq!(rotated_high.token, "fixture-key-high-rotated");
    let rotated_low = rotated
        .iter()
        .find(|target| target.connection_id == "conn-gemma-low")
        .expect("low target stays");
    assert_eq!(rotated_low.token, "fixture-key-low");

    let high_only = rewrite_targets_to_stub(vec![rotated_high.clone()], &stub.uri());
    assert_all_targets_loopback(&high_only, stub_port);
    assert_loopback_url(&high_only[0].base_url, stub_port);
    let run = measure_target_on_stub(&high_only[0], &stub, &client, &coordinator).await;
    assert!(run.outcome.error.is_none());
    assert_eq!(run.requests, 2);
    let all_requests = stub.received_requests().await.unwrap_or_default();
    let new_requests = &all_requests[before_rotation..];
    assert_eq!(new_requests.len(), 2);
    for request in new_requests {
        assert!(
            header_value(request, "authorization") == Some("Bearer fixture-key-high-rotated"),
            "rotated connection must send the new key only"
        );
    }
}
