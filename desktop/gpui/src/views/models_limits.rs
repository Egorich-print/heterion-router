//! Models & Limits — the published catalogue and the observed budgets.
//!
//! Providers stays the screen that *manages* connections (keys, toggles,
//! probes). This screen answers two different questions with the measurements
//! the gateway already stores:
//!
//! * what does each platform say it serves today — \`GET /api/providers/catalog\`;
//! * what does each platform say is left — \`GET /api/providers/quota\`,
//!   together with the matrix reasons of \`GET /api/providers\` and the
//!   connections of \`GET /api/connections\`.
//!
//! Everything below is derived from those four manage-only GETs. The screen
//! never calls a platform itself, so opening it costs nothing and cannot
//! consume a quota. In particular the Codex subscription is never measured
//! live: the executor keeps its \`x-codex-*\` readings in memory and does not
//! publish them, so a pool account without a stored snapshot is \`unknown\` —
//! not \`0\` and not \`100\`.
//!
//! What the contract does *not* carry yet is marked as such rather than
//! guessed:
//!
//! * a catalogue entry has no support flag, no freshness flag, no price and no
//!   task class — support is derived from the matrix reason (a measurement),
//!   price and class stay \`Unknown\`;
//! * a quota reading has no unit and no scope beyond its window key — the
//!   window is shown verbatim and readings of different windows are never
//!   summed or merged;
//! * \`GET /api/routing/budget\` does not exist yet (M3), so the paid pool is
//!   shown as \`off\`;
//! * there is no prune-preview endpoint — removing registry rows is an offline
//!   script over a reviewed diff, so the action is shown as unavailable
//!   instead of writing anything.
//!
//! Loading is lazy (nothing is requested until the screen becomes visible),
//! never overlaps itself, refreshes once a minute while visible and keeps the
//! previous snapshot with its age when a request fails.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use gpui::prelude::*;
use gpui::{AnyElement, App, Context, IntoElement, Render, SharedString, Window, div, px};

use crate::api::{
    self, ApiError, CatalogModel, CatalogProvider, CatalogResponse, Connection,
    ConnectionsResponse, MatrixEntry, ProviderCatalog, QuotaReading, QuotaResponse,
};
use crate::theme;
use crate::widgets::{self, ColumnAlign, ColumnDef, ColumnSizing, Tone};

/// How often the visible screen re-reads the gateway.
const REFRESH_SECS: u64 = 60;

/// One quota area, exactly as the gateway reported it.
///
/// A "area" is the triple the platform answered about: which provider, which
/// connection and which window (\`credits\`, \`rate_limit\`, \`daily\`, …). Two
/// readings of different windows are different areas even when they belong to
/// one provider: a spent daily window says nothing about the monthly one.
#[derive(Debug, Clone, PartialEq)]
pub struct QuotaRow {
    /// Provider id.
    pub provider: String,
    /// Connection the reading was taken with.
    pub connection_id: String,
    /// The window key, verbatim — the contract has no friendlier name.
    pub window: String,
    /// The state the platform reported.
    pub state: QuotaState,
    /// How much of the window is left, in percent. \`None\` is unknown, not 0.
    pub remaining: Option<f64>,
    /// When the window resets, when the platform said.
    pub resets_at: Option<String>,
    /// When the reading was taken.
    pub measured_at: Option<String>,
    /// A reading older than a day is history, not a measurement (the gateway
    /// decides this; the client never re-derives it from a timestamp).
    pub stale: bool,
    /// The platform's own words, flattened to one short line.
    pub note: String,
}

/// The quota state of one area.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuotaState {
    /// The platform answered and has budget left.
    Available,
    /// The platform refused for want of budget.
    Exhausted,
    /// The platform wants a balance topped up.
    CreditsRequired,
    /// The platform needs a credential.
    NeedsKey,
    /// Nothing usable was reported.
    Unknown,
}

impl QuotaState {
    /// Classify the gateway's \`state\` field. Anything unknown stays unknown.
    pub fn from_field(state: &str, exhausted: bool) -> Self {
        match state.trim() {
            "available" => Self::Available,
            "exhausted" => Self::Exhausted,
            "credits_required" => Self::CreditsRequired,
            "needs_key" => Self::NeedsKey,
            "unknown" => Self::Unknown,
            "" if exhausted => Self::Exhausted,
            _ => Self::Unknown,
        }
    }

    /// The label the screen shows.
    pub fn label(self) -> &'static str {
        match self {
            Self::Available => "доступно",
            Self::Exhausted => "исчерпано",
            Self::CreditsRequired => "нужны кредиты",
            Self::NeedsKey => "нужен ключ",
            Self::Unknown => "неизвестно",
        }
    }
}

/// What the catalogue says about one provider's models.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Support {
    /// The platform published these models in its live catalogue.
    Listed,
    /// The gateway measured that the platform is not a chat API (or speaks an
    /// unsupported format) — the models are visible but never routed to.
    Unsupported,
    /// The platform needs a credential before it can be measured.
    NeedsKey,
    /// The gateway measured nothing usable: no connection row, a dead endpoint
    /// or a refusal. This is not an error.
    NotMeasured,
    /// Nobody measured it, and nothing says why.
    Unknown,
}

impl Support {
    /// The label the screen shows.
    pub fn label(self) -> &'static str {
        match self {
            Self::Listed => "в каталоге",
            Self::Unsupported => "не поддерживается",
            Self::NeedsKey => "нужен ключ",
            Self::NotMeasured => "не измеряется",
            Self::Unknown => "неизвестно",
        }
    }
}

/// The price tier of a model.
///
/// The catalogue contract carries no price, so every row is \`Unknown\` today.
/// The variant exists so the filter axis can never silently claim "free".
// The variants exist so the gap is explicit: the day the catalogue carries a
// price, the filter starts working — and until then nothing can claim "free".
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PriceTier {
    /// Published as free.
    Free,
    /// Published as metered.
    Paid,
    /// The contract did not say — the only honest value today.
    Unknown,
}

/// One row of the catalogue table.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelRow {
    /// Provider id.
    pub provider: String,
    /// Bare model id; empty for a provider that published no catalogue.
    pub model: String,
    /// Context window, when the platform published one.
    pub context_length: Option<i64>,
    /// When the catalogue of this provider was fetched.
    pub fetched_at: Option<String>,
    pub catalog_stale: bool,
    pub catalog_source: Option<String>,
    /// What the catalogue and the matrix say about this provider's models.
    pub support: Support,
    /// Price tier — \`Unknown\` until the contract carries a price.
    pub price: PriceTier,
}

/// Why a provider with an active connection has no quota reading.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnmeasuredReason {
    /// The platform needs a key and the connection has none.
    NeedsKey,
    /// A subscription route whose executor does not publish its readings.
    Subscription,
    /// A credential is present, the platform just has not been measured.
    NoReading,
}

impl UnmeasuredReason {
    /// The label the screen shows.
    pub fn label(self) -> &'static str {
        match self {
            Self::NeedsKey => "нужен ключ",
            Self::Subscription => "подписка: квота не публикуется",
            Self::NoReading => "нет снимка",
        }
    }
}

/// One provider that cannot be shown with a budget, and why.
#[derive(Debug, Clone, PartialEq)]
pub struct Unmeasured {
    /// Provider id.
    pub provider: String,
    /// Connection the reason was derived from.
    pub connection_id: String,
    /// Human-readable account label (never a token or a platform id).
    pub label: String,
    /// Why there is no reading.
    pub reason: UnmeasuredReason,
}

/// Counts of quota areas by state.
///
/// These are counts of *areas*, never a sum of percentages: adding an account
/// credit balance to a request-rate window would produce a number that means
/// nothing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct QuotaSummary {
    /// Areas the platform reported as usable.
    pub available: usize,
    /// Areas the platform reported as spent.
    pub exhausted: usize,
    /// Areas that need a balance top-up.
    pub credits: usize,
    /// Areas that need a credential.
    pub needs_key: usize,
    /// Areas with no usable reading.
    pub unknown: usize,
    /// Areas whose reading is older than a day.
    pub stale: usize,
}

impl QuotaSummary {
    /// Total number of areas counted.
    pub fn total(self) -> usize {
        self.available + self.exhausted + self.credits + self.needs_key + self.unknown
    }
}

/// Which catalogue rows the operator wants to see.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SupportFilter {
    /// Every row.
    #[default]
    All,
    /// Models the platform published.
    Listed,
    /// Measured as not a chat API.
    Unsupported,
    /// Waiting for a credential.
    NeedsKey,
    /// Measured as unreachable.
    NotMeasured,
}

impl SupportFilter {
    /// Every option, in the order the toolbar shows them.
    pub const ALL: [SupportFilter; 5] = [
        SupportFilter::All,
        SupportFilter::Listed,
        SupportFilter::Unsupported,
        SupportFilter::NeedsKey,
        SupportFilter::NotMeasured,
    ];

    /// The label of the option.
    pub fn label(self) -> &'static str {
        match self {
            Self::All => "все",
            Self::Listed => "в каталоге",
            Self::Unsupported => "не поддерживается",
            Self::NeedsKey => "нужен ключ",
            Self::NotMeasured => "не измеряется",
        }
    }

    /// Whether a row passes the filter.
    pub fn accepts(self, support: Support) -> bool {
        match self {
            Self::All => true,
            Self::Listed => support == Support::Listed,
            Self::Unsupported => support == Support::Unsupported,
            Self::NeedsKey => support == Support::NeedsKey,
            Self::NotMeasured => support == Support::NotMeasured,
        }
    }
}

/// Which quota areas the operator wants to see.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StaleFilter {
    /// Every area.
    #[default]
    All,
    /// Only readings older than a day.
    Stale,
    /// Only readings the gateway considers current.
    Fresh,
}

impl StaleFilter {
    /// Every option, in the order the toolbar shows them.
    pub const ALL: [StaleFilter; 3] = [StaleFilter::All, StaleFilter::Stale, StaleFilter::Fresh];

    /// The label of the option.
    pub fn label(self) -> &'static str {
        match self {
            Self::All => "все",
            Self::Stale => "устаревшие",
            Self::Fresh => "свежие",
        }
    }

    /// Whether a row passes the filter.
    pub fn accepts(self, stale: bool) -> bool {
        match self {
            Self::All => true,
            Self::Stale => stale,
            Self::Fresh => !stale,
        }
    }
}

/// The filter state of the screen.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Filters {
    /// Catalogue support filter.
    pub support: SupportFilter,
    /// Quota freshness filter.
    pub stale: StaleFilter,
}

/// The rows of the quota table: one row per (provider, connection, window).
///
/// Two readings of different windows are never merged: a spent daily window
/// says nothing about the monthly one, and the contract has no field that
/// would make them comparable.
pub fn quota_rows(quota: &QuotaResponse) -> Vec<QuotaRow> {
    let mut rows: Vec<QuotaRow> = quota.providers.iter().map(quota_row).collect();
    rows.sort_by(|left, right| {
        (&left.provider, &left.connection_id, &left.window).cmp(&(
            &right.provider,
            &right.connection_id,
            &right.window,
        ))
    });
    rows
}

/// One reading as a table row.
fn quota_row(reading: &QuotaReading) -> QuotaRow {
    QuotaRow {
        provider: reading.provider.clone(),
        connection_id: reading.connection_id.clone(),
        window: if reading.window.trim().is_empty() {
            "unknown".to_string()
        } else {
            reading.window.clone()
        },
        state: QuotaState::from_field(&reading.state, reading.exhausted),
        // The percentage is the platform's own number: absent stays absent,
        // it never becomes zero.
        remaining: reading.remaining_percentage,
        resets_at: reading.resets_at.clone(),
        measured_at: reading.measured_at.clone(),
        stale: reading.stale,
        note: if reading.provider == "codex" {
            String::new()
        } else {
            platform_note(reading.detail.as_deref())
        },
    }
}

/// The providers that hold an active connection but have no quota reading.
pub fn unmeasured(
    connections: &ConnectionsResponse,
    providers: &ProviderCatalog,
    quota: &QuotaResponse,
) -> Vec<Unmeasured> {
    let measured: HashSet<&str> = quota
        .providers
        .iter()
        .map(|reading| reading.provider.as_str())
        .collect();
    let needs_key: HashSet<&str> = providers
        .providers
        .iter()
        .filter(|provider| provider.needs_key)
        .map(|provider| provider.id.as_str())
        .chain(
            providers
                .matrix
                .iter()
                .filter(|entry| entry.reason == "needs_key")
                .map(|entry| entry.id.as_str()),
        )
        .collect();

    let mut rows: Vec<Unmeasured> = Vec::new();
    for connection in &connections.connections {
        if !connection.is_active || measured.contains(connection.provider.as_str()) {
            continue;
        }
        let reason =
            if !connection.has_credential && needs_key.contains(connection.provider.as_str()) {
                UnmeasuredReason::NeedsKey
            } else if connection.auth_type.eq_ignore_ascii_case("oauth") {
                // A subscription executor reads its own quota and keeps it in
                // memory: there is no published snapshot, and none is taken here.
                UnmeasuredReason::Subscription
            } else {
                UnmeasuredReason::NoReading
            };
        rows.push(Unmeasured {
            provider: connection.provider.clone(),
            connection_id: connection.id.clone(),
            label: connection_label(connection),
            reason,
        });
    }
    rows.sort_by(|left, right| {
        (&left.provider, &left.connection_id).cmp(&(&right.provider, &right.connection_id))
    });
    rows.dedup_by(|left, right| {
        left.provider == right.provider && left.connection_id == right.connection_id
    });
    rows
}

/// The operator's own label for a connection — never a credential.
fn connection_label(connection: &Connection) -> String {
    let name = connection.name.trim();
    if name.is_empty() {
        "—".to_string()
    } else {
        name.to_string()
    }
}

/// The rows of the catalogue table.
///
/// Every model of every published catalogue is a row. A provider the matrix
/// measured but that published no catalogue still gets one row with an empty
/// model id, so "needs a key" and "not a chat API" are visible instead of
/// silently missing.
pub fn model_rows(catalog: &CatalogResponse, matrix: &[MatrixEntry]) -> Vec<ModelRow> {
    let mut rows: Vec<ModelRow> = Vec::new();
    let mut listed: HashSet<&str> = HashSet::new();

    for provider in &catalog.providers {
        listed.insert(provider.provider.as_str());
        let measured = matrix
            .iter()
            .find(|entry| entry.id == provider.provider)
            .map(|entry| support_from_reason(&entry.reason))
            .unwrap_or(Support::Unknown);
        // A published catalogue is itself the measurement: a spent balance or
        // an empty reason does not unlist a model the platform just served.
        let support = if measured == Support::Unsupported {
            Support::Unsupported
        } else {
            Support::Listed
        };
        for model in &provider.models {
            rows.push(model_row(provider, model, support));
        }
        if provider.models.is_empty() {
            rows.push(ModelRow {
                provider: provider.provider.clone(),
                model: String::new(),
                context_length: None,
                fetched_at: provider.fetched_at.clone(),
                catalog_stale: false,
                catalog_source: None,
                support,
                price: PriceTier::Unknown,
            });
        }
    }

    for entry in matrix {
        if listed.contains(entry.id.as_str()) {
            continue;
        }
        rows.push(ModelRow {
            provider: entry.id.clone(),
            model: String::new(),
            context_length: None,
            fetched_at: None,
            catalog_stale: false,
            catalog_source: None,
            support: support_from_reason(&entry.reason),
            price: PriceTier::Unknown,
        });
    }

    rows.sort_by(|left, right| (&left.provider, &left.model).cmp(&(&right.provider, &right.model)));
    rows
}

/// What the matrix reason says about a provider's models.
///
/// The reason is the gateway's own measurement (ADR-032), not the registry's
/// claim; an unknown reason stays unknown rather than becoming "supported".
fn support_from_reason(reason: &str) -> Support {
    match reason.trim() {
        "served" => Support::Listed,
        "not_a_chat_api" | "unsupported_format" | "no_web_adapter" => Support::Unsupported,
        "needs_key" => Support::NeedsKey,
        "credits_required" | "not_served" | "no_connection_row" | "dead_endpoint" => {
            Support::NotMeasured
        }
        _ => Support::Unknown,
    }
}

/// One catalogue entry as a table row.
fn model_row(provider: &CatalogProvider, model: &CatalogModel, support: Support) -> ModelRow {
    ModelRow {
        provider: provider.provider.clone(),
        model: model.id.clone(),
        context_length: model.context_length,
        fetched_at: model
            .last_seen
            .clone()
            .or_else(|| provider.fetched_at.clone()),
        catalog_stale: model.freshness.as_deref() == Some("stale"),
        catalog_source: model.source.clone(),
        support: match model.support.as_deref() {
            Some("unsupported") => Support::Unsupported,
            Some("supported") => Support::Listed,
            _ => support,
        },
        // The answer carries no price: it is never guessed from the id.
        price: PriceTier::Unknown,
    }
}

/// Count the quota areas by state.
///
/// Counting rows is not summing limits: the result says how many areas are in
/// each state, never a combined percentage.
pub fn quota_summary(rows: &[QuotaRow]) -> QuotaSummary {
    let mut summary = QuotaSummary::default();
    for row in rows {
        match row.state {
            QuotaState::Available => summary.available += 1,
            QuotaState::Exhausted => summary.exhausted += 1,
            QuotaState::CreditsRequired => summary.credits += 1,
            QuotaState::NeedsKey => summary.needs_key += 1,
            QuotaState::Unknown => summary.unknown += 1,
        }
        if row.stale {
            summary.stale += 1;
        }
    }
    summary
}

/// The platform's own words, flattened into one short line.
///
/// A reading is stored as the platform's answer wrapped in the state it
/// produced (`{"state":"…","detail":"…"}`), and the detail is often JSON of its
/// own. Three steps to one line: open the wrapper, take the sentence inside it
/// (`error.message` or `message`), fold the line breaks away — a line break
/// inside a table cell spills over the row below it.
fn platform_note(detail: Option<&str>) -> String {
    let Some(raw) = detail else {
        return String::new();
    };
    let inner = serde_json::from_str::<serde_json::Value>(raw)
        .ok()
        .and_then(|value| {
            value
                .get("detail")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_else(|| raw.to_string());

    let sentence = serde_json::from_str::<serde_json::Value>(&inner)
        .ok()
        .and_then(|value| {
            value
                .get("error")
                .and_then(|error| error.get("message"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
                .or_else(|| {
                    value
                        .get("message")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_string)
                })
        })
        .unwrap_or(inner);

    let flat = sentence.replace(['\n', '\r'], " ");
    let joined = flat.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut note: String = joined.chars().take(110).collect();
    if joined.chars().count() > 110 {
        note.push('…');
    }
    note
}

/// The view.
pub struct ModelsLimitsView {
    catalog: Option<CatalogResponse>,
    quota: Option<QuotaResponse>,
    providers: Option<ProviderCatalog>,
    connections: Option<ConnectionsResponse>,
    filters: Filters,
    loading: bool,
    in_flight: bool,
    syncing: bool,
    error: Option<String>,
    sync_note: Option<String>,
    snapshot_at: Option<Instant>,
    visible: bool,
    ticker: Option<gpui::Task<()>>,
}

/// The four answers of one refresh.
struct Snapshot {
    catalog: Result<CatalogResponse, ApiError>,
    quota: Result<QuotaResponse, ApiError>,
    providers: Result<ProviderCatalog, ApiError>,
    connections: Result<ConnectionsResponse, ApiError>,
}

impl ModelsLimitsView {
    /// Build the view. Nothing is requested until the screen becomes visible.
    pub fn new(_cx: &mut Context<Self>) -> Self {
        Self {
            catalog: None,
            quota: None,
            providers: None,
            connections: None,
            filters: Filters::default(),
            loading: false,
            in_flight: false,
            syncing: false,
            error: None,
            sync_note: None,
            snapshot_at: None,
            visible: false,
            ticker: None,
        }
    }

    /// Show or hide the screen.
    ///
    /// Hiding stops the refresh loop; showing starts it and loads the data the
    /// first time. Two calls with the same value do nothing, so the shell may
    /// call this from every navigation.
    pub fn set_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        if self.visible == visible {
            return;
        }
        self.visible = visible;
        if visible {
            self.refresh(cx);
            self.start_ticker(cx);
        } else {
            self.ticker = None;
        }
        cx.notify();
    }

    /// Ask the gateway for the four reads the screen shows.
    ///
    /// One request is in flight at a time: a second call while one is pending
    /// is dropped, which is what keeps a slow answer from overwriting a newer
    /// one.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        if self.in_flight {
            return;
        }
        let Some(client) = api::session_client(cx) else {
            return;
        };
        self.in_flight = true;
        if self.catalog.is_none() && self.quota.is_none() {
            self.loading = true;
        }
        cx.notify();

        api::spawn_request(
            cx,
            move || {
                Ok::<Snapshot, ApiError>(Snapshot {
                    catalog: client.get_json::<CatalogResponse>("/api/providers/catalog"),
                    quota: client.get_json::<QuotaResponse>("/api/providers/quota"),
                    providers: client.get_json::<ProviderCatalog>("/api/providers"),
                    connections: client.get_json::<ConnectionsResponse>("/api/connections"),
                })
            },
            |result, view: &mut Self, cx| match result {
                Ok(snapshot) => view.apply(snapshot, cx),
                Err(error) => {
                    view.in_flight = false;
                    view.loading = false;
                    view.error = Some(error.to_string());
                    crate::app::report_error(cx, &error);
                    cx.notify();
                }
            },
        );
    }

    /// Take one refresh's answers.
    ///
    /// A failed part keeps its previous value: the screen then shows the last
    /// snapshot with its age and an error banner, instead of pretending the
    /// old numbers are current.
    fn apply(&mut self, snapshot: Snapshot, cx: &mut Context<Self>) {
        let mut failures: Vec<String> = Vec::new();
        let mut accepted = false;

        match snapshot.catalog {
            Ok(value) => {
                self.catalog = Some(value);
                accepted = true;
            }
            Err(error) => {
                failures.push(format!("каталог: {error}"));
                crate::app::report_error(cx, &error);
            }
        }
        match snapshot.quota {
            Ok(value) => {
                self.quota = Some(value);
                accepted = true;
            }
            Err(error) => {
                failures.push(format!("квота: {error}"));
                crate::app::report_error(cx, &error);
            }
        }
        match snapshot.providers {
            Ok(value) => {
                self.providers = Some(value);
                accepted = true;
            }
            Err(error) => {
                failures.push(format!("площадки: {error}"));
                crate::app::report_error(cx, &error);
            }
        }
        match snapshot.connections {
            Ok(value) => {
                self.connections = Some(value);
                accepted = true;
            }
            Err(error) => {
                failures.push(format!("соединения: {error}"));
                crate::app::report_error(cx, &error);
            }
        }

        self.in_flight = false;
        self.loading = false;
        if failures.is_empty() {
            self.error = None;
        } else {
            self.error = Some(failures.join(" · "));
        }
        if accepted {
            self.snapshot_at = Some(Instant::now());
        }
        cx.notify();
    }

    /// Publish a fresh catalogue snapshot without a restart, then re-read it.
    fn sync_now(&mut self, cx: &mut Context<Self>) {
        if self.syncing || self.in_flight {
            return;
        }
        let Some(client) = api::session_client(cx) else {
            return;
        };
        self.syncing = true;
        self.sync_note = None;
        self.error = None;
        cx.notify();

        api::spawn_request(
            cx,
            move || client.post_empty::<serde_json::Value>("/api/providers/sync"),
            |result, view: &mut Self, cx| {
                view.syncing = false;
                match result {
                    Ok(_) => {
                        view.sync_note = Some("каталог синхронизирован".to_string());
                        view.refresh(cx);
                    }
                    Err(error) => {
                        view.error = Some(format!("синхронизация: {error}"));
                        crate::app::report_error(cx, &error);
                    }
                }
                cx.notify();
            },
        );
    }

    /// Keep the screen current while it is visible.
    ///
    /// The task lives in the view: hiding the screen drops it and the loop
    /// stops with it.
    fn start_ticker(&mut self, cx: &mut Context<Self>) {
        if self.ticker.is_some() {
            return;
        }
        self.ticker = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_secs(REFRESH_SECS))
                    .await;
                let alive = this.update(cx, |view, cx| view.refresh(cx)).is_ok();
                if !alive {
                    break;
                }
            }
        }));
    }

    /// The quota rows after the freshness filter.
    fn visible_quota_rows(&self) -> Vec<QuotaRow> {
        let rows = self.quota.as_ref().map(quota_rows).unwrap_or_default();
        rows.into_iter()
            .filter(|row| self.filters.stale.accepts(row.stale))
            .collect()
    }

    /// The catalogue rows after the support filter.
    fn visible_model_rows(&self) -> Vec<ModelRow> {
        let matrix: &[MatrixEntry] = self
            .providers
            .as_ref()
            .map(|providers| providers.matrix.as_slice())
            .unwrap_or_default();
        let rows = self
            .catalog
            .as_ref()
            .map(|catalog| model_rows(catalog, matrix))
            .unwrap_or_default();
        rows.into_iter()
            .filter(|row| {
                self.filters.support.accepts(row.support)
                    && self.filters.stale.accepts(row.catalog_stale)
            })
            .collect()
    }

    /// The providers that hold a connection but no quota reading.
    fn unmeasured_rows(&self) -> Vec<Unmeasured> {
        let (Some(connections), Some(providers), Some(quota)) =
            (&self.connections, &self.providers, &self.quota)
        else {
            return Vec::new();
        };
        unmeasured(connections, providers, quota)
    }

    /// How long ago the shown snapshot was taken.
    fn freshness(&self) -> String {
        match self.snapshot_at {
            Some(instant) => {
                let seconds = instant.elapsed().as_secs();
                if seconds < 90 {
                    format!("обновлено {seconds} с назад")
                } else {
                    format!("обновлено {} мин назад", seconds / 60)
                }
            }
            None => "нет снимка".to_string(),
        }
    }
}

/// The columns of the quota table.
fn quota_columns() -> Vec<ColumnDef> {
    vec![
        ColumnDef {
            label: "ПЛОЩАДКА",
            sizing: ColumnSizing::Flex,
            align: ColumnAlign::Left,
        },
        ColumnDef {
            label: "ОБЛАСТЬ",
            sizing: ColumnSizing::Fixed(104),
            align: ColumnAlign::Left,
        },
        ColumnDef {
            label: "СОСТОЯНИЕ",
            sizing: ColumnSizing::Fixed(132),
            align: ColumnAlign::Left,
        },
        ColumnDef {
            label: "ОСТАТОК",
            sizing: ColumnSizing::Fixed(84),
            align: ColumnAlign::Right,
        },
        ColumnDef {
            label: "СБРОС",
            sizing: ColumnSizing::Fixed(120),
            align: ColumnAlign::Left,
        },
        ColumnDef {
            label: "ИЗМЕРЕНО",
            sizing: ColumnSizing::Fixed(140),
            align: ColumnAlign::Left,
        },
        ColumnDef {
            label: "ЧТО СКАЗАЛА ПЛОЩАДКА",
            sizing: ColumnSizing::GrowBasis(180),
            align: ColumnAlign::Left,
        },
    ]
}

/// The columns of the catalogue table.
fn model_columns() -> Vec<ColumnDef> {
    vec![
        ColumnDef {
            label: "МОДЕЛЬ",
            sizing: ColumnSizing::Flex,
            align: ColumnAlign::Left,
        },
        ColumnDef {
            label: "ПРОВАЙДЕР",
            sizing: ColumnSizing::Fixed(140),
            align: ColumnAlign::Left,
        },
        ColumnDef {
            label: "КОНТЕКСТ",
            sizing: ColumnSizing::Fixed(90),
            align: ColumnAlign::Right,
        },
        ColumnDef {
            label: "СОСТОЯНИЕ",
            sizing: ColumnSizing::Fixed(150),
            align: ColumnAlign::Left,
        },
        ColumnDef {
            label: "ПОСЛЕДНИЙ SYNC",
            sizing: ColumnSizing::Fixed(160),
            align: ColumnAlign::Left,
        },
        ColumnDef {
            label: "ИСТОЧНИК",
            sizing: ColumnSizing::Flex,
            align: ColumnAlign::Left,
        },
    ]
}

/// The tone of a quota state.
fn quota_tone(state: QuotaState) -> Tone {
    match state {
        QuotaState::Available => Tone::Ok,
        QuotaState::Exhausted => Tone::Bad,
        QuotaState::CreditsRequired => Tone::Warn,
        QuotaState::NeedsKey => Tone::Bad,
        QuotaState::Unknown => Tone::Neutral,
    }
}

/// The tone of a support state.
fn support_tone(support: Support) -> Tone {
    match support {
        Support::Listed => Tone::Ok,
        Support::Unsupported => Tone::Warn,
        Support::NeedsKey => Tone::Bad,
        Support::NotMeasured | Support::Unknown => Tone::Neutral,
    }
}

/// A small labelled chip that shows whether it is selected.
fn filter_chip(
    key: impl Into<SharedString>,
    label: impl Into<SharedString>,
    on: bool,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let key = key.into();
    let label = label.into();
    div()
        .id(theme::element_id(key))
        .flex()
        .items_center()
        .px(px(10.0))
        .py(px(5.0))
        .rounded(px(theme::RADIUS_SM))
        .border_1()
        .border_color(if on { theme::accent() } else { theme::border() })
        .bg(if on {
            theme::accent_faint()
        } else {
            theme::panel()
        })
        .text_size(px(12.0))
        .text_color(if on { theme::accent() } else { theme::muted() })
        .cursor(gpui::CursorStyle::PointingHand)
        .hover(|style| style.border_color(theme::muted()))
        .on_click(move |_event, window, cx| on_click(window, cx))
        .child(label)
}

impl Render for ModelsLimitsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let entity = cx.entity();

        let mut root = div()
            .flex()
            .flex_col()
            .gap_4()
            .px(px(theme::CONTENT_PADDING_X))
            .py(px(theme::CONTENT_PADDING_Y));

        // Header: what the screen is, when it was read, and the one action.
        let sync_enabled = !self.syncing && !self.in_flight;
        let sync = {
            let entity = entity.clone();
            move |_: &mut Window, cx: &mut App| {
                entity.update(cx, |view, cx| view.sync_now(cx));
            }
        };
        let sync_label = if self.syncing { "Sync…" } else { "Sync now" };
        root = root.child(
            div()
                .flex()
                .items_end()
                .justify_between()
                .gap_4()
                .child(widgets::page_header(
                    "Models & Limits",
                    "живой каталог площадок и измеренная квота — без вызовов провайдеров",
                ))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_3()
                        .child(
                            div()
                                .text_size(px(12.0))
                                .text_color(theme::muted())
                                .child(self.freshness()),
                        )
                        .child(widgets::compact_button(
                            "models-sync-now",
                            sync_label,
                            sync_enabled,
                            sync,
                        )),
                ),
        );

        if let Some(message) = self.error.clone() {
            let retry = {
                let entity = entity.clone();
                move |_: &mut Window, cx: &mut App| {
                    entity.update(cx, |view, cx| view.refresh(cx));
                }
            };
            root = root.child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(div().flex_1().child(widgets::error_banner(message)))
                    .child(widgets::compact_button(
                        "models-retry",
                        "Повторить",
                        !self.in_flight,
                        retry,
                    )),
            );
        }
        if let Some(note) = self.sync_note.clone() {
            root = root.child(widgets::notice_banner(note));
        }

        let quota_rows_now = self.visible_quota_rows();
        let summary = quota_summary(&quota_rows_now);
        let unmeasured = self.unmeasured_rows();
        let model_rows_now = self.visible_model_rows();
        let catalog_models: usize = self
            .catalog
            .as_ref()
            .map(|catalog| {
                catalog
                    .providers
                    .iter()
                    .map(|provider| provider.count)
                    .sum()
            })
            .unwrap_or(0);

        if self.loading && self.quota.is_none() && self.catalog.is_none() {
            root = root.child(widgets::empty_state("загрузка каталога и квот…"));
            return root;
        }

        // The paid pool has no endpoint until M3: say so, do not draw a zero.
        root = root.child(
            div()
                .flex()
                .gap_3()
                .flex_wrap()
                .child(widgets::stat_card("платный пул (M3)", "off"))
                .child(widgets::stat_card(
                    "моделей в каталоге",
                    catalog_models.to_string(),
                ))
                .child(widgets::stat_card(
                    "областей квот",
                    summary.total().to_string(),
                ))
                .child(widgets::stat_card(
                    "площадок без снимка",
                    unmeasured.len().to_string(),
                )),
        );

        // The states the plan names, in its own words.
        root = root.child(
            div()
                .flex()
                .gap_3()
                .flex_wrap()
                .child(widgets::stat_card(
                    "квот: доступно",
                    summary.available.to_string(),
                ))
                .child(widgets::stat_card(
                    "квот: исчерпано",
                    summary.exhausted.to_string(),
                ))
                .child(widgets::stat_card(
                    "квот: нужны кредиты",
                    summary.credits.to_string(),
                ))
                .child(widgets::stat_card(
                    "квот: нужен ключ",
                    summary.needs_key.to_string(),
                ))
                .child(widgets::stat_card(
                    "квот: неизвестно",
                    summary.unknown.to_string(),
                ))
                .child(widgets::stat_card(
                    "квот: устарело",
                    summary.stale.to_string(),
                )),
        );

        // Quota areas: one row per (provider, connection, window).
        let mut quota_section = div()
            .flex()
            .flex_col()
            .gap_2()
            .child(widgets::section_title("Квота площадок"))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .flex_wrap()
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(theme::muted())
                            .child("область:"),
                    )
                    .children(StaleFilter::ALL.iter().map(|option| {
                        let entity = entity.clone();
                        let option = *option;
                        let on = self.filters.stale == option;
                        filter_chip(
                            format!("models-quota-{}", option.label()),
                            option.label(),
                            on,
                            move |_: &mut Window, cx: &mut App| {
                                entity.update(cx, |view, cx| {
                                    view.filters.stale = option;
                                    cx.notify();
                                });
                            },
                        )
                        .into_any_element()
                    })),
            );

        let quota_columns = quota_columns();
        let mut quota_cells: Vec<AnyElement> = Vec::new();
        for row in &quota_rows_now {
            let label = if row.stale {
                format!("{} · устарело", row.state.label())
            } else {
                row.state.label().to_string()
            };
            let remaining = row
                .remaining
                .map(|value| format!("{value:.1}%"))
                .unwrap_or_else(|| "—".to_string());
            quota_cells.push(widgets::defined_row(
                &quota_columns,
                vec![
                    div()
                        .text_size(px(13.0))
                        .text_color(theme::text())
                        .truncate()
                        .child(row.provider.clone())
                        .into_any_element(),
                    div()
                        .text_size(px(12.0))
                        .text_color(theme::muted())
                        .truncate()
                        .child(row.window.clone())
                        .into_any_element(),
                    widgets::compact_badge(label, quota_tone(row.state)),
                    widgets::number(remaining).into_any_element(),
                    div()
                        .text_size(px(12.0))
                        .text_color(theme::muted())
                        .truncate()
                        .child(optional_text(row.resets_at.as_deref()))
                        .into_any_element(),
                    div()
                        .text_size(px(12.0))
                        .text_color(theme::muted())
                        .truncate()
                        .child(optional_text(row.measured_at.as_deref()))
                        .into_any_element(),
                    div()
                        .text_size(px(12.0))
                        .text_color(theme::muted())
                        .truncate()
                        .child(row.note.clone())
                        .into_any_element(),
                ],
                32.0,
            ));
        }
        let mut quota_panel = widgets::table_panel(vec![
            widgets::defined_header(&quota_columns).into_any_element(),
        ]);
        if quota_cells.is_empty() {
            let message = if self.quota.is_some() {
                "ни одна область квот не подходит под фильтр"
            } else {
                "квота ещё не измерена — нажмите «Sync now»"
            };
            quota_panel = quota_panel.child(widgets::empty_state(message).into_any_element());
        } else {
            quota_panel = quota_panel.children(quota_cells);
        }
        quota_section = quota_section.child(quota_panel);
        root = root.child(quota_section);

        // Providers the gateway cannot budget, with the reason.
        if !unmeasured.is_empty() {
            let mut list: Vec<AnyElement> = Vec::new();
            for row in &unmeasured {
                list.push(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .px(px(10.0))
                        .py(px(6.0))
                        .border_b_1()
                        .border_color(theme::border())
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .text_size(px(13.0))
                                        .text_color(theme::text())
                                        .child(row.provider.clone()),
                                )
                                .child(
                                    div()
                                        .text_size(px(12.0))
                                        .text_color(theme::muted())
                                        .truncate()
                                        .child(row.label.clone()),
                                ),
                        )
                        .child(widgets::compact_badge(row.reason.label(), Tone::Neutral))
                        .into_any_element(),
                );
            }
            root = root.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(widgets::section_title("Не измеряется"))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .w_full()
                            .bg(theme::panel())
                            .border_1()
                            .border_color(theme::border())
                            .rounded(px(theme::RADIUS))
                            .overflow_hidden()
                            .children(list),
                    )
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(theme::muted())
                            .child(
                                "отсутствие снимка — это не ноль: подписки вроде Codex не публикуют квоту, а площадка без ключа её не сообщает",
                            ),
                    ),
            );
        }

        // The catalogue itself.
        let mut model_section = div()
            .flex()
            .flex_col()
            .gap_2()
            .child(widgets::section_title("Каталог моделей"))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .flex_wrap()
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(theme::muted())
                            .child("поддержка:"),
                    )
                    .children(SupportFilter::ALL.iter().map(|option| {
                        let entity = entity.clone();
                        let option = *option;
                        let on = self.filters.support == option;
                        filter_chip(
                            format!("models-support-{}", option.label()),
                            option.label(),
                            on,
                            move |_: &mut Window, cx: &mut App| {
                                entity.update(cx, |view, cx| {
                                    view.filters.support = option;
                                    cx.notify();
                                });
                            },
                        )
                        .into_any_element()
                    })),
            )
            .child(
                div()
                    .text_size(px(12.0))
                    .text_color(theme::muted())
                    .child(
                        "фильтры «free/paid» и «класс задачи» показывают «неизвестно»: в ответе каталога нет цены и класса — клиент их не выдумывает",
                    ),
            );

        let model_columns = model_columns();
        let mut model_cells: Vec<AnyElement> = Vec::new();
        for row in &model_rows_now {
            let price_note = match row.price {
                PriceTier::Free => "free",
                PriceTier::Paid => "paid",
                PriceTier::Unknown => "—",
            };
            let model_label = if row.model.is_empty() {
                "—".to_string()
            } else {
                row.model.clone()
            };
            let context = row
                .context_length
                .map(|value| value.to_string())
                .unwrap_or_else(|| "—".to_string());
            model_cells.push(widgets::defined_row(
                &model_columns,
                vec![
                    div()
                        .text_size(px(13.0))
                        .text_color(theme::text())
                        .truncate()
                        .child(model_label)
                        .into_any_element(),
                    div()
                        .text_size(px(12.0))
                        .text_color(theme::muted())
                        .truncate()
                        .child(row.provider.clone())
                        .into_any_element(),
                    widgets::number(context).into_any_element(),
                    widgets::compact_badge(row.support.label(), support_tone(row.support)),
                    div()
                        .text_size(px(12.0))
                        .text_color(theme::muted())
                        .truncate()
                        .child(if row.catalog_stale {
                            format!("устарело · {}", optional_text(row.fetched_at.as_deref()))
                        } else {
                            optional_text(row.fetched_at.as_deref()).to_string()
                        })
                        .into_any_element(),
                    div()
                        .text_size(px(12.0))
                        .text_color(theme::muted())
                        .truncate()
                        .child(format!(
                            "{} · цена {price_note}",
                            row.catalog_source
                                .as_deref()
                                .unwrap_or("источник неизвестен")
                        ))
                        .into_any_element(),
                ],
                32.0,
            ));
        }
        let mut model_panel = widgets::table_panel(vec![
            widgets::defined_header(&model_columns).into_any_element(),
        ]);
        if model_cells.is_empty() {
            let message = if self.catalog.is_some() {
                "ни одна модель не подходит под фильтр"
            } else {
                "каталог пуст: площадки ещё не публиковали модели"
            };
            model_panel = model_panel.child(widgets::empty_state(message).into_any_element());
        } else {
            model_panel = model_panel.children(model_cells);
        }
        model_section = model_section.child(model_panel);
        root = root.child(model_section);

        // Prune: no endpoint exists, and the registry is edited offline only.
        root = root.child(
            div()
                .flex()
                .items_center()
                .gap_3()
                .child(widgets::compact_button(
                    "models-prune",
                    "Prune (dry-run)",
                    false,
                    |_: &mut Window, _cx: &mut App| {},
                ))
                .child(
                    div()
                        .text_size(px(12.0))
                        .text_color(theme::muted())
                        .child(
                            "недоступно: admin-API предпросмотра исключений нет — registry.json правится только офлайн-скриптом по ревью-diff",
                        ),
                ),
        );

        root
    }
}

/// Show a stored timestamp, or a dash when the gateway sent none.
fn optional_text(value: Option<&str>) -> String {
    match value {
        Some(text) if !text.trim().is_empty() => text.to_string(),
        _ => "—".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A quota answer shaped exactly like \`GET /api/providers/quota\`.
    fn quota(payload: &str) -> QuotaResponse {
        serde_json::from_str(payload).expect("quota payload")
    }

    /// A catalogue answer shaped exactly like \`GET /api/providers/catalog\`.
    fn catalog(payload: &str) -> CatalogResponse {
        serde_json::from_str(payload).expect("catalog payload")
    }

    /// A provider list shaped exactly like \`GET /api/providers\`.
    fn providers(payload: &str) -> ProviderCatalog {
        serde_json::from_str(payload).expect("providers payload")
    }

    /// A connections answer shaped exactly like \`GET /api/connections\`.
    fn connections(payload: &str) -> ConnectionsResponse {
        serde_json::from_str(payload).expect("connections payload")
    }

    #[test]
    fn two_windows_of_one_provider_stay_two_areas() {
        // A spent daily window says nothing about the monthly one: the two
        // readings must never be merged into a single number.
        let answer = quota(
            r#"{"providers":[
                {"provider":"groq","connection_id":"c1","window":"rate_limit",
                 "state":"available","remaining_percentage":77.5,"exhausted":false,
                 "resets_at":"2026-12-11T06:00:00Z","detail":null,
                 "measured_at":"2026-12-11 05:00:00","stale":false},
                {"provider":"groq","connection_id":"c1","window":"daily",
                 "state":"exhausted","remaining_percentage":null,"exhausted":true,
                 "resets_at":null,"detail":null,
                 "measured_at":"2026-12-11 05:00:00","stale":false}
            ]}"#,
        );
        let rows = quota_rows(&answer);
        assert_eq!(rows.len(), 2, "every window is its own area");
        assert_eq!(rows[0].window, "daily");
        assert_eq!(rows[0].state, QuotaState::Exhausted);
        assert_eq!(rows[1].window, "rate_limit");
        assert_eq!(rows[1].remaining, Some(77.5));
        // The unknown remainder of the exhausted area is not the other
        // area's percentage, and not zero.
        assert_eq!(rows[0].remaining, None);
    }

    #[test]
    fn an_unreported_remaining_is_unknown_not_zero() {
        let answer = quota(
            r#"{"providers":[
                {"provider":"x","connection_id":"c1","window":"unknown",
                 "state":"unknown","remaining_percentage":null,"exhausted":false,
                 "resets_at":null,"detail":null,"measured_at":null,"stale":false}
            ]}"#,
        );
        let rows = quota_rows(&answer);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].state, QuotaState::Unknown);
        assert_eq!(rows[0].remaining, None, "unknown must not become 0");
        assert_eq!(rows[0].state.label(), "неизвестно");
    }

    #[test]
    fn an_exhausted_reading_without_a_percentage_is_still_exhausted() {
        let answer = quota(
            r#"{"providers":[
                {"provider":"x","connection_id":"c1","window":"credits",
                 "state":"exhausted","remaining_percentage":null,"exhausted":true,
                 "resets_at":null,"detail":null,"measured_at":null,"stale":false}
            ]}"#,
        );
        let rows = quota_rows(&answer);
        assert_eq!(rows[0].state, QuotaState::Exhausted);
        assert_eq!(rows[0].remaining, None);
        assert_eq!(rows[0].state.label(), "исчерпано");
    }

    #[test]
    fn the_stale_flag_comes_from_the_gateway_and_filters_areas() {
        let answer = quota(
            r#"{"providers":[
                {"provider":"old","connection_id":"c1","window":"credits",
                 "state":"available","remaining_percentage":10.0,"exhausted":false,
                 "resets_at":null,"detail":null,"measured_at":"2026-01-01 00:00:00","stale":true},
                {"provider":"new","connection_id":"c1","window":"credits",
                 "state":"available","remaining_percentage":20.0,"exhausted":false,
                 "resets_at":null,"detail":null,"measured_at":"2026-12-11 05:00:00","stale":false}
            ]}"#,
        );
        let rows = quota_rows(&answer);
        assert!(rows.iter().any(|row| row.provider == "old" && row.stale));
        assert!(rows.iter().any(|row| row.provider == "new" && !row.stale));

        // The client never re-derives staleness from the timestamp: only the
        // gateway's flag decides, and the filter reads that flag.
        let stale: Vec<&QuotaRow> = rows
            .iter()
            .filter(|row| StaleFilter::Stale.accepts(row.stale))
            .collect();
        assert_eq!(stale.len(), 1);
        assert_eq!(stale[0].provider, "old");
        let fresh: Vec<&QuotaRow> = rows
            .iter()
            .filter(|row| StaleFilter::Fresh.accepts(row.stale))
            .collect();
        assert_eq!(fresh.len(), 1);
        assert_eq!(fresh[0].provider, "new");
    }

    #[test]
    fn the_catalogue_lists_the_models_the_platform_published() {
        let answer = catalog(
            r#"{"providers":[
                {"provider":"groq","count":2,"fetched_at":"2026-12-11 04:00:00",
                 "models":[
                    {"id":"qwen-3.8","context_length":131072,"connection_id":"c1"},
                    {"id":"llama-3.3-70b","context_length":null,"connection_id":"c1"}
                 ]}
            ]}"#,
        );
        let matrix = vec![MatrixEntry {
            id: "groq".to_string(),
            name: "Groq".to_string(),
            format: "openai".to_string(),
            models: 2,
            served: true,
            reason: "served".to_string(),
            last_probe: None,
        }];
        let rows = model_rows(&answer, &matrix);
        assert_eq!(rows.len(), 2);
        // Deterministic order, and the provider's sync time on every row.
        assert_eq!(rows[0].model, "llama-3.3-70b");
        assert_eq!(rows[0].context_length, None);
        assert_eq!(rows[1].model, "qwen-3.8");
        assert_eq!(rows[1].context_length, Some(131072));
        assert!(rows.iter().all(|row| row.support == Support::Listed));
        assert_eq!(rows[0].fetched_at.as_deref(), Some("2026-12-11 04:00:00"));
    }

    #[test]
    fn a_provider_measured_as_not_a_chat_api_is_visible_and_filtered() {
        // No catalogue, and the matrix says the platform is not a chat API:
        // the operator must see it and be able to filter it out of routing.
        let answer = catalog(r#"{"providers":[]}"#);
        let matrix = vec![MatrixEntry {
            id: "images".to_string(),
            name: "Images".to_string(),
            format: "openai".to_string(),
            models: 3,
            served: false,
            reason: "not_a_chat_api".to_string(),
            last_probe: None,
        }];
        let rows = model_rows(&answer, &matrix);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].provider, "images");
        assert_eq!(rows[0].model, "", "no catalogue row to name");
        assert_eq!(rows[0].support, Support::Unsupported);

        let unsupported: Vec<&ModelRow> = rows
            .iter()
            .filter(|row| SupportFilter::Unsupported.accepts(row.support))
            .collect();
        assert_eq!(unsupported.len(), 1);

        let listed: Vec<&ModelRow> = rows
            .iter()
            .filter(|row| SupportFilter::Listed.accepts(row.support))
            .collect();
        assert!(listed.is_empty(), "it is not in the live catalogue");
    }

    #[test]
    fn a_provider_without_any_measurement_is_not_called_supported() {
        let matrix = vec![MatrixEntry {
            id: "mystery".to_string(),
            name: "Mystery".to_string(),
            format: String::new(),
            models: 0,
            served: false,
            reason: String::new(),
            last_probe: None,
        }];
        let rows = model_rows(&catalog(r#"{"providers":[]}"#), &matrix);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].support, Support::Unknown);
        assert_ne!(rows[0].support, Support::Listed);
    }

    #[test]
    fn a_provider_that_needs_a_key_is_reported_as_such() {
        let matrix = vec![MatrixEntry {
            id: "oneminai".to_string(),
            name: "OneMinAI".to_string(),
            format: "openai".to_string(),
            models: 0,
            served: false,
            reason: "needs_key".to_string(),
            last_probe: None,
        }];
        let rows = model_rows(&catalog(r#"{"providers":[]}"#), &matrix);
        assert_eq!(rows[0].support, Support::NeedsKey);
        assert_eq!(rows[0].support.label(), "нужен ключ");
    }

    #[test]
    fn a_listed_provider_with_a_spent_balance_stays_listed() {
        // The catalogue is a measurement of what the platform serves; a spent
        // balance is a quota state, not a support state.
        let answer = catalog(
            r#"{"providers":[
                {"provider":"agentrouter","count":1,"fetched_at":"2026-12-11 04:00:00",
                 "models":[{"id":"gpt-5.6-sol","context_length":870000,"connection_id":"c1"}]}
            ]}"#,
        );
        let matrix = vec![MatrixEntry {
            id: "agentrouter".to_string(),
            name: "AgentRouter".to_string(),
            format: "openai-responses".to_string(),
            models: 3,
            served: false,
            reason: "credits_required".to_string(),
            last_probe: None,
        }];
        let rows = model_rows(&answer, &matrix);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].support, Support::Listed);
    }

    #[test]
    fn price_and_task_class_are_never_guessed() {
        // The catalogue contract carries neither a price nor a task class:
        // the row must say "unknown" instead of inventing "free".
        let answer = catalog(
            r#"{"providers":[
                {"provider":"groq","count":1,"fetched_at":null,
                 "models":[{"id":"llama","context_length":null,"connection_id":"c1"}]}
            ]}"#,
        );
        let rows = model_rows(&answer, &[]);
        assert_eq!(rows[0].price, PriceTier::Unknown);
        assert_ne!(rows[0].price, PriceTier::Free);
    }

    #[test]
    fn an_oauth_subscription_without_a_snapshot_is_unknown_not_full() {
        // Codex keeps its readings in memory and does not publish them: the
        // screen must not claim 100% and must not measure it live.
        let conns = connections(
            r#"{"connections":[
                {"id":"cx1","provider":"codex","name":"ChatGPT Plus","auth_type":"oauth",
                 "is_active":true,"priority":0,"expires_at":null,"test_status":null,
                 "last_error":null,"has_credential":true,"servable":true}
            ]}"#,
        );
        let provs = providers(r#"{"providers":[],"matrix":[]}"#);
        let rows = unmeasured(&conns, &provs, &quota(r#"{"providers":[]}"#));
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].provider, "codex");
        assert_eq!(rows[0].reason, UnmeasuredReason::Subscription);
        assert_eq!(rows[0].reason.label(), "подписка: квота не публикуется");
    }

    #[test]
    fn an_inactive_or_measured_connection_is_not_listed_as_unmeasured() {
        let conns = connections(
            r#"{"connections":[
                {"id":"off","provider":"groq","name":"old","auth_type":"apikey",
                 "is_active":false,"priority":0,"expires_at":null,"test_status":null,
                 "last_error":null,"has_credential":true,"servable":true},
                {"id":"on","provider":"groq","name":"live","auth_type":"apikey",
                 "is_active":true,"priority":0,"expires_at":null,"test_status":null,
                 "last_error":null,"has_credential":true,"servable":true}
            ]}"#,
        );
        let provs = providers(r#"{"providers":[],"matrix":[]}"#);
        let measured = quota(
            r#"{"providers":[
                {"provider":"groq","connection_id":"on","window":"rate_limit",
                 "state":"available","remaining_percentage":50.0,"exhausted":false,
                 "resets_at":null,"detail":null,"measured_at":null,"stale":false}
            ]}"#,
        );
        let rows = unmeasured(&conns, &provs, &measured);
        assert!(
            rows.is_empty(),
            "the active connection is measured and the inactive one is not asked"
        );
    }

    #[test]
    fn a_connection_without_a_credential_asks_for_a_key() {
        let conns = connections(
            r#"{"connections":[
                {"id":"c9","provider":"oneminai","name":"pending","auth_type":"apikey",
                 "is_active":true,"priority":0,"expires_at":null,"test_status":null,
                 "last_error":null,"has_credential":false,"servable":false}
            ]}"#,
        );
        let provs = providers(
            r#"{"providers":[
                {"id":"oneminai","name":"OneMinAI","auth_type":"apikey","format":"openai",
                 "needs_key":true,"base_url":"https://example.test/v1"}
            ],"matrix":[]}"#,
        );
        let rows = unmeasured(&conns, &provs, &quota(r#"{"providers":[]}"#));
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].reason, UnmeasuredReason::NeedsKey);
    }

    #[test]
    fn the_summary_counts_areas_and_never_adds_percentages() {
        let answer = quota(
            r#"{"providers":[
                {"provider":"a","connection_id":"c1","window":"credits",
                 "state":"available","remaining_percentage":90.0,"exhausted":false,
                 "resets_at":null,"detail":null,"measured_at":null,"stale":false},
                {"provider":"b","connection_id":"c1","window":"credits",
                 "state":"unknown","remaining_percentage":null,"exhausted":false,
                 "resets_at":null,"detail":null,"measured_at":null,"stale":true},
                {"provider":"c","connection_id":"c1","window":"rate_limit",
                 "state":"exhausted","remaining_percentage":null,"exhausted":true,
                 "resets_at":null,"detail":null,"measured_at":null,"stale":false}
            ]}"#,
        );
        let rows = quota_rows(&answer);
        let summary = quota_summary(&rows);
        assert_eq!(summary.available, 1);
        assert_eq!(summary.exhausted, 1);
        assert_eq!(summary.unknown, 1, "unknown is its own bucket");
        assert_eq!(summary.stale, 1);
        assert_eq!(summary.total(), rows.len());
        // No field of the summary is a percentage sum.
        assert_eq!(summary.credits, 0);
        assert_eq!(summary.needs_key, 0);
    }

    #[test]
    fn the_platform_answer_is_flattened_to_one_short_line() {
        let wrapped = r#"{"state":"exhausted","detail":"{\"error\":{\"message\":\"Free usage limit reached\\nsubscribe\"}}"}"#;
        let note = platform_note(Some(wrapped));
        assert_eq!(note, "Free usage limit reached subscribe");
        assert!(!note.contains('\n'));

        let long = format!("\"{}\"", "word ".repeat(40));
        let note = platform_note(Some(&long));
        assert!(note.chars().count() <= 111);
        assert!(note.ends_with('…'));

        assert_eq!(platform_note(None), "");
    }

    #[test]
    fn the_rows_are_ordered_deterministically() {
        let answer = quota(
            r#"{"providers":[
                {"provider":"z","connection_id":"c2","window":"daily","state":"unknown",
                 "remaining_percentage":null,"exhausted":false,"resets_at":null,
                 "detail":null,"measured_at":null,"stale":false},
                {"provider":"a","connection_id":"c1","window":"credits","state":"available",
                 "remaining_percentage":1.0,"exhausted":false,"resets_at":null,
                 "detail":null,"measured_at":null,"stale":false},
                {"provider":"z","connection_id":"c1","window":"credits","state":"available",
                 "remaining_percentage":2.0,"exhausted":false,"resets_at":null,
                 "detail":null,"measured_at":null,"stale":false}
            ]}"#,
        );
        let rows = quota_rows(&answer);
        let keys: Vec<(String, String, String)> = rows
            .into_iter()
            .map(|row| (row.provider, row.connection_id, row.window))
            .collect();
        let mut sorted = keys.clone();
        sorted.sort();
        assert_eq!(
            keys, sorted,
            "the table order must not depend on input order"
        );
    }

    #[test]
    fn the_quota_vocabulary_is_the_one_the_plan_names() {
        // The screen, the summary cards and the tests all speak one
        // vocabulary: доступно / исчерпано / нужны кредиты / нужен ключ /
        // неизвестно. An unrecognised word from a platform stays unknown.
        let cases = [
            ("available", false, QuotaState::Available, "доступно"),
            ("exhausted", true, QuotaState::Exhausted, "исчерпано"),
            (
                "credits_required",
                false,
                QuotaState::CreditsRequired,
                "нужны кредиты",
            ),
            ("needs_key", false, QuotaState::NeedsKey, "нужен ключ"),
            ("unknown", false, QuotaState::Unknown, "неизвестно"),
            ("something_new", false, QuotaState::Unknown, "неизвестно"),
        ];
        for (field, exhausted, state, label) in cases {
            assert_eq!(QuotaState::from_field(field, exhausted), state, "{field}");
            assert_eq!(state.label(), label, "{field}");
        }
        // An empty state with the exhausted flag is still a spent area.
        assert_eq!(QuotaState::from_field("", true), QuotaState::Exhausted);
    }

    #[test]
    fn a_reading_without_a_window_is_not_given_a_made_up_one() {
        let answer = quota(
            r#"{"providers":[
                {"provider":"x","connection_id":"c1","window":"",
                 "state":"unknown","remaining_percentage":null,"exhausted":false,
                 "resets_at":null,"detail":null,"measured_at":null,"stale":false}
            ]}"#,
        );
        let rows = quota_rows(&answer);
        assert_eq!(rows[0].window, "unknown");
    }
}
