//! Admin API backing the dashboard.
//!
//! Serves what the JS dashboard showed, over the same SQLite the gateway
//! already uses: which providers are live, how combos resolve, recent usage
//! and recent calls, and the API keys that guard it all. Secrets are never
//! serialised — list endpoints expose only prefixes — except at creation,
//! when the new secret is returned exactly once.
//!
//! Mutations stay deliberately small: combo metadata and contents,
//! connection activity/priority, and key issuance/revocation. Credential
//! rotation for providers is not exposed here; it stays a JS-dashboard/CLI
//! operation until the Rust side owns decryption.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path as StdPath, PathBuf};
use std::time::Duration;

use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
};
use heterion_router_core::ChatCompletionRequest;
use heterion_router_crypto::{FieldCrypto, load_secret};
use heterion_router_db::repos;
use heterion_router_db::repos::ProviderProbeRow;
use heterion_router_providers::{ProviderEntry, parse_wire_format};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::AppState;
use crate::JsonBody;
use crate::apikeys;
use crate::auth::ManageAuthenticated;
use crate::combos::{dispatch_backend, parse_combo_rich};
use crate::{provider_status, provider_sync, restart};

/// Query for the time-ranged endpoints.
#[derive(Debug, Deserialize)]
pub struct ListQuery {
    /// Window length in days (clamped to 1..=90). Defaults to 7.
    pub days: Option<u32>,
    /// Maximum rows to return (clamped to 1..=500). Defaults to 100.
    pub limit: Option<u32>,
}

impl ListQuery {
    /// SQLite datetime modifier for the requested window.
    fn since(&self) -> String {
        format!("-{} days", self.days.unwrap_or(7).clamp(1, 90))
    }

    fn limit(&self) -> usize {
        self.limit.unwrap_or(100).clamp(1, 500) as usize
    }
}

/// `GET /api/overview` — gateway identity, live backends and row counts.
pub async fn overview(State(state): State<AppState>, _auth: ManageAuthenticated) -> Json<Value> {
    let mut combos = 0;
    let mut connections_active = 0;
    let mut connections_total = 0;
    let mut api_keys = 0;

    if let Some(db) = state.db.as_ref() {
        let guard = db.connection();
        combos = repos::list_active_combos(&guard)
            .map(|rows| rows.len())
            .unwrap_or(0);
        if let Ok(rows) = repos::list_connections(&guard) {
            connections_total = rows.len();
            connections_active = rows.iter().filter(|row| row.is_active).count();
        }
        api_keys = repos::count_active_api_keys(&guard).unwrap_or(0);
    }

    let mut backends = state.backend_names.clone();
    backends.sort();
    backends.dedup();

    Json(json!({
        "status": "ok",
        "backend": state.backend.name(),
        "backends": backends,
        "counts": {
            "combos": combos,
            "connections_active": connections_active,
            "connections_total": connections_total,
            "api_keys": api_keys,
        },
    }))
}

/// `GET /api/combos` — every combo with each entry's dispatch verdict.
///
/// `servable` per entry comes from the router's own predicate, so the UI shows
/// exactly what the gateway would do.
pub async fn combos(State(state): State<AppState>, _auth: ManageAuthenticated) -> Json<Value> {
    let Some(db) = state.db.as_ref() else {
        return Json(json!({ "combos": [] }));
    };
    let Some(registry) = state.registry.as_ref() else {
        return Json(json!({ "combos": [] }));
    };

    let available: std::collections::HashSet<String> =
        state.backend_names.iter().cloned().collect();
    let guard = db.connection();
    let mut out: Vec<Value> = Vec::new();

    if let Ok(rows) = repos::list_active_combos(&guard) {
        for row in rows {
            let data: Value = serde_json::from_str(&row.data).unwrap_or(Value::Null);
            let (strategy, rich) = parse_combo_rich(&data).unwrap_or_default();
            let entries: Vec<Value> = rich
                .iter()
                .map(|item| {
                    let backend = dispatch_backend(&item.entry, registry, &available);
                    json!({
                        "id": item.id,
                        "provider": item.entry.provider,
                        "model": item.entry.model,
                        "weight": item.weight,
                        "backend": backend,
                        "servable": backend.is_some(),
                    })
                })
                .collect();
            out.push(json!({
                "id": row.id,
                "name": row.name,
                "strategy": strategy,
                "sort_order": row.sort_order,
                "is_hidden": is_hidden(&row.data),
                "active": row.active,
                "servable_entries": entries.iter().filter(|entry| entry["servable"] == json!(true)).count(),
                "total_entries": entries.len(),
                "entries": entries,
            }));
        }
    }

    Json(json!({ "combos": out }))
}

/// `GET /api/connections` — providers and their connections, secrets masked.
pub async fn connections(State(state): State<AppState>, _auth: ManageAuthenticated) -> Json<Value> {
    let Some(db) = state.db.as_ref() else {
        return Json(json!({ "connections": [] }));
    };

    let servable: std::collections::HashSet<String> = {
        let mut set = std::collections::HashSet::new();
        if let Some(registry) = state.registry.as_ref() {
            for name in &state.backend_names {
                // Backend names are canonical ids; also expose aliases that
                // point at them so the UI can match stored provider strings.
                set.insert(name.clone());
                for entry in registry.iter() {
                    if &entry.id == name
                        && let Some(alias) = entry.alias.as_deref()
                    {
                        set.insert(alias.to_string());
                    }
                }
            }
        }
        set
    };

    let guard = db.connection();
    let rows = match repos::list_connections(&guard) {
        Ok(rows) => rows,
        Err(error) => {
            return Json(json!({ "connection_error": error.to_string(), "connections": [] }));
        }
    };

    let connections: Vec<Value> = rows
        .iter()
        .map(|row| {
            json!({
                "id": row.id,
                "provider": row.provider,
                "name": row.name,
                "email": row.email,
                "auth_type": row.auth_type,
                "is_active": row.is_active,
                "priority": row.priority,
                "expires_at": row.expires_at,
                "test_status": row.test_status,
                "last_error": row.last_error,
                "has_credential": row.has_credential,
                "has_proxy": row.has_proxy,
                "proxy_enabled": row.proxy_enabled,
                "proxy": proxy_summary_from_sidecar(row.provider_specific_data.as_deref()),
                "servable": servable.contains(&row.provider),
            })
        })
        .collect();

    Json(json!({ "connections": connections }))
}

/// `GET /api/providers` — the providers an operator can add a key for.
///
/// The catalogue is the registry filtered down to what the gateway can
/// actually serve: an HTTP(S) base URL, at least one model, and a wire
/// format the transports understand. The registry is bigger; this is the
/// subset a credential can be attached to.
///
/// Every entry also carries the *measured* reason it is (not) served, and the
/// `matrix` key holds the whole registry with the same reasons — so the
/// operator can tell "needs a key" from "needs code" from "the platform is
/// gone".
pub async fn providers(State(state): State<AppState>, _auth: ManageAuthenticated) -> Json<Value> {
    let Some(registry) = state.registry.as_ref() else {
        return Json(json!({ "providers": [], "matrix": [] }));
    };

    let (probes, connected) = provider_probe_state(&state);
    let (all_probes, account_stats) = provider_detail_state(&state);
    let served: HashSet<&str> = state.backend_names.iter().map(String::as_str).collect();
    let web_adapters = web_adapter_ids(&state);

    let snapshot = state
        .catalog_state
        .as_ref()
        .map(|catalog| catalog.snapshot());
    let matrix: Vec<Value> = registry
        .iter()
        .map(|entry| {
            let facts = crate::provider_status::ProviderFacts {
                served: served.contains(entry.id.as_str()),
                connected: connected.contains(entry.id.as_str()),
                format: entry.format.clone(),
                executor: entry.executor.clone(),
                auth_type: entry.auth_type.clone(),
                modelled: entry
                    .format
                    .as_deref()
                    .is_some_and(|format| parse_wire_format(format).is_some())
                    || has_own_executor(entry),
                web_adapter: web_adapters.contains(entry.id.as_str()),
                probe: probes
                    .get(entry.id.as_str())
                    .map(|row| crate::provider_status::ProviderReason::parse(&row.reason)),
            };
            let reason = crate::provider_status::reason_for(&facts);
            // The probe of this provider, written out here and not in a helper:
            // the shape of the answer is part of the contract, and a helper
            // hides it from everything that reads the handler.
            // Inline contract shape: desktop/gpui/tests/contract.rs reads these keys.
            let last_probe = match all_probes.get(entry.id.as_str()) {
                Some(probe) => json!({
                    "url": probe.url,
                    "status": probe.status,
                    "reason": probe.reason,
                    "body": probe.body,
                    "at": probe.at,
                    "stale_at": probe.stale_at,
                    "stale": probe.stale,
                }),
                None => Value::Null,
            };
            let (active, total, last_success_at) = account_stats
                .get(entry.id.as_str())
                .map(|(a, t, ts)| (*a, *t, ts.clone()))
                .unwrap_or((0, 0, None));
            let accounts = json!({
                "active": active,
                "total": total,
                "last_success_at": last_success_at,
            });
            json!({
                "id": entry.id,
                "name": provider_label(&entry.id),
                "auth_type": entry.auth_type.clone().unwrap_or_default(),
                "format": entry.format.clone().unwrap_or_default(),
                "needs_key": !matches!(
                    entry.auth_type.as_deref().unwrap_or_default(),
                    "none" | "optional"
                ),
                "base_url": entry.base_url.clone().unwrap_or_default(),
                "models": snapshot.as_ref().and_then(|s|s.account_models(&entry.id)).map_or(entry.models.len(), |models|models.len()),
                "served": reason.is_served(),
                "reason": reason.as_str(),
                "can_add_key": is_key_provider(entry),
                "last_probe": last_probe,
                "accounts": accounts,
            })
        })
        .collect();

    let providers: Vec<Value> = matrix
        .iter()
        .filter(|entry| entry["can_add_key"] == json!(true))
        .cloned()
        .collect();

    Json(json!({ "providers": providers, "matrix": matrix }))
}

/// The stored probes and the providers that have a connection.
fn provider_probe_state(state: &AppState) -> (HashMap<String, ProviderProbeRow>, HashSet<String>) {
    let Some(db) = state.db.as_ref() else {
        return (HashMap::new(), HashSet::new());
    };
    let guard = db.connection();
    // Probes use SQLite UTC timestamps. Expire the panel's verdict, not the history.
    let cutoff: String = guard
        .query_row("SELECT datetime('now', '-24 hours')", [], |row| row.get(0))
        .unwrap_or_default();
    let probes = repos::list_provider_probes(&guard)
        .into_iter()
        .filter(|row| row.probed_at > cutoff)
        .map(|row| (row.provider.clone(), row))
        .collect();
    let connected = repos::list_connections(&guard)
        .unwrap_or_default()
        .into_iter()
        .map(|row| row.provider)
        .collect();
    (probes, connected)
}

struct ProbeDetail {
    url: String,
    status: Option<i64>,
    reason: String,
    body: String,
    at: String,
    stale_at: Option<String>,
    stale: bool,
}

/// Latest stored probe per provider (including expired history, explicitly
/// tagged with `stale` and `stale_at`) plus live connection/call-log health.
/// `provider_probe_state` remains the source for `reason`, so old probes never
/// produce `needs_key`; this helper only supplies values rendered inline below.
type ProbeDetailMap = HashMap<String, ProbeDetail>;
type AccountSummaryRows = HashMap<String, (i64, i64, Option<String>)>;

fn provider_detail_state(state: &AppState) -> (ProbeDetailMap, AccountSummaryRows) {
    let Some(db) = state.db.as_ref() else {
        return (HashMap::new(), HashMap::new());
    };
    let guard = db.connection();
    let mut probes_map = HashMap::new();
    if let Ok(mut stmt) = guard.prepare(
        "SELECT provider, url, status, reason, body_excerpt, probed_at, \
         datetime(probed_at, '+24 hours'), probed_at > datetime('now', '-24 hours') \
         FROM provider_probes",
    ) && let Ok(rows) = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            ProbeDetail {
                url: row.get(1)?,
                status: row.get(2)?,
                reason: row.get(3)?,
                body: row.get(4)?,
                at: row.get(5)?,
                stale_at: row.get(6)?,
                stale: !row.get::<_, bool>(7)?,
            },
        ))
    }) {
        for (provider, detail) in rows.flatten() {
            probes_map.insert(provider, detail);
        }
    }
    let mut account_stats: HashMap<String, (i64, i64)> = HashMap::new();
    if let Ok(mut stmt) = guard.prepare(
        "SELECT provider, SUM(CASE WHEN is_active = 1 THEN 1 ELSE 0 END), COUNT(*) \
         FROM provider_connections GROUP BY provider",
    ) && let Ok(rows) = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, i64>(1)?.max(0),
            row.get::<_, i64>(2)?,
        ))
    }) {
        for (provider, active, total) in rows.flatten() {
            account_stats.insert(provider, (active, total));
        }
    }
    let mut last_success: HashMap<String, String> = HashMap::new();
    if let Ok(mut stmt) = guard.prepare(
        "SELECT provider, MAX(timestamp) FROM call_logs WHERE status BETWEEN 200 AND 299 GROUP BY provider",
    ) && let Ok(rows) = stmt.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))) {
        for (provider, ts) in rows.flatten() {
            if let Some(ts) = ts {
                last_success.insert(provider, ts);
            }
        }
    }
    let accounts_map = account_stats
        .into_iter()
        .map(|(provider, (active, total))| {
            let ts = last_success.get(&provider).cloned();
            (provider, (active, total, ts))
        })
        .collect();
    (probes_map, accounts_map)
}

/// The providers the web driver has an adapter for.
fn web_adapter_ids(state: &AppState) -> HashSet<String> {
    state.web_adapters.iter().cloned().collect()
}

/// `GET /api/routing/plan?model=auto` — the `auto` plan with its reasons.
///
/// The plan says which models are tried and in which order. This says why a
/// model the registry lists is *not* in it: every candidate of the pool
/// carries its base priority, quality score, availability, soft cooldown and
/// — when it was dropped — the reason (`no_backend`, `no_vision`,
/// `no_tools`, `context`, `cooldown`, `breaker`, `zero_score`).
pub async fn routing_plan(
    State(state): State<AppState>,
    _auth: ManageAuthenticated,
    axum::extract::Query(query): axum::extract::Query<PlanQuery>,
) -> Json<Value> {
    let Some(router) = state.router.as_ref() else {
        return Json(json!({ "error": "the gateway does not run a router" }));
    };

    let model = query.model.unwrap_or_else(|| "auto".to_string());
    if model != "auto" && model != crate::routing::AUTO_COMBO_NAME {
        return Json(json!({ "error": format!("only the auto plan is explained, got {model}") }));
    }

    // The plan is built for a request, so the filters that depend on the
    // request (vision, tools, context) are decided for it. The caller says
    // what the request looks like: an agent run carries tools, a chat does
    // not, and the two plans differ.
    let with_tools = PlanQuery::flag(query.tools.as_ref());
    let with_images = PlanQuery::flag(query.images.as_ref());
    let content = if with_images {
        json!([
            { "type": "text", "text": "plan" },
            {
                "type": "image_url",
                "image_url": { "url": "data:image/png;base64,iVBORw0KGgoAAAANSUhEUg==" }
            }
        ])
    } else {
        json!("plan")
    };
    let tools = with_tools.then(|| {
        json!([
            {
                "type": "function",
                "function": {
                    "name": "probe",
                    "description": "a tool, so the plan is built for a request that has one",
                    "parameters": { "type": "object", "properties": {} }
                }
            }
        ])
    });
    let request = ChatCompletionRequest {
        model: model.clone(),
        messages: vec![heterion_router_core::ChatMessage {
            role: "user".to_string(),
            content: Some(content),
            reasoning_content: None,
            tool_calls: None,
            tool_call_id: None,
            name: None,
        }],
        stream: false,
        max_tokens: None,
        temperature: None,
        top_p: None,
        tools,
        tool_choice: None,
        ..Default::default()
    };

    // The candidates are written out here, and not taken from the router as a
    // value: the shape of a row of the plan is part of the contract, and the
    // client decodes it field by field.
    let candidates: Vec<Value> = router
        .auto_plan_debug(&request)
        .iter()
        .map(|candidate| {
            json!({
                "provider": candidate.provider,
                "model": candidate.model,
                "base_priority": candidate.base_priority,
                "quality_score": candidate.quality_score,
                "availability": candidate.availability,
                "soft_cooldown": candidate.soft_cooldown,
                "effective": candidate.effective,
                "excluded": candidate.excluded,
            })
        })
        .collect();
    Json(json!({
        "model": model,
        "tools": with_tools,
        "images": with_images,
        "candidates": candidates,
    }))
}

/// The query of `GET /api/routing/plan`.
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct PlanQuery {
    /// The model whose plan to explain; only `auto` is explained.
    #[serde(default)]
    pub model: Option<String>,
    /// Whether the request carries tools (an agent run does).
    ///
    /// A string, not a bool: `?tools=1` is what an operator types, and axum's
    /// bool deserializer rejects it.
    #[serde(default)]
    pub tools: Option<String>,
    /// Whether the request carries an image.
    #[serde(default)]
    pub images: Option<String>,
}

impl PlanQuery {
    /// Whether a flag was switched on: `1`, `true` and `yes` all mean yes.
    fn flag(value: Option<&String>) -> bool {
        value.is_some_and(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
    }
}

/// `POST /api/providers/{id}/probe` — measure one provider again.
///
/// The probe asks the platform whether it answers *without* a credential and
/// stores the verdict, so the matrix stops being a snapshot of a past run.
/// A provider that cannot be probed (no base URL, a format the gateway cannot
/// speak) is reported as such rather than silently kept.
pub async fn probe_provider(
    State(state): State<AppState>,
    Path(provider): Path<String>,
    _auth: ManageAuthenticated,
) -> impl IntoResponse {
    let Some(registry) = state.registry.as_ref() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "registry unavailable"})),
        );
    };
    let Some(entry) = registry.get(&provider) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": format!("unknown provider: {provider}")})),
        );
    };
    probe_provider_entry(&state, provider, entry, || {
        provider_sync::local_keyless_base_url(registry)
    })
    .await
}

async fn probe_provider_entry(
    state: &AppState,
    provider: String,
    entry: &ProviderEntry,
    local_base_url: impl FnOnce() -> Option<String>,
) -> (StatusCode, Json<Value>) {
    let local = entry.id == "heterion-local";
    let base_url = if local {
        local_base_url()
            .filter(|url| provider_sync::is_local_keyless_url(url))
            .map(Cow::Owned)
    } else {
        entry.base_url.as_deref().map(Cow::Borrowed)
    };
    let Some(base_url) = base_url else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "the provider declares no base URL"})),
        );
    };
    let model = entry.models.first().map(|model| model.id.as_str());
    let timeout = Duration::from_secs(10);
    let http = if local {
        provider_sync::local_keyless_http(timeout)
    } else {
        reqwest::Client::builder().timeout(timeout).build()
    };
    let http = match http {
        Ok(http) => http,
        Err(error) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"error": error.to_string()})),
            );
        }
    };
    let Some(outcome) =
        provider_status::probe(&http, entry.format.as_deref(), &base_url, model).await
    else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "the provider has no probeable endpoint"})),
        );
    };
    if let Some(db) = state.db.as_ref() {
        let probe_id = if local { entry.id.as_str() } else { &provider };
        provider_sync::store_provider_probe(db, probe_id, &base_url, &outcome);
    }
    (
        StatusCode::OK,
        Json(json!({
            "provider": provider,
            "url": outcome.url,
            "status": outcome.status,
            "reason": outcome.reason.as_str(),
            "body": outcome.body,
        })),
    )
}

/// The storage sentinel for a keyless provider is not a connection the
/// clients can open: present it as an unscoped measurement.
fn connection_scope(connection_id: &str) -> &str {
    if connection_id == crate::provider_sync::ANONYMOUS_CONNECTION {
        ""
    } else {
        connection_id
    }
}

/// `GET /api/providers/catalog` — the model catalogue the platforms themselves
/// published.
///
/// The registry says what a platform looked like on the day the catalogue was
/// written; this says what it serves today. The two are kept apart on
/// purpose: the registry is the curated list, this is the measurement.
pub async fn provider_catalog(
    State(state): State<AppState>,
    _auth: ManageAuthenticated,
) -> Json<Value> {
    let Some(db) = state.db.as_ref() else {
        return Json(json!({ "providers": [] }));
    };
    let guard = db.connection();
    let rows = repos::list_provider_catalog(&guard);
    let availability = repos::model_availability(&guard).unwrap_or_default();
    let hidden_providers = repos::unavailable_providers(&guard).unwrap_or_default();

    let mut by_provider: std::collections::BTreeMap<String, Vec<&repos::ProviderCatalogRow>> =
        std::collections::BTreeMap::new();
    for row in &rows {
        if hidden_providers.contains(&row.provider) {
            continue;
        }
        if availability
            .get(&(row.provider.clone(), row.model_id.clone()))
            .is_some_and(|entry| !entry.available)
        {
            continue;
        }
        by_provider
            .entry(row.provider.clone())
            .or_default()
            .push(row);
    }

    let providers: Vec<Value> = by_provider
        .into_iter()
        .map(|(provider, rows)| {
            // Several connections of one provider publish the same list, so the
            // catalogue is deduplicated: the area serves one set of models, the
            // connections only differ in the key.
            let mut seen: HashSet<&str> = HashSet::new();
            let models: Vec<Value> = rows
                .iter()
                .filter(|row| seen.insert(row.model_id.as_str()))
                .map(|row| {
                    let stale = row.stale_at.is_some();
                    // Any authoritative observation proves the model was supported
                    // then; misses change freshness, not that historical evidence.
                    let support = if row.observed_unix > 0 {
                        "supported"
                    } else {
                        "unknown"
                    };
                    let freshness = if stale {
                        "stale"
                    } else if row.observed_unix > 0 {
                        "fresh"
                    } else {
                        "unknown"
                    };
                    json!({
                        "id": row.model_id,
                        "context_length": row.context_length,
                        "connection_id": connection_scope(&row.connection_id),
                        "support": support,
                        "freshness": freshness,
                        "stale": stale,
                        "source": Value::Null,
                        "as_of": row.fetched_at,
                        "last_seen": (row.observed_unix > 0).then_some(row.observed_unix),
                        "stale_at": row.stale_at,
                        "misses": row.misses,
                        "admitted": row.admitted,
                        "admission": if row.observed_unix == 0 { "unknown" } else if row.admitted { "admitted_to_auto" } else { "excluded_from_auto" },
                        "reason": (row.misses >= 2).then_some("two_consecutive_misses"),
                    })
                })
                .collect();
            json!({
                "provider": provider,
                "count": models.len(),
                "fetched_at": rows.first().map(|row| row.fetched_at.clone()),
                "models": models,
            })
        })
        .collect();
    Json(json!({ "providers": providers }))
}

/// `GET /api/providers/quota` — how much of each provider's budget is left.
///
/// The reading is what the platform said: the rate-limit headers of its
/// answers, the `retry-after` of a refusal, or the sentence in which it names
/// the remaining credit. A provider that says nothing is `unknown`, never a
/// guess.
pub async fn provider_quota(
    State(state): State<AppState>,
    _auth: ManageAuthenticated,
) -> Json<Value> {
    let Some(db) = state.db.as_ref() else {
        return Json(json!({ "providers": [] }));
    };
    let guard = db.connection();
    let rows = repos::latest_quota_snapshots(&guard);
    // A reading older than a day is history, not a measurement: the table
    // carries readings from the JS era too, and they must not pass as fresh.
    let cutoff: String = guard
        .query_row("SELECT datetime('now', '-1 day')", [], |row| row.get(0))
        .unwrap_or_default();
    let providers: Vec<Value> = rows
        .iter()
        .map(|row| {
            json!({
                "provider": row.provider,
                "connection_id": connection_scope(&row.connection_id),
                "window": row.window_key,
                "state": quota_state(row.raw_data.as_deref()),
                "remaining_percentage": row.remaining_percentage,
                "exhausted": row.is_exhausted,
                "resets_at": row.next_reset_at,
                "detail": row.raw_data,
                "measured_at": row.created_at,
                "stale": is_stale(&row.created_at, &cutoff),
            })
        })
        .collect();
    Json(json!({ "providers": providers }))
}

/// `GET /api/accounts/quota` — one row per connection, never a provider aggregate.
///
/// Every stored connection is listed, whatever its provider. Only the shared
/// per-account cache supplies a reading, keyed by connection id: a row with no
/// exact reading reports why (`unknown`, `unsupported`, `disabled`,
/// `needs_key`) instead of borrowing a provider-wide figure. Names, emails and
/// credentials never enter the answer, and storage failures are not echoed.
pub async fn account_quota(
    State(state): State<AppState>,
    _auth: ManageAuthenticated,
) -> Json<Value> {
    let Some(db) = state.db.as_ref() else {
        return Json(json!({ "accounts": [], "connection_error": null }));
    };
    let rows = match repos::list_connections(&db.connection()) {
        Ok(rows) => rows,
        Err(_) => {
            return Json(json!({
                "accounts": [],
                "connection_error": "connections unavailable",
            }));
        }
    };

    let now = crate::now_unix();
    let accounts: Vec<Value> = rows
        .iter()
        .map(|row| {
            let windows = state.account_quota.windows(&row.id);
            let credential_required =
                !matches!(row.auth_type.as_deref(), Some("none" | "optional"));
            let needs_key = credential_required && !row.has_credential;
            let (status, reading) = if !row.is_active {
                ("disabled", None)
            } else if needs_key {
                ("needs_key", None)
            } else if let Some(windows) = windows {
                let mut reading = json!(windows.reading());
                let weekly_fresh = windows.weekly.map(|w| w.fresh(now));
                let short_fresh = windows.short.map(|w| w.fresh(now));
                // Keep the legacy shape when both windows share a timestamp and
                // status. Mixed readings expose each window's own clock/status.
                if let (Some(weekly), Some(short)) = (windows.weekly, windows.short)
                    && (weekly.checked_at != short.checked_at || weekly_fresh != short_fresh)
                {
                    reading["weekly_checked_at"] = json!(weekly.checked_at);
                    reading["short_checked_at"] = json!(short.checked_at);
                    reading["weekly_fresh"] = json!(weekly_fresh);
                    reading["short_fresh"] = json!(short_fresh);
                }
                let status = if weekly_fresh == Some(false) || short_fresh == Some(false) {
                    "stale"
                } else {
                    "fresh"
                };
                (status, Some(reading))
            } else if account_quota_supported(&row.provider) {
                ("unknown", None)
            } else {
                ("unsupported", None)
            };
            json!({
                "connection_id": row.id,
                "provider": row.provider,
                "is_active": row.is_active,
                "status": status,
                "reading": reading,
            })
        })
        .collect();

    Json(json!({ "accounts": accounts, "connection_error": null }))
}

/// Providers with an exact per-account quota reader today.
fn account_quota_supported(provider: &str) -> bool {
    provider == "codex"
}

/// The state a reading was taken in, read out of the stored payload.
///
/// The reading is stored as the platform's own answer wrapped in the state it
/// produced (`{"state":"exhausted","detail":"…"}`), so the state lives inside
/// that payload. It is lifted into its own field here, so a client does not
/// have to parse a JSON string inside a JSON response to learn whether a
/// platform is spent.
///
/// The rows of the JS era — and the rows written before the payload became
/// valid JSON — carry the same field as plain text inside a broken string, so
/// the reader also looks for it there.
fn quota_state(raw_data: Option<&str>) -> String {
    let Some(raw) = raw_data else {
        return "unknown".to_string();
    };
    if let Some(value) = serde_json::from_str::<Value>(raw).ok()
        && let Some(state) = value.get("state").and_then(Value::as_str)
    {
        return state.to_string();
    }
    if let Some(start) = raw.find("\"state\":\"") {
        let tail = &raw[start + "\"state\":\"".len()..];
        if let Some(end) = tail.find('"') {
            return tail[..end].to_string();
        }
    }
    "unknown".to_string()
}

/// Whether a reading was taken before the cutoff.
///
/// The two eras write the timestamp differently — SQLite writes
/// `2026-11-17 17:55:43`, the JS server wrote `2026-11-17T17:55:43.320Z` —
/// so both are cut to the same shape before they are compared.
fn is_stale(measured_at: &str, cutoff: &str) -> bool {
    if cutoff.is_empty() {
        return false;
    }
    let normalized: String = measured_at.replace('T', " ").chars().take(19).collect();
    normalized.as_str() < cutoff
}

/// Measure a connection after its credential changed (ADR-034).
///
/// The trigger checks only what the new credential is allowed to reach: the
/// listing and the quota. Backends are still built at startup, so
/// `restart_required` keeps its contract. The work runs in the background —
/// an admin response is not held by a platform's timeout — and a measurement
/// already in flight for the old credential is invalidated, so its late
/// result cannot reopen the route.
fn trigger_measurement(state: &AppState, provider: String, connection: Option<String>) {
    let (Some(db), Some(registry), Some(coordinator)) = (
        state.db.as_ref(),
        state.registry.as_ref(),
        state.sync_coordinator.as_ref(),
    ) else {
        return;
    };
    if let Some(connection) = connection.as_deref() {
        coordinator.invalidate_credential(&provider, Some(connection));
    }
    let db = db.clone();
    let registry = registry.clone();
    let coordinator = coordinator.clone();
    let crypto = state.crypto.clone();
    let catalog_state = state.catalog_state.clone();
    tokio::spawn(async move {
        let Ok(http) = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(20))
            .build()
        else {
            return;
        };
        let snapshot = coordinator.generation_snapshot();
        let targets: Vec<_> = crate::provider_sync::sync_targets(&db, &registry, crypto.as_deref())
            .into_iter()
            .filter(|target| {
                target.provider == provider
                    && connection
                        .as_deref()
                        .is_none_or(|id| target.connection_id == id)
            })
            .collect();
        if targets.is_empty() {
            return;
        }
        let outcomes = coordinator
            .measure_captured(&db, targets, &http, snapshot)
            .await;
        if let Some(catalog) = catalog_state.as_ref() {
            #[cfg(test)]
            normal_admin_races::hook(&db, "before_publish");
            let generation = catalog
                .publish_from(|| crate::provider_sync::live_catalog(&db, &coordinator.health()));
            #[cfg(test)]
            normal_admin_races::hook(&db, "after_publish");
            tracing::info!(
                generation,
                provider = %provider,
                measured = outcomes.len(),
                "credential-triggered measurement published"
            );
        }
    });
}

/// The body of the sticky reset: one tenant, or every tenant when absent.
#[derive(Debug, serde::Deserialize)]
pub struct ResetStickyBody {
    pub tenant: Option<String>,
}

/// `POST /api/router/sticky/reset` — clear conversation bindings (ADR-033).
///
/// The tenant id travels in the body and never reaches a URL or a log: only
/// the number of cleared bindings is recorded.
pub async fn reset_sticky(
    State(state): State<AppState>,
    _auth: ManageAuthenticated,
    JsonBody(body): JsonBody<ResetStickyBody>,
) -> impl IntoResponse {
    let Some(router) = state.router.as_ref() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "router unavailable"})),
        );
    };
    let cleared = router.reset_sticky(body.tenant.as_deref());
    tracing::info!(cleared, "sticky bindings cleared");
    (
        StatusCode::OK,
        Json(json!({"status": "ok", "cleared": cleared})),
    )
}

/// Publish the committed catalogue as a new immutable snapshot (ADR-034).
///
/// Called after a manual sync has stored its measurements: the router picks
/// the new generation up without a restart, and a half-written measurement is
/// never visible because the snapshot is built from committed rows only.
fn publish_catalog_snapshot(state: &AppState) -> Option<u64> {
    let db = state.db.as_ref()?;
    let catalog = state.catalog_state.as_ref()?;
    let generation = catalog.publish_from(|| match state.sync_coordinator.as_ref() {
        Some(coordinator) => crate::provider_sync::live_catalog(db, &coordinator.health()),
        None => {
            let guard = db.connection();
            heterion_router_db::repos::catalog_snapshot(&guard)
        }
    });
    let providers = catalog.snapshot().models.len();
    tracing::info!(
        generation,
        providers,
        "catalogue snapshot published after a manual sync"
    );
    Some(generation)
}

/// `POST /api/providers/{id}/sync` — measure one provider now.
///
/// It fetches the platform's catalogue and reads its quota with the
/// connection's own credential, and stores both.
pub async fn sync_provider(
    State(state): State<AppState>,
    Path(provider): Path<String>,
    _auth: ManageAuthenticated,
) -> impl IntoResponse {
    let Some(registry) = state.registry.as_ref() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "registry unavailable"})),
        );
    };
    let Some(entry) = registry.get(&provider) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": format!("unknown provider: {provider}")})),
        );
    };
    let Some(base_url) = entry.base_url.clone() else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "the provider declares no base URL"})),
        );
    };
    let Some(db) = state.db.as_ref() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "no database"})),
        );
    };
    let Ok(http) = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .build()
    else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "http client unavailable"})),
        );
    };

    let Some(coordinator) = state.sync_coordinator.as_ref() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error":"no sync coordinator"})),
        );
    };
    let snapshot = coordinator.generation_snapshot();
    let credentials = {
        let guard = db.connection();
        crate::credentials::load_credentials(&guard, &provider, state.crypto.as_deref())
            .unwrap_or_default()
    };
    #[cfg(test)]
    normal_admin_races::hook(db, "after_targets");
    if credentials.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "the provider has no active credential"})),
        );
    }
    let model = entry.models.first().map(|model| model.id.clone());
    let free_only = entry.free_only.unwrap_or(false);
    let targets = credentials
        .into_iter()
        .map(|credential| crate::provider_sync::SyncTarget {
            provider: provider.clone(),
            format: entry.format.clone().unwrap_or_default(),
            base_url: base_url.clone(),
            model: model.clone(),
            connection_id: credential.connection_id.clone(),
            token: credential.token.clone(),
            proxy_url: credential.proxy_url.clone(),
            free_only,
        })
        .collect();
    let mut outcomes = Vec::new();
    for outcome in coordinator
        .measure_captured(db, targets, &http, snapshot)
        .await
    {
        outcomes.push(json!({
            "connection_id": outcome.connection_id,
            "models": outcome.catalog.len(),
            "quota": outcome.quota.as_ref().map(|reading| json!({
                "state": reading.state.as_str(),
                "window": reading.window_key,
                "remaining_percentage": reading.remaining_percentage,
                "resets_at": reading.next_reset_at,
                "detail": reading.detail,
            })),
            "error": outcome.error,
        }));
    }
    let generation = publish_catalog_snapshot(&state);
    (
        StatusCode::OK,
        Json(json!({
            "provider": provider,
            "results": outcomes,
            "generation": generation,
        })),
    )
}

/// `POST /api/providers/sync` — measure every provider that has a credential.
///
/// This is the automatic pass, on demand: the same measurement the gateway
/// makes when it starts.
pub async fn sync_providers(
    State(state): State<AppState>,
    _auth: ManageAuthenticated,
) -> impl IntoResponse {
    let (Some(registry), Some(db)) = (state.registry.as_ref(), state.db.as_ref()) else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "registry or database unavailable"})),
        );
    };
    let Ok(http) = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .build()
    else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "http client unavailable"})),
        );
    };
    let outcomes: Vec<std::sync::Arc<crate::provider_sync::SyncOutcome>> =
        match state.sync_coordinator.as_ref() {
            Some(coordinator) => {
                coordinator
                    .measure_all(db, registry, state.crypto.as_deref(), &http)
                    .await
            }
            None => crate::provider_sync::sync_all(db, registry, state.crypto.as_deref(), &http)
                .await
                .into_iter()
                .map(std::sync::Arc::new)
                .collect(),
        };
    let measured = outcomes.len();
    let models: usize = outcomes.iter().map(|outcome| outcome.catalog.len()).sum();
    let with_quota = outcomes
        .iter()
        .filter(|outcome| outcome.quota.is_some())
        .count();
    let generation = publish_catalog_snapshot(&state);
    (
        StatusCode::OK,
        Json(json!({
            "measured": measured,
            "models": models,
            "quota_readings": with_quota,
            "generation": generation,
            "failures": outcomes
                .iter()
                .filter_map(|outcome| outcome.error.as_ref().map(|error| json!({
                    "provider": outcome.provider,
                    "connection_id": outcome.connection_id,
                    "error": error,
                })))
                .collect::<Vec<_>>(),
        })),
    )
}

/// Whether a registry entry can take a provider credential.
///
/// The gate mirrors what the runtime builds: a base URL the gateway can
/// call, at least one model, and a transport the core models. Most providers
/// declare a modelled wire format; the rest are excluded because a key for
/// them could not be served by any transport.
fn is_key_provider(entry: &ProviderEntry) -> bool {
    let modelled = entry
        .format
        .as_deref()
        .is_some_and(|format| parse_wire_format(format).is_some())
        || has_own_executor(entry);
    if !modelled {
        return false;
    }
    let Some(base_url) = entry.base_url.as_deref() else {
        return false;
    };
    if !(base_url.starts_with("http://") || base_url.starts_with("https://")) {
        return false;
    }
    !entry.models.is_empty()
}

/// Whether the gateway implements a transport of its own for this entry.
///
/// A provider with a dedicated executor is served even though the core does
/// not model its wire format: `exa-search` speaks Exa's search protocol
/// (ADR-019) and the gateway builds `ExaBackend` for it. The key it needs
/// comes from `provider_connections`, exactly like for every other provider.
fn has_own_executor(entry: &ProviderEntry) -> bool {
    matches!(entry.executor.as_deref(), Some("exa"))
}

/// A display label for a provider id: `open-router` becomes `Open Router`.
///
/// The registry carries no display names, so the label is derived from the id
/// — and the id stays visible next to it, so a row never leaves the operator
/// guessing which provider it means.
fn provider_label(id: &str) -> String {
    id.split(['-', '_', '.'])
        .filter(|word| !word.is_empty())
        .map(|word| {
            let mut chars = word.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Body of `POST /api/connections` — add a provider credential.
#[derive(Debug, Deserialize)]
pub struct CreateConnectionBody {
    /// Provider id, taken from `GET /api/providers`.
    pub provider: String,
    /// Display name of the connection.
    pub name: Option<String>,
    /// The credential; omitted when the provider needs none.
    pub api_key: Option<String>,
    /// Dispatch priority; the default applies when omitted.
    pub priority: Option<i64>,
    /// Whether the connection starts active.
    pub is_active: Option<bool>,
}

/// The dispatch priority a new connection gets when the body does not name one.
const DEFAULT_CONNECTION_PRIORITY: i64 = 10;

/// `POST /api/connections` — add a provider connection with its credential.
///
/// The secret is encrypted with the field crypto before it reaches the
/// database (`enc:v1:`), exactly like the tokens the gateway stores itself;
/// the plaintext never leaves this function. `restart_required` is true for
/// an active connection: the backends are built once at startup, so the new
/// provider only starts serving requests after a restart.
pub async fn create_connection(
    State(state): State<AppState>,
    _auth: ManageAuthenticated,
    JsonBody(body): crate::JsonBody<CreateConnectionBody>,
) -> impl IntoResponse {
    let provider = body.provider.trim().to_string();
    if provider.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "provider must not be empty" })),
        );
    }

    let Some(registry) = state.registry.as_ref() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "provider registry not configured" })),
        );
    };
    let Some(entry) = registry.get(&provider) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": format!("unknown provider: {provider}") })),
        );
    };
    if entry.executor.as_deref() == Some("codex") {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": "codex accounts sign in with OAuth: use POST /api/connections/oauth/codex/start"
            })),
        );
    }
    if !is_key_provider(entry) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": format!("provider not supported: {provider}") })),
        );
    }

    let name = body.name.unwrap_or_default().trim().to_string();
    if name.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "name must not be empty" })),
        );
    }

    let auth_type = entry.auth_type.clone().unwrap_or_default();
    let needs_key = !matches!(auth_type.as_str(), "none" | "optional");
    let api_key = body.api_key.unwrap_or_default().trim().to_string();
    if needs_key && api_key.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "api_key must not be empty" })),
        );
    }

    let Some(db) = state.db.as_ref() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "database not configured" })),
        );
    };

    let stored_key = if api_key.is_empty() {
        None
    } else {
        match encrypt_secret(state.data_dir.as_deref(), &api_key) {
            Ok(encrypted) => Some(encrypted),
            Err(error) => {
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(json!({ "error": error })),
                );
            }
        }
    };

    let row = repos::ConnectionRow {
        id: new_connection_id(),
        provider: entry.id.clone(),
        auth_type: Some(auth_type),
        name: Some(name),
        email: None,
        priority: body.priority.unwrap_or(DEFAULT_CONNECTION_PRIORITY),
        is_active: body.is_active.unwrap_or(true),
        access_token: None,
        refresh_token: None,
        expires_at: None,
        api_key: stored_key,
        proxy_url: None,
        proxy_enabled: true,
        provider_specific_data: None,
    };

    let guard = db.connection();
    match repos::upsert_connection(&guard, &row) {
        Ok(()) => {
            if row.is_active {
                trigger_measurement(&state, row.provider.clone(), Some(row.id.clone()));
            } else if let Some(coordinator) = state.sync_coordinator.as_ref() {
                coordinator.invalidate_credential(&row.provider, Some(&row.id));
            }
            (
                StatusCode::CREATED,
                Json(json!({
                    "status": "ok",
                    "id": row.id,
                    "provider": row.provider,
                    "restart_required": row.is_active,
                })),
            )
        }
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": error.to_string() })),
        ),
    }
}

/// Encrypt a secret with the field crypto.
///
/// The gateway stores its own tokens the same way, and it fails closed: a
/// secret that cannot be encrypted is not stored at all, rather than written
/// to the database in plaintext. The error names the missing configuration
/// and nothing else — the secret is never part of it.
fn encrypt_secret(data_dir: Option<&StdPath>, plaintext: &str) -> Result<String, String> {
    if plaintext.is_empty() {
        return Ok(String::new());
    }
    let Some(crypto) = load_secret(data_dir).and_then(|secret| FieldCrypto::from_secret(&secret))
    else {
        return Err(
            "storage encryption is not configured: set STORAGE_ENCRYPTION_KEY in the environment \
             or in the data directory .env file"
                .to_string(),
        );
    };
    Ok(crypto.encrypt(plaintext))
}

/// What an operator may see about a proxy URL: no userinfo, no full URL.
///
/// The URL never leaves the gateway in a response — a console log or a
/// screenshot of the dashboard would otherwise leak proxy credentials.
pub(crate) fn masked_proxy_summary(url: &str) -> Value {
    let (scheme, authority) = url
        .split_once("://")
        .map(|(scheme, rest)| (scheme.to_ascii_lowercase(), rest))
        .unwrap_or_else(|| (String::new(), url));
    let (userinfo, host_port) = match authority.rsplit_once('@') {
        Some((userinfo, host_port)) => (Some(userinfo), host_port),
        None => (None, authority),
    };
    let (host, port) = split_host_port(host_port);
    json!({
        "scheme": scheme,
        "host": host,
        "port": port,
        "has_auth": userinfo.is_some_and(|value| !value.is_empty()),
    })
}

/// Split a proxy authority into host and port, keeping IPv6 literals whole.
fn split_host_port(host_port: &str) -> (String, Option<u16>) {
    let host_port = host_port.split('/').next().unwrap_or(host_port);
    if let Some(rest) = host_port.strip_prefix('[')
        && let Some((host, tail)) = rest.split_once(']')
    {
        let port = tail
            .strip_prefix(':')
            .and_then(|port| port.parse::<u16>().ok());
        return (format!("[{host}]"), port);
    }
    match host_port.rsplit_once(':') {
        Some((host, port)) if port.chars().all(|digit| digit.is_ascii_digit()) => {
            (host.to_string(), port.parse::<u16>().ok())
        }
        _ => (host_port.to_string(), None),
    }
}

/// The masked proxy summary already stored on the row, if any.
fn proxy_summary_from_sidecar(raw: Option<&str>) -> Value {
    raw.and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .and_then(|data| data.get("proxy_summary").cloned())
        .unwrap_or(Value::Null)
}

/// Store or drop the masked proxy summary inside provider_specific_data.
///
/// The sidecar holds no secret, so the admin list can render proxy state
/// without decrypting anything.
fn merge_proxy_summary(existing: Option<&str>, summary: Option<Value>) -> String {
    let mut data = existing
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}));
    match summary {
        Some(summary) => data["proxy_summary"] = summary,
        None => {
            if let Some(object) = data.as_object_mut() {
                object.remove("proxy_summary");
            }
        }
    }
    data.to_string()
}

/// A UUID v4 row id for a new connection.
fn new_connection_id() -> String {
    let mut bytes = [0u8; 16];
    if getrandom::fill(&mut bytes).is_err() {
        // A random id that fails is a random id that cannot be trusted to be
        // unique; the timestamp fallback keeps the row insertable.
        return format!(
            "conn-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos())
                .unwrap_or_default()
        );
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    format!(
        "{}-{}-{}-{}-{}",
        hex::encode(&bytes[..4]),
        hex::encode(&bytes[4..6]),
        hex::encode(&bytes[6..8]),
        hex::encode(&bytes[8..10]),
        hex::encode(&bytes[10..16]),
    )
}

/// `GET /api/keys` — every API key, secrets masked to their prefix.
///
/// Nothing here is credential material: the response carries the display
/// prefix and metadata only, never `api_keys.key` and never `key_hash`. A row
/// whose `key` column is `enc:v1:`-encrypted is reported as such — the
/// plaintext branch of the credential predicate skips those rows, so they
/// authenticate through their own `key_hash` and nothing else.
pub async fn keys(State(state): State<AppState>, _auth: ManageAuthenticated) -> Json<Value> {
    let Some(db) = state.db.as_ref() else {
        return Json(json!({ "keys": [] }));
    };
    let guard = db.connection();
    let rows = match repos::list_api_keys(&guard) {
        Ok(rows) => rows,
        Err(error) => {
            return Json(json!({ "error": error.to_string(), "keys": [] }));
        }
    };
    let keys: Vec<Value> = rows
        .iter()
        .map(|row| {
            json!({
                "id": row.id,
                "name": row.name,
                "prefix": row.key_prefix,
                "encrypted": row.is_encrypted,
                "created_at": row.created_at,
                "revoked_at": row.revoked_at,
                "expires_at": row.expires_at,
                "last_used_at": row.last_used_at,
                "is_active": row.is_active,
                "revoked": row.revoked_at.is_some(),
            })
        })
        .collect();
    Json(json!({ "keys": keys }))
}

/// Body for `POST /api/keys`.
#[derive(Debug, Deserialize)]
pub struct CreateKeyBody {
    pub name: Option<String>,
}

/// `POST /api/keys` — issue an operator key.
///
/// Mirrors the JS dashboard's key shape (`sk-` + 32 hex, prefix, sha256
/// hash, manage scope) so the key works on both sides. The row keeps only the
/// hash: `repos::insert_full_api_key` writes the `hash-only:<id>` marker into
/// the `key` column, so nothing readable in the database — not the secret, not
/// the digest, not the display prefix — can be presented back as a bearer
/// token. The full secret is returned exactly once, here, and never logged or
/// echoed into an error.
pub async fn create_key(
    State(state): State<AppState>,
    _auth: ManageAuthenticated,
    JsonBody(body): crate::JsonBody<CreateKeyBody>,
) -> impl IntoResponse {
    let name = body.name.unwrap_or_default().trim().to_string();
    if name.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "name must not be empty" })),
        );
    }
    if name.len() > 64 {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "name must be at most 64 characters" })),
        );
    }
    let Some(db) = state.db.as_ref() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "database not configured" })),
        );
    };
    let guard = db.connection();
    // Paranoia retries on id/secret collision; 128 bits do not collide twice.
    for _ in 0..3 {
        let generated = match apikeys::generate() {
            Ok(generated) => generated,
            Err(error) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": format!("randomness failed: {error}") })),
                );
            }
        };
        let row = repos::NewApiKey {
            id: generated.id.clone(),
            name: name.clone(),
            // Carried for the caller that returns it once; the row keeps the
            // hash only, so the secret is not recoverable from the database.
            key: generated.secret.clone(),
            key_prefix: generated.prefix.clone(),
            key_hash: generated.hash.clone(),
            allowed_models: "[]".to_string(),
            scopes: "[\"manage\",\"self:usage\",\"self:account-quota\"]".to_string(),
        };
        match repos::insert_full_api_key(&guard, &row) {
            Ok(()) => {
                return (
                    StatusCode::CREATED,
                    Json(json!({
                        "status": "ok",
                        "id": generated.id,
                        "name": name,
                        "key": generated.secret,
                        "prefix": generated.prefix,
                        "warning": "Copy the key now — the gateway never shows it again.",
                    })),
                );
            }
            Err(error) if is_unique_violation(&error) => continue,
            Err(error) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": error.to_string() })),
                );
            }
        }
    }
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({ "error": "could not issue a unique key" })),
    )
}

/// `POST /api/keys/:id/revoke` — revoke a key.
///
/// Takes effect immediately: authentication reads the table on every
/// request. Idempotent.
pub async fn revoke_key(
    State(state): State<AppState>,
    _auth: ManageAuthenticated,
    Path(id): Path<String>,
) -> impl IntoResponse {
    set_key_revoked(state, &id, true).await
}

/// `POST /api/keys/:id/restore` — un-revoke a key. Idempotent.
pub async fn restore_key(
    State(state): State<AppState>,
    _auth: ManageAuthenticated,
    Path(id): Path<String>,
) -> impl IntoResponse {
    set_key_revoked(state, &id, false).await
}

async fn set_key_revoked(state: AppState, id: &str, revoked: bool) -> (StatusCode, Json<Value>) {
    let Some(db) = state.db.as_ref() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "database not configured" })),
        );
    };
    let guard = db.connection();
    match repos::set_api_key_revoked(&guard, id, revoked) {
        Ok(false) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "api key not found" })),
        ),
        Ok(true) => {
            let revoked_at = repos::get_api_key_summary(&guard, id)
                .ok()
                .flatten()
                .and_then(|row| row.revoked_at);
            (
                StatusCode::OK,
                Json(json!({
                    "status": "ok",
                    "id": id,
                    "revoked": revoked,
                    "revoked_at": revoked_at,
                })),
            )
        }
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": error.to_string() })),
        ),
    }
}

/// `POST /api/restart` — restart the supervised gateway.
///
/// The dashboard offers this after connection activity changes, which only
/// take effect on restart. Succeeds only when launchd supervises us
/// (`HETERION_ROUTER_SERVICE_LABEL`, legacy `OMNIROUTE_SERVICE_LABEL`,
/// default `com.heterion.router`): elsewhere it
/// answers 409 so a dev-process operator never kills their own shell by
/// accident. The restart re-execs the same binary ~2s after the 202, so
/// in-flight requests are dropped — call it from a quiet moment.
pub async fn restart_service(_auth: ManageAuthenticated) -> impl IntoResponse {
    let label = restart::service_label();
    let Some(uid) = restart::current_uid() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "cannot determine current user" })),
        );
    };
    if !restart::is_supervised(&label, &uid) {
        return (
            StatusCode::CONFLICT,
            Json(json!({ "error": "gateway is not supervised by launchd; restart it yourself" })),
        );
    }
    match restart::request_restart(&label, &uid) {
        Ok(()) => (
            StatusCode::ACCEPTED,
            Json(json!({ "status": "restarting", "label": label })),
        ),
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": error.to_string() })),
        ),
    }
}

/// `GET /api/usage?days=7&limit=10` — totals plus top providers and models.
pub async fn usage(
    State(state): State<AppState>,
    _auth: ManageAuthenticated,
    Query(query): Query<ListQuery>,
) -> Json<Value> {
    let Some(db) = state.db.as_ref() else {
        return Json(json!({ "usage": null }));
    };
    let guard = db.connection();
    let since = query.since();
    let limit = query.limit().min(50);

    let summary = match repos::usage_summary(&guard, &since, limit) {
        Ok(summary) => summary,
        Err(error) => return Json(json!({ "error": error.to_string() })),
    };

    let buckets = |rows: &[repos::UsageBucket]| -> Vec<Value> {
        rows.iter()
            .map(|bucket| {
                json!({
                    "key": bucket.key,
                    "requests": bucket.requests,
                    "tokens_input": bucket.tokens_input,
                    "tokens_output": bucket.tokens_output,
                })
            })
            .collect()
    };

    Json(json!({
        "window_days": query.days.unwrap_or(7).clamp(1, 90),
        "requests": summary.requests,
        "successes": summary.successes,
        "tokens_input": summary.tokens_input,
        "tokens_output": summary.tokens_output,
        "tokens_cache_read": summary.tokens_cache_read,
        // Percentiles, not just sums: an operator reading a dashboard needs
        // the tail, and the tail is also the only data source a
        // `least-latency` routing strategy will ever have.
        "latency": {
            "p50_ms": summary.latency.p50_ms,
            "p95_ms": summary.latency.p95_ms,
            "p99_ms": summary.latency.p99_ms,
        },
        "by_provider": buckets(&summary.by_provider),
        "by_model": buckets(&summary.by_model),
    }))
}

/// List published benchmark observations; unknown scores remain JSON null.
pub async fn intelligence_models(
    State(state): State<AppState>,
    _auth: ManageAuthenticated,
) -> Json<Value> {
    let now = crate::now_unix();
    let snapshot = state.intelligence.snapshot();
    let rows: Vec<_> = snapshot
        .observations()
        .map(|observation| {
            json!({
                "provider": observation.provider,
                "model_id": observation.model_id,
                "dimension": observation.dimension,
                "score": observation.score,
                "band": null,
                "freshness": observation.freshness(now),
                "source": observation.source,
                "source_url": observation.source_url,
                "as_of": observation.as_of,
                "confidence": observation.confidence,
                "time_per_task_min": observation.time_per_task_min,
            })
        })
        .collect();
    Json(json!({"models": rows}))
}

/// Publish a fresh immutable snapshot after an offline import; no DB writes.
pub async fn reload_intelligence(
    State(state): State<AppState>,
    _auth: ManageAuthenticated,
) -> (StatusCode, Json<Value>) {
    let Some(db) = state.db.clone() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "intelligence storage unavailable"})),
        );
    };
    match tokio::task::spawn_blocking(move || state.intelligence.reload(&db)).await {
        Ok(Ok(snapshot)) => (
            StatusCode::OK,
            Json(json!({"observations": snapshot.observations().count()})),
        ),
        _ => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "intelligence reload failed"})),
        ),
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsageSeriesQuery {
    days: u32,
    provider: Option<String>,
    model: Option<String>,
}

fn usage_series_filter(value: Option<&str>, max: usize) -> bool {
    value.is_none_or(|value| {
        !value.is_empty()
            && value.len() <= max
            && value.trim() == value
            && !value.chars().any(char::is_control)
    })
}

/// One rolling UTC history window for the operator dashboard.
pub async fn usage_series(
    State(state): State<AppState>,
    _auth: ManageAuthenticated,
    Query(query): Query<UsageSeriesQuery>,
) -> Result<Json<heterion_router_db::usage_series::Series>, (StatusCode, Json<Value>)> {
    if !matches!(query.days, 1 | 7 | 30 | 90)
        || !usage_series_filter(query.provider.as_deref(), 128)
        || !usage_series_filter(query.model.as_deref(), 512)
    {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "invalid usage series filter"})),
        ));
    }
    let Some(db) = state.db.clone() else {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "usage storage unavailable"})),
        ));
    };
    let to = crate::provider_sync::unix_now().min(i64::MAX as u64) as i64;
    let result = tokio::task::spawn_blocking(move || {
        heterion_router_db::usage_series::read(
            &db.connection(),
            query.days,
            to,
            query.provider.as_deref(),
            query.model.as_deref(),
        )
    })
    .await;
    match result {
        Ok(Ok(series)) => Ok(Json(series)),
        _ => Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "usage series unavailable"})),
        )),
    }
}

/// `GET /api/logs?limit=50` — recent calls, newest first.
pub async fn logs(
    State(state): State<AppState>,
    _auth: ManageAuthenticated,
    Query(query): Query<ListQuery>,
) -> Json<Value> {
    let Some(db) = state.db.as_ref() else {
        return Json(json!({ "logs": [] }));
    };
    let guard = db.connection();
    let rows = match repos::recent_calls(&guard, query.limit()) {
        Ok(rows) => rows,
        Err(error) => return Json(json!({ "error": error.to_string(), "logs": [] })),
    };

    let logs: Vec<Value> = rows
        .iter()
        .map(|row| {
            json!({
                "timestamp": row.timestamp,
                "model": row.model,
                "requested_model": row.requested_model,
                "provider": row.provider,
                "status": row.status,
                "duration_ms": row.duration_ms,
                "tokens_input": row.tokens_input,
                "tokens_output": row.tokens_output,
                "combo_name": row.combo_name,
                "error_summary": row.error_summary,
            })
        })
        .collect();

    Json(json!({ "logs": logs }))
}

fn application_log_path(data_dir: &StdPath) -> PathBuf {
    let direct = data_dir.join("gateway.log");
    if direct.is_file() {
        return direct;
    }
    std::fs::read_dir(data_dir)
        .ok()
        .into_iter()
        .flatten()
        .filter_map(std::result::Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_file()
                && path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("gateway.log."))
        })
        .max_by_key(|path| {
            path.file_name()
                .map(|name| name.to_owned())
                .unwrap_or_default()
        })
        .unwrap_or(direct)
}

/// Bytes read from the end of an application log (512 KiB). `GET /api/logs/app`
/// returns at most 1000 lines, so reading the whole daily log only ever
/// allocated megabytes to throw them away. The window is generous enough to
/// cover the limit many times over at any realistic line length.
pub const APP_LOG_TAIL_BYTES: usize = 512 * 1024;

/// Last `limit` lines of a log file, oldest first, reading only the tail.
///
/// Missing/unreadable files yield no lines, as before. When the read window
/// starts mid-file the first (partial) line is dropped, and when the cut
/// lands inside a multi-byte character the leading bytes are trimmed rather
/// than decoded, so a truncated read can never panic or emit a replacement
/// character.
fn tail_lines(path: &StdPath, limit: usize) -> Vec<String> {
    let Ok(mut file) = std::fs::File::open(path) else {
        return Vec::new();
    };
    let Ok(len) = file.metadata().map(|meta| meta.len()) else {
        return Vec::new();
    };
    let start = len.saturating_sub(APP_LOG_TAIL_BYTES as u64);
    let mut window = Vec::with_capacity((len - start) as usize);
    if file.seek(SeekFrom::Start(start)).is_err()
        || file.take(len - start).read_to_end(&mut window).is_err()
    {
        return Vec::new();
    }
    let text: Cow<'_, str> = match std::str::from_utf8(&window) {
        Ok(text) => Cow::Borrowed(text),
        // A multi-byte character straddles the cut: skip its leading bytes,
        // and only fall back to lossy for a genuinely corrupt log.
        Err(_) => (1..=3)
            .find_map(|skip| std::str::from_utf8(&window[skip..]).ok())
            .map_or_else(|| String::from_utf8_lossy(&window), Cow::Borrowed),
    };
    let mut lines: Vec<&str> = text.lines().collect();
    let start_index = lines.len().saturating_sub(limit);
    lines
        .split_off(start_index)
        .into_iter()
        .map(String::from)
        .collect()
}

/// `GET /api/logs/app?limit=50` — recent application/tracing log lines.
pub async fn logs_app(
    State(state): State<AppState>,
    _auth: ManageAuthenticated,
    Query(query): Query<LogAppQuery>,
) -> Json<Value> {
    let Some(data_dir) = state.data_dir.as_ref() else {
        return Json(json!({ "lines": [] }));
    };
    let log_path = application_log_path(data_dir);
    let limit = query.limit().min(1000) as usize;

    Json(json!({ "lines": tail_lines(&log_path, limit) }))
}

/// Query for the application log endpoint.
#[derive(Debug, Deserialize)]
pub struct LogAppQuery {
    /// Maximum lines to return (clamped to 1..=1000). Defaults to 50.
    pub limit: Option<u32>,
}

impl LogAppQuery {
    fn limit(&self) -> u32 {
        self.limit.unwrap_or(50).clamp(1, 1000)
    }
}

/// Read the `isHidden` flag out of a combo `data` blob.
///
/// A corrupt or non-object blob counts as visible: hiding must be explicit.
fn is_hidden(data: &str) -> bool {
    serde_json::from_str::<Value>(data)
        .ok()
        .and_then(|value| value.get("isHidden")?.as_bool())
        .unwrap_or(false)
}

/// Body for `PATCH /api/combos/:id`. Every field is optional; absent fields
/// are left untouched.
#[derive(Debug, Deserialize)]
pub struct UpdateComboBody {
    pub name: Option<String>,
    pub sort_order: Option<i64>,
    pub is_hidden: Option<bool>,
    pub is_active: Option<bool>,
    pub strategy: Option<String>,
    pub models: Option<Vec<ComboModelBody>>,
}

/// One model entry in a combo rewrite: provider plus bare model id.
///
/// The model may be the bare id (`openai/gpt-oss-20b` for groq) or the full
/// ref (`groq/openai/gpt-oss-20b`): a leading segment that names the
/// provider is stripped, everything else is the id the platform knows.
///
/// `weight` defaults to 50 when absent. Entry `id` is kept when sent back
/// (the dashboard round-trips it); otherwise the server derives one.
#[derive(Debug, Deserialize)]
pub struct ComboModelBody {
    pub id: Option<String>,
    pub provider: String,
    pub model: String,
    pub weight: Option<i64>,
}

/// Strategies the gateway understands. Anything else is a 400: storing an
/// unknown strategy would silently change routing semantics.
fn is_known_strategy(strategy: &str) -> bool {
    matches!(strategy, "priority" | "auto")
}

/// Body for `PATCH /api/connections/:id`. Every field is optional; absent
/// fields are left untouched.
#[derive(Debug, Deserialize)]
pub struct UpdateConnectionBody {
    pub name: Option<String>,
    pub is_active: Option<bool>,
    pub priority: Option<i64>,
    /// Full proxy URL to pin this account to; encrypted before storage.
    pub proxy_url: Option<String>,
    /// Remove the stored proxy so the row goes direct again.
    pub clear_proxy: Option<bool>,
    /// Toggle the stored proxy without deleting it.
    pub proxy_enabled: Option<bool>,
}

/// A SQLite unique-constraint failure (duplicate combo name on rename).
fn is_unique_violation(error: &heterion_router_db::DbError) -> bool {
    error.to_string().contains("UNIQUE constraint failed")
}

/// `PATCH /api/combos/:id` — rename, reorder, hide, restyle or restock a combo.
///
/// Combo routing reads the database on every request, so the change takes
/// effect immediately. `404` when `id` is unknown, `409` when `name` collides
/// with another combo, `400` when the body carries nothing usable, names an
/// unknown strategy, or sends an empty/unusable model list.
pub async fn update_combo(
    State(state): State<AppState>,
    _auth: ManageAuthenticated,
    Path(id): Path<String>,
    JsonBody(body): crate::JsonBody<UpdateComboBody>,
) -> impl IntoResponse {
    if let Some(name) = body.name.as_deref()
        && name.trim().is_empty()
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "name must not be empty" })),
        );
    }
    if let Some(strategy) = body.strategy.as_deref()
        && !is_known_strategy(strategy)
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "strategy must be \"priority\" or \"auto\"" })),
        );
    }
    let mut models: Option<Vec<repos::ComboModelSpec>> = None;
    if let Some(items) = body.models.as_deref() {
        if items.is_empty() {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "models must not be empty" })),
            );
        }
        let mut specs = Vec::with_capacity(items.len());
        for item in items {
            if item.provider.trim().is_empty() || item.model.trim().is_empty() {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": "every model needs a provider and a model id" })),
                );
            }
            let weight = item.weight.unwrap_or(50);
            if !(0..=100).contains(&weight) {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": "weight must be between 0 and 100" })),
                );
            }
            specs.push(repos::ComboModelSpec {
                id: item.id.clone(),
                provider: item.provider.trim().to_string(),
                model: item.model.trim().to_string(),
                weight,
            });
        }
        models = Some(specs);
    }
    let patch = repos::ComboMetaPatch {
        name: body.name.map(|name| name.trim().to_string()),
        sort_order: body.sort_order,
        is_hidden: body.is_hidden,
        is_active: body.is_active,
        strategy: body.strategy,
        models,
    };
    if patch.name.is_none()
        && patch.sort_order.is_none()
        && patch.is_hidden.is_none()
        && patch.strategy.is_none()
        && patch.models.is_none()
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "no fields to update" })),
        );
    }
    let Some(db) = state.db.as_ref() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "database not configured" })),
        );
    };
    let guard = db.connection();
    match repos::update_combo_meta(&guard, &id, &patch) {
        Ok(Some(row)) => (
            StatusCode::OK,
            Json(json!({
                "status": "ok",
                "id": row.id,
                "name": row.name,
                "sort_order": row.sort_order,
                "is_hidden": is_hidden(&row.data),
                "active": row.active,
            })),
        ),
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "combo not found" })),
        ),
        Err(error) if is_unique_violation(&error) => (
            StatusCode::CONFLICT,
            Json(json!({ "error": "another combo already uses that name" })),
        ),
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": error.to_string() })),
        ),
    }
}

/// `PATCH /api/connections/:id` — rename, toggle or reprioritise a provider
/// connection.
///
/// `restart_required` is true when `is_active` flipped: backends are built
/// once at startup, so the live gateway only picks the change up on restart.
pub async fn update_connection(
    State(state): State<AppState>,
    _auth: ManageAuthenticated,
    Path(id): Path<String>,
    JsonBody(body): crate::JsonBody<UpdateConnectionBody>,
) -> impl IntoResponse {
    let clear_proxy = body.clear_proxy.unwrap_or(false);
    let proxy_url = body
        .proxy_url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .map(str::to_string);
    if clear_proxy && proxy_url.is_some() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "send either proxy_url or clear_proxy, not both" })),
        );
    }
    if body.name.is_none()
        && body.is_active.is_none()
        && body.priority.is_none()
        && proxy_url.is_none()
        && !clear_proxy
        && body.proxy_enabled.is_none()
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "no fields to update" })),
        );
    }
    let Some(db) = state.db.as_ref() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "database not configured" })),
        );
    };
    // The proxy URL is a secret like a token: encrypt before it reaches the
    // row, and refuse the write (never downgrade to plaintext) when no storage
    // key is configured.
    let stored_proxy = match &proxy_url {
        Some(url) => match encrypt_secret(state.data_dir.as_deref(), url) {
            Ok(encrypted) => Some(encrypted),
            Err(error) => {
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(json!({ "error": error })),
                );
            }
        },
        None => None,
    };
    let summary = proxy_url.as_deref().map(masked_proxy_summary);
    let guard = db.connection();
    let current = repos::get_connection(&guard, &id).ok().flatten();
    let previously_active = current.as_ref().map(|row| row.is_active);
    let sidecar = if clear_proxy || summary.is_some() {
        Some(merge_proxy_summary(
            current
                .as_ref()
                .and_then(|row| row.provider_specific_data.as_deref()),
            summary,
        ))
    } else {
        None
    };
    let proxy_changed = clear_proxy || proxy_url.is_some() || body.proxy_enabled.is_some();
    let patch = repos::ConnectionMetaPatch {
        name: body.name,
        is_active: body.is_active,
        priority: body.priority,
        proxy_url: stored_proxy,
        clear_proxy,
        proxy_enabled: body.proxy_enabled,
        provider_specific_data: sidecar,
    };
    match repos::update_connection_meta(&guard, &id, &patch) {
        Ok(Some(row)) => {
            let restart_required =
                previously_active.is_some_and(|active| active != row.is_active) || proxy_changed;
            if row.is_active {
                trigger_measurement(&state, row.provider.clone(), Some(row.id.clone()));
            } else if let Some(coordinator) = state.sync_coordinator.as_ref() {
                coordinator.invalidate_credential(&row.provider, Some(&row.id));
            }
            (
                StatusCode::OK,
                Json(json!({
                    "status": "ok",
                    "id": row.id,
                    "is_active": row.is_active,
                    "priority": row.priority,
                    "restart_required": restart_required,
                })),
            )
        }
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "connection not found" })),
        ),
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": error.to_string() })),
        ),
    }
}

/// Body of POST /api/connections/oauth/codex/start.
#[derive(Debug, Deserialize)]
pub struct StartCodexLoginBody {
    /// browser (default) or device_code.
    pub method: Option<String>,
    /// Operator label; the email is used when omitted.
    pub name: Option<String>,
    /// Pinned egress for this account, used for the token exchange too.
    pub proxy_url: Option<String>,
}

fn login_error_response(error: crate::codex_login::LoginError) -> (StatusCode, Json<Value>) {
    use crate::codex_login::LoginError;
    match error {
        LoginError::Busy => (
            StatusCode::CONFLICT,
            Json(json!({ "error": "another Codex login is already pending" })),
        ),
        LoginError::PortsBusy(reason) => (
            StatusCode::CONFLICT,
            Json(json!({
                "error": format!("Codex OAuth callback port is already in use: {reason}")
            })),
        ),
        LoginError::Config(reason) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": reason })),
        ),
        LoginError::Upstream(reason) => (StatusCode::BAD_GATEWAY, Json(json!({ "error": reason }))),
    }
}

/// `POST /api/connections/oauth/codex/start` — begin a browser or device login.
pub async fn start_codex_login(
    State(state): State<AppState>,
    _auth: ManageAuthenticated,
    JsonBody(body): crate::JsonBody<StartCodexLoginBody>,
) -> impl IntoResponse {
    let Some(manager) = state.codex_logins.as_ref() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "Codex login is not configured" })),
        );
    };
    let proxy_url = body
        .proxy_url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .map(str::to_string);
    let method = body
        .method
        .as_deref()
        .map(str::trim)
        .filter(|method| !method.is_empty())
        .unwrap_or("browser")
        .to_string();
    let name = body
        .name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string);
    let start = match method.as_str() {
        "browser" => manager.start_browser(name, proxy_url).await,
        "device_code" | "device" => manager.start_device(name, proxy_url).await,
        other => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": format!("unknown login method: {other}") })),
            );
        }
    };
    match start {
        Ok(start) => (
            StatusCode::OK,
            Json(json!({
                "login_id": start.login_id,
                "method": start.method,
                "auth_url": start.auth_url,
                "user_code": start.user_code,
                "verification_uri": start.verification_uri,
                "expires_at": start.expires_at,
            })),
        ),
        Err(error) => login_error_response(error),
    }
}

/// `GET /api/connections/oauth/codex/{login_id}` — pending/connected/failed.
pub async fn codex_login_status(
    State(state): State<AppState>,
    _auth: ManageAuthenticated,
    Path(login_id): Path<String>,
) -> impl IntoResponse {
    let Some(manager) = state.codex_logins.as_ref() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "Codex login is not configured" })),
        );
    };
    match manager.status(&login_id).await {
        Some(snapshot) => (
            StatusCode::OK,
            Json(json!({
                "login_id": snapshot.login_id,
                "method": snapshot.method,
                "state": snapshot.state,
                "connection_id": snapshot.connection_id,
                "email": snapshot.email,
                "plan_type": snapshot.plan_type,
                "error": snapshot.error,
                "expires_at": snapshot.expires_at,
                // Backends are built once at startup, so a freshly connected
                // account starts serving only after a restart.
                "restart_required": snapshot.state == "connected",
            })),
        ),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "login not found" })),
        ),
    }
}

/// `POST /api/connections/oauth/codex/{login_id}/cancel` — stop a pending login.
pub async fn cancel_codex_login(
    State(state): State<AppState>,
    _auth: ManageAuthenticated,
    Path(login_id): Path<String>,
) -> impl IntoResponse {
    let Some(manager) = state.codex_logins.as_ref() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "Codex login is not configured" })),
        );
    };
    if manager.cancel(&login_id).await {
        (
            StatusCode::OK,
            Json(json!({ "status": "cancelled", "login_id": login_id })),
        )
    } else {
        (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "login not found" })),
        )
    }
}

#[cfg(test)]
#[path = "normal_admin_races.rs"]
pub(crate) mod normal_admin_races;

#[cfg(test)]
mod tests {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;
    use std::path::{Path as StdPath, PathBuf};
    use std::sync::Arc;

    use axum::extract::{Query, State};
    use serde_json::Value;

    use super::*;
    use crate::auth::ManageAuthenticated;
    use crate::backend::EchoBackend;
    use heterion_router_providers::ProviderRegistry;

    #[tokio::test]
    async fn manual_local_probe_uses_the_effective_url_without_overwriting_its_proof() {
        use wiremock::{
            Mock, MockServer, ResponseTemplate,
            matchers::{method, path},
        };

        let db = Arc::new(heterion_router_db::Db::open_in_memory().unwrap());
        db.migrate().unwrap();
        let state = AppState::with_db(Arc::new(EchoBackend), db.clone());
        let registry = ProviderRegistry::load();
        let mut entry = registry.get("heterion-local").unwrap().clone();
        let registry_server = MockServer::start().await;
        let override_server = MockServer::start().await;
        entry.base_url = Some(format!("{}/v1", registry_server.uri()));
        let base_url = format!("http://localhost:{}/v1", override_server.address().port());
        let chat_url = crate::openai::resolve_chat_url(&base_url);
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_string("local probe"))
            .mount(&override_server)
            .await;

        let run_probe =
            || probe_provider_entry(&state, entry.id.clone(), &entry, || Some(base_url.clone()));
        let (status, Json(probe)) = run_probe().await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            probe,
            json!({
                "provider": "heterion-local", "url": chat_url, "status": 200,
                "reason": "served", "body": "local probe",
            }),
        );
        assert!(
            registry_server
                .received_requests()
                .await
                .unwrap()
                .is_empty()
        );
        let requests = override_server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        assert!(!requests[0].headers.contains_key("authorization"));
        let proof = repos::get_provider_probe(&db.connection(), &entry.id).unwrap();
        assert_eq!(proof.url, chat_url);
        assert_eq!(proof.reason, "served");

        let (status, _) = probe_provider_entry(&state, entry.id.clone(), &entry, || None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(
            registry_server
                .received_requests()
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            repos::get_provider_probe(&db.connection(), &entry.id),
            Some(proof),
        );

        override_server.reset().await;
        let location = format!("{}/v1/chat/completions", registry_server.uri());
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(307).insert_header("location", location.as_str()))
            .mount(&override_server)
            .await;
        let (status, Json(probe)) = run_probe().await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(probe["url"], chat_url);
        assert_eq!(probe["status"], 307);
        assert_eq!(probe["reason"], "unknown");
        assert!(
            registry_server
                .received_requests()
                .await
                .unwrap()
                .is_empty()
        );
        let stored = repos::get_provider_probe(&db.connection(), &entry.id).unwrap();
        assert_eq!(stored.url, chat_url);
        assert_eq!(stored.status, Some(307));
    }

    #[test]
    fn provider_probe_expires_without_changing_history() {
        let db = Arc::new(heterion_router_db::Db::open_in_memory().unwrap());
        db.migrate().unwrap();
        let state = AppState::with_db(Arc::new(EchoBackend), db.clone());
        db.connection()
            .execute_batch(
                "INSERT INTO provider_probes(provider,url,status,reason,body_excerpt,probed_at)
             VALUES ('codex','',401,'needs_key','',datetime('now'))",
            )
            .unwrap();
        assert!(provider_probe_state(&state).0.contains_key("codex"));
        db.connection()
            .execute_batch("UPDATE provider_probes SET probed_at = datetime('now','-25 hours')")
            .unwrap();
        assert!(!provider_probe_state(&state).0.contains_key("codex"));
        assert!(repos::get_provider_probe(&db.connection(), "codex").is_some());
        let (detail_probes, accounts) = provider_detail_state(&state);
        let stale = &detail_probes["codex"];
        assert!(stale.stale, "expired probe marked stale for display");
        assert!(stale.stale_at.as_deref().is_some_and(|s| !s.is_empty()));
        assert!(!stale.at.is_empty());
        assert!(accounts.is_empty());
    }

    /// Counts live bytes allocated by the *current thread* while armed, so a
    /// test can prove a handler did not pull a whole file into memory. Only
    /// armed tests pay for the bookkeeping; the counters are const-init
    /// `Cell`s (no destructor), so the allocator never allocates or unwinds.
    struct AllocationProbe;

    thread_local! {
        static ARMED: Cell<bool> = const { Cell::new(false) };
        static LIVE: Cell<isize> = const { Cell::new(0) };
        static PEAK: Cell<isize> = const { Cell::new(0) };
    }

    fn adjust(delta: isize) {
        if !ARMED.get() {
            return;
        }
        let live = LIVE.get() + delta;
        LIVE.set(live);
        PEAK.set(PEAK.get().max(live));
    }

    // SAFETY: every method forwards to `System`, the global allocator, with
    // the layout it was given, so alignment/size are the std contract's. The
    // only added work is a const-init `Cell` update on the current thread, so
    // no other thread observes it and the allocator never re-enters itself
    // (the counters have no destructor and allocate nothing).
    // SAFETY: see the note directly above this impl.
    unsafe impl GlobalAlloc for AllocationProbe {
        // SAFETY: forwarding to `System.alloc` with the same `layout`.
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            // SAFETY: as above.
            let ptr = unsafe { System.alloc(layout) };
            if !ptr.is_null() {
                adjust(layout.size() as isize);
            }
            ptr
        }

        // SAFETY: as above.
        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            // SAFETY: as above.
            let ptr = unsafe { System.alloc_zeroed(layout) };
            if !ptr.is_null() {
                adjust(layout.size() as isize);
            }
            ptr
        }

        // SAFETY: as above — the pointer came from this allocator.
        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            // SAFETY: as above.
            unsafe { System.dealloc(ptr, layout) };
            adjust(-(layout.size() as isize));
        }

        // SAFETY: as above — the pointer came from this allocator.
        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            // SAFETY: as above.
            let new_ptr = unsafe { System.realloc(ptr, layout, new_size) };
            if !new_ptr.is_null() {
                adjust(new_size as isize - layout.size() as isize);
            }
            new_ptr
        }
    }

    #[global_allocator]
    static PROBE: AllocationProbe = AllocationProbe;

    /// Peak live bytes allocated on this thread while `f` runs.
    fn peak_bytes<T>(f: impl FnOnce() -> T) -> (T, usize) {
        LIVE.set(0);
        PEAK.set(0);
        ARMED.set(true);
        let out = f();
        ARMED.set(false);
        (out, PEAK.get().max(0) as usize)
    }

    fn scratch_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "heterion-router-admin-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_log(dir: &StdPath, content: &[u8]) {
        std::fs::write(dir.join("gateway.log"), content).unwrap();
    }

    /// Call `GET /api/logs/app` the way axum does and return its JSON body.
    async fn get_app_log(dir: &StdPath, limit: Option<u32>) -> Value {
        let state = AppState::new(Arc::new(EchoBackend)).with_data_dir(dir.to_path_buf());
        let query = LogAppQuery { limit };
        logs_app(State(state), ManageAuthenticated, Query(query))
            .await
            .0
    }

    fn lines_of(value: &Value) -> Vec<String> {
        value["lines"]
            .as_array()
            .expect("lines array")
            .iter()
            .map(|line| line.as_str().expect("string line").to_string())
            .collect()
    }

    /// The contract as it stood before the tail-read fix: last `limit` lines
    /// of the whole file, oldest first.
    fn expected_tail(content: &[u8], limit: usize) -> Vec<String> {
        let text = String::from_utf8_lossy(content);
        let all: Vec<&str> = text.lines().collect();
        all[all.len().saturating_sub(limit)..]
            .iter()
            .map(|line| line.to_string())
            .collect()
    }

    // --- The `api_keys.key` digest-is-a-credential exploit (W-13 / C-9 / E4),
    // driven through the real issuance path.

    /// Run the `Authenticated` extractor over a bearer token, exactly as axum
    /// does for `/v1/*`. `Ok(())` authenticated; `Err` is the rejection status.
    async fn authenticate(
        state: &AppState,
        token: &str,
    ) -> std::result::Result<(), axum::http::StatusCode> {
        use axum::body::Body;
        use axum::extract::FromRequestParts;
        use axum::http::Request;

        let request = Request::builder()
            .header(axum::http::header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        let (mut parts, _) = request.into_parts();
        <crate::auth::Authenticated as FromRequestParts<AppState>>::from_request_parts(
            &mut parts, state,
        )
        .await
        .map(|_authenticated| ())
        .map_err(|rejection| rejection.status())
    }

    /// Issue a key through `POST /api/keys` against a throwaway database file
    /// (never a live `~/.heterion-router`), then read the row back raw.
    async fn issue_key_on_disk(dir: &StdPath) -> (AppState, Value, String, String) {
        use http_body_util::BodyExt;

        let db =
            std::sync::Arc::new(heterion_router_db::Db::open(&dir.join("storage.sqlite")).unwrap());
        db.migrate().unwrap();
        let state = AppState::with_db(Arc::new(EchoBackend), db.clone());

        let response = create_key(
            State(state.clone()),
            ManageAuthenticated,
            JsonBody(CreateKeyBody {
                name: Some("ops".to_string()),
            }),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::CREATED);
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("body")
            .to_bytes();
        let body: Value = serde_json::from_slice(&bytes).expect("json body");
        let secret = body["key"].as_str().expect("secret once").to_string();
        assert!(secret.starts_with("sk-"));

        let (stored_key, stored_hash) = {
            let guard = db.connection();
            guard
                .query_row(
                    "SELECT key, key_hash FROM api_keys WHERE id = ?1",
                    rusqlite::params![body["id"].as_str().expect("id")],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                )
                .unwrap()
        };
        (state, body, stored_key, stored_hash)
    }

    #[tokio::test(flavor = "current_thread")]
    async fn an_issued_key_stores_nothing_that_authenticates() {
        let dir = scratch_dir("key-exploit");
        let (state, body, stored_key, stored_hash) = issue_key_on_disk(&dir).await;
        let secret = body["key"].as_str().unwrap().to_string();

        assert_eq!(stored_hash, repos::api_key_hash(&secret));
        assert!(
            authenticate(&state, &secret).await.is_ok(),
            "the secret returned once must authenticate"
        );
        for (label, presented) in [("key column", &stored_key), ("digest", &stored_hash)] {
            assert_eq!(
                authenticate(&state, presented).await,
                Err(axum::http::StatusCode::UNAUTHORIZED),
                "the value read from the {label} authenticated as a bearer token"
            );
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn the_key_list_endpoint_never_returns_the_secret_or_digest() {
        let dir = scratch_dir("key-list");
        let (state, body, stored_key, stored_hash) = issue_key_on_disk(&dir).await;
        let secret = body["key"].as_str().unwrap().to_string();

        let listed = keys(State(state), ManageAuthenticated).await.0;
        let rendered = listed.to_string();
        assert!(
            !rendered.contains(&secret),
            "GET /api/keys leaked the secret"
        );
        assert!(
            !rendered.contains(&stored_key),
            "GET /api/keys leaked api_keys.key"
        );
        assert!(
            !rendered.contains(&stored_hash),
            "GET /api/keys leaked the digest"
        );
        assert_eq!(listed["keys"][0]["id"], body["id"]);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A legacy row from the frozen JS server: plaintext in `key`, matched
    /// verbatim. It must keep authenticating after the fix.
    #[tokio::test(flavor = "current_thread")]
    async fn a_legacy_plaintext_row_still_authenticates() {
        let dir = scratch_dir("key-legacy");
        let db =
            std::sync::Arc::new(heterion_router_db::Db::open(&dir.join("storage.sqlite")).unwrap());
        db.migrate().unwrap();
        {
            let guard = db.connection();
            guard
                .execute(
                    "INSERT INTO api_keys (id, name, key, allowed_models, scopes, created_at)
                     VALUES ('js-1', 'js-1', 'sk-legacy-plaintext-synthetic', '[]',
                             '[\"manage\"]', datetime('now'))",
                    [],
                )
                .unwrap();
        }
        let state = AppState::with_db(Arc::new(EchoBackend), db);
        assert_eq!(
            authenticate(&state, "sk-legacy-plaintext-synthetic").await,
            Ok(()),
            "legacy plaintext rows must keep working"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn dated_application_log_is_discovered() {
        let dir =
            std::env::temp_dir().join(format!("heterion-router-log-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("gateway.log.2026-09-24"), "line\n").unwrap();
        assert!(application_log_path(&dir).ends_with("gateway.log.2026-09-24"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn dated_application_log_is_discovered_in_scratch() {
        let dir = scratch_dir("dated");
        write_log(&dir, b"line\n");
        std::fs::write(dir.join("gateway.log.2026-09-24"), b"older\n").unwrap();
        assert!(application_log_path(&dir).ends_with("gateway.log"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn app_log_endpoint_stays_bounded_on_a_huge_file() {
        let dir = scratch_dir("huge");
        let line = "2026-09-24T00:00:00Z INFO request served model=synthetic-model\n";
        let body = line.repeat(500_000); // ~27 MiB, far over any tail cap.
        write_log(&dir, body.as_bytes());

        let (value, peak) = peak_bytes(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(get_app_log(&dir, Some(1000)))
        });

        let lines = lines_of(&value);
        assert_eq!(lines.len(), 1000);
        assert_eq!(lines.last().map(String::as_str), Some(line.trim_end()));
        assert!(
            peak < 4 * 1024 * 1024,
            "reading the log tail allocated {peak} bytes; the endpoint must not buffer the file"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn small_app_log_is_returned_whole() {
        let dir = scratch_dir("small");
        let content = "first line\nsecond line\nthird line\n";
        write_log(&dir, content.as_bytes());
        let lines = lines_of(&get_app_log(&dir, None).await);
        assert_eq!(lines, expected_tail(content.as_bytes(), 50));
        assert_eq!(lines, vec!["first line", "second line", "third line"]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn many_lines_return_the_last_requested_lines() {
        let dir = scratch_dir("many");
        let mut content = String::new();
        for index in 0..40_000 {
            content.push_str(&format!(
                "2026-09-24T00:00:00Z INFO line {index:06} synthetic\n"
            ));
        }
        write_log(&dir, content.as_bytes());
        assert!(
            content.len() > 1024 * 1024,
            "fixture must exceed the tail cap"
        );

        let lines = lines_of(&get_app_log(&dir, Some(1000)).await);
        assert_eq!(lines.len(), 1000);
        assert_eq!(lines, expected_tail(content.as_bytes(), 1000));
        assert_eq!(
            lines.last().map(String::as_str),
            Some("2026-09-24T00:00:00Z INFO line 039999 synthetic")
        );
        assert_eq!(
            lines.first().map(String::as_str),
            Some("2026-09-24T00:00:00Z INFO line 039000 synthetic")
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn empty_app_log_returns_no_lines() {
        let dir = scratch_dir("empty");
        write_log(&dir, b"");
        let value = get_app_log(&dir, Some(1000)).await;
        assert_eq!(value, json!({ "lines": [] }));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn missing_app_log_returns_no_lines() {
        let dir = scratch_dir("missing");
        let value = get_app_log(&dir, Some(1000)).await;
        assert_eq!(value, json!({ "lines": [] }));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn multibyte_lines_survive_a_cut_inside_a_character() {
        let dir = scratch_dir("utf8");
        let mut content = String::new();
        for index in 0..20_000 {
            content.push_str(&format!("line {index:06} привет 😀 café\n"));
        }
        assert!(
            content.len() > APP_LOG_TAIL_BYTES,
            "fixture must exceed the tail window"
        );
        let mut bytes = content.into_bytes();
        // Park a 4-byte character so that the byte window the tail reader
        // seeks to starts inside it.
        let marker = "😀".as_bytes().to_vec();
        let cut = bytes.len().saturating_sub(APP_LOG_TAIL_BYTES) + 3;
        bytes.splice(cut..cut, marker);
        assert!(
            std::str::from_utf8(&bytes[bytes.len() - APP_LOG_TAIL_BYTES..]).is_err(),
            "fixture must split a multi-byte character"
        );
        write_log(&dir, &bytes);

        let lines = lines_of(&get_app_log(&dir, Some(1000)).await);
        assert_eq!(lines.len(), 1000);
        assert_eq!(lines, expected_tail(&bytes, 1000));
        assert!(lines.iter().all(|line| line.contains("😀")));
        let _ = std::fs::remove_dir_all(dir);
    }

    // --- provider keys -------------------------------------------------------

    /// A state with the real registry, a throwaway database and a storage key
    /// in the data directory — the three things a provider connection needs.
    fn state_with_registry(dir: &StdPath) -> (AppState, Arc<heterion_router_db::Db>) {
        let db = Arc::new(heterion_router_db::Db::open(&dir.join("storage.sqlite")).unwrap());
        db.migrate().unwrap();
        std::fs::write(
            dir.join(".env"),
            "STORAGE_ENCRYPTION_KEY=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\n",
        )
        .unwrap();
        let state = AppState::with_db(Arc::new(EchoBackend), db.clone())
            .with_catalog(Arc::new(ProviderRegistry::load()), Vec::new())
            .with_data_dir(dir.to_path_buf());
        (state, db)
    }

    /// The body of a handler answer.
    async fn body_of(response: axum::response::Response) -> Value {
        use http_body_util::BodyExt;
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("body")
            .to_bytes();
        serde_json::from_slice(&bytes).expect("json body")
    }

    /// A provider of the registry that needs no credential.
    fn keyless_provider() -> Option<ProviderEntry> {
        ProviderRegistry::load()
            .iter()
            .find(|entry| {
                matches!(entry.auth_type.as_deref(), Some("none" | "optional"))
                    && is_key_provider(entry)
            })
            .cloned()
    }

    #[tokio::test(flavor = "current_thread")]
    async fn the_provider_catalog_lists_only_providers_a_key_can_be_added_for() {
        let dir = scratch_dir("provider-catalog");
        let (state, _db) = state_with_registry(&dir);

        let body = body_of(
            providers(State(state), ManageAuthenticated)
                .await
                .into_response(),
        )
        .await;
        let providers = body["providers"].as_array().expect("providers");
        assert!(!providers.is_empty(), "the catalogue must not be empty");

        for provider in providers {
            for field in ["id", "name", "auth_type", "format", "needs_key", "base_url"] {
                assert!(
                    provider.get(field).is_some(),
                    "{field} must be present for every provider: {provider}"
                );
            }
            let base_url = provider["base_url"].as_str().expect("base_url");
            assert!(
                base_url.starts_with("http://") || base_url.starts_with("https://"),
                "only providers the gateway can call belong in the catalogue: {base_url}"
            );
        }

        let openai = providers
            .iter()
            .find(|provider| provider["id"] == "openai")
            .expect("openai is a provider with a key");
        assert_eq!(openai["needs_key"], json!(true));

        if let Some(keyless) = keyless_provider() {
            let entry = providers
                .iter()
                .find(|provider| provider["id"] == keyless.id)
                .expect("a keyless provider belongs in the catalogue");
            assert_eq!(entry["needs_key"], json!(false));
        }

        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn provider_catalog_projects_authoritative_support_and_freshness() {
        let db = Arc::new(heterion_router_db::Db::open_in_memory().unwrap());
        db.migrate().unwrap();
        db.connection().execute(
            "INSERT INTO provider_catalog (provider, connection_id, model_id, context_length, fetched_at, misses, stale_at, admitted, observed_unix, first_seen_unix) VALUES ('p', 'c', 'm', 32768, '2026-12-10 12:00:00', 0, NULL, 0, 1796904000, 1796817600), ('p', 'c', 'old', NULL, '2026-12-01 12:00:00', 2, '2026-12-10 12:00:00', 1, 1796126400, 1795000000)", [],
        ).unwrap();
        let state = AppState::with_db(Arc::new(EchoBackend), db);
        let body = body_of(
            provider_catalog(State(state), ManageAuthenticated)
                .await
                .into_response(),
        )
        .await;
        let models = body["providers"][0]["models"].as_array().unwrap();
        let fresh = models.iter().find(|row| row["id"] == "m").unwrap();
        assert_eq!(fresh["context_length"], 32768);
        assert_eq!(fresh["connection_id"], "c");
        assert_eq!(fresh["support"], "supported");
        assert_eq!(fresh["freshness"], "fresh");
        assert_eq!(fresh["stale"], false);
        assert_eq!(fresh["source"], Value::Null);
        assert_eq!(fresh["as_of"], "2026-12-10 12:00:00");
        assert_eq!(fresh["last_seen"], 1796904000);
        assert_eq!(fresh["stale_at"], Value::Null);
        assert_eq!(fresh["admitted"], false);
        assert_eq!(fresh["admission"], "excluded_from_auto");
        let stale = models.iter().find(|row| row["id"] == "old").unwrap();
        assert_eq!(stale["freshness"], "stale");
        assert_eq!(stale["stale"], true);
        assert_eq!(stale["support"], "supported");
        assert_eq!(stale["last_seen"], 1796126400);
        assert_eq!(stale["stale_at"], "2026-12-10 12:00:00");
        assert_eq!(stale["misses"], 2);
        assert_eq!(stale["reason"], "two_consecutive_misses");
    }

    /// Exa Search speaks its own protocol (`executor: "exa"`), so it carries
    /// no modelled wire format — but the gateway does build a backend for it
    /// (ADR-019), and a key stored in `provider_connections` is exactly what
    /// that backend reads. A provider the runtime can serve must be addable
    /// from the UI, or the operator has to edit the database by hand.
    #[tokio::test(flavor = "current_thread")]
    async fn the_provider_catalog_lists_the_exa_search_provider() {
        let dir = scratch_dir("provider-catalog-exa");
        let (state, _db) = state_with_registry(&dir);

        let body = body_of(
            providers(State(state), ManageAuthenticated)
                .await
                .into_response(),
        )
        .await;
        let providers = body["providers"].as_array().expect("providers");
        let exa = providers
            .iter()
            .find(|provider| provider["id"] == "exa-search")
            .expect("exa-search belongs in the catalogue");
        assert_eq!(exa["needs_key"], json!(true));
        assert_eq!(exa["base_url"], json!("https://api.exa.ai"));

        let _ = std::fs::remove_dir_all(dir);
    }

    /// The gate must not stop at the wire format: a provider with a dedicated
    /// executor is served by the gateway, so its key has to be addable.
    #[tokio::test(flavor = "current_thread")]
    async fn a_connection_can_be_created_for_the_exa_search_provider() {
        let dir = scratch_dir("connection-create-exa");
        let (state, _db) = state_with_registry(&dir);

        let response = create_connection(
            State(state),
            ManageAuthenticated,
            JsonBody(CreateConnectionBody {
                provider: "exa-search".to_string(),
                name: Some("My Exa".to_string()),
                api_key: Some("exa-test-not-a-real-key".to_string()),
                priority: None,
                is_active: None,
            }),
        )
        .await
        .into_response();

        assert_eq!(
            response.status(),
            StatusCode::CREATED,
            "exa-search must accept a key: the runtime serves it"
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn adding_a_connection_stores_the_key_encrypted() {
        let dir = scratch_dir("connection-create");
        let (state, db) = state_with_registry(&dir);

        let response = create_connection(
            State(state),
            ManageAuthenticated,
            JsonBody(CreateConnectionBody {
                provider: "openai".to_string(),
                name: Some("My OpenAI".to_string()),
                api_key: Some("sk-test-not-a-real-key".to_string()),
                priority: None,
                is_active: None,
            }),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::CREATED);
        let body = body_of(response).await;
        assert_eq!(body["status"], json!("ok"));
        assert_eq!(body["provider"], json!("openai"));
        assert_eq!(
            body["restart_required"],
            json!(true),
            "an active connection only serves requests after a restart"
        );

        let stored: String = {
            let guard = db.connection();
            guard
                .query_row(
                    "SELECT api_key FROM provider_connections WHERE id = ?1",
                    rusqlite::params![body["id"].as_str().expect("id")],
                    |row| row.get(0),
                )
                .unwrap()
        };
        assert!(
            stored.starts_with("enc:v1:"),
            "the key must be stored encrypted: {stored}"
        );
        let crypto = FieldCrypto::from_secret(
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        )
        .unwrap();
        assert_eq!(
            crypto.decrypt(&stored).as_deref(),
            Some("sk-test-not-a-real-key")
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn an_unknown_provider_is_rejected() {
        let dir = scratch_dir("connection-unknown");
        let (state, _db) = state_with_registry(&dir);

        let response = create_connection(
            State(state),
            ManageAuthenticated,
            JsonBody(CreateConnectionBody {
                provider: "no-such-provider".to_string(),
                name: Some("nope".to_string()),
                api_key: Some("sk-test-not-a-real-key".to_string()),
                priority: None,
                is_active: None,
            }),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = body_of(response).await;
        assert!(
            body["error"]
                .as_str()
                .expect("error")
                .contains("unknown provider"),
            "the error must name the problem: {body}"
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_connection_without_a_name_or_a_key_is_rejected() {
        let dir = scratch_dir("connection-invalid");
        let (state, _db) = state_with_registry(&dir);

        let without_name = create_connection(
            State(state.clone()),
            ManageAuthenticated,
            JsonBody(CreateConnectionBody {
                provider: "openai".to_string(),
                name: Some("   ".to_string()),
                api_key: Some("sk-test-not-a-real-key".to_string()),
                priority: None,
                is_active: None,
            }),
        )
        .await
        .into_response();
        assert_eq!(without_name.status(), StatusCode::BAD_REQUEST);
        assert!(
            body_of(without_name).await["error"]
                .as_str()
                .expect("error")
                .contains("name")
        );

        let without_key = create_connection(
            State(state),
            ManageAuthenticated,
            JsonBody(CreateConnectionBody {
                provider: "openai".to_string(),
                name: Some("My OpenAI".to_string()),
                api_key: Some("  ".to_string()),
                priority: None,
                is_active: None,
            }),
        )
        .await
        .into_response();
        assert_eq!(without_key.status(), StatusCode::BAD_REQUEST);
        assert!(
            body_of(without_key).await["error"]
                .as_str()
                .expect("error")
                .contains("api_key")
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_provider_that_needs_no_key_is_created_without_one() {
        let dir = scratch_dir("connection-keyless");
        let (state, db) = state_with_registry(&dir);
        let Some(keyless) = keyless_provider() else {
            let _ = std::fs::remove_dir_all(dir);
            return;
        };

        let response = create_connection(
            State(state),
            ManageAuthenticated,
            JsonBody(CreateConnectionBody {
                provider: keyless.id.clone(),
                name: Some("Keyless".to_string()),
                api_key: None,
                priority: None,
                is_active: Some(false),
            }),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::CREATED);
        let body = body_of(response).await;
        assert_eq!(
            body["restart_required"],
            json!(false),
            "an inactive connection needs no restart"
        );

        let stored: Option<String> = {
            let guard = db.connection();
            guard
                .query_row(
                    "SELECT api_key FROM provider_connections WHERE id = ?1",
                    rusqlite::params![body["id"].as_str().expect("id")],
                    |row| row.get(0),
                )
                .unwrap()
        };
        assert!(
            stored.is_none(),
            "no credential was given, so none is stored"
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_provider_label_reads_like_a_name() {
        assert_eq!(provider_label("open-router"), "Open Router");
        assert_eq!(provider_label("anthropic"), "Anthropic");
        assert_eq!(provider_label(""), "");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn account_quota_lists_every_connection_without_leaking_details() {
        use crate::account_quota::{QuotaCache, Reading};

        let db = Arc::new(heterion_router_db::Db::open_in_memory().unwrap());
        db.migrate().unwrap();
        let now = crate::now_unix();
        let stale_checked_at = now.saturating_sub(700);
        let connection = |id: &str,
                          provider: &str,
                          auth_type: &str,
                          is_active: bool,
                          credential: Option<&str>| {
            let (access_token, api_key) = if auth_type == "oauth" {
                (credential.map(str::to_string), None)
            } else {
                (None, credential.map(str::to_string))
            };
            repos::ConnectionRow {
                id: id.to_string(),
                provider: provider.to_string(),
                auth_type: Some(auth_type.to_string()),
                name: Some(format!("Private {id}")),
                email: Some(format!("{id}@private.invalid")),
                priority: 10,
                is_active,
                access_token,
                refresh_token: None,
                expires_at: None,
                api_key,
                proxy_url: None,
                proxy_enabled: true,
                provider_specific_data: None,
            }
        };
        let rows = [
            connection(
                "codex-fresh",
                "codex",
                "oauth",
                true,
                Some("enc:v1:oauth-secret-token-fresh"),
            ),
            connection(
                "codex-stale",
                "codex",
                "oauth",
                true,
                Some("enc:v1:oauth-secret-token-stale"),
            ),
            connection(
                "codex-unknown",
                "codex",
                "oauth",
                true,
                Some("enc:v1:oauth-secret-token-unknown"),
            ),
            connection(
                "codex-disabled",
                "codex",
                "oauth",
                false,
                Some("enc:v1:oauth-secret-token-disabled"),
            ),
            connection("codex-needs-key", "codex", "oauth", true, None),
            connection(
                "openai-unsupported",
                "openai",
                "apikey",
                true,
                Some("sk-live-very-secret-key"),
            ),
        ];
        {
            let guard = db.connection();
            for row in &rows {
                repos::upsert_connection(&guard, row).unwrap();
            }
        }

        let cache = QuotaCache::default();
        cache.put(
            "codex-fresh",
            Reading {
                weekly_remaining_pct: Some(23.5),
                short_remaining_pct: Some(75.0),
                weekly_reset_at: Some(now + 500_000),
                short_reset_at: Some(now + 1_000),
                checked_at: now,
            },
        );
        cache.put(
            "codex-stale",
            Reading {
                weekly_remaining_pct: Some(90.0),
                short_remaining_pct: Some(10.0),
                weekly_reset_at: Some(now + 400_000),
                short_reset_at: Some(now + 2_000),
                checked_at: stale_checked_at,
            },
        );
        cache.put(
            "codex-stale",
            Reading {
                short_remaining_pct: Some(12.0),
                short_reset_at: Some(now + 3_000),
                checked_at: now,
                ..Reading::default()
            },
        );
        let state = AppState::with_db(Arc::new(EchoBackend), db).with_account_quota(cache);

        let response = account_quota(State(state), ManageAuthenticated)
            .await
            .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_of(response).await;
        assert_eq!(body["connection_error"], Value::Null);

        let accounts = body["accounts"].as_array().expect("accounts array");
        assert_eq!(
            accounts.len(),
            rows.len(),
            "every connection is listed: {body}"
        );
        let find = |id: &str| {
            accounts
                .iter()
                .find(|account| account["connection_id"] == id)
                .unwrap_or_else(|| panic!("missing account {id}: {body}"))
        };

        let fresh = find("codex-fresh");
        assert_eq!(fresh["provider"], "codex");
        assert_eq!(fresh["is_active"], true);
        assert_eq!(fresh["status"], "fresh");
        assert_eq!(fresh["reading"]["weekly_remaining_pct"], json!(23.5));
        assert_eq!(fresh["reading"]["short_remaining_pct"], json!(75.0));
        assert_eq!(fresh["reading"]["weekly_reset_at"], json!(now + 500_000));
        assert_eq!(fresh["reading"]["short_reset_at"], json!(now + 1_000));
        assert_eq!(fresh["reading"]["checked_at"], json!(now));

        let stale = find("codex-stale");
        assert_eq!(stale["status"], "stale");
        assert_eq!(stale["reading"]["weekly_remaining_pct"], json!(90.0));
        assert_eq!(stale["reading"]["short_remaining_pct"], json!(12.0));
        assert_eq!(stale["reading"]["checked_at"], json!(stale_checked_at));
        assert_eq!(
            stale["reading"]["weekly_checked_at"],
            json!(stale_checked_at)
        );
        assert_eq!(stale["reading"]["short_checked_at"], json!(now));
        assert_eq!(stale["reading"]["weekly_fresh"], false);
        assert_eq!(stale["reading"]["short_fresh"], true);

        let unknown = find("codex-unknown");
        assert_eq!(unknown["status"], "unknown");
        assert_eq!(unknown["reading"], Value::Null);
        assert_eq!(unknown["provider"], "codex");
        assert_eq!(unknown["is_active"], true);

        let unsupported = find("openai-unsupported");
        assert_eq!(unsupported["status"], "unsupported");
        assert_eq!(unsupported["reading"], Value::Null);
        assert_eq!(unsupported["provider"], "openai");

        let disabled = find("codex-disabled");
        assert_eq!(disabled["status"], "disabled");
        assert_eq!(disabled["is_active"], false);
        assert_eq!(disabled["reading"], Value::Null);

        let needs_key = find("codex-needs-key");
        assert_eq!(needs_key["status"], "needs_key");
        assert_eq!(needs_key["reading"], Value::Null);

        for account in accounts {
            let mut fields: Vec<&str> = account
                .as_object()
                .expect("account object")
                .keys()
                .map(String::as_str)
                .collect();
            fields.sort_unstable();
            assert_eq!(
                fields,
                [
                    "connection_id",
                    "is_active",
                    "provider",
                    "reading",
                    "status"
                ],
                "no names, emails or secrets may be exposed: {account}"
            );
        }
        let text = body.to_string();
        for secret in [
            "Private ",
            "@private.invalid",
            "oauth-secret-token",
            "sk-live-very-secret-key",
        ] {
            assert!(!text.contains(secret), "leaked {secret}: {body}");
        }
    }
}
