//! Состояние шлюза, снимки квот аккаунтов и активность за 24 часа.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gpui::prelude::*;
use gpui::{
    AnyElement, App, Context, Entity, FontWeight, IntoElement, Render, SharedString, Task, Timer,
    Window, div, px,
};

use crate::api::{self, AccountQuota, AccountQuotas, ApiError, Overview, UsageSeries};
use crate::theme;
use crate::widgets::{self, ChartMark, ChartPoint, ChartSeries, TimeChartOptions};

const CHART_HEIGHT: f32 = 184.0;

/// How often a visible Overview asks the gateway again.
const POLL_INTERVAL: Duration = Duration::from_secs(60);

/// A callback that moves the shell to another section.
///
/// Navigation belongs to the shell, not to the screen: the Overview calls the
/// callback with the period it is showing (24 hours), so Usage opens on the
/// same window, and with the Models & Limits entry when the quota needs a
/// closer look.
pub type Navigate = Arc<dyn Fn(&mut gpui::App) + 'static>;

/// The overview section.
pub struct OverviewView {
    /// The loaded gateway identity and row counts.
    pub data: Option<Overview>,
    /// The requests of the last 24 hours, from `GET /api/usage/series`.
    pub series: Option<UsageSeries>,
    quotas: Option<AccountQuotas>,
    quota_error: Option<String>,
    quota_at: Option<u64>,
    gateway_at: Option<u64>,
    /// The last failure of the overview request, rendered as a banner.
    pub error: Option<String>,
    /// The last failure of the series request.
    ///
    /// The previous series stays on screen and carries the failure: a failed
    /// refresh must not pass the old numbers off as the current window.
    pub series_error: Option<String>,
    /// Whether a request is in flight.
    pub loading: bool,
    /// Bucket under the pointer or selected with the arrow keys.
    selected_bucket: Option<usize>,
    /// Whether the screen is on top. Only a visible screen polls.
    active: bool,
    poller: Option<Task<()>>,
    sequence: u64,
    applied: u64,
    quota_loading: bool,
    series_loading: bool,
    /// Switch to Usage with the same period.
    navigate_usage: Option<Navigate>,
    /// Switch to Models & Limits.
    navigate_models: Option<Navigate>,
}

impl OverviewView {
    /// Build the view and load its data.
    pub fn new(cx: &mut Context<Self>) -> Self {
        let mut view = Self {
            data: None,
            series: None,
            quotas: None,
            quota_error: None,
            quota_at: None,
            gateway_at: None,
            error: None,
            series_error: None,
            loading: false,
            selected_bucket: None,
            active: false,
            poller: None,
            sequence: 0,
            quota_loading: false,
            series_loading: false,
            applied: 0,
            navigate_usage: None,
            navigate_models: None,
        };
        view.refresh(cx);
        view
    }

    /// Wire the navigation callbacks the shell passes in.
    ///
    /// `usage` switches to Usage on the same 24-hour window; `models` opens
    /// Models & Limits. Either may be absent while the shell is being built.
    #[allow(dead_code)] // wired by the shell (app.rs) in the same change set
    pub fn set_navigation(&mut self, usage: Option<Navigate>, models: Option<Navigate>) {
        self.navigate_usage = usage;
        self.navigate_models = models;
    }

    /// Tell the screen whether it is the visible section.
    ///
    /// Entering the screen fetches a fresh snapshot and starts the 60-second
    /// poll; leaving it stops the poll at once. The shell calls this whenever
    /// the active section changes — the Overview never guesses.
    #[allow(dead_code)] // wired by the shell (app.rs) in the same change set
    pub fn set_visible(&mut self, active: bool, cx: &mut Context<Self>) {
        if self.active == active {
            return;
        }
        self.active = active;
        if active {
            self.refresh(cx);
            self.start_poller(cx);
        } else {
            self.poller = None;
        }
        cx.notify();
    }

    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.refresh_gateway(cx);
        if self.active {
            self.refresh_series(cx);
            self.refresh_quotas(cx);
        }
    }

    fn refresh_gateway(&mut self, cx: &mut Context<Self>) {
        let Some(client) = api::session_client(cx) else {
            return;
        };
        self.loading = true;
        self.sequence += 1;
        let sequence = self.sequence;
        api::spawn_request(
            cx,
            move || client.get_json::<Overview>("/api/overview"),
            move |result, view: &mut Self, cx| {
                if sequence <= view.applied {
                    return;
                }
                view.applied = sequence;
                view.loading = sequence != view.sequence;
                match result {
                    Ok(data) => {
                        view.gateway_at = u64::try_from(unix_now()).ok();
                        view.data = Some(data);
                        view.error = None;
                    }
                    Err(error) => {
                        view.error = Some(safe_error(&error));
                        report_auth(cx, &error);
                    }
                }
                cx.notify();
            },
        );
        cx.notify();
    }

    fn refresh_quotas(&mut self, cx: &mut Context<Self>) {
        let Some(client) = api::session_client(cx) else {
            return;
        };
        if self.quota_loading {
            return;
        }
        self.quota_loading = true;
        api::spawn_request(
            cx,
            move || client.get_json::<AccountQuotas>("/api/accounts/quota"),
            |result, view: &mut Self, cx| {
                view.quota_loading = false;
                match result {
                    Ok(quotas) if quotas.connection_error.is_none() => {
                        view.quotas = Some(quotas);
                        view.quota_at = u64::try_from(unix_now()).ok();
                        view.quota_error = None;
                    }
                    Ok(_) => view.quota_error = Some("Хранилище подключений недоступно".into()),
                    Err(error) => {
                        view.quota_error = Some(safe_error(&error));
                        report_auth(cx, &error);
                    }
                }
                cx.notify();
            },
        );
        cx.notify();
    }

    fn refresh_series(&mut self, cx: &mut Context<Self>) {
        let Some(client) = api::session_client(cx) else {
            return;
        };
        if self.series_loading {
            return;
        }
        self.series_loading = true;
        api::spawn_request(
            cx,
            move || client.get_json::<UsageSeries>(&api::usage_series_path(1, None, None)),
            |result, view: &mut Self, cx| {
                view.series_loading = false;
                match result {
                    Ok(series) => {
                        view.series = Some(series);
                        view.series_error = None;
                    }
                    Err(error) => {
                        view.series_error = Some(safe_error(&error));
                        report_auth(cx, &error);
                    }
                }
                cx.notify();
            },
        );
        cx.notify();
    }

    fn start_poller(&mut self, cx: &mut Context<Self>) {
        self.poller = Some(cx.spawn(async move |this, cx| {
            loop {
                Timer::after(POLL_INTERVAL).await;
                if this
                    .update(cx, |view, cx| {
                        if !view.loading {
                            view.refresh_gateway(cx);
                        }
                        view.refresh_series(cx);
                        view.refresh_quotas(cx);
                    })
                    .is_err()
                {
                    break;
                }
            }
        }));
    }

    /// The requests panel — the visual centre of the screen.
    fn requests_panel(&self, entity: Entity<Self>) -> impl IntoElement {
        let retry = entity.clone();
        let open_usage = self.navigate_usage.clone();
        let leave = entity.clone();
        let now = unix_now();
        let totals = self.series.as_ref().map(|series| &series.totals);

        let mut panel =
            div()
                .flex()
                .flex_col()
                .gap(px(16.0))
                .w_full()
                .p(px(20.0))
                .bg(theme::panel())
                .border_1()
                .border_color(theme::border())
                .rounded(px(theme::RADIUS))
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap(px(12.0))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(4.0))
                                .child(heading("Запросы", 16.0))
                                .child(widgets::muted("Последние 24 часа · UTC")),
                        )
                        .child(widgets::button(
                            "overview-open-usage",
                            "Использование · 24 ч",
                            move |_: &mut Window, cx: &mut App| {
                                leave.update(cx, |view, cx| view.set_visible(false, cx));
                                if let Some(callback) = open_usage.as_ref() {
                                    callback(cx);
                                }
                            },
                        )),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_end()
                        .gap(px(24.0))
                        .child(metric(
                            "Всего запросов",
                            count_label(totals.map(|totals| totals.requests)),
                            40.0,
                        ))
                        .child(metric(
                            "Доля успешных",
                            format_share(totals.and_then(|totals| {
                                share_percent(totals.successes, totals.requests)
                            })),
                            20.0,
                        ))
                        .child(metric(
                            "Сбои",
                            count_label(totals.map(|totals| totals.failures)),
                            20.0,
                        )),
                );

        if let Some(error) = self.series_error.as_ref() {
            let status = self.series.as_ref().map_or_else(
                || "История запросов недоступна".to_string(),
                |series| {
                    format!(
                        "Не удалось обновить · Снимок {}",
                        age_label(series.as_of, now)
                    )
                },
            );
            panel = panel.child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .min_w_0()
                            .gap(px(4.0))
                            .child(
                                div()
                                    .text_size(px(13.0))
                                    .text_color(theme::warn())
                                    .child(status),
                            )
                            .child(widgets::muted(error.clone())),
                    )
                    .child(widgets::button(
                        "overview-series-retry",
                        "Повторить",
                        move |_: &mut Window, cx: &mut App| {
                            retry.update(cx, |view, cx| view.refresh_series(cx))
                        },
                    )),
            );
        }

        panel = panel.child(self.chart_slot(entity));
        if let Some(series) = self.series.as_ref().filter(|_| self.series_error.is_none()) {
            panel = panel.child(widgets::muted(format!(
                "Снимок {}",
                age_label(series.as_of, now)
            )));
        }
        panel
    }

    /// Use the shared chart for actual bucket counts; never turn missing data into zeros.
    fn chart_slot(&self, entity: Entity<Self>) -> AnyElement {
        const KEY: &str = "overview-requests-chart";
        let empty = |message: &'static str| {
            div()
                .id(theme::element_id(KEY))
                .flex()
                .items_center()
                .justify_center()
                .w_full()
                .h(px(CHART_HEIGHT + 24.0))
                .child(widgets::muted(message))
                .into_any_element()
        };
        let Some(series) = self.series.as_ref() else {
            return empty(if self.series_loading {
                "Получаем историю запросов…"
            } else {
                "Нет истории запросов"
            });
        };
        if series.totals.requests == 0 {
            return empty("За последние 24 часа запросов не было");
        }
        if series.points.is_empty() {
            return empty("Нет почасовых данных");
        }

        let points = series
            .points
            .iter()
            .map(|point| ChartPoint::new(point.start, point.end, point.requests as f64))
            .collect();
        let values: Vec<_> = series.points.iter().map(|point| point.requests).collect();
        let peak = busiest_index(&values).map(|index| &series.points[index]);
        let chart = widgets::time_series_chart(
            &[ChartSeries::new("Запросы в час", theme::accent(), points).with_unit("запросов")],
            i64::from(series.bucket),
            TimeChartOptions::new(KEY)
                .with_mark(ChartMark::Bar)
                .with_height(CHART_HEIGHT)
                .with_selected(self.selected_bucket),
            move |selected, _, cx| {
                entity.update(cx, |view, cx| {
                    if view.selected_bucket != selected {
                        view.selected_bucket = selected;
                        cx.notify();
                    }
                });
            },
        );
        div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .pt(px(12.0))
            .border_t_1()
            .border_color(theme::border())
            .child(chart)
            .children(peak.filter(|point| point.requests > 0).map(|point| {
                div()
                    .flex()
                    .items_baseline()
                    .gap(px(4.0))
                    .child(widgets::muted("Пик"))
                    .child(widgets::mono(format!(
                        "{} UTC · {}",
                        hour_label(point.start),
                        format_count(point.requests)
                    )))
                    .child(widgets::muted("запросов"))
            }))
            .into_any_element()
    }
}

/// The action of the Refresh button.
///
/// It re-queries `/api/overview` (and, on a visible screen, the 24-hour
/// series) and redraws the view, so the cards show the current counts. It is a
/// function of its own so that a test can run exactly what the button runs.
pub(crate) fn refresh_action(entity: Entity<OverviewView>) -> impl Fn(&mut App) + 'static {
    move |cx: &mut App| {
        entity.update(cx, |view, cx| {
            view.refresh(cx);
            cx.notify();
        });
    }
}

/// Unix seconds of the moment the screen is drawn.
pub(super) fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or_default()
}

pub(super) fn percentage(value: Option<f64>) -> String {
    match value.filter(|v| v.is_finite() && (0.0..=100.0).contains(v)) {
        None => "Нет замера".into(),
        Some(v) if v > 0.0 && v < 1.0 => "<1 %".into(),
        Some(v) => format!("{:.0} %", v.abs()),
    }
}

pub(super) fn unix_utc(seconds: Option<u64>) -> String {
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
pub(super) fn parse_utc(value: &str) -> Option<u64> {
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
    let (year, month, day, hour, minute) = (n(0, 4)?, n(5, 7)?, n(8, 10)?, n(11, 13)?, n(14, 16)?);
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
        [sign @ (b'+' | b'-'), h0, h1, b':', m0, m1] | [sign @ (b'+' | b'-'), h0, h1, m0, m1]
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
    let days =
        era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + (153 * mp + 2) / 5 + day - 1 - 719_468;
    u64::try_from(days * 86_400 + hour * 3600 + minute * 60 + second - offset).ok()
}

pub(super) fn stored_utc(value: Option<&str>) -> String {
    unix_utc(value.and_then(parse_utc))
}

pub(super) fn safe_error(error: &ApiError) -> String {
    if error.status == 0 {
        "Не удалось прочитать ответ шлюза".into()
    } else {
        format!("HTTP {}", error.status)
    }
}

pub(super) fn click<V: 'static, F: Fn(&mut V, &mut Window, &mut Context<V>) + 'static>(
    cx: &Context<V>,
    action: F,
) -> impl Fn(&mut Window, &mut App) + use<V, F> {
    let entity = cx.weak_entity();
    move |window, cx| {
        let _ = entity.update(cx, |view, cx| action(view, window, cx));
    }
}

pub(super) fn report_auth<T: 'static>(cx: &mut Context<T>, error: &ApiError) {
    if theme::is_auth_error(error) {
        crate::app::report_error(cx, error);
    }
}

fn exhausted_account_window(row: &AccountQuota) -> Option<(&'static str, Option<u64>, u64)> {
    if !row.is_active || row.status != "fresh" {
        return None;
    }
    let reading = row.reading.as_ref()?;
    let short = (reading.short_remaining_pct == Some(0.0)).then_some((
        if row.provider == "codex" {
            "5 ч"
        } else {
            "Короткое окно"
        },
        reading.short_reset_at,
        reading.checked_at,
    ));
    let weekly = (reading.weekly_remaining_pct == Some(0.0)).then_some((
        "Неделя",
        reading.weekly_reset_at,
        reading.checked_at,
    ));
    short
        .into_iter()
        .chain(weekly)
        .min_by_key(|(_, reset, _)| reset.unwrap_or(u64::MAX))
}

/// How old a snapshot is, in the words the panel uses.
fn age_label(as_of: i64, now: i64) -> String {
    let seconds = (now - as_of).max(0);
    if seconds < 60 {
        "только что".to_string()
    } else if seconds < 3600 {
        format!("{} мин назад", seconds / 60)
    } else if seconds < 86_400 {
        format!("{} ч назад", seconds / 3600)
    } else {
        format!("{} дн назад", seconds / 86_400)
    }
}

/// The actual UTC start of a rolling bucket (not necessarily on the hour).
fn hour_label(start: i64) -> String {
    let minutes = start.div_euclid(60).rem_euclid(24 * 60);
    format!("{:02}:{:02}", minutes / 60, minutes % 60)
}

/// Group digits by thousands: `1284` becomes `1,284`.
fn format_count(value: u64) -> String {
    let digits = value.to_string();
    let bytes = digits.as_bytes();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, byte) in bytes.iter().enumerate() {
        if index > 0 && (bytes.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(*byte as char);
    }
    out
}

/// The share of successful requests, in percent.
///
/// `None` when the window holds no requests at all: a share of nothing is
/// unknown, not 0 %.
fn share_percent(successes: u64, requests: u64) -> Option<f64> {
    if requests == 0 {
        None
    } else {
        Some(successes as f64 / requests as f64 * 100.0)
    }
}

/// Render a share with one decimal; an unknown share is an em dash.
fn format_share(share: Option<f64>) -> String {
    match share {
        Some(share) => format!("{share:.1}%"),
        None => "—".to_string(),
    }
}

/// The index of the busiest bucket; ties keep the earlier one.
fn busiest_index(values: &[u64]) -> Option<usize> {
    let mut best: Option<usize> = None;
    for (index, value) in values.iter().enumerate() {
        match best {
            Some(current) if values[current] >= *value => {}
            _ => best = Some(index),
        }
    }
    best
}

fn count_label(value: Option<u64>) -> String {
    value.map_or_else(|| "—".to_string(), format_count)
}

fn heading(label: &'static str, size: f32) -> gpui::Div {
    div()
        .text_size(px(size))
        .line_height(px(size + 4.0))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme::text())
        .child(label)
}

/// One value and its label, with the same baseline rhythm at each scale.
fn metric(label: impl Into<SharedString>, value: String, size: f32) -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .gap(px(4.0))
        .child(
            div()
                .font_family(theme::MONO_FAMILY)
                .font_weight(FontWeight::SEMIBOLD)
                .text_size(px(size))
                .line_height(px(size + 4.0))
                .text_color(theme::text())
                .child(value),
        )
        .child(widgets::muted(label))
}

/// Pick the singular or plural form for `count`.
/// Secondary information, kept on the page surface rather than in cards.
fn gateway_details(data: &Overview) -> impl IntoElement {
    let counts = &data.counts;
    let live = data.backends.len();
    let inventory = [
        ("Работающие бэкенды", format_count(live as u64)),
        ("Комбинации", format_count(counts.combos as u64)),
        (
            "Подключения: активные / всего",
            format!(
                "{} / {}",
                format_count(counts.connections_active as u64),
                format_count(counts.connections_total as u64)
            ),
        ),
        ("Ключи API", format_count(counts.api_keys as u64)),
    ];

    div()
        .flex()
        .flex_col()
        .gap(px(12.0))
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_baseline()
                .justify_between()
                .gap(px(8.0))
                .child(heading("Состав шлюза", 16.0))
                .child(
                    div()
                        .flex()
                        .items_baseline()
                        .gap(px(8.0))
                        .child(widgets::muted("Шлюз"))
                        .child(widgets::mono(data.backend.clone())),
                ),
        )
        .child(
            div().flex().flex_wrap().gap(px(12.0)).children(
                inventory
                    .into_iter()
                    .map(|(label, value)| metric(label, value, 16.0).flex_1().min_w(px(124.0))),
            ),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .pt(px(12.0))
                .border_t_1()
                .border_color(theme::border())
                .child(heading("Работающие бэкенды", 12.0))
                .child(widgets::muted(if data.backends.is_empty() {
                    "Нет работающих бэкендов".to_string()
                } else {
                    data.backends.join(" · ")
                })),
        )
}

impl Render for OverviewView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let entity = cx.entity();
        let refresh = refresh_action(entity.clone());
        let open_models = self.navigate_models.clone();
        let leave = entity.clone();

        let mut content = div().flex().flex_col().w_full().gap(px(20.0)).child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(12.0))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(4.0))
                        .child(heading("Обзор", 24.0))
                        .child(widgets::muted("Состояние и активность шлюза")),
                )
                .child(widgets::button(
                    "overview-refresh",
                    if self.loading || self.series_loading || self.quota_loading {
                        "Получаем снимки…"
                    } else {
                        "Обновить"
                    },
                    move |_: &mut Window, cx: &mut App| refresh(cx),
                )),
        );

        let gateway = if self.error.is_some() {
            "Не удалось проверить шлюз"
        } else if self.data.as_ref().is_some_and(|data| data.status == "ok") {
            "Шлюз доступен"
        } else {
            "Состояние шлюза неизвестно"
        };
        let issue = self.quotas.as_ref().and_then(|quotas| {
            quotas
                .accounts
                .iter()
                .filter_map(|row| exhausted_account_window(row).map(|window| (row, window)))
                .min_by_key(|(_, (_, reset, _))| reset.unwrap_or(u64::MAX))
        });
        let mut status = div()
            .flex()
            .flex_col()
            .gap_2()
            .child(heading(gateway, 24.0))
            .child(widgets::muted(format!(
                "Последняя успешная проверка: {}",
                unix_utc(self.gateway_at)
            )));
        if let Some(error) = &self.error {
            status = status
                .child(widgets::muted(error.clone()))
                .child(widgets::button(
                    "overview-retry-gateway",
                    "Повторить проверку шлюза",
                    click(cx, |view, _, cx| view.refresh_gateway(cx)),
                ));
        }
        if let Some((row, (window, reset, checked))) = issue {
            status = status
                .child(div().text_color(theme::limit()).child(format!(
                    "Исчерпана квота аккаунта {} · {window}",
                    row.provider
                )))
                .child(widgets::muted(format!(
                    "Измерено {} · Сброс {}",
                    unix_utc(Some(checked)),
                    unix_utc(reset)
                )));
        } else if self.quotas.is_some() {
            status = status.child(widgets::muted(
                "В свежих замерах нет исчерпанных окон аккаунтов",
            ));
        } else {
            status = status.child(widgets::muted("Нет снимка квот аккаунтов"));
        }
        if let Some(error) = &self.quota_error {
            status = status.child(widgets::muted(format!(
                "Квоты недоступны: {error} · Последний снимок {}",
                unix_utc(self.quota_at)
            )));
        }
        if self.quota_error.is_some() {
            status = status.child(widgets::button(
                "overview-retry-quotas",
                "Повторить чтение квот",
                click(cx, |view, _, cx| view.refresh_quotas(cx)),
            ));
        }
        if let Some(callback) = open_models {
            status = status.child(widgets::button(
                "overview-open-models",
                "Модели и лимиты",
                move |_, cx| {
                    leave.update(cx, |view, cx| view.set_visible(false, cx));
                    callback(cx);
                },
            ));
        }
        content = content.child(status).child(self.requests_panel(entity));
        if let Some(data) = self.data.as_ref() {
            content = content.child(gateway_details(data));
        }

        div().flex().flex_col().p(px(24.0)).child(
            div()
                .id(theme::element_id("overview-page"))
                .flex()
                .flex_col()
                .flex_1()
                .w_full()
                .overflow_y_scroll()
                .items_start()
                .child(content),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{
        age_label, busiest_index, exhausted_account_window, format_count, format_share, hour_label,
        share_percent,
    };

    #[test]
    fn a_share_without_requests_is_unknown_not_zero() {
        assert_eq!(share_percent(0, 0), None);
        assert_eq!(format_share(None), "—");
    }

    #[test]
    fn a_share_keeps_one_decimal() {
        assert_eq!(format_share(share_percent(197, 200)), "98.5%");
        assert_eq!(format_share(share_percent(0, 10)), "0.0%");
        assert_eq!(format_share(share_percent(10, 10)), "100.0%");
    }

    #[test]
    fn counts_are_grouped_by_thousands() {
        assert_eq!(format_count(0), "0");
        assert_eq!(format_count(999), "999");
        assert_eq!(format_count(1_000), "1,000");
        assert_eq!(format_count(1_284), "1,284");
        assert_eq!(format_count(1_234_567), "1,234,567");
    }

    #[test]
    fn the_age_of_a_snapshot_is_spoken_in_minutes_hours_and_days() {
        assert_eq!(age_label(1_000, 1_000), "только что");
        assert_eq!(age_label(941, 1_000), "только что");
        assert_eq!(age_label(940, 1_000), "1 мин назад");
        assert_eq!(age_label(1_000 - 3_599, 1_000), "59 мин назад");
        assert_eq!(age_label(1_000 - 3_600, 1_000), "1 ч назад");
        assert_eq!(age_label(1_000 - 86_400, 1_000), "1 дн назад");
        // A clock that runs behind must not produce a negative age.
        assert_eq!(age_label(1_100, 1_000), "только что");
    }

    #[test]
    fn a_bucket_is_labelled_with_its_actual_utc_start() {
        assert_eq!(hour_label(0), "00:00");
        assert_eq!(hour_label(7 * 3600 + 59 * 60), "07:59");
        assert_eq!(hour_label(-60), "23:59");
        assert_eq!(hour_label(24 * 3600), "00:00");
        assert_eq!(hour_label(-3600), "23:00");
    }

    #[test]
    fn the_busiest_bucket_is_the_first_peak() {
        assert_eq!(busiest_index(&[3, 9, 9, 2]), Some(1));
        assert_eq!(busiest_index(&[0, 0]), Some(0));
        assert_eq!(busiest_index(&[]), None);
    }

    #[test]
    fn exhausted_window_is_independent_of_gateway_health_and_ignores_stale_data() {
        let mut account: crate::api::AccountQuota = serde_json::from_value(serde_json::json!({
            "provider": "codex", "is_active": true, "status": "fresh", "reading": {
                "short_remaining_pct": 0.0, "short_reset_at": 200, "weekly_remaining_pct": 0.0,
                "weekly_reset_at": 100, "checked_at": 1,
            }
        }))
        .unwrap();
        assert_eq!(
            exhausted_account_window(&account),
            Some(("Неделя", Some(100), 1))
        );
        account.status = "stale".into();
        assert_eq!(exhausted_account_window(&account), None);
    }
}
