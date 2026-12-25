//! Stored model catalogues, exact account quotas and separate provider measurements.
//! Refresh reads the gateway only; the explicit sync action uses its existing coordinator.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gpui::prelude::*;
use gpui::{
    AnyElement, App, ClipboardItem, Context, Entity, FocusHandle, IntoElement, Pixels, Render,
    SharedString, UniformListScrollHandle, Window, div, point, px, rems, uniform_list,
};

use crate::api::{
    self, AccountQuota, AccountQuotas, ApiError, CatalogModel, CatalogProvider, CatalogResponse,
    Connection, ConnectionsResponse, MatrixEntry, ProviderCatalog, QuotaReading, QuotaResponse,
};
use crate::theme;
use crate::widgets::{self, ColumnAlign, ColumnDef, ColumnSizing, TextInput};

/// Shell navigation to one exact provider connection.
pub type ConnectionNavigate = Arc<dyn Fn(&str, &str, &mut App) + Send + Sync>;

/// Test-only probes for the row-virtualisation regression (D03).
///
/// Thread-local so that unit tests running in parallel cannot mix one test's
/// counts into another's. Compiled only under `cfg(test)`.
#[cfg(test)]
mod probe {
    use std::cell::Cell;

    thread_local! {
        static DATA_BUILDS: Cell<usize> = const { Cell::new(0) };
        static FRAME_ROWS_BUILT: Cell<usize> = const { Cell::new(0) };
        static LAST_ROW: Cell<usize> = const { Cell::new(0) };
        static RENDER_CALLS: Cell<usize> = const { Cell::new(0) };
    }

    pub(super) fn reset() {
        DATA_BUILDS.with(|cell| cell.set(0));
        FRAME_ROWS_BUILT.with(|cell| cell.set(0));
        LAST_ROW.with(|cell| cell.set(0));
        RENDER_CALLS.with(|cell| cell.set(0));
    }

    pub(super) fn note_data_build() {
        DATA_BUILDS.with(|cell| cell.set(cell.get() + 1));
    }

    pub(super) fn note_frame_row_built(index: usize) {
        LAST_ROW.with(|cell| cell.set(cell.get().max(index)));
        FRAME_ROWS_BUILT.with(|cell| cell.set(cell.get() + 1));
    }

    pub(super) fn note_render() {
        RENDER_CALLS.with(|cell| cell.set(cell.get() + 1));
    }

    pub(super) fn data_builds() -> usize {
        DATA_BUILDS.with(Cell::get)
    }

    pub(super) fn frame_rows_built() -> usize {
        FRAME_ROWS_BUILT.with(Cell::get)
    }

    pub(super) fn last_row() -> usize {
        LAST_ROW.with(Cell::get)
    }

    pub(super) fn render_calls() -> usize {
        RENDER_CALLS.with(Cell::get)
    }
}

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
            _ if exhausted => Self::Exhausted,
            "available" => Self::Available,
            "exhausted" => Self::Exhausted,
            "credits_required" => Self::CreditsRequired,
            "needs_key" => Self::NeedsKey,
            "unknown" => Self::Unknown,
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

/// Per-model catalogue freshness, kept separate from provider support.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Freshness {
    /// The gateway observed the model recently.
    Fresh,
    /// The gateway marked the model stale.
    Stale,
    /// The gateway had no freshness observation for the model.
    Unknown,
}

impl Freshness {
    /// The label the screen shows.
    pub fn label(self) -> &'static str {
        match self {
            Self::Fresh => "запись свежая",
            Self::Stale => "запись устарела",
            Self::Unknown => "свежесть неизвестна",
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
    connection_id: String,
    /// Context window, when the platform published one.
    pub context_length: Option<i64>,
    /// When this model was recorded: per-model `as_of`, falling back to the
    /// provider's `fetched_at`.
    pub catalog_at: Option<String>,
    /// Per-model freshness — never conflated with provider support.
    pub freshness: Freshness,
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
            Self::Subscription => "нет замера провайдера",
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
#[cfg(test)]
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

#[cfg(test)]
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
        note: platform_note(reading.detail.as_deref()),
    }
}

/// The providers that hold an active connection but have no quota reading.
pub fn unmeasured(
    connections: &ConnectionsResponse,
    providers: &ProviderCatalog,
    quota: &QuotaResponse,
) -> Vec<Unmeasured> {
    let measured: HashSet<(&str, &str)> = quota
        .providers
        .iter()
        .filter(|reading| !reading.connection_id.is_empty())
        .map(|reading| (reading.provider.as_str(), reading.connection_id.as_str()))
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
        if !connection.is_active
            || measured.contains(&(connection.provider.as_str(), connection.id.as_str()))
        {
            continue;
        }
        let reason =
            if !connection.has_credential && needs_key.contains(connection.provider.as_str()) {
                UnmeasuredReason::NeedsKey
            } else if connection.auth_type.eq_ignore_ascii_case("oauth") {
                // This is only the provider feed; exact account quotas are separate.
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
    #[cfg(test)]
    probe::note_data_build();
    let mut rows: Vec<ModelRow> = Vec::new();
    let mut listed: HashSet<&str> = HashSet::new();

    for provider in &catalog.providers {
        listed.insert(provider.provider.as_str());
        let measured = matrix
            .iter()
            .find(|entry| entry.id == provider.provider)
            .map(|entry| support_from_reason(&entry.reason))
            .unwrap_or(Support::Unknown);
        // A missing key blocks access even if a previous catalogue survives.
        // Exhausted credit is a quota condition, independent of support.
        let support = match measured {
            Support::Unsupported | Support::NeedsKey => measured,
            _ => Support::Listed,
        };
        for model in &provider.models {
            rows.push(model_row(provider, model, support));
        }
        if provider.models.is_empty() {
            rows.push(ModelRow {
                provider: provider.provider.clone(),
                model: String::new(),
                connection_id: String::new(),
                context_length: None,
                catalog_at: provider.fetched_at.clone(),
                freshness: Freshness::Unknown,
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
            connection_id: String::new(),
            context_length: None,
            catalog_at: None,
            freshness: Freshness::Unknown,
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
        connection_id: model.connection_id.clone(),
        context_length: model.context_length,
        catalog_at: model_catalog_at(provider, model),
        freshness: model_freshness(model),
        support,
        // The answer carries no price: it is never guessed from the id.
        price: PriceTier::Unknown,
    }
}

/// Per-model time wins; empty or missing `as_of` falls back to the provider's
/// `fetched_at`.
fn model_catalog_at(provider: &CatalogProvider, model: &CatalogModel) -> Option<String> {
    if let Some(as_of) = model
        .as_of
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return Some(as_of.to_string());
    }
    provider
        .fetched_at
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

/// The gateway's freshness/stale flags decide; the client never re-derives it
/// from the timestamp, and a stale model keeps its provider support.
fn model_freshness(model: &CatalogModel) -> Freshness {
    let stale = model.stale == Some(true)
        || model.freshness.eq_ignore_ascii_case("stale")
        || model
            .stale_at
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty());
    if stale {
        Freshness::Stale
    } else if model.freshness.eq_ignore_ascii_case("fresh") {
        Freshness::Fresh
    } else {
        Freshness::Unknown
    }
}

/// Count the quota areas by state.
///
/// Counting rows is not summing limits: the result says how many areas are in
/// each state, never a combined percentage.
#[cfg(test)]
pub fn quota_summary<'a>(rows: impl IntoIterator<Item = &'a QuotaRow>) -> QuotaSummary {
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

const ROW_HEIGHT: f32 = 32.0;

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
enum Tab {
    #[default]
    Models,
    Limits,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
enum LimitScope {
    #[default]
    Accounts,
    Linked,
    Shared,
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum LimitKey {
    Account(String, String),
    Quota {
        provider: String,
        connection_id: String,
        window: String,
    },
    Missing {
        provider: String,
        connection_id: String,
    },
}

#[derive(Clone, PartialEq, Eq, Debug)]
enum RowKey {
    Model(String, String),
    Limit(LimitKey),
}

#[derive(Clone, Copy, Debug)]
enum Source {
    Catalog,
    Matrix,
    Accounts,
    Quota,
    Connections,
}

impl Source {
    fn name(self) -> &'static str {
        match self {
            Self::Catalog => "Каталог моделей",
            Self::Matrix => "Матрица поддержки",
            Self::Accounts => "Лимиты аккаунтов",
            Self::Quota => "Замеры провайдеров",
            Self::Connections => "Подключения",
        }
    }
}

#[derive(Default)]
struct ReadStatus {
    received_at: Option<u64>,
    error: Option<String>,
}

fn accept<T>(
    answer: Option<Result<T, ApiError>>,
    data: &mut Option<T>,
    status: &mut ReadStatus,
    now: u64,
) -> Option<ApiError> {
    match answer? {
        Ok(value) => {
            *data = Some(value);
            status.received_at = Some(now);
            status.error = None;
            None
        }
        Err(error) => {
            status.error = Some(if error.status != 0 {
                format!("HTTP {}", error.status)
            } else if error.message == CONNECTIONS_UNAVAILABLE {
                CONNECTIONS_UNAVAILABLE.into()
            } else {
                "Не удалось прочитать ответ шлюза".into()
            });
            // Never send a response body to a banner or the app's logging path.
            theme::is_auth_error(&error).then_some(error)
        }
    }
}

const CONNECTIONS_UNAVAILABLE: &str = "Хранилище подключений недоступно";

fn connections_unavailable() -> ApiError {
    ApiError {
        status: 0,
        message: CONNECTIONS_UNAVAILABLE.into(),
    }
}

/// The view. Indexes and labels are rebuilt on snapshots/filters, never on scroll.
pub struct ModelsLimitsView {
    catalog: Option<CatalogResponse>,
    quota: Option<QuotaResponse>,
    accounts: Option<AccountQuotas>,
    providers: Option<ProviderCatalog>,
    connections: Option<ConnectionsResponse>,
    status: [ReadStatus; 5],
    filters: Filters,
    tab: Tab,
    scope: LimitScope,
    provider: String,
    provider_input: Entity<TextInput>,
    model_search: Entity<TextInput>,
    limit_search: Entity<TextInput>,
    queries: [String; 2],
    model_scroll: UniformListScrollHandle,
    limits_scroll: UniformListScrollHandle,
    account_scroll: UniformListScrollHandle,
    shared_scroll: UniformListScrollHandle,
    row_height: f32,
    list_focus: [FocusHandle; 4],
    detail_focus: [FocusHandle; 4],
    cursor: [Option<RowKey>; 4],
    selected: [Option<RowKey>; 4],
    copied: bool,
    models: Vec<ModelRow>,
    model_indices: Vec<usize>,
    catalog_models: usize,
    quotas: Vec<QuotaRow>,
    quota_indices: Vec<usize>,
    shared_indices: Vec<usize>,
    account_indices: Vec<usize>,
    account_count: usize,
    connection_names: HashMap<String, HashMap<String, String>>,
    missing: Vec<Unmeasured>,
    missing_indices: Vec<usize>,
    in_flight: bool,
    navigate_connection: Option<ConnectionNavigate>,
    syncing: bool,
    sync_note: Option<(bool, &'static str)>,
    visible: bool,
    ticker: Option<gpui::Task<()>>,
}

#[derive(Default)]
struct Snapshot {
    catalog: Option<Result<CatalogResponse, ApiError>>,
    quota: Option<Result<QuotaResponse, ApiError>>,
    accounts: Option<Result<AccountQuotas, ApiError>>,
    providers: Option<Result<ProviderCatalog, ApiError>>,
    connections: Option<Result<ConnectionsResponse, ApiError>>,
}

impl ModelsLimitsView {
    /// Nothing is requested until the screen becomes visible.
    pub fn new(cx: &mut Context<Self>) -> Self {
        let search = |cx: &mut Context<Self>, i, placeholder: &'static str| {
            let view = cx.weak_entity();
            let submit_view = view.clone();
            cx.new(|cx| {
                let mut input = TextInput::new(cx, "");
                input.set_placeholder(placeholder);
                input.set_on_change(move |text, cx| {
                    view.update(cx, |view, cx| {
                        view.queries[i] = text.trim().to_lowercase();
                        view.reset_filter(if i == 0 { Tab::Models } else { Tab::Limits });
                        cx.notify();
                    })
                    .ok();
                });
                input.set_on_submit(move |_, window, cx| {
                    submit_view
                        .update(cx, |view, _| {
                            view.list_focus[view.slot()].focus(window);
                        })
                        .ok();
                });
                input
            })
        };
        Self {
            catalog: None,
            quota: None,
            accounts: None,
            providers: None,
            connections: None,
            status: Default::default(),
            filters: Filters::default(),
            tab: Tab::default(),
            scope: LimitScope::default(),
            provider: String::new(),
            provider_input: {
                let view = cx.weak_entity();
                cx.new(|cx| {
                    let mut input = TextInput::new(cx, "");
                    input.set_placeholder("Все провайдеры");
                    input.set_on_change(move |text, cx| {
                        view.update(cx, |view, cx| {
                            view.provider = text.trim().to_lowercase();
                            view.reset_filter(Tab::Models);
                            view.reset_filter(Tab::Limits);
                            cx.notify();
                        })
                        .ok();
                    });
                    input
                })
            },
            model_search: search(cx, 0, "Найти модель по ID"),
            limit_search: search(cx, 1, "Найти аккаунт, ID или окно"),
            queries: Default::default(),
            model_scroll: UniformListScrollHandle::new(),
            limits_scroll: UniformListScrollHandle::new(),
            account_scroll: UniformListScrollHandle::new(),
            shared_scroll: UniformListScrollHandle::new(),
            row_height: ROW_HEIGHT,
            list_focus: std::array::from_fn(|_| cx.focus_handle()),
            detail_focus: std::array::from_fn(|_| cx.focus_handle()),
            cursor: Default::default(),
            selected: Default::default(),
            copied: false,
            models: Vec::new(),
            model_indices: Vec::new(),
            catalog_models: 0,
            quotas: Vec::new(),
            quota_indices: Vec::new(),
            shared_indices: Vec::new(),
            account_indices: Vec::new(),
            account_count: 0,
            connection_names: HashMap::new(),
            missing: Vec::new(),
            missing_indices: Vec::new(),
            in_flight: false,
            navigate_connection: None,
            syncing: false,
            sync_note: None,
            visible: false,
            ticker: None,
        }
    }

    /// Called by the shell to open one exact connection in Providers.
    pub fn set_connection_navigation(&mut self, navigate: ConnectionNavigate) {
        self.navigate_connection = Some(navigate);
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

    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.read_sources(None, cx);
    }

    fn read_sources(&mut self, only: Option<Source>, cx: &mut Context<Self>) {
        if self.in_flight || self.syncing {
            return;
        }
        let Some(client) = api::session_client(cx) else {
            return;
        };
        self.in_flight = true;
        cx.notify();
        api::spawn_request(
            cx,
            move || {
                let requested =
                    |source: Source| only.is_none_or(|only| only as usize == source as usize);
                Ok(Snapshot {
                    catalog: requested(Source::Catalog)
                        .then(|| client.get_json("/api/providers/catalog")),
                    providers: requested(Source::Matrix).then(|| client.get_json("/api/providers")),
                    accounts: requested(Source::Accounts)
                        .then(|| client.get_json("/api/accounts/quota")),
                    quota: requested(Source::Quota)
                        .then(|| client.get_json("/api/providers/quota")),
                    connections: requested(Source::Connections)
                        .then(|| client.get_json("/api/connections")),
                })
            },
            |result, view: &mut Self, cx| {
                if let Ok(snapshot) = result {
                    view.apply(snapshot, cx);
                } else {
                    view.in_flight = false;
                    cx.notify();
                }
            },
        );
    }

    fn apply(&mut self, mut snapshot: Snapshot, cx: &mut Context<Self>) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        if let Some(Ok(value)) = &snapshot.accounts
            && value.connection_error.is_some()
        {
            snapshot.accounts = Some(Err(connections_unavailable()));
        }
        if let Some(Ok(value)) = &snapshot.connections
            && value.connection_error.is_some()
        {
            snapshot.connections = Some(Err(connections_unavailable()));
        }
        let ok = |source: Source| match source {
            Source::Catalog => snapshot.catalog.as_ref().is_some_and(Result::is_ok),
            Source::Matrix => snapshot.providers.as_ref().is_some_and(Result::is_ok),
            Source::Accounts => snapshot.accounts.as_ref().is_some_and(Result::is_ok),
            Source::Quota => snapshot.quota.as_ref().is_some_and(Result::is_ok),
            Source::Connections => snapshot.connections.as_ref().is_some_and(Result::is_ok),
        };
        let models_changed = ok(Source::Catalog) || ok(Source::Matrix);
        let limits_changed = ok(Source::Accounts)
            || ok(Source::Quota)
            || ok(Source::Connections)
            || ok(Source::Matrix);
        let quotas_changed = ok(Source::Quota);
        let anchors = self.anchors();
        for error in [
            accept(
                snapshot.catalog,
                &mut self.catalog,
                &mut self.status[Source::Catalog as usize],
                now,
            ),
            accept(
                snapshot.providers,
                &mut self.providers,
                &mut self.status[Source::Matrix as usize],
                now,
            ),
            accept(
                snapshot.accounts,
                &mut self.accounts,
                &mut self.status[Source::Accounts as usize],
                now,
            ),
            accept(
                snapshot.quota,
                &mut self.quota,
                &mut self.status[Source::Quota as usize],
                now,
            ),
            accept(
                snapshot.connections,
                &mut self.connections,
                &mut self.status[Source::Connections as usize],
                now,
            ),
        ]
        .into_iter()
        .flatten()
        {
            crate::app::report_error(cx, &error);
        }
        self.in_flight = false;
        if models_changed {
            self.prepare_models();
        }
        if limits_changed {
            if let Some(accounts) = &mut self.accounts {
                accounts.accounts.sort_by(|a, b| {
                    (&a.provider, &a.connection_id).cmp(&(&b.provider, &b.connection_id))
                });
            }
            if quotas_changed {
                self.quotas = self.quota.as_ref().map(quota_rows).unwrap_or_default();
            }
            self.connection_names.clear();
            for c in self.connections.iter().flat_map(|c| &c.connections) {
                self.connection_names
                    .entry(c.provider.clone())
                    .or_default()
                    .insert(c.id.clone(), c.name.clone());
            }
            self.missing = match (&self.connections, &self.providers, &self.quota) {
                (Some(connections), providers, Some(quota)) => unmeasured(
                    connections,
                    providers.as_ref().unwrap_or(&ProviderCatalog::default()),
                    quota,
                ),
                _ => Vec::new(),
            };
            self.filter_limits();
        }
        if models_changed || limits_changed {
            self.restore_anchors(anchors);
        }
        cx.notify();
    }

    /// Publish through the existing coordinator, then re-read the stored snapshots.
    fn sync_now(&mut self, cx: &mut Context<Self>) {
        if self.syncing || self.in_flight {
            return;
        }
        let Some(client) = api::session_client(cx) else {
            return;
        };
        self.syncing = true;
        self.sync_note = None;
        cx.notify();
        api::spawn_request(
            cx,
            move || client.post_empty::<serde_json::Value>("/api/providers/sync"),
            |result, view: &mut Self, cx| {
                view.syncing = false;
                match result {
                    Ok(result) => {
                        view.sync_note = Some(match result["failures"].as_array() {
                            Some(errors) if errors.is_empty() => (true, "Синхронизация завершена"),
                            Some(_) => (false, "Не все подключения обновлены"),
                            None => (false, "Неизвестный результат синхронизации"),
                        });
                        view.refresh(cx);
                    }
                    Err(error) => {
                        let note = match error.status {
                            0 if error.message == "timeout" => {
                                "Время ожидания истекло. Прочитайте снимки позже"
                            }
                            0 => "Нет ответа от шлюза. Проверьте подключение",
                            401 | 403 => "Недостаточно прав для синхронизации",
                            503 => "Сервис синхронизации недоступен",
                            _ => "Ошибка ответа шлюза при синхронизации",
                        };
                        view.sync_note = Some((false, note));
                        if theme::is_auth_error(&error) {
                            crate::app::report_error(cx, &error);
                        }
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

    fn slot(&self) -> usize {
        match (self.tab, self.scope) {
            (Tab::Models, _) => 0,
            (Tab::Limits, LimitScope::Accounts) => 1,
            (Tab::Limits, LimitScope::Linked) => 2,
            (Tab::Limits, LimitScope::Shared) => 3,
        }
    }

    fn scroll(&self, slot: usize) -> &UniformListScrollHandle {
        match slot {
            0 => &self.model_scroll,
            1 => &self.account_scroll,
            2 => &self.limits_scroll,
            _ => &self.shared_scroll,
        }
    }

    fn row_count(&self, slot: usize) -> usize {
        match slot {
            0 => self.model_indices.len(),
            1 => self.account_indices.len(),
            2 => self.quota_indices.len() + self.missing_indices.len(),
            _ => self.shared_indices.len(),
        }
    }

    fn row(&self, slot: usize, index: usize) -> Option<Row<'_>> {
        Some(match slot {
            0 => Row::Model(&self.models[*self.model_indices.get(index)?]),
            1 => Row::Account(&self.accounts.as_ref()?.accounts[*self.account_indices.get(index)?]),
            2 if index >= self.quota_indices.len() => Row::Missing(
                &self.missing[*self.missing_indices.get(index - self.quota_indices.len())?],
            ),
            2 => Row::Quota(&self.quotas[*self.quota_indices.get(index)?]),
            _ => Row::Quota(&self.quotas[*self.shared_indices.get(index)?]),
        })
    }

    fn locate(&self, slot: usize, key: &RowKey) -> Result<usize, usize> {
        // Binary search the virtual projection without building keys or rows.
        let mut start = 0;
        let mut end = self.row_count(slot);
        while start < end {
            let mid = start + (end - start) / 2;
            match self.row(slot, mid).unwrap().compare(key) {
                std::cmp::Ordering::Equal => return Ok(mid),
                std::cmp::Ordering::Less => start = mid + 1,
                std::cmp::Ordering::Greater => end = mid,
            }
        }
        Err(start)
    }

    fn top(&self, slot: usize) -> (usize, Pixels) {
        let offset = self.scroll(slot).0.borrow().base_handle.offset().y;
        let top = (-offset / px(self.row_height)).floor().max(0.0) as usize;
        (top, offset + px(self.row_height) * top)
    }

    fn anchors(&self) -> [Option<(RowKey, Pixels)>; 4] {
        std::array::from_fn(|slot| {
            let (top, delta) = self.top(slot);
            Some((self.row(slot, top)?.key(), delta))
        })
    }

    fn restore_anchors(&mut self, anchors: [Option<(RowKey, Pixels)>; 4]) {
        for (slot, anchor) in anchors.into_iter().enumerate() {
            let count = self.row_count(slot);
            if let Some((key, delta)) = anchor {
                let index = self
                    .locate(slot, &key)
                    .unwrap_or_else(|next| next.min(count.saturating_sub(1)));
                let offset = if count == 0 {
                    px(0.)
                } else {
                    delta - px(self.row_height) * index
                };
                self.scroll(slot)
                    .0
                    .borrow()
                    .base_handle
                    .set_offset(point(px(0.), offset));
            }
            if let Some(key) = &self.cursor[slot]
                && let Err(next) = self.locate(slot, key)
            {
                self.cursor[slot] = self
                    .row(slot, next.min(count.saturating_sub(1)))
                    .map(Row::key);
            }
            // Keep the focus target on screen when the detail row disappears:
            // its now-empty panel still accepts Escape back to the list.
        }
    }

    fn prepare_models(&mut self) {
        let matrix = self
            .providers
            .as_ref()
            .map_or(&[][..], |p| p.matrix.as_slice());
        let empty = CatalogResponse::default();
        let catalog = self.catalog.as_ref().unwrap_or(&empty);
        self.catalog_models = catalog.providers.iter().map(|p| p.models.len()).sum();
        self.models = model_rows(catalog, matrix);
        self.filter_models();
    }

    fn matches(&self, provider: &str, query: &str, fields: &[&str]) -> bool {
        (self.provider.is_empty() || provider.to_lowercase().contains(&self.provider))
            && (query.is_empty()
                || fields
                    .iter()
                    .any(|field| field.to_lowercase().contains(query)))
    }

    fn filter_models(&mut self) {
        self.model_indices = self
            .models
            .iter()
            .enumerate()
            .filter_map(|(i, row)| {
                (self.filters.support.accepts(row.support)
                    && self.matches(
                        &row.provider,
                        &self.queries[0],
                        &[&row.model, &row.provider],
                    ))
                .then_some(i)
            })
            .collect();
    }

    fn filter_limits(&mut self) {
        let query = &self.queries[1];
        let mut linked = Vec::new();
        let mut shared = Vec::new();
        for (i, row) in self.quotas.iter().enumerate() {
            if self.filters.stale.accepts(row.stale)
                && self.matches(
                    &row.provider,
                    query,
                    &[
                        &row.provider,
                        &row.window,
                        window_label(&row.window),
                        &row.connection_id,
                        self.name(&row.provider, &row.connection_id),
                    ],
                )
            {
                if row.connection_id.is_empty() {
                    shared.push(i);
                } else {
                    linked.push(i);
                }
            }
        }
        self.quota_indices = linked;
        self.shared_indices = shared;
        self.missing_indices = if self.filters.stale == StaleFilter::All {
            self.missing
                .iter()
                .enumerate()
                .filter_map(|(i, row)| {
                    self.matches(
                        &row.provider,
                        query,
                        &[&row.provider, &row.connection_id, &row.label],
                    )
                    .then_some(i)
                })
                .collect()
        } else {
            Vec::new()
        };
        self.account_indices = self
            .accounts
            .iter()
            .flat_map(|a| &a.accounts)
            .enumerate()
            .filter_map(|(i, a)| {
                ((self.filters.stale == StaleFilter::All
                    || (a.reading.is_some() && self.filters.stale.accepts(a.status == "stale")))
                    && self.matches(
                        &a.provider,
                        query,
                        &[
                            &a.provider,
                            &a.connection_id,
                            self.name(&a.provider, &a.connection_id),
                        ],
                    ))
                .then_some(i)
            })
            .collect();
        self.account_count = self.accounts.as_ref().map_or(0, |answer| {
            self.account_indices
                .iter()
                .map(|&i| answer.accounts[i].connection_id.as_str())
                .filter(|id| !id.is_empty())
                .collect::<HashSet<_>>()
                .len()
        });
    }

    fn name<'a>(&'a self, provider: &str, id: &'a str) -> &'a str {
        self.connection_names
            .get(provider)
            .and_then(|names| names.get(id))
            .map(String::as_str)
            .filter(|name| !name.trim().is_empty())
            .unwrap_or(id)
    }

    fn reset_filter(&mut self, tab: Tab) {
        let slots = match tab {
            Tab::Models => {
                self.filter_models();
                0..1
            }
            Tab::Limits => {
                self.filter_limits();
                1..4
            }
        };
        for slot in slots {
            self.scroll(slot)
                .0
                .borrow()
                .base_handle
                .set_offset(point(px(0.), px(0.)));
            self.cursor[slot] = None;
            self.selected[slot] = None;
        }
    }
}

#[derive(Clone, Copy)]
enum Row<'a> {
    Model(&'a ModelRow),
    Account(&'a AccountQuota),
    Quota(&'a QuotaRow),
    Missing(&'a Unmeasured),
}

impl Row<'_> {
    fn key(self) -> RowKey {
        match self {
            Self::Model(r) => RowKey::Model(r.provider.clone(), r.model.clone()),
            Self::Account(r) => RowKey::Limit(LimitKey::Account(
                r.provider.clone(),
                r.connection_id.clone(),
            )),
            Self::Quota(r) => RowKey::Limit(LimitKey::Quota {
                provider: r.provider.clone(),
                connection_id: r.connection_id.clone(),
                window: r.window.clone(),
            }),
            Self::Missing(r) => RowKey::Limit(LimitKey::Missing {
                provider: r.provider.clone(),
                connection_id: r.connection_id.clone(),
            }),
        }
    }

    fn compare(self, key: &RowKey) -> std::cmp::Ordering {
        use std::cmp::Ordering::{Greater, Less};
        match (self, key) {
            (Self::Model(r), RowKey::Model(provider, model)) => {
                (&r.provider, &r.model).cmp(&(provider, model))
            }
            (Self::Account(r), RowKey::Limit(LimitKey::Account(provider, id))) => {
                (&r.provider, &r.connection_id).cmp(&(provider, id))
            }
            (
                Self::Quota(r),
                RowKey::Limit(LimitKey::Quota {
                    provider,
                    connection_id,
                    window,
                }),
            ) => (&r.provider, &r.connection_id, &r.window).cmp(&(provider, connection_id, window)),
            (
                Self::Missing(r),
                RowKey::Limit(LimitKey::Missing {
                    provider,
                    connection_id,
                }),
            ) => (&r.provider, &r.connection_id).cmp(&(provider, connection_id)),
            (Self::Quota(_), RowKey::Limit(LimitKey::Missing { .. })) => Less,
            (Self::Missing(_), RowKey::Limit(LimitKey::Quota { .. })) => Greater,
            _ => unreachable!("key comes from the same projection"),
        }
    }

    fn id(&self) -> &str {
        match self {
            Self::Model(r) => &r.model,
            Self::Account(r) => &r.connection_id,
            Self::Quota(r) => &r.connection_id,
            Self::Missing(r) => &r.connection_id,
        }
    }
}

fn percentage(value: Option<f64>) -> String {
    match value.filter(|v| v.is_finite() && (0.0..=100.0).contains(v)) {
        None => "Нет замера".into(),
        Some(v) if v > 0.0 && v < 1.0 => "<1 %".into(),
        Some(v) => format!("{:.0} %", v.abs()),
    }
}

fn unix_utc(seconds: Option<u64>) -> String {
    let Some(seconds) = seconds.filter(|s| *s > 0 && *s < 253_402_300_800) else {
        return "Нет данных".into();
    };
    // Same Gregorian conversion as Usage, without local timezone or dependencies.
    let z = seconds / 86_400 + 719_468;
    let era = z / 146_097;
    let doe = z % 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = year + u64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02} UTC",
        seconds / 3_600 % 24,
        seconds / 60 % 60,
        seconds % 60
    )
}

// Admin's SQL dates are UTC; provider resets may be RFC3339 with an offset.
fn stored_utc(value: Option<&str>) -> String {
    fn parse(value: &str) -> Option<u64> {
        if matches!(value.len(), 10 | 13) && value.bytes().all(|b| b.is_ascii_digit()) {
            return Some(value.parse::<u64>().ok()? / if value.len() == 13 { 1000 } else { 1 });
        }
        let bytes = value.as_bytes();
        if bytes.get(4) != Some(&b'-')
            || bytes.get(7) != Some(&b'-')
            || !matches!(bytes.get(10), Some(b' ' | b'T'))
            || bytes.get(13) != Some(&b':')
        {
            return None;
        }
        let n = |start, end| value.get(start..end)?.parse::<i64>().ok();
        let (year, month, day, hour, minute) =
            (n(0, 4)?, n(5, 7)?, n(8, 10)?, n(11, 13)?, n(14, 16)?);
        let (second, tail) = if bytes.get(16) == Some(&b':') {
            (n(17, 19)?, value.get(19..)?)
        } else {
            (0, value.get(16..)?)
        };
        let mdays = match month {
            2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
            2 => 28,
            4 | 6 | 9 | 11 => 30,
            1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
            _ => return None,
        };
        if !(1..=mdays).contains(&day)
            || !(0..24).contains(&hour)
            || !(0..60).contains(&minute)
            || !(0..60).contains(&second)
        {
            return None;
        }
        let tail = tail
            .strip_prefix('.')
            .map_or(tail, |s| s.trim_start_matches(|c: char| c.is_ascii_digit()));
        let offset = match tail.as_bytes() {
            b"" | b"Z" | b"z" => 0,
            [sign @ (b'+' | b'-'), h0, h1, b':', m0, m1]
            | [sign @ (b'+' | b'-'), h0, h1, m0, m1]
                if [h0, h1, m0, m1].into_iter().all(u8::is_ascii_digit) =>
            {
                let hours = i64::from((h0 - b'0') * 10 + (h1 - b'0'));
                let minutes = i64::from((m0 - b'0') * 10 + (m1 - b'0'));
                if hours >= 24 || minutes >= 60 {
                    return None;
                }
                (hours * 60 + minutes) * if *sign == b'-' { -60 } else { 60 }
            }
            _ => return None,
        };
        let y = year - i64::from(month <= 2);
        let era = y.div_euclid(400);
        let yoe = y.rem_euclid(400);
        let mp = if month > 2 { month - 3 } else { month + 9 };
        let days = era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + (153 * mp + 2) / 5 + day
            - 1
            - 719_468;
        u64::try_from(days * 86_400 + hour * 3600 + minute * 60 + second - offset).ok()
    }
    unix_utc(value.and_then(parse))
}

fn account_state(row: &AccountQuota) -> &'static str {
    if !row.is_active || row.status == "disabled" {
        return "Отключено";
    }
    match row.status.as_str() {
        "needs_key" => "Нужен ключ",
        "unsupported" => "Не поддерживается",
        "fresh" if row.reading.is_some() => "Свежий замер",
        "stale" if row.reading.is_some() => "Устарело",
        _ => "Нет замера",
    }
}

fn short_window(row: &AccountQuota) -> &'static str {
    if row.provider == "codex" {
        "5 ч"
    } else {
        "Короткое окно"
    }
}

fn nearest_reset(row: &AccountQuota, now: u64) -> String {
    let Some(reading) = &row.reading else {
        return "Нет данных".into();
    };
    [
        (short_window(row), reading.short_reset_at),
        ("Неделя", reading.weekly_reset_at),
    ]
    .into_iter()
    .filter_map(|(name, ts)| {
        Some((
            name,
            ts.filter(|&ts| ts >= now && ts > 0 && ts < 253_402_300_800)?,
        ))
    })
    .min_by_key(|&(_, ts)| ts)
    .map_or_else(
        || "Нет данных".into(),
        |(name, ts)| format!("{name} · {}", unix_utc(Some(ts))),
    )
}

fn window_label(window: &str) -> &str {
    match window {
        "credits" => "Кредиты",
        "daily" => "Сутки",
        "weekly" => "Неделя",
        "rate_limit" => "Частота запросов",
        "unknown" | "" => "Нет данных",
        other => other,
    }
}

fn compact_id(id: &str) -> String {
    let count = id.chars().count();
    if count <= 34 {
        return id.into();
    }
    id.chars()
        .take(20)
        .chain(std::iter::once('…'))
        .chain(id.chars().skip(count - 12))
        .collect()
}

fn meta(value: impl Into<SharedString>, color: gpui::Hsla) -> gpui::Div {
    div()
        .text_size(rems(0.75))
        .line_height(rems(1.0))
        .text_color(color)
        .child(value.into())
}

fn cell(value: impl Into<SharedString>, mono: bool, color: gpui::Hsla) -> AnyElement {
    div()
        .min_w_0()
        .flex_shrink()
        .truncate()
        .text_size(rems(0.875))
        .line_height(rems(1.25))
        .text_color(color)
        .when(mono, |e| e.font_family(theme::MONO_FAMILY))
        .child(value.into())
        .into_any_element()
}

fn column(label: &'static str, sizing: ColumnSizing, align: ColumnAlign) -> ColumnDef {
    ColumnDef {
        label,
        sizing,
        align,
    }
}

impl Render for ModelsLimitsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(test)]
        probe::note_render();
        let ratio = (window.rem_size() / px(16.)).max(1.0);
        let height = ROW_HEIGHT * ratio;
        if self.row_height != height {
            let anchors = self.anchors();
            self.row_height = height;
            self.restore_anchors(anchors);
        }
        let width = window.viewport_size().width / px(1.) - theme::SIDEBAR_WIDTH - 48.;
        let slot = self.slot();
        let wide = width / ratio >= if slot == 1 { 990. } else { 720. };
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let sources: &[Source] = match slot {
            0 => &[Source::Catalog, Source::Matrix],
            1 => &[Source::Accounts, Source::Connections],
            2 => &[Source::Quota, Source::Connections],
            _ => &[Source::Quota],
        };
        let busy = self.in_flight || self.syncing;
        let primary = &self.status[sources[0] as usize];
        let have_rows = self.row_count(slot) > 0;
        let active_filters = !self.provider.is_empty()
            || !self.queries[usize::from(slot != 0)].is_empty()
            || if slot == 0 {
                self.filters.support != SupportFilter::All
            } else {
                self.filters.stale != StaleFilter::All
            };
        let accounts = if self.accounts.is_some() {
            format!("Лимиты · {} подключений", self.account_count)
        } else {
            "Лимиты".into()
        };
        let tabs = div()
            .flex()
            .gap_2()
            .flex_wrap()
            .child(tab_button(
                "models-tab",
                format!("Модели · {}", self.catalog_models),
                self.tab == Tab::Models,
                cx.listener(|view, _, _, cx| {
                    view.tab = Tab::Models;
                    cx.notify();
                }),
            ))
            .child(tab_button(
                "limits-tab",
                accounts,
                self.tab == Tab::Limits,
                cx.listener(|view, _, _, cx| {
                    view.tab = Tab::Limits;
                    cx.notify();
                }),
            ));
        let scopes = div().flex().gap_2().flex_wrap().children(
            [
                (LimitScope::Accounts, "accounts", "Аккаунты"),
                (LimitScope::Linked, "linked", "Замеры подключений"),
                (LimitScope::Shared, "shared", "Общие замеры"),
            ]
            .map(|(scope, id, label)| {
                tab_button(
                    id,
                    label,
                    self.scope == scope,
                    cx.listener(move |view, _, _, cx| {
                        view.scope = scope;
                        cx.notify();
                    }),
                )
            }),
        );
        let mut root = div()
            .size_full()
            .min_h_0()
            .min_w_0()
            .overflow_hidden()
            .flex()
            .flex_col()
            .gap_2()
            .px_6()
            .py_3()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .flex_wrap()
                    .child(
                        div()
                            .text_size(rems(1.5))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child("Модели и лимиты"),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .flex_wrap()
                            .child(widgets::compact_button(
                                "models-refresh",
                                if self.in_flight {
                                    "Получаем снимок…"
                                } else {
                                    "Прочитать снимки"
                                },
                                true,
                                {
                                    let view = cx.entity();
                                    move |_, cx| view.update(cx, |view, cx| view.refresh(cx))
                                },
                            ))
                            .child(widgets::compact_button(
                                "models-sync-now",
                                if self.syncing {
                                    "Синхронизируем…"
                                } else {
                                    "Синхронизировать провайдеров"
                                },
                                !busy,
                                {
                                    let view = cx.entity();
                                    move |_, cx| view.update(cx, |view, cx| view.sync_now(cx))
                                },
                            )),
                    ),
            )
            .child(meta(
                "Чтение — из шлюза. Синхронизация — запросы к провайдерам.",
                theme::muted(),
            ))
            .child(tabs)
            .child(self.toolbar(cx))
            .when(slot != 0, |root| root.child(scopes));
        let mut status = div().flex().items_center().gap_x_3().gap_y_1().flex_wrap();
        if self.in_flight {
            status = status.child(meta("Получаем снимок…", theme::pending()));
        }
        if let Some(at) = primary.received_at {
            status = status.child(meta(
                format!("{}: снимок от {}", sources[0].name(), unix_utc(Some(at))),
                theme::muted(),
            ));
        }
        for &source in sources {
            let state = &self.status[source as usize];
            if let Some(error) = &state.error {
                status = status.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .flex_wrap()
                        .child(meta(
                            format!("{}: недоступно · {error}", source.name()),
                            theme::failure(),
                        ))
                        .when(
                            source as usize != sources[0] as usize && state.received_at.is_some(),
                            |e| {
                                e.child(meta(
                                    format!("Снимок от {}", unix_utc(state.received_at)),
                                    theme::muted(),
                                ))
                            },
                        )
                        .child(widgets::compact_button(
                            format!("retry-{source:?}"),
                            "Повторить",
                            true,
                            {
                                let view = cx.entity();
                                move |_, cx| {
                                    view.update(cx, |view, cx| view.read_sources(Some(source), cx))
                                }
                            },
                        )),
                );
            }
        }
        if let Some((ok, note)) = self.sync_note {
            status = status.child(meta(
                note,
                if ok { theme::muted() } else { theme::failure() },
            ));
        }
        root = root.child(status);
        if !have_rows {
            let label = if primary.received_at.is_none() {
                if self.in_flight {
                    "Получаем первый снимок…"
                } else {
                    "Нет снимка для этой области"
                }
            } else if active_filters {
                "Нет совпадений"
            } else {
                "В снимке нет записей для этой области"
            };
            root = root.child(
                div()
                    .flex()
                    .gap_2()
                    .items_center()
                    .child(meta(label, theme::muted())),
            );
        }
        root.child(self.render_list(slot, wide, ratio, now, cx))
            .when(self.selected[slot].is_some(), |root| {
                root.child(self.render_details(slot, cx))
            })
    }
}

fn tab_button(
    id: &'static str,
    label: impl Into<SharedString>,
    selected: bool,
    click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    div()
        .id(id)
        .focusable()
        .tab_stop(true)
        .focus(|s| s.shadow(theme::focus_ring()))
        .px_2()
        .py_1()
        .cursor_pointer()
        .border_b_2()
        .border_color(if selected {
            theme::paper()
        } else {
            theme::bg()
        })
        .text_size(rems(0.875))
        .on_click(click)
        .child(label.into())
}

impl ModelsLimitsView {
    fn toolbar(&self, cx: &Context<Self>) -> impl IntoElement {
        let tab = self.tab;
        let entity = cx.entity();
        let is_models = tab == Tab::Models;
        let filtered = !self.provider.is_empty()
            || !self.queries[usize::from(!is_models)].is_empty()
            || if is_models {
                self.filters.support != SupportFilter::All
            } else {
                self.filters.stale != StaleFilter::All
            };
        div()
            .flex()
            .items_center()
            .gap_2()
            .flex_wrap()
            .child(div().w(rems(10.)).child(self.provider_input.clone()))
            .child(
                div()
                    .min_w(rems(9.))
                    .max_w(rems(22.))
                    .flex_1()
                    .child(if is_models {
                        self.model_search.clone()
                    } else {
                        self.limit_search.clone()
                    }),
            )
            .child(widgets::compact_button(
                "models-filter",
                if is_models {
                    format!("Поддержка: {}", self.filters.support.label())
                } else {
                    format!("Свежесть: {}", self.filters.stale.label())
                },
                true,
                {
                    let entity = entity.clone();
                    move |_, cx| {
                        entity.update(cx, |view, cx| {
                            if is_models {
                                let all = SupportFilter::ALL;
                                view.filters.support = all[(all
                                    .iter()
                                    .position(|&x| x == view.filters.support)
                                    .unwrap_or(0)
                                    + 1)
                                    % all.len()];
                            } else {
                                let all = StaleFilter::ALL;
                                view.filters.stale = all[(all
                                    .iter()
                                    .position(|&x| x == view.filters.stale)
                                    .unwrap_or(0)
                                    + 1)
                                    % all.len()];
                            }
                            view.reset_filter(tab);
                            cx.notify();
                        })
                    }
                },
            ))
            .when(filtered, |e| {
                e.child(widgets::compact_button(
                    "models-reset",
                    "Сбросить",
                    true,
                    move |window, cx| {
                        entity.update(cx, |view, cx| {
                            if !view.provider.is_empty() {
                                view.provider.clear();
                                view.provider_input.update(cx, |input, cx| {
                                    input.clear();
                                    cx.notify();
                                });
                                view.reset_filter(Tab::Models);
                                view.reset_filter(Tab::Limits);
                            }
                            let search = if is_models {
                                view.queries[0].clear();
                                view.filters.support = SupportFilter::All;
                                &view.model_search
                            } else {
                                view.queries[1].clear();
                                view.filters.stale = StaleFilter::All;
                                &view.limit_search
                            };
                            search.update(cx, |input, cx| {
                                input.clear();
                                input.focus_handle().focus(window);
                                cx.notify();
                            });
                            view.reset_filter(tab);
                            cx.notify();
                        });
                    },
                ))
            })
    }

    fn render_list(
        &self,
        slot: usize,
        wide: bool,
        ratio: f32,
        now: u64,
        cx: &Context<Self>,
    ) -> AnyElement {
        let fixed = |label, width: f32, align| {
            column(label, ColumnSizing::Fixed((width * ratio) as u32), align)
        };
        let left = ColumnAlign::Left;
        let right = ColumnAlign::Right;
        let mut columns = vec![
            fixed("Провайдер", if wide { 108. } else { 86. }, left),
            column(
                ["Модель (ID)", "Аккаунт", "Подключение", "Окно"][slot],
                ColumnSizing::Flex,
                left,
            ),
            fixed(
                if slot == 0 {
                    "Поддержка"
                } else {
                    "Состояние"
                },
                if wide { 132. } else { 110. },
                left,
            ),
        ];
        if slot == 1 {
            columns.extend([
                fixed("5 ч / короткое", if wide { 108. } else { 84. }, right),
                fixed("Неделя", if wide { 83. } else { 76. }, right),
            ]);
        } else if wide {
            columns.push(fixed(
                if slot == 0 {
                    "Контекст"
                } else {
                    "Остаток"
                },
                90.,
                right,
            ));
        }
        if wide {
            if slot == 1 {
                columns.push(fixed("Ближайший сброс, UTC", 174., left));
            }
            columns.push(fixed(
                if slot == 0 {
                    "Каталог, UTC"
                } else {
                    "Измерено, UTC"
                },
                149.,
                left,
            ));
        }
        let header = widgets::defined_header(&columns);
        let count = self.row_count(slot);
        let (top, _) = self.top(slot);
        let entity = cx.entity();
        let list = uniform_list(
            [
                "model-scroll",
                "account-scroll",
                "linked-scroll",
                "shared-scroll",
            ][slot],
            count,
            move |range, _window, app| {
                let view = entity.read(app);
                range
                    .filter_map(|index| {
                        let row = view.row(slot, index)?;
                        #[cfg(test)]
                        if slot == 0 {
                            probe::note_frame_row_built(index);
                        }
                        let key = row.key();
                        let current = view.cursor[slot]
                            .as_ref()
                            .map_or(index == top, |cursor| cursor == &key);
                        let selected = view.selected[slot].as_ref() == Some(&key);
                        let entity = entity.clone();
                        Some(
                            div()
                                .id(theme::element_id(format!("models-row-{key:?}")))
                                .min_w_0()
                                .w_full()
                                .h(px(view.row_height))
                                .cursor_pointer()
                                .when(selected, |e| e.bg(theme::selected()))
                                .when(current, |e| {
                                    e.child(
                                        div()
                                            .absolute()
                                            .left_0()
                                            .top_1()
                                            .bottom_1()
                                            .w(px(2.))
                                            .bg(theme::paper()),
                                    )
                                })
                                .relative()
                                .on_click(move |_, window, cx| {
                                    entity.update(cx, |view, cx| {
                                        view.open(slot, key.clone(), window);
                                        cx.notify();
                                    })
                                })
                                .child(widgets::defined_row(
                                    &columns,
                                    view.cells(row, wide, now),
                                    view.row_height,
                                )),
                        )
                    })
                    .collect::<Vec<_>>()
            },
        )
        .track_scroll(self.scroll(slot).clone())
        .flex_1()
        .min_h_0()
        .w_full();
        div()
            .id("models-list-focus")
            .track_focus(&self.list_focus[slot])
            .tab_stop(true)
            .border_1()
            .border_color(theme::rule())
            .focus(|s| s.border_color(theme::paper()))
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .on_key_down(
                cx.listener(move |view, event: &gpui::KeyDownEvent, window, cx| {
                    if !view.list_focus[slot].is_focused(window) {
                        return;
                    }
                    let count = view.row_count(slot);
                    if count == 0 {
                        return;
                    }
                    let (top, _) = view.top(slot);
                    let index = view.cursor[slot]
                        .as_ref()
                        .and_then(|key| view.locate(slot, key).ok())
                        .unwrap_or(top)
                        .min(count - 1);
                    let next = match event.keystroke.key.as_str() {
                        "up" => index.saturating_sub(1),
                        "down" => (index + 1).min(count - 1),
                        "home" => 0,
                        "end" => count - 1,
                        "enter" => {
                            if let Some(row) = view.row(slot, index) {
                                view.open(slot, row.key(), window);
                            }
                            view.scroll(slot)
                                .scroll_to_item(index, gpui::ScrollStrategy::Top);
                            cx.stop_propagation();
                            cx.notify();
                            return;
                        }
                        "escape" if view.selected[slot].is_some() => {
                            view.close(slot, window);
                            cx.stop_propagation();
                            cx.notify();
                            return;
                        }
                        _ => return,
                    };
                    view.cursor[slot] = view.row(slot, next).map(Row::key);
                    let full_rows = (view
                        .scroll(slot)
                        .0
                        .borrow()
                        .base_handle
                        .bounds()
                        .size
                        .height
                        / px(view.row_height))
                    .floor()
                    .max(1.) as usize;
                    if next <= top || next >= top + full_rows {
                        view.scroll(slot)
                            .scroll_to_item(next, gpui::ScrollStrategy::Top);
                    }
                    cx.stop_propagation();
                    cx.notify();
                }),
            )
            .child(header)
            .child(list)
            .into_any_element()
    }

    fn open(&mut self, slot: usize, key: RowKey, window: &mut Window) {
        self.cursor[slot] = Some(key.clone());
        self.selected[slot] = Some(key);
        self.copied = false;
        self.detail_focus[slot].focus(window);
    }

    fn close(&mut self, slot: usize, window: &mut Window) {
        self.selected[slot] = None;
        self.copied = false;
        self.list_focus[slot].focus(window);
    }

    fn cells(&self, row: Row<'_>, wide: bool, now: u64) -> Vec<AnyElement> {
        let muted = theme::muted();
        let paper = theme::paper();
        let limit = theme::limit();
        let data = |s: String| cell(s, true, muted);
        let text = |s: &str| cell(s.to_owned(), false, paper);
        let id = |s: &str| cell(compact_id(s), true, paper);
        match row {
            Row::Model(r) => {
                let support = if r.freshness == Freshness::Stale {
                    cell(format!("Устарело · {}", r.support.label()), false, limit)
                } else {
                    text(r.support.label())
                };
                let mut v = vec![
                    id(&r.provider),
                    if r.model.is_empty() {
                        text("Нет каталога")
                    } else {
                        id(&r.model)
                    },
                    support,
                ];
                if wide {
                    v.extend([
                        data(context_label(r)),
                        data(stored_utc(r.catalog_at.as_deref()).replace(" UTC", "")),
                    ]);
                }
                v
            }
            Row::Account(r) => {
                let reading = r.reading.as_ref();
                let state = cell(
                    account_state(r),
                    false,
                    if r.status == "stale" { limit } else { muted },
                );
                let mut v = vec![
                    id(&r.provider),
                    id(self.name(&r.provider, &r.connection_id)),
                    state,
                    data(percentage(reading.and_then(|m| m.short_remaining_pct))),
                    data(percentage(reading.and_then(|m| m.weekly_remaining_pct))),
                ];
                if wide {
                    v.extend([
                        data(nearest_reset(r, now).replace(" UTC", "")),
                        data(unix_utc(reading.map(|m| m.checked_at)).replace(" UTC", "")),
                    ]);
                }
                v
            }
            Row::Quota(r) => {
                let color = if r.stale
                    || matches!(r.state, QuotaState::Exhausted | QuotaState::CreditsRequired)
                {
                    limit
                } else {
                    muted
                };
                let state = if r.stale {
                    format!("Устарело · {}", r.state.label())
                } else {
                    r.state.label().to_owned()
                };
                let label = if r.connection_id.is_empty() {
                    window_label(&r.window).to_owned()
                } else {
                    format!(
                        "{} · {}",
                        compact_id(self.name(&r.provider, &r.connection_id)),
                        window_label(&r.window)
                    )
                };
                let mut v = vec![id(&r.provider), text(&label), cell(state, false, color)];
                if wide {
                    v.extend([
                        data(percentage(r.remaining)),
                        data(stored_utc(r.measured_at.as_deref()).replace(" UTC", "")),
                    ]);
                }
                v
            }
            Row::Missing(r) => vec![
                id(&r.provider),
                id(self.name(&r.provider, &r.connection_id)),
                text(r.reason.label()),
            ],
        }
    }

    fn render_details(&self, slot: usize, cx: &Context<Self>) -> impl IntoElement {
        let row = self.selected[slot]
            .as_ref()
            .and_then(|key| self.locate(slot, key).ok())
            .and_then(|i| self.row(slot, i));
        let id = row
            .map(|row| row.id().to_owned())
            .filter(|id| !id.is_empty());
        let extra_id = match row {
            Some(Row::Model(r)) if !r.connection_id.is_empty() => Some(r.connection_id.clone()),
            _ => None,
        };
        let lines = match row {
            Some(Row::Model(r)) => vec![
                format!(
                    "{} · Поддержка: {} · Свежесть: {} · Контекст: {} · Каталог: {}",
                    r.provider,
                    r.support.label(),
                    r.freshness.label(),
                    context_label(r),
                    stored_utc(r.catalog_at.as_deref())
                ),
                if r.model.is_empty() {
                    "Нет опубликованных моделей. См. раздел «Провайдеры».".into()
                } else {
                    "Источник: GET /api/providers/catalog · Запись не гарантирует выполнение запроса".into()
                },
            ],
            Some(Row::Account(r)) => {
                let m = r.reading.as_ref();
                vec![
                    format!(
                        "{}: {} · Сброс: {}",
                        short_window(r),
                        percentage(m.and_then(|m| m.short_remaining_pct)),
                        unix_utc(m.and_then(|m| m.short_reset_at))
                    ),
                    format!(
                        "Неделя: {} · Сброс: {}",
                        percentage(m.and_then(|m| m.weekly_remaining_pct)),
                        unix_utc(m.and_then(|m| m.weekly_reset_at))
                    ),
                    format!(
                        "{} · {} · Измерено: {}",
                        r.provider,
                        account_state(r),
                        unix_utc(m.map(|m| m.checked_at))
                    ),
                    "Источник: GET /api/accounts/quota · Подключения: раздел «Провайдеры»".into(),
                ]
            }
            Some(Row::Quota(r)) => vec![
                format!(
                    "{} · {} · Остаток: {}",
                    window_label(&r.window),
                    r.state.label(),
                    percentage(r.remaining)
                ),
                format!(
                    "Сброс: {} · Измерено: {}{}",
                    stored_utc(r.resets_at.as_deref()),
                    stored_utc(r.measured_at.as_deref()),
                    if r.stale { " · Устарело" } else { "" }
                ),
                format!(
                    "Источник: GET /api/providers/quota · {}",
                    if r.connection_id.is_empty() {
                        "Без привязки к аккаунту"
                    } else {
                        "Замер по подключению"
                    }
                ),
            ],
            Some(Row::Missing(r)) => vec![
                format!(
                    "{} · В снимке провайдера нет замера для подключения",
                    r.reason.label()
                ),
                "Источник: GET /api/providers/quota".into(),
            ],
            None => vec!["Запись исчезла из снимка".into()],
        };
        let copy = id.clone();
        let connection = match row {
            Some(Row::Model(r)) if !r.connection_id.is_empty() => {
                Some((r.provider.clone(), r.connection_id.clone()))
            }
            Some(Row::Account(r)) if !r.connection_id.is_empty() => {
                Some((r.provider.clone(), r.connection_id.clone()))
            }
            Some(Row::Quota(r)) if !r.connection_id.is_empty() => {
                Some((r.provider.clone(), r.connection_id.clone()))
            }
            Some(Row::Missing(r)) if !r.connection_id.is_empty() => {
                Some((r.provider.clone(), r.connection_id.clone()))
            }
            _ => None,
        };
        div()
            .id("models-details")
            .track_focus(&self.detail_focus[slot])
            .tab_stop(true)
            .border_1()
            .border_color(theme::rule())
            .focus(|s| s.border_color(theme::paper()))
            .bg(theme::raised())
            .min_w_0()
            .max_h(rems(12.))
            .overflow_y_scroll()
            .px_3()
            .py_2()
            .flex()
            .flex_col()
            .gap_1()
            .on_key_down(
                cx.listener(move |view, event: &gpui::KeyDownEvent, window, cx| {
                    let key = event.keystroke.key.as_str();
                    let modifiers = event.keystroke.modifiers;
                    if key == "escape" {
                        view.close(slot, window);
                    } else if (key == "enter" && view.detail_focus[slot].is_focused(window))
                        || (key == "c" && (modifiers.platform || modifiers.control))
                    {
                        if let Some(id) = &copy {
                            view.copy_id(id, cx);
                        } else {
                            return;
                        }
                    } else {
                        return;
                    }
                    cx.stop_propagation();
                    cx.notify();
                }),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .flex_wrap()
                    .child(meta("Подробности", theme::paper()))
                    .when_some(id.clone(), |e, id| {
                        e.child(widgets::compact_button(
                            "copy-models-id",
                            if self.copied {
                                "ID скопирован"
                            } else {
                                "Скопировать точный ID"
                            },
                            true,
                            {
                                let view = cx.entity();
                                move |_, cx| view.update(cx, |view, cx| view.copy_id(&id, cx))
                            },
                        ))
                    })
                    .child(widgets::compact_button(
                        "close-models-details",
                        "Свернуть · Esc",
                        true,
                        {
                            let view = cx.entity();
                            move |window, cx| {
                                view.update(cx, |view, cx| {
                                    view.close(slot, window);
                                    cx.notify();
                                })
                            }
                        },
                    ))
                    .when_some(
                        connection.zip(self.navigate_connection.clone()),
                        |e, ((provider, connection), navigate)| {
                            e.child(widgets::compact_button(
                                format!("open-models-connection-{slot}"),
                                "Открыть подключение",
                                true,
                                move |_, cx| {
                                    navigate(&provider, &connection, cx);
                                },
                            ))
                        },
                    ),
            )
            .when_some(id, |e, id| {
                e.child(
                    div()
                        .font_family(theme::MONO_FAMILY)
                        .text_size(rems(0.875))
                        .min_w_0()
                        .child(id),
                )
            })
            .when_some(extra_id, |e, id| {
                e.child(meta(format!("ID подключения: {id}"), theme::muted()))
            })
            .children(lines.into_iter().map(|line| meta(line, theme::muted())))
    }

    fn copy_id(&mut self, id: &str, cx: &mut Context<Self>) {
        api::app_mut(cx).write_to_clipboard(ClipboardItem::new_string(id.to_owned()));
        self.copied = true;
        cx.notify();
    }
}

fn context_label(row: &ModelRow) -> String {
    row.context_length
        .map_or_else(|| "Нет данных".into(), |n| n.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    use gpui::{
        AppContext, Entity, ScrollDelta, ScrollHandle, ScrollWheelEvent, TestAppContext,
        VisualTestContext, point, size,
    };

    #[gpui::test]
    fn u06_account_sources_and_independent_windows(cx: &mut TestAppContext) {
        cx.update(|app| {
            let view = app.new(ModelsLimitsView::new);
            view.update(app, |view, cx| {
                let accounts = serde_json::from_str::<AccountQuotas>(r#"{"accounts":[
                    {"provider":"codex","connection_id":"synthetic-b","is_active":true,"status":"stale",
                     "reading":{"weekly_remaining_pct":0,"weekly_reset_at":1796947200}},
                    {"provider":"codex","connection_id":"synthetic-a","is_active":true,"status":"fresh",
                     "reading":{"weekly_remaining_pct":92,"short_remaining_pct":0.4,"short_reset_at":1796950800,"weekly_reset_at":1796947200}},
                    {"provider":"other","connection_id":"synthetic-c","is_active":true,"status":"unsupported"}
                ]}"#).unwrap();
                view.apply(Snapshot {
                    accounts: Some(Ok(accounts)),
                    quota: Some(Ok(quota(r#"{"providers":[
                      {"provider":"codex","window":"daily","remaining_percentage":77},
                      {"provider":"codex","connection_id":"synthetic-a","window":"daily","remaining_percentage":90}
                    ]}"#))),
                    ..Default::default()
                }, cx);
                assert_eq!((view.row_count(1), view.row_count(2), view.row_count(3)), (3, 1, 1));
                assert_eq!(view.account_count, 3);
                let Some(Row::Account(a)) = view.row(1, 0) else { panic!("account row") };
                let reading = a.reading.as_ref().unwrap();
                assert_eq!(percentage(reading.short_remaining_pct), "<1 %");
                assert_eq!(percentage(reading.weekly_remaining_pct), "92 %");
                assert_eq!(nearest_reset(a, 1796947199), "Неделя · 2026-12-11 00:00:00 UTC");
                assert_eq!(nearest_reset(a, 1796947201), "5 ч · 2026-12-11 01:00:00 UTC");
                let Some(Row::Account(b)) = view.row(1, 1) else { panic!("account row") };
                assert_eq!(account_state(b), "Устарело");
                let reading = b.reading.as_ref().unwrap();
                assert_eq!(percentage(reading.short_remaining_pct), "Нет замера");
                assert_eq!(percentage(reading.weekly_remaining_pct), "0 %");
                assert_eq!(stored_utc(Some("2026-12-11T03:00:00+03:00")), "2026-12-11 00:00:00 UTC");
                assert_eq!(stored_utc(Some("5h")), "Нет данных");

                let last = view.status[Source::Accounts as usize].received_at;
                view.in_flight = true;
                view.apply(Snapshot {
                    accounts: Some(Ok(AccountQuotas { accounts: vec![], connection_error: Some("fixture".into()) })),
                    catalog: Some(Ok(catalog(r#"{"providers":[{"provider":"codex","models":[{"id":"fixture-model"}]}]}"#))),
                    ..Default::default()
                }, cx);
                assert!(!view.in_flight);
                assert_eq!(view.row_count(0), 1);
                assert_eq!(view.status[Source::Accounts as usize].received_at, last);
                assert_eq!(view.status[Source::Accounts as usize].error.as_deref(), Some(CONNECTIONS_UNAVAILABLE));
                assert_eq!(view.row_count(1), 3);
                view.apply(Snapshot { accounts: Some(Ok(AccountQuotas { accounts: vec![], connection_error: None })), ..Default::default() }, cx);
                assert_eq!(view.row_count(1), 0);
                assert!(view.status[Source::Accounts as usize].error.is_none());
                assert_eq!(view.row_count(3), 1);
            });
        });
    }

    #[gpui::test]
    fn u06_keyboard_search_details_copy_and_escape(cx: &mut TestAppContext) {
        let exact = "модель/".repeat(10) + "точный-id-🧪";
        let mut data = fixture(250);
        data.catalog.providers[0].models[0].id = exact.clone();
        let (view, vcx, _) = mount_snapshot(cx, data, 250);
        vcx.update(|window, app| {
            view.update(app, |view, cx| {
                view.queries[0] = "точный-id".into();
                view.reset_filter(Tab::Models);
                view.list_focus[0].focus(window);
                cx.notify();
            });
        });
        draw_one_frame(vcx);
        vcx.simulate_keystrokes("enter");
        draw_one_frame(vcx);
        vcx.update(|window, app| {
            view.read_with(app, |view, _| {
                assert!(view.detail_focus[0].is_focused(window));
                assert_eq!(view.row_count(0), 1);
            })
        });
        vcx.simulate_keystrokes("enter");
        vcx.update(|_, app| {
            let item = app.read_from_clipboard().expect("copied synthetic ID");
            assert_eq!(item.text().as_deref(), Some(exact.as_str()));
        });
        vcx.simulate_keystrokes("escape");
        vcx.update(|window, app| {
            view.read_with(app, |view, _| {
                assert!(view.list_focus[0].is_focused(window));
                assert!(view.selected[0].is_none());
                assert_eq!(view.queries, ["точный-id", ""]);
            })
        });
    }

    #[gpui::test]
    fn u06_scale_keeps_virtual_rows_and_distinct_anchors(cx: &mut TestAppContext) {
        let (view, vcx, models) = mount_snapshot(cx, fixture(250), 250);
        models.set_offset(point(px(0.), px(-178.)));
        let (model_anchor, limit_anchor) = vcx.update(|window, app| {
            view.update(app, |view, cx| {
                view.scope = LimitScope::Accounts;
                view.apply(
                    Snapshot {
                        accounts: Some(Ok(AccountQuotas {
                            accounts: (0..124)
                                .map(|i| AccountQuota {
                                    provider: "codex".into(),
                                    connection_id: format!("synthetic-{i:03}"),
                                    status: "unknown".into(),
                                    reading: None,
                                    is_active: true,
                                })
                                .collect(),
                            connection_error: None,
                        })),
                        ..Default::default()
                    },
                    cx,
                );
                view.account_scroll
                    .0
                    .borrow()
                    .base_handle
                    .set_offset(point(px(0.), px(-322.)));
                let a = view.anchors();
                view.queries[1] = "synthetic".into();
                view.filter_limits();
                view.tab = Tab::Limits;
                window.set_rem_size(px(24.));
                cx.notify();
                (a[0].clone(), a[1].clone())
            })
        });
        assert!(model_anchor.is_some() && limit_anchor.is_some());
        vcx.simulate_resize(size(px(1024.), px(700.)));
        draw_one_frame(vcx);
        vcx.update(|_, app| {
            view.read_with(app, |view, _| {
                assert_eq!(view.row_height, 48.);
                let anchors = view.anchors();
                assert_eq!(anchors[0], model_anchor);
                assert_eq!(anchors[1], limit_anchor);
                assert!(
                    view.account_scroll
                        .0
                        .borrow()
                        .base_handle
                        .bounds()
                        .size
                        .height
                        >= px(96.)
                );
                assert_eq!(view.queries, ["", "synthetic"]);
            })
        });
    }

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
            accounts: Default::default(),
        }];
        let rows = model_rows(&answer, &matrix);
        assert_eq!(rows.len(), 2);
        // Deterministic order, and the provider's sync time on every row.
        assert_eq!(rows[0].model, "llama-3.3-70b");
        assert_eq!(rows[0].context_length, None);
        assert_eq!(rows[1].model, "qwen-3.8");
        assert_eq!(rows[1].context_length, Some(131072));
        assert!(rows.iter().all(|row| row.support == Support::Listed));
        assert_eq!(rows[0].catalog_at.as_deref(), Some("2026-12-11 04:00:00"));
    }

    #[test]
    fn mixed_catalogue_keeps_per_model_as_of_freshness_and_provider_support_separate() {
        // Same synthetic payload as desktop/ui/tests/normal-parity.test.mjs.
        let answer = catalog(
            r#"{"providers":[
                {"provider":"example","count":5,"fetched_at":"2026-12-14 10:00:00","models":[
                    {"id":"m-fresh","context_length":32768,"connection_id":"c1","support":"supported","freshness":"fresh","source":null,"as_of":"2026-12-14 09:59:00","last_seen":1797242340,"stale_at":null},
                    {"id":"m-stale","context_length":null,"connection_id":"c1","support":"supported","freshness":"stale","source":null,"as_of":"2026-12-01 08:00:00","last_seen":1796112000,"stale_at":"2026-12-10 12:00:00","misses":2,"reason":"two_consecutive_misses"},
                    {"id":"m-fallback","context_length":4096,"connection_id":"","support":"unknown","freshness":"unknown","source":null,"as_of":null,"last_seen":null,"stale_at":null},
                    {"id":"m-empty-asof","context_length":8192,"connection_id":"c1","support":"supported","freshness":"fresh","source":null,"as_of":"","stale_at":null},
                    {"id":"m-bool-stale","context_length":2048,"connection_id":"c2","support":"supported","stale":true}
                ]},
                {"provider":"needs-key","count":1,"fetched_at":null,"models":[
                    {"id":"m-needs","context_length":null,"connection_id":"","support":"unknown","freshness":"stale","as_of":"2026-11-30 00:00:00","stale_at":"2026-12-10 00:00:00"}
                ]},
                {"provider":"unsupported","count":1,"fetched_at":"2026-12-14 10:00:00","models":[
                    {"id":"m-unsupported","context_length":null,"connection_id":"","support":"supported","freshness":"fresh","as_of":"2026-12-14 10:00:00","stale_at":null}
                ]}
            ]}"#,
        );
        let matrix = vec![
            MatrixEntry {
                id: "example".to_string(),
                name: String::new(),
                format: "openai".to_string(),
                models: 5,
                served: true,
                reason: "served".to_string(),
                last_probe: None,
                accounts: Default::default(),
            },
            MatrixEntry {
                id: "needs-key".to_string(),
                name: String::new(),
                format: "openai".to_string(),
                models: 1,
                served: false,
                reason: "needs_key".to_string(),
                last_probe: None,
                accounts: Default::default(),
            },
            MatrixEntry {
                id: "unsupported".to_string(),
                name: String::new(),
                format: "openai".to_string(),
                models: 1,
                served: false,
                reason: "not_a_chat_api".to_string(),
                last_probe: None,
                accounts: Default::default(),
            },
        ];
        let rows = model_rows(&answer, &matrix);
        assert_eq!(rows.len(), 7);
        let at = |provider: &str, model: &str| {
            rows.iter()
                .position(|row| row.provider == provider && row.model == model)
                .unwrap_or_else(|| panic!("missing synthetic row {provider}/{model}"))
        };

        let fresh = &rows[at("example", "m-fresh")];
        assert_eq!(fresh.catalog_at.as_deref(), Some("2026-12-14 09:59:00"));
        assert_eq!(fresh.freshness, Freshness::Fresh);
        assert_eq!(fresh.support, Support::Listed);

        let stale = &rows[at("example", "m-stale")];
        assert_eq!(stale.catalog_at.as_deref(), Some("2026-12-01 08:00:00"));
        assert_eq!(stale.freshness, Freshness::Stale);
        assert_eq!(
            stale.support,
            Support::Listed,
            "stale freshness is not provider unsupported support"
        );

        let fallback = &rows[at("example", "m-fallback")];
        assert_eq!(fallback.catalog_at.as_deref(), Some("2026-12-14 10:00:00"));
        assert_eq!(fallback.freshness, Freshness::Unknown);
        assert_eq!(fallback.support, Support::Listed);

        let empty = &rows[at("example", "m-empty-asof")];
        assert_eq!(empty.catalog_at.as_deref(), Some("2026-12-14 10:00:00"));
        assert_eq!(empty.freshness, Freshness::Fresh);

        let bool_stale = &rows[at("example", "m-bool-stale")];
        assert_eq!(
            bool_stale.catalog_at.as_deref(),
            Some("2026-12-14 10:00:00")
        );
        assert_eq!(bool_stale.freshness, Freshness::Stale);

        let needs = &rows[at("needs-key", "m-needs")];
        assert_eq!(needs.catalog_at.as_deref(), Some("2026-11-30 00:00:00"));
        assert_eq!(needs.freshness, Freshness::Stale);
        assert_eq!(needs.support, Support::NeedsKey);

        let unsupported = &rows[at("unsupported", "m-unsupported")];
        assert_eq!(
            unsupported.catalog_at.as_deref(),
            Some("2026-12-14 10:00:00")
        );
        assert_eq!(unsupported.freshness, Freshness::Fresh);
        assert_eq!(unsupported.support, Support::Unsupported);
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
            accounts: Default::default(),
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
            accounts: Default::default(),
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
            accounts: Default::default(),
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
            accounts: Default::default(),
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
        // The provider feed has no reading; exact account readings are independent.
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
        assert_eq!(rows[0].reason.label(), "нет замера провайдера");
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

    /// The viewport of the headless frame probe.
    const D03_VIEWPORT_WIDTH: f32 = 1280.0;
    const D03_VIEWPORT_HEIGHT: f32 = 860.0;
    /// The height of one catalogue row in the current render.
    const D03_MODEL_ROW_HEIGHT: f32 = 32.0;
    /// Fixed overscan reserve allowed on top of the rows that fit.
    const D03_ROW_RESERVE: usize = 32;
    const D03_SIZES: [usize; 3] = [250, 2_414, 10_000];
    const D03_REPEATS: usize = 5;

    const FIXTURE_PROVIDERS: [&str; 12] = [
        "fixture-alpha",
        "fixture-beta",
        "fixture-gamma",
        "fixture-delta",
        "fixture-epsilon",
        "fixture-zeta",
        "fixture-eta",
        "fixture-theta",
        "fixture-iota",
        "fixture-kappa",
        "fixture-lambda",
        "fixture-mu",
    ];

    /// One in-memory snapshot of all four reads the screen makes.
    struct FixtureData {
        catalog: CatalogResponse,
        providers: ProviderCatalog,
        quota: QuotaResponse,
        connections: ConnectionsResponse,
    }

    /// Deterministic synthetic data: 250 / 2 414 / 10 000 models, shared ids
    /// across two providers, a long Unicode id, missing fields, 124
    /// connections, 108 quota readings (some with two windows) and one
    /// provider without a catalogue. No network, no real data, no secrets.
    fn fixture(total: usize) -> FixtureData {
        let mut catalog_providers = Vec::with_capacity(FIXTURE_PROVIDERS.len());
        let base = total / FIXTURE_PROVIDERS.len();
        let extra = total % FIXTURE_PROVIDERS.len();
        for (p, provider) in FIXTURE_PROVIDERS.iter().enumerate() {
            let count = base + usize::from(p < extra);
            let mut models = Vec::with_capacity(count);
            for m in 0..count {
                let id = if m == 0 && (p == 0 || p == 1) {
                    "fixture/shared/model-alpha".to_string()
                } else if m == 1 && p == 0 {
                    "fixture/длинное-имя-模型-🚀-معرف-abcdefghijklmnopqrstuvwxyz-0123456789"
                        .to_string()
                } else {
                    format!("fixture/{provider}/model-{m:05}")
                };
                models.push(CatalogModel {
                    id,
                    context_length: if m % 7 == 0 { None } else { Some(131_072) },
                    connection_id: if m % 11 == 0 {
                        String::new()
                    } else {
                        format!("fixture-conn-{:03}", p + 1)
                    },
                    as_of: None,
                    freshness: String::new(),
                    stale_at: None,
                    stale: None,
                });
            }
            catalog_providers.push(CatalogProvider {
                provider: (*provider).to_string(),
                count: models.len(),
                fetched_at: if p == 5 {
                    None
                } else {
                    Some("2026-12-14 10:00:00".to_string())
                },
                models,
            });
        }
        let catalog = CatalogResponse {
            providers: catalog_providers,
        };

        let mut matrix = Vec::with_capacity(FIXTURE_PROVIDERS.len() + 1);
        for (p, provider) in FIXTURE_PROVIDERS.iter().enumerate() {
            matrix.push(MatrixEntry {
                id: (*provider).to_string(),
                name: format!("Fixture {p}"),
                format: "openai".to_string(),
                models: catalog.providers[p].count,
                served: p != 8,
                reason: if p == 8 { "not_a_chat_api" } else { "served" }.to_string(),
                last_probe: None,
                accounts: Default::default(),
            });
        }
        matrix.push(MatrixEntry {
            id: "fixture-nolist".to_string(),
            name: "Fixture NoList".to_string(),
            format: "openai".to_string(),
            models: 4,
            served: false,
            reason: "needs_key".to_string(),
            last_probe: None,
            accounts: Default::default(),
        });
        let providers = ProviderCatalog {
            providers: Vec::new(),
            matrix,
        };

        let connections = ConnectionsResponse {
            connections: (0..124usize)
                .map(|n| Connection {
                    id: format!("fixture-conn-{:03}", n + 1),
                    provider: FIXTURE_PROVIDERS[n % FIXTURE_PROVIDERS.len()].to_string(),
                    name: format!("Fixture Account {:03}", n + 1),
                    auth_type: if n % 9 == 0 { "oauth" } else { "apikey" }.to_string(),
                    is_active: n % 17 != 0,
                    priority: n as i64,
                    expires_at: None,
                    test_status: None,
                    last_error: None,
                    has_credential: n % 13 != 0,
                    servable: true,
                })
                .collect(),
            connection_error: None,
        };

        let states = [
            "available",
            "exhausted",
            "credits_required",
            "needs_key",
            "unknown",
        ];
        let mut readings = Vec::with_capacity(108);
        for n in 0..88usize {
            let state = states[n % states.len()];
            let reading = QuotaReading {
                provider: FIXTURE_PROVIDERS[n % FIXTURE_PROVIDERS.len()].to_string(),
                connection_id: format!("fixture-conn-{:03}", (n % 124) + 1),
                window: "rate_limit".to_string(),
                state: state.to_string(),
                remaining_percentage: if n % 5 == 4 {
                    None
                } else {
                    Some((n % 101) as f64)
                },
                exhausted: state == "exhausted",
                resets_at: if n % 3 == 0 {
                    None
                } else {
                    Some("2026-12-14T15:00:00Z".to_string())
                },
                detail: if state == "exhausted" {
                    Some(
                        r#"{"state":"exhausted","detail":"{\"error\":{\"message\":\"fixture limit reached\"}}"}"#
                            .to_string(),
                    )
                } else {
                    None
                },
                measured_at: if n % 4 == 0 {
                    None
                } else {
                    Some("2026-12-14 10:00:00".to_string())
                },
                stale: n % 11 == 0,
            };
            if n < 20 {
                let mut daily = reading.clone();
                daily.window = "daily".to_string();
                daily.state = "available".to_string();
                daily.exhausted = false;
                daily.stale = false;
                daily.remaining_percentage = Some((n % 101) as f64);
                readings.push(daily);
            }
            readings.push(reading);
        }
        let quota = QuotaResponse {
            providers: readings,
        };

        FixtureData {
            catalog,
            providers,
            quota,
            connections,
        }
    }

    /// Match the shell's bounded, non-scrolling content branch.
    struct D03Harness(Entity<ModelsLimitsView>);

    impl Render for D03Harness {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            div().size_full().flex().flex_col().child(
                div()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .overflow_hidden()
                    .child(self.0.clone()),
            )
        }
    }

    /// Apply an in-memory snapshot through the production path before measuring the frame.
    fn mount_fixture(
        cx: &mut TestAppContext,
        catalogue_size: usize,
    ) -> (
        Entity<ModelsLimitsView>,
        &mut VisualTestContext,
        ScrollHandle,
    ) {
        mount_snapshot(cx, fixture(catalogue_size), catalogue_size)
    }

    fn mount_snapshot(
        cx: &mut TestAppContext,
        data: FixtureData,
        catalogue_size: usize,
    ) -> (
        Entity<ModelsLimitsView>,
        &mut VisualTestContext,
        ScrollHandle,
    ) {
        let (view, scroll) = cx.update(|app| {
            let view = app.new(ModelsLimitsView::new);
            let scroll = view.update(app, |view, cx| {
                probe::reset();
                view.apply(
                    Snapshot {
                        catalog: Some(Ok(data.catalog)),
                        providers: Some(Ok(data.providers)),
                        quota: Some(Ok(data.quota)),
                        connections: Some(Ok(data.connections)),
                        ..Default::default()
                    },
                    cx,
                );
                assert_eq!(
                    probe::data_builds(),
                    1,
                    "snapshot builds the catalogue once"
                );
                assert_eq!(view.catalog_models, catalogue_size);
                assert_eq!(view.tab, Tab::Models);
                view.model_scroll.0.borrow().base_handle.clone()
            });
            (view, scroll)
        });
        let harness_view = view.clone();
        let (_, vcx) = cx.add_window_view(move |_window, _cx| D03Harness(harness_view));
        vcx.simulate_resize(size(px(D03_VIEWPORT_WIDTH), px(D03_VIEWPORT_HEIGHT)));
        draw_one_frame(vcx);
        (view, vcx, scroll)
    }

    /// Draw exactly one frame through gpui's window path.
    fn draw_one_frame(cx: &mut VisualTestContext) {
        cx.update(|window, _| window.refresh());
    }

    /// One scroll-wheel movement and the frame it causes.
    struct ScrollFrame {
        render_calls: usize,
        data_builds: usize,
        rows_built: usize,
        moved: bool,
        first_offset: gpui::Pixels,
        last_offset: gpui::Pixels,
        last_row: usize,
        elapsed: std::time::Duration,
    }

    fn scroll_one_frame(cx: &mut VisualTestContext, scroll: &ScrollHandle) -> ScrollFrame {
        probe::reset();
        let first_offset = scroll.offset().y;
        let start = Instant::now();
        cx.simulate_event(ScrollWheelEvent {
            position: scroll.bounds().center(),
            delta: ScrollDelta::Pixels(point(px(0.0), px(-320.0))),
            ..Default::default()
        });
        // The input dispatch normally repaints the dirty window; if a gpui
        // build only invalidates it, force the frame so the measurement still
        // covers the movement's frame.
        if probe::render_calls() == 0 {
            draw_one_frame(cx);
        }
        ScrollFrame {
            render_calls: probe::render_calls(),
            data_builds: probe::data_builds(),
            rows_built: probe::frame_rows_built(),
            moved: scroll.offset().y < first_offset,
            first_offset,
            last_offset: scroll.offset().y,
            last_row: probe::last_row(),
            elapsed: start.elapsed(),
        }
    }

    /// A 10 000-row catalogue must not build all its rows
    /// for a 1280×860 viewport.
    #[gpui::test]
    fn d03_large_catalogue_builds_only_bounded_model_rows(cx: &mut TestAppContext) {
        let viewport_rows = (D03_VIEWPORT_HEIGHT / D03_MODEL_ROW_HEIGHT).ceil() as usize;
        let max_rows = viewport_rows + D03_ROW_RESERVE;
        for total in [10_000usize, 2_414, 250] {
            let (_root, vcx, _scroll) = mount_fixture(cx, total);
            probe::reset();
            draw_one_frame(vcx);
            let built = probe::frame_rows_built();
            assert!(
                probe::last_row() > 0,
                "the viewport must build more than the sizing row"
            );
            assert_eq!(
                probe::data_builds(),
                0,
                "the frame uses the prepared snapshot"
            );
            println!(
                "D03 regression size={total} frame_rows_built={built} viewport_rows={viewport_rows} max_allowed={max_rows}"
            );
            assert!(
                built <= max_rows,
                "size={total}: one frame built {built} model rows for a {D03_VIEWPORT_HEIGHT:.0}px viewport; at most {max_rows} (viewport {viewport_rows} + reserve {D03_ROW_RESERVE}) should be materialised"
            );
        }
    }

    /// A scroll movement must repaint without
    /// rebuilding the catalogue data on every frame.
    #[gpui::test]
    fn d03_scroll_movement_does_not_rebuild_catalogue_data(cx: &mut TestAppContext) {
        let (_root, vcx, scroll) = mount_fixture(cx, 2_414);
        probe::reset();
        draw_one_frame(vcx);
        let first_render_calls = probe::render_calls();
        let first_data_builds = probe::data_builds();
        assert_eq!(first_render_calls, 1, "the baseline frame renders once");
        assert_eq!(
            first_data_builds, 0,
            "the baseline frame uses the once-built snapshot"
        );
        let previous_last_row = probe::last_row();

        let frame = scroll_one_frame(vcx, &scroll);
        println!(
            "D03 scroll render_calls={} data_builds={} rows_built={} scroll_moved={} offset={:?}->{:?} last_row={}→{} elapsed_us={}",
            frame.render_calls,
            frame.data_builds,
            frame.rows_built,
            frame.moved,
            frame.first_offset,
            frame.last_offset,
            previous_last_row,
            frame.last_row,
            frame.elapsed.as_micros()
        );
        assert!(
            frame.moved,
            "the scroll wheel must move the scroll container"
        );
        assert!(
            frame.last_row > previous_last_row,
            "scroll must materialise newly visible rows"
        );
        assert!(
            frame.rows_built
                <= (D03_VIEWPORT_HEIGHT / D03_MODEL_ROW_HEIGHT).ceil() as usize + D03_ROW_RESERVE
        );
        assert!(
            frame.render_calls >= 1,
            "the scroll movement must repaint the screen"
        );
        assert_eq!(
            frame.data_builds, 0,
            "one scroll movement must not rebuild the catalogue rows (model_rows called {} times)",
            frame.data_builds
        );
    }

    #[gpui::test]
    fn d03_tabs_keep_offsets_and_count_only_published_models(cx: &mut TestAppContext) {
        let mut data = fixture(2_286);
        data.catalog.providers[0].count += 128;
        let (view, vcx, models) = mount_snapshot(cx, data, 2_286);
        let model_frame = scroll_one_frame(vcx, &models);
        assert!(model_frame.moved);

        let switch = |vcx: &mut VisualTestContext, tab| {
            vcx.update(|_, app| {
                view.update(app, |view, cx| {
                    view.tab = tab;
                    view.scope = LimitScope::Linked;
                    cx.notify();
                    view.limits_scroll.0.borrow().base_handle.clone()
                })
            })
        };
        let limits = switch(vcx, Tab::Limits);
        assert_eq!(limits.offset().y, px(0.0));
        assert!(scroll_one_frame(vcx, &limits).moved);
        let limits_frame = scroll_one_frame(vcx, &limits);
        assert!(limits_frame.moved);
        assert_ne!(limits_frame.last_offset, model_frame.last_offset);
        assert_eq!(
            limits_frame.rows_built, 0,
            "no model rows on the Limits tab"
        );

        switch(vcx, Tab::Models);
        assert_eq!(models.offset().y, model_frame.last_offset);
        switch(vcx, Tab::Limits);
        assert_eq!(limits.offset().y, limits_frame.last_offset);
        println!("U03 count: 2286 catalog models vs 2414 reported; both tabs retain their offsets");
    }

    /// Measurements for D03: 250 / 2 414 / 10 000 rows, five repeats each,
    /// with the data-only (headless) cost kept separate from a painted frame.
    #[gpui::test]
    fn d03_measure_catalogue_rows_250_2414_10000(cx: &mut TestAppContext) {
        for total in D03_SIZES {
            let data = fixture(total);
            for repeat in 1..=D03_REPEATS {
                probe::reset();
                let start = Instant::now();
                let rows = model_rows(&data.catalog, &data.providers.matrix);
                let elapsed = start.elapsed();
                println!(
                    "D03 size={total} repeat={repeat} kind=headless data_rows={} data_builds={} elapsed_us={}",
                    rows.len(),
                    probe::data_builds(),
                    elapsed.as_micros()
                );
            }

            let (_root, vcx, scroll) = mount_fixture(cx, total);
            // Warm-up frame: one-time layout caches must not skew repeat 1.
            draw_one_frame(vcx);
            for repeat in 1..=D03_REPEATS {
                probe::reset();
                let start = Instant::now();
                draw_one_frame(vcx);
                let elapsed = start.elapsed();
                println!(
                    "D03 size={total} repeat={repeat} kind=frame frame_rows_built={} data_builds={} render_calls={} elapsed_us={}",
                    probe::frame_rows_built(),
                    probe::data_builds(),
                    probe::render_calls(),
                    elapsed.as_micros()
                );
            }
            for repeat in 1..=D03_REPEATS {
                let scroll_frame = scroll_one_frame(vcx, &scroll);
                assert!(scroll_frame.moved && scroll_frame.last_row > 0);
                assert_eq!(scroll_frame.data_builds, 0);
                println!(
                    "D03 size={total} repeat={repeat} kind=scroll_frame frame_rows_built={} data_builds={} render_calls={} scroll_moved={} elapsed_us={}",
                    scroll_frame.rows_built,
                    scroll_frame.data_builds,
                    scroll_frame.render_calls,
                    scroll_frame.moved,
                    scroll_frame.elapsed.as_micros()
                );
            }
        }
    }

    fn d09_top_index(offset: gpui::Pixels) -> usize {
        ((-offset / px(ROW_HEIGHT)).floor().max(0.0)) as usize
    }

    fn d09_model_anchor(
        view: &ModelsLimitsView,
        handle: &ScrollHandle,
    ) -> (usize, (String, String), gpui::Pixels) {
        let offset = handle.offset().y;
        let top = d09_top_index(offset);
        let index = view
            .model_indices
            .get(top)
            .copied()
            .expect("model row at top");
        let row = &view.models[index];
        (
            top,
            (row.provider.clone(), row.model.clone()),
            offset + px(ROW_HEIGHT) * top,
        )
    }

    fn d09_limits_anchor(
        view: &ModelsLimitsView,
        handle: &ScrollHandle,
    ) -> (usize, (String, String, String), gpui::Pixels) {
        let offset = handle.offset().y;
        let top = d09_top_index(offset);
        let index = view
            .quota_indices
            .get(top)
            .copied()
            .expect("quota row at top");
        let row = &view.quotas[index];
        (
            top,
            (
                row.provider.clone(),
                row.connection_id.clone(),
                row.window.clone(),
            ),
            offset + px(ROW_HEIGHT) * top,
        )
    }

    fn d09_apply(view: &Entity<ModelsLimitsView>, vcx: &mut VisualTestContext, data: FixtureData) {
        vcx.update(|_, app| {
            view.update(app, |view, cx| {
                view.apply(
                    Snapshot {
                        catalog: Some(Ok(data.catalog)),
                        providers: Some(Ok(data.providers)),
                        quota: Some(Ok(data.quota)),
                        connections: Some(Ok(data.connections)),
                        ..Default::default()
                    },
                    cx,
                );
            });
        });
    }

    fn d09_switch(view: &Entity<ModelsLimitsView>, vcx: &mut VisualTestContext, tab: Tab) {
        vcx.update(|_, app| {
            view.update(app, |view, cx| {
                view.tab = tab;
                view.scope = LimitScope::Linked;
                cx.notify();
            });
        });
        draw_one_frame(vcx);
    }

    fn d09_quota_reading(provider: &str, connection: &str, window: &str) -> QuotaReading {
        QuotaReading {
            provider: provider.to_string(),
            connection_id: connection.to_string(),
            window: window.to_string(),
            state: "available".to_string(),
            remaining_percentage: Some(50.0),
            exhausted: false,
            resets_at: None,
            detail: None,
            measured_at: None,
            stale: false,
        }
    }

    /// 60 quota rows across six platforms, every platform reusing the same
    /// connection ids (c00..c09), plus a tiny two-platform catalogue.
    fn d09_limits_fixture(readings: Vec<QuotaReading>) -> FixtureData {
        let mut providers = Vec::new();
        for p in ["m-alpha", "m-beta"] {
            let models = (0..30)
                .map(|m| CatalogModel {
                    id: format!("shared-model-{m:02}"),
                    context_length: Some(4096),
                    connection_id: format!("shared-{p}"),
                    as_of: None,
                    freshness: String::new(),
                    stale_at: None,
                    stale: None,
                })
                .collect::<Vec<_>>();
            providers.push(CatalogProvider {
                provider: p.to_string(),
                count: 30,
                fetched_at: Some("2026-12-14 10:00:00".to_string()),
                models,
            });
        }
        FixtureData {
            catalog: CatalogResponse { providers },
            providers: ProviderCatalog::default(),
            quota: QuotaResponse {
                providers: readings,
            },
            connections: ConnectionsResponse::default(),
        }
    }

    fn d09_base_readings() -> Vec<QuotaReading> {
        let mut rows = Vec::new();
        for p in 0..6 {
            for c in 0..10 {
                rows.push(d09_quota_reading(
                    &format!("p{p:02}"),
                    &format!("c{c:02}"),
                    "rate_limit",
                ));
            }
        }
        rows
    }

    /// The Models tab keeps the top (provider, model) and intra-row offset
    /// across apply: an insertion above shifts the index, deleting the anchor
    /// picks the next key, and equal model ids on two platforms stay distinct.
    #[gpui::test]
    fn d09_models_anchor_survives_apply_insert_above_and_delete_neighbor(cx: &mut TestAppContext) {
        let (view, vcx, scroll) = mount_fixture(cx, 250);
        let target_key = (
            "fixture-beta".to_string(),
            "fixture/shared/model-alpha".to_string(),
        );
        let target_index = vcx.update(|_, app| {
            view.read_with(app, |view, _| {
                let beta = view
                    .model_indices
                    .iter()
                    .position(|&i| {
                        view.models[i].provider == target_key.0
                            && view.models[i].model == target_key.1
                    })
                    .expect("shared beta row");
                let alpha = view
                    .model_indices
                    .iter()
                    .position(|&i| {
                        view.models[i].provider == "fixture-alpha"
                            && view.models[i].model == target_key.1
                    })
                    .expect("same id on the alpha platform");
                assert_ne!(
                    beta, alpha,
                    "fixture must hold the same id on two platforms"
                );
                beta
            })
        });
        scroll.set_offset(point(
            px(0.0),
            px(-((target_index as f32) * ROW_HEIGHT + 18.0)),
        ));
        draw_one_frame(vcx);
        let before =
            vcx.update(|_, app| view.read_with(app, |view, _| d09_model_anchor(view, &scroll)));
        assert_eq!(before.0, target_index);
        assert_eq!(before.1, target_key);
        assert_eq!(before.2, px(-18.0));

        // A model inserted above the anchor must not move the visible top.
        let mut inserted = fixture(250);
        let alpha = inserted
            .catalog
            .providers
            .iter_mut()
            .find(|provider| provider.provider == "fixture-alpha")
            .expect("fixture-alpha");
        alpha.models.push(CatalogModel {
            id: "fixture/aaa-inserted-above".to_string(),
            context_length: Some(4096),
            connection_id: "fixture-conn-001".to_string(),
            as_of: None,
            freshness: String::new(),
            stale_at: None,
            stale: None,
        });
        alpha.count += 1;
        d09_apply(&view, vcx, inserted);
        draw_one_frame(vcx);
        let after_insert =
            vcx.update(|_, app| view.read_with(app, |view, _| d09_model_anchor(view, &scroll)));
        assert_eq!(
            after_insert.1, target_key,
            "insertion above keeps the top (provider, model), not the equal id on alpha"
        );
        assert_eq!(after_insert.0, target_index + 1);
        assert_eq!(after_insert.2, px(-18.0), "intra-row offset is preserved");
        assert_eq!(
            scroll.offset().y,
            px(-(((target_index + 1) as f32) * ROW_HEIGHT + 18.0))
        );

        let expected_neighbor = vcx.update(|_, app| {
            view.read_with(app, |view, _| {
                let pos = view
                    .model_indices
                    .iter()
                    .position(|&i| {
                        view.models[i].provider == target_key.0
                            && view.models[i].model == target_key.1
                    })
                    .expect("anchor before deletion");
                let neighbor = view
                    .model_indices
                    .get(pos + 1)
                    .copied()
                    .unwrap_or_else(|| view.model_indices[pos - 1]);
                (
                    view.models[neighbor].provider.clone(),
                    view.models[neighbor].model.clone(),
                )
            })
        });

        // Deleting the anchor picks the nearest neighbor (next key).
        let mut deleted = fixture(250);
        let beta = deleted
            .catalog
            .providers
            .iter_mut()
            .find(|provider| provider.provider == "fixture-beta")
            .expect("fixture-beta");
        let before_len = beta.models.len();
        beta.models
            .retain(|model| model.id != "fixture/shared/model-alpha");
        assert_eq!(beta.models.len(), before_len - 1);
        beta.count = beta.models.len();
        d09_apply(&view, vcx, deleted);
        draw_one_frame(vcx);
        let after_delete =
            vcx.update(|_, app| view.read_with(app, |view, _| d09_model_anchor(view, &scroll)));
        assert_eq!(
            after_delete.1, expected_neighbor,
            "removing the anchor falls to the next key"
        );
        assert_eq!(after_delete.2, px(-18.0), "neighbor keeps intra-row offset");
    }

    /// The Limits tab keeps its own top key and offset across apply when rows
    /// are inserted above or the anchor is deleted, even with equal
    /// connection/window ids on different platforms; the Models handle stays
    /// independent on the same apply.
    #[gpui::test]
    fn d09_limits_and_models_anchors_restore_separately(cx: &mut TestAppContext) {
        let data = d09_limits_fixture(d09_base_readings());
        let (view, vcx, models_scroll) = mount_snapshot(cx, data, 60);
        let limits_scroll = vcx.update(|_, app| {
            view.read_with(app, |view, _| {
                view.limits_scroll.0.borrow().base_handle.clone()
            })
        });
        d09_switch(&view, vcx, Tab::Limits);

        let model_target = ("m-beta".to_string(), "shared-model-00".to_string());
        let model_index = vcx.update(|_, app| {
            view.read_with(app, |view, _| {
                view.model_indices
                    .iter()
                    .position(|&i| {
                        view.models[i].provider == model_target.0
                            && view.models[i].model == model_target.1
                    })
                    .expect("model target")
            })
        });
        models_scroll.set_offset(point(
            px(0.0),
            px(-((model_index as f32) * ROW_HEIGHT + 18.0)),
        ));

        let limits_index = 20usize;
        limits_scroll.set_offset(point(
            px(0.0),
            px(-((limits_index as f32) * ROW_HEIGHT + 18.0)),
        ));
        draw_one_frame(vcx);
        let limits_before = vcx.update(|_, app| {
            view.read_with(app, |view, _| d09_limits_anchor(view, &limits_scroll))
        });
        assert_eq!(limits_before.0, limits_index);
        assert_eq!(
            limits_before.1,
            (
                "p02".to_string(),
                "c00".to_string(),
                "rate_limit".to_string()
            )
        );
        assert_eq!(limits_before.2, px(-18.0));
        let models_before = vcx
            .update(|_, app| view.read_with(app, |view, _| d09_model_anchor(view, &models_scroll)));
        assert_eq!(models_before.1, model_target);
        assert_eq!(models_before.2, px(-18.0));

        // Insert a quota row above the anchor and a model above its anchor in
        // one apply while the Limits tab is active.
        let mut inserted_rows = d09_base_readings();
        inserted_rows.push(d09_quota_reading("p00", "c00", "aaa"));
        let mut next = d09_limits_fixture(inserted_rows);
        let alpha = next
            .catalog
            .providers
            .iter_mut()
            .find(|provider| provider.provider == "m-alpha")
            .expect("m-alpha");
        alpha.models.push(CatalogModel {
            id: "aaa-inserted-above".to_string(),
            context_length: Some(4096),
            connection_id: "shared-m-alpha".to_string(),
            as_of: None,
            freshness: String::new(),
            stale_at: None,
            stale: None,
        });
        alpha.count += 1;
        d09_apply(&view, vcx, next);
        draw_one_frame(vcx);

        let limits_after_insert = vcx.update(|_, app| {
            view.read_with(app, |view, _| d09_limits_anchor(view, &limits_scroll))
        });
        assert_eq!(
            limits_after_insert.1, limits_before.1,
            "Limits keeps the top (provider, connection, window) after insertion above"
        );
        assert_eq!(limits_after_insert.0, limits_index + 1);
        assert_eq!(limits_after_insert.2, px(-18.0));
        assert_eq!(
            limits_scroll.offset().y,
            px(-(((limits_index + 1) as f32) * ROW_HEIGHT + 18.0))
        );
        let models_after_insert = vcx
            .update(|_, app| view.read_with(app, |view, _| d09_model_anchor(view, &models_scroll)));
        assert_eq!(
            models_after_insert.1, model_target,
            "the Models handle is restored independently while Limits is active"
        );
        assert_eq!(models_after_insert.0, model_index + 1);
        assert_eq!(models_after_insert.2, px(-18.0));

        // Deleting the limits anchor falls to the next key, not the equal
        // connection/window id on p00 or another platform.
        let mut deleted_rows: Vec<QuotaReading> = d09_base_readings()
            .into_iter()
            .filter(|row| {
                !(row.provider == "p02" && row.connection_id == "c00" && row.window == "rate_limit")
            })
            .collect();
        deleted_rows.push(d09_quota_reading("p00", "c00", "aaa"));
        let next = d09_limits_fixture(deleted_rows);
        d09_apply(&view, vcx, next);
        draw_one_frame(vcx);
        let limits_after_delete = vcx.update(|_, app| {
            view.read_with(app, |view, _| d09_limits_anchor(view, &limits_scroll))
        });
        assert_eq!(
            limits_after_delete.1,
            (
                "p02".to_string(),
                "c01".to_string(),
                "rate_limit".to_string()
            ),
            "removing the limits anchor falls to the next quota key"
        );
        assert_eq!(limits_after_delete.0, limits_index + 1);
        assert_eq!(limits_after_delete.2, px(-18.0));

        // Switching tabs does not disturb either preserved position.
        d09_switch(&view, vcx, Tab::Models);
        let models_after_switch = vcx
            .update(|_, app| view.read_with(app, |view, _| d09_model_anchor(view, &models_scroll)));
        assert_eq!(models_after_switch.1, model_target);
        assert_eq!(models_after_switch.2, px(-18.0));
        d09_switch(&view, vcx, Tab::Limits);
        let limits_after_switch = vcx.update(|_, app| {
            view.read_with(app, |view, _| d09_limits_anchor(view, &limits_scroll))
        });
        assert_eq!(limits_after_switch.1, limits_after_delete.1);
        assert_eq!(limits_after_switch.2, px(-18.0));
    }

    /// Anchor bookkeeping lives in apply, not in render: one scroll step
    /// still builds only the visible window and never rebuilds model_rows.
    #[gpui::test]
    fn d09_scroll_keeps_virtualization_and_cached_data(cx: &mut TestAppContext) {
        let (_root, vcx, scroll) = mount_fixture(cx, 2_414);
        probe::reset();
        draw_one_frame(vcx);
        assert_eq!(probe::data_builds(), 0);
        let frame = scroll_one_frame(vcx, &scroll);
        assert!(frame.moved, "the scroll wheel must move the list");
        assert!(frame.render_calls >= 1, "the scroll step must repaint");
        assert_eq!(
            frame.data_builds, 0,
            "scrolling must not rebuild the catalogue rows"
        );
        let max_rows =
            (D03_VIEWPORT_HEIGHT / D03_MODEL_ROW_HEIGHT).ceil() as usize + D03_ROW_RESERVE;
        assert!(
            frame.rows_built <= max_rows,
            "scroll built {} rows, at most {max_rows} allowed",
            frame.rows_built
        );
        assert!(
            frame.last_row > 0,
            "the visible window must be materialised"
        );
    }
}
