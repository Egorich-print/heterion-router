//! Usage — the usage series, latency, coverage and the provider/model split.
//!
//! The view reads one payload: GET /api/usage/series. The series, its totals
//! and both breakdowns come from the same snapshot, so the chart, the KPI
//! cards and the tables can never disagree about the window.
//!
//! Rules kept from the W3/M2a plan §6.3:
//!
//! - One request in flight per filter. A filter change supersedes the old
//!   request (its reply is dropped), a plain refresh while the same filter is
//!   already loading is a no-op.
//! - Polling only while visible. set_visible arms a 60 s timer; leaving the
//!   section disarms it and an old timer cannot revive itself.
//! - A failed refresh keeps the previous snapshot, labelled. The snapshot
//!   keeps its own as_of and window; it is never shown as the current one.
//! - 401/403 goes through app::report_error, which drops the session; the
//!   view also forgets its data so nothing survives a sign-out.
//! - Unknown is not zero. A missing token value renders as an em dash, a
//!   missing chart point as a gap; a real zero renders as a zero.
//! - UTC everywhere; the payload already carries UTC Unix seconds.

use std::time::Duration;

use gpui::prelude::*;
use gpui::{
    AnyElement, App, ClickEvent, Context, CursorStyle, FontWeight, IntoElement, Render, TextAlign,
    Timer, Window, div, px, rems,
};

use crate::api::{
    self, UsageFieldCoverage, UsageSeries, UsageSeriesBreakdown, UsageSeriesLatency,
    UsageSeriesPoint, UsageSeriesTotals, usage_series_path,
};
use crate::theme;
use crate::widgets::{self, ChartMark, ChartPoint, ChartSeries, RingSlice, TimeChartOptions};

/// The reporting windows the dashboard offers, in days.
const WINDOWS: [(u32, &str); 4] = [
    (1, "24 часа"),
    (7, "7 дней"),
    (30, "30 дней"),
    (90, "90 дней"),
];

/// How often a visible view re-reads the series.
const POLL_SECONDS: u64 = 60;

/// The donut keeps this many named slices; everything below them (and the
/// server's own other row) is aggregated into one Other slice.
const TOP_SLICES: usize = 5;

/// The height of the time-series drawing area, in pixels.
const CHART_HEIGHT: f32 = 220.0;

/// The chart metric the operator picked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Metric {
    /// Recorded requests.
    Requests,
    /// Input + output tokens. Cache reads are shown separately and never
    /// added to the input tokens.
    Tokens,
    /// Recorded failures.
    Errors,
}

impl Metric {
    /// Every mode, in the order of the toggle.
    const ALL: [Metric; 3] = [Metric::Requests, Metric::Tokens, Metric::Errors];

    /// The label of the toggle pill.
    fn label(self) -> &'static str {
        match self {
            Metric::Requests => "Запросы",
            Metric::Tokens => "Токены",
            Metric::Errors => "Ошибки",
        }
    }

    /// The title of the chart for this metric.
    fn chart_title(self) -> &'static str {
        match self {
            Metric::Requests => "Запросы по времени",
            Metric::Tokens => "Токены по времени",
            Metric::Errors => "Записанные ошибки",
        }
    }

    /// The stable key of the pill (and of its debug selector).
    fn key(self) -> &'static str {
        match self {
            Metric::Requests => "requests",
            Metric::Tokens => "tokens",
            Metric::Errors => "errors",
        }
    }

    /// The unit shown next to a total.
    fn unit(self) -> &'static str {
        match self {
            Metric::Requests => "запросы",
            Metric::Tokens => "токены",
            Metric::Errors => "сбои",
        }
    }

    /// The value of the window totals.
    fn totals_value(self, totals: &UsageSeriesTotals) -> Option<u64> {
        match self {
            Metric::Requests => Some(totals.requests),
            Metric::Errors => Some(totals.failures),
            Metric::Tokens => match (totals.input_tokens, totals.output_tokens) {
                (Some(input), Some(output)) => Some(input.saturating_add(output)),
                _ => None,
            },
        }
    }

    /// The value of one provider/model breakdown row.
    fn breakdown_value(self, row: &UsageSeriesBreakdown) -> Option<u64> {
        match self {
            Metric::Requests => Some(row.requests),
            Metric::Errors => Some(row.failures),
            Metric::Tokens => match (row.input_tokens, row.output_tokens) {
                (Some(input), Some(output)) => Some(input.saturating_add(output)),
                _ => None,
            },
        }
    }
}

/// Which dimension a breakdown row describes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side {
    /// Grouped by provider.
    Provider,
    /// Grouped by model.
    Model,
}

impl Side {
    /// The filterable key of a row, when it has one.
    fn key(self, row: &UsageSeriesBreakdown) -> Option<String> {
        match self {
            Side::Provider => row.provider.clone(),
            Side::Model => row.model.clone(),
        }
    }

    /// The label shown in a table or a donut legend.
    fn label(self, row: &UsageSeriesBreakdown) -> String {
        if row.other {
            return "Другое".to_string();
        }
        self.key(row).unwrap_or_else(|| "неизвестно".to_string())
    }

    /// The table heading of the dimension column.
    fn column(self) -> &'static str {
        match self {
            Side::Provider => "провайдер",
            Side::Model => "модель",
        }
    }
}

/// The filters that define one request.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Filter {
    days: u32,
    provider: Option<String>,
    model: Option<String>,
}

/// The snapshot the view keeps when a refresh fails.
///
/// It names its own window and as_of, so the banner can say exactly what is
/// on screen and how old it is.
#[derive(Debug, Clone)]
struct StaleSnapshot {
    as_of: i64,
    days: u32,
    message: String,
}

/// The usage section.
pub struct UsageView {
    /// The loaded series snapshot.
    pub data: Option<UsageSeries>,
    /// The failure of the latest refresh when there is no snapshot to keep.
    pub error: Option<String>,
    /// Whether a request is in flight.
    pub loading: bool,
    /// The selected reporting window, in days. Changing it re-queries the
    /// gateway.
    pub days: u32,
    /// The provider filter, when a table row or a donut slice was clicked.
    provider: Option<String>,
    /// The model filter, when a table row or a donut slice was clicked.
    model: Option<String>,
    /// The chart metric.
    metric: Metric,
    /// The bucket the pointer or the keyboard selected in the time chart.
    selected: Option<usize>,
    /// Whether the section is on screen. Polling is armed only while it is.
    visible: bool,
    /// The id of the request in flight; a reply for an older id is dropped.
    request: u64,
    /// The filter of the request in flight. A second request for the same
    /// filter would only race the first one.
    in_flight: Option<Filter>,
    /// The snapshot kept after a failed refresh, with its own date.
    stale: Option<StaleSnapshot>,
    /// Bumped whenever polling is armed or disarmed. An old timer whose token
    /// no longer matches stops instead of refreshing a hidden view.
    poll_token: u64,
}

impl UsageView {
    /// Build the view and load its first snapshot.
    ///
    /// Polling is not armed here: the shell owns visibility and calls
    /// UsageView::set_visible when the section appears. Without that call the
    /// view still loads once and stays faithful to the old behaviour.
    pub fn new(cx: &mut Context<Self>) -> Self {
        let mut view = Self {
            data: None,
            error: None,
            loading: true,
            days: 7,
            provider: None,
            model: None,
            metric: Metric::Requests,
            selected: None,
            visible: false,
            request: 0,
            in_flight: None,
            stale: None,
            poll_token: 0,
        };
        view.refresh(cx);
        view
    }

    /// Show or hide the section.
    ///
    /// Appearing re-reads the series immediately (the window may have moved on
    /// while the view was hidden) and arms the 60 s timer; leaving disarms it.
    /// Calling it with the current value is a no-op, so the shell may call it
    /// on every frame.
    pub fn set_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        if self.visible == visible {
            return;
        }
        self.visible = visible;
        self.poll_token += 1;
        if visible {
            self.refresh(cx);
            self.arm_poll(cx);
        }
        cx.notify();
    }

    /// Switch to the last 24 hours with no provider/model filter.
    ///
    /// This is the Overview -> Usage hand-off: the operator clicked the 24 h
    /// chart, so Usage must open on the same window rather than on the window
    /// it was left on.
    pub fn show_24_hours(&mut self, cx: &mut Context<Self>) {
        let changed = self.days != 1 || self.provider.is_some() || self.model.is_some();
        self.days = 1;
        self.provider = None;
        self.model = None;
        if changed {
            self.reload(cx);
        } else {
            self.refresh(cx);
            cx.notify();
        }
    }

    /// Reload the series for the current filters.
    ///
    /// A request for the same filter is already in flight: it will deliver,
    /// starting a second one would only race it.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        let Some(client) = api::session_client(cx) else {
            self.loading = false;
            return;
        };
        let filter = self.filter();
        if !may_start(self.in_flight.as_ref(), &filter) {
            return;
        }

        self.request += 1;
        let request = self.request;
        self.in_flight = Some(filter.clone());
        self.loading = true;
        self.error = None;

        let path = usage_series_path(
            filter.days,
            filter.provider.as_deref(),
            filter.model.as_deref(),
        );
        api::spawn_request(
            cx,
            move || client.get_json::<UsageSeries>(&path),
            move |result, view: &mut UsageView, cx| {
                // A reply for a superseded filter must not overwrite the
                // newer request (and must not clear its in-flight marker).
                if view.request != request {
                    return;
                }
                view.in_flight = None;
                view.loading = false;
                match result {
                    Ok(series) => {
                        view.data = Some(series);
                        if view.selected.is_some_and(|index| {
                            index >= view.data.as_ref().map_or(0, |data| data.points.len())
                        }) {
                            view.selected = None;
                        }
                        view.stale = None;
                        view.error = None;
                    }
                    Err(error) => {
                        let auth = theme::is_auth_error(&error);
                        crate::app::report_error(cx, &error);
                        if auth {
                            // The session is gone; do not keep data that the
                            // operator can no longer refresh.
                            view.data = None;
                            view.stale = None;
                            view.error = Some(error.to_string());
                        } else if let Some(data) = view.data.as_ref() {
                            // Keep the previous snapshot, but label it with
                            // its own date and window.
                            view.stale = Some(StaleSnapshot {
                                as_of: data.as_of,
                                days: filter.days,
                                message: error.to_string(),
                            });
                            view.error = None;
                        } else {
                            view.error = Some(error.to_string());
                        }
                    }
                }
                cx.notify();
            },
        );
    }

    /// The filter the next request will use.
    fn filter(&self) -> Filter {
        Filter {
            days: self.days,
            provider: self.provider.clone(),
            model: self.model.clone(),
        }
    }

    /// Forget the current snapshot and load the new filter.
    ///
    /// The old data is dropped on purpose: showing an unfiltered chart under a
    /// provider filter would present another window's numbers as this one's.
    fn reload(&mut self, cx: &mut Context<Self>) {
        self.data = None;
        self.selected = None;
        self.stale = None;
        self.error = None;
        self.refresh(cx);
        cx.notify();
    }

    /// Arm the 60 s timer for this visibility generation.
    fn arm_poll(&mut self, cx: &mut Context<Self>) {
        let token = self.poll_token;
        cx.spawn(async move |this, cx| {
            loop {
                Timer::after(Duration::from_secs(POLL_SECONDS)).await;
                let keep = this.update(cx, |view, cx| {
                    if !view.visible || view.poll_token != token {
                        return false;
                    }
                    view.refresh(cx);
                    true
                });
                if !matches!(keep, Ok(true)) {
                    break;
                }
            }
        })
        .detach();
    }

    /// Toggle a provider/model filter and reload.
    fn toggle_side(&mut self, side: Side, key: String, cx: &mut Context<Self>) {
        match side {
            Side::Provider => self.provider = toggle(self.provider.take(), key),
            Side::Model => self.model = toggle(self.model.take(), key),
        }
        self.reload(cx);
    }

    /// Clear a filter and reload.
    fn clear_side(&mut self, side: Side, cx: &mut Context<Self>) {
        match side {
            Side::Provider => self.provider = None,
            Side::Model => self.model = None,
        }
        self.reload(cx);
    }

    /// Set a filter from a ring slice; the same value clears it.
    fn set_side(&mut self, side: Side, value: Option<String>, cx: &mut Context<Self>) {
        let current = match side {
            Side::Provider => self.provider.clone(),
            Side::Model => self.model.clone(),
        };
        if current == value {
            return;
        }
        match side {
            Side::Provider => self.provider = value,
            Side::Model => self.model = value,
        }
        self.reload(cx);
    }

    /// The window selector — the same windows the Svelte view offers.
    fn render_window_selector(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let mut pills: Vec<AnyElement> = Vec::new();
        for (days, label) in WINDOWS {
            let active = days == self.days;
            pills.push(
                div()
                    .id(theme::element_id(format!("usage-window:{days}")))
                    .focusable()
                    .tab_stop(true)
                    .focus(|style| style.shadow(theme::focus_ring()))
                    .flex()
                    .items_center()
                    .min_h(rems(2.0))
                    .px_2()
                    .rounded(px(theme::RADIUS_SM))
                    .border_b_2()
                    .border_color(if active {
                        theme::paper()
                    } else {
                        gpui::transparent_black()
                    })
                    .text_size(rems(0.875))
                    .line_height(rems(1.25))
                    .text_color(if active {
                        theme::paper()
                    } else {
                        theme::muted()
                    })
                    .hover(|style| style.bg(theme::raised()).text_color(theme::paper()))
                    .cursor(CursorStyle::PointingHand)
                    .on_click(cx.listener(
                        move |view: &mut UsageView,
                              _event: &ClickEvent,
                              _window: &mut Window,
                              cx: &mut Context<UsageView>| {
                            if view.days != days {
                                view.days = days;
                                view.reload(cx);
                            }
                        },
                    ))
                    .child(label)
                    .into_any_element(),
            );
        }

        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .text_size(rems(0.75))
                    .line_height(rems(1.0))
                    .text_color(theme::muted())
                    .child("период (UTC)"),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .children(pills),
            )
            .into_any_element()
    }

    /// The Requests / Tokens / Errors toggle.
    fn render_metric_selector(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let mut pills: Vec<AnyElement> = Vec::new();
        for metric in Metric::ALL {
            let active = metric == self.metric;
            pills.push(
                div()
                    .id(theme::element_id(format!("usage-metric:{}", metric.key())))
                    .focusable()
                    .tab_stop(true)
                    .focus(|style| style.shadow(theme::focus_ring()))
                    .flex()
                    .items_center()
                    .min_h(rems(2.0))
                    .px_2()
                    .rounded(px(theme::RADIUS_SM))
                    .border_b_2()
                    .border_color(if active {
                        theme::paper()
                    } else {
                        gpui::transparent_black()
                    })
                    .text_size(rems(0.875))
                    .line_height(rems(1.25))
                    .text_color(if active {
                        theme::paper()
                    } else {
                        theme::muted()
                    })
                    .hover(|style| style.bg(theme::raised()).text_color(theme::paper()))
                    .cursor(CursorStyle::PointingHand)
                    .on_click(cx.listener(
                        move |view: &mut UsageView,
                              _event: &ClickEvent,
                              _window: &mut Window,
                              cx: &mut Context<UsageView>| {
                            if view.metric != metric {
                                view.metric = metric;
                                cx.notify();
                            }
                        },
                    ))
                    .child(metric.label())
                    .into_any_element(),
            );
        }

        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .text_size(rems(0.75))
                    .line_height(rems(1.0))
                    .text_color(theme::muted())
                    .child("метрика"),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .children(pills),
            )
            .into_any_element()
    }

    /// The active provider/model filters as clearable chips.
    fn render_filter_chips(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let mut chips: Vec<AnyElement> = Vec::new();
        if let Some(provider) = self.provider.clone() {
            chips.push(self.filter_chip("provider", "Провайдер", provider, Side::Provider, cx));
        }
        if let Some(model) = self.model.clone() {
            chips.push(self.filter_chip("model", "Модель", model, Side::Model, cx));
        }

        if chips.is_empty() {
            return div().into_any_element();
        }

        div()
            .flex()
            .items_center()
            .flex_wrap()
            .gap_2()
            .child(
                div()
                    .text_size(rems(0.75))
                    .line_height(rems(1.0))
                    .text_color(theme::muted())
                    .child("фильтр"),
            )
            .children(chips)
            .into_any_element()
    }

    /// One clearable filter chip.
    fn filter_chip(
        &mut self,
        id: &'static str,
        label: &'static str,
        value: String,
        side: Side,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        div()
            .id(theme::element_id(format!("usage-filter-clear:{id}")))
            .focusable()
            .tab_stop(true)
            .focus(|style| style.shadow(theme::focus_ring()))
            .flex()
            .items_center()
            .min_h(rems(1.75))
            .gap_1()
            .px(px(9.0))
            .py(px(4.0))
            .rounded(px(theme::RADIUS_SM))
            .border_1()
            .border_color(theme::paper())
            .bg(theme::selected())
            .text_size(rems(0.75))
            .line_height(rems(1.0))
            .text_color(theme::paper())
            .cursor(CursorStyle::PointingHand)
            .on_click(cx.listener(
                move |view: &mut UsageView,
                      _event: &ClickEvent,
                      _window: &mut Window,
                      cx: &mut Context<UsageView>| {
                    view.clear_side(side, cx);
                },
            ))
            .child(format!("{label}: {value}"))
            .child(div().text_color(theme::muted()).child("×"))
            .into_any_element()
    }

    /// The compact summary of the five values other than the chart metric.
    fn render_summary(&self, totals: &UsageSeriesTotals) -> AnyElement {
        let items = summary_items(self.metric, totals);
        let row = div()
            .flex()
            .flex_wrap()
            .items_baseline()
            .gap_x(px(16.0))
            .gap_y(px(4.0))
            .children(items.into_iter().map(|(label, value)| {
                div()
                    .flex()
                    .items_baseline()
                    .flex_none()
                    .gap_1()
                    .child(
                        div()
                            .text_size(rems(0.75))
                            .line_height(rems(1.0))
                            .text_color(theme::muted())
                            .child(label),
                    )
                    .child(
                        div()
                            .text_size(rems(0.875))
                            .line_height(rems(1.25))
                            .text_color(theme::paper())
                            .child(value),
                    )
                    .into_any_element()
            }));
        let mut panel = div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .w_full()
            .p(px(8.0))
            .px(px(12.0))
            .rounded(px(theme::RADIUS))
            .border_1()
            .border_color(theme::rule())
            .bg(theme::panel())
            .child(row);
        if self.metric != Metric::Tokens {
            panel = panel.child(
                div()
                    .text_size(rems(0.75))
                    .line_height(rems(1.0))
                    .text_color(theme::muted())
                    .child(format!("Задержка: {}", latency_line(&totals.latency))),
            );
        }
        panel.into_any_element()
    }

    /// How many token values were reported, estimated, historical or unknown.
    ///
    /// The gateway sends this explicitly. All-zero coverage means the field
    /// was never recorded, not that every value is known.
    fn render_coverage(&self, totals: &UsageSeriesTotals) -> AnyElement {
        let fields = [
            ("вход, ток.", &totals.coverage.input_tokens),
            ("выход, ток.", &totals.coverage.output_tokens),
            ("кэш, ток.", &totals.coverage.cache_read_tokens),
        ];
        let reported = fields.iter().any(|(_, field)| coverage_total(field) > 0);

        let mut rows = vec![data_header(&[
            "поле",
            "заявлено",
            "оценка",
            "история",
            "неизвестно",
        ])];
        for (label, field) in fields {
            rows.push(data_row(vec![
                label_cell(label),
                number_cell(format_count(field.reported)),
                number_cell(format_count(field.estimated)),
                number_cell(format_count(field.historical)),
                number_cell(format_count(field.unknown)),
            ]));
        }

        let mut section = div()
            .flex()
            .flex_col()
            .gap_2()
            .child(widgets::section_title("Покрытие измерений"));
        if reported {
            section = section.child(table_panel(rows));
        } else {
            section = section.child(widgets::muted(
                "покрытие не передано для этого окна; отсутствующие значения токенов показаны как —",
            ));
        }
        section.into_any_element()
    }

    /// The time-series chart and its textual equivalent.
    fn render_timeline(&mut self, series: &UsageSeries, cx: &mut Context<Self>) -> AnyElement {
        let bucket = i64::from(series.bucket.max(1));
        let points = &series.points;
        let chart_series = chart_series_for(series, self.metric);
        let metric = self.metric;
        let total = match metric.totals_value(&series.totals) {
            Some(value) => format_count(value),
            None => "—".to_string(),
        };
        let heading = div()
            .flex()
            .flex_wrap()
            .items_baseline()
            .justify_between()
            .gap_x(px(16.0))
            .gap_y(px(4.0))
            .child(
                div()
                    .text_size(rems(1.0))
                    .line_height(rems(1.25))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme::paper())
                    .child(format!("{} · {}", metric.chart_title(), total)),
            )
            .child(
                div()
                    .text_size(rems(0.75))
                    .line_height(rems(1.0))
                    .text_color(theme::muted())
                    .child(format!(
                        "{} — {} · шаг {}",
                        format_utc(series.from),
                        format_utc(series.to),
                        bucket_label(series.bucket)
                    )),
            );

        let mut section = div().flex().flex_col().gap_2().child(heading);

        if points.is_empty() {
            return section
                .child(widgets::empty_state("в этом окне нет интервалов времени"))
                .into_any_element();
        }

        // The shared chart owns the geometry (line runs, bars, gaps, axes and
        // the readout); the view only decides which series to plot and keeps
        // the selected bucket, so hover and keyboard stay in sync.
        let entity = cx.entity();
        // A line keeps a measured zero on the axis and breaks at a gap; the
        // shared bar mark skips a zero-height bar, which would blur zero and
        // a missing measurement.
        let options = TimeChartOptions::new("usage-timeline")
            .with_mark(ChartMark::Line)
            .with_height(CHART_HEIGHT)
            .with_selected(self.selected);
        let chart = widgets::time_series_chart(
            &chart_series,
            bucket,
            options,
            move |selected, _window, cx| {
                entity.update(cx, |view, cx| {
                    let clamped = selected.filter(|index| {
                        view.data
                            .as_ref()
                            .is_some_and(|data| *index < data.points.len())
                    });
                    if view.selected != clamped {
                        view.selected = clamped;
                        cx.notify();
                    }
                });
            },
        );

        section = section
            .child(chart)
            .child(
                div()
                    .text_size(rems(0.75))
                    .line_height(rems(1.0))
                    .text_color(theme::muted())
                    .child("Ноль — измеренное значение и касается оси. Разрыв — отсутствие измерения, не ноль. Пропуски токенов приходят как null."),
            )
            .child(self.render_points_table(points, bucket));
        section.into_any_element()
    }

    /// The textual equivalent of the time-series chart: exact rows under it.
    fn render_points_table(&self, points: &[UsageSeriesPoint], bucket: i64) -> AnyElement {
        let mut rows = vec![data_header(&[
            "интервал (UTC)",
            "запросы",
            "успешно",
            "сбои",
            "вход, ток.",
            "выход, ток.",
            "кэш, ток.",
        ])];
        for point in points {
            rows.push(data_row(vec![
                label_cell(format_bucket_time(point.start, bucket)),
                number_cell(format_count(point.requests)),
                number_cell(format_count(point.successes)),
                number_cell(format_count(point.failures)),
                number_cell(format_optional(point.input_tokens)),
                number_cell(format_optional(point.output_tokens)),
                number_cell(format_optional(point.cache_read_tokens)),
            ]));
        }

        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .text_size(rems(0.875))
                    .line_height(rems(1.25))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme::paper())
                    .child("Точные значения по интервалам · UTC"),
            )
            .child(
                div()
                    .id(theme::element_id("usage-points-scroll"))
                    .max_h(px(320.0))
                    .overflow_y_scroll()
                    .child(table_panel(rows)),
            )
            .into_any_element()
    }

    /// One provider/model panel: donut share, legend and the clickable table.
    fn render_breakdown(
        &mut self,
        title: &'static str,
        side: Side,
        rows: &[UsageSeriesBreakdown],
        totals: &UsageSeriesTotals,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let metric = self.metric;
        let (ring, unknown_rows) = ring_slices(rows, metric, side);

        let mut panel = div()
            .flex()
            .flex_col()
            .gap_2()
            .child(widgets::section_title(title));

        if ring.is_empty() && unknown_rows == 0 {
            return panel
                .child(widgets::empty_state(format!(
                    "для этой разбивки нет записей: {}",
                    metric.unit()
                )))
                .into_any_element();
        }

        if !ring.is_empty() {
            let current = match side {
                Side::Provider => self.provider.clone(),
                Side::Model => self.model.clone(),
            };
            let selected = ring.iter().position(|slice| {
                slice.label.as_ref() != "Другое" && current.as_deref() == Some(slice.label.as_ref())
            });
            let labels: Vec<Option<String>> = ring
                .iter()
                .map(|slice| {
                    if slice.label.as_ref() == "Другое" {
                        None
                    } else {
                        Some(slice.label.to_string())
                    }
                })
                .collect();
            let entity = cx.entity();
            panel = panel.child(widgets::ring_chart(
                format!("usage-ring:{}", side.column()),
                &ring,
                match metric.totals_value(totals) {
                    Some(value) => format_count(value),
                    None => "—".to_string(),
                },
                metric.unit(),
                selected,
                168.0,
                move |index, _window, cx| {
                    // A named slice sets the filter; clicking the selected row
                    // again (None) clears it; "Other" has nothing to filter.
                    let key = match index {
                        None => None,
                        Some(index) => match labels.get(index).cloned().flatten() {
                            Some(key) => Some(key),
                            None => return,
                        },
                    };
                    entity.update(cx, |view, cx| view.set_side(side, key, cx));
                },
            ));
        }

        if unknown_rows > 0 {
            panel = panel.child(widgets::muted(format!(
                "{} строк с неизвестным значением ({}) показаны ниже, не на графике",
                unknown_rows,
                metric.unit()
            )));
        }

        // The table: deterministic order, numeric columns, clickable rows.
        let mut rows_out = vec![data_header(&[
            side.column(),
            "запросы",
            "успешно",
            "сбои",
            "вход, ток.",
            "выход, ток.",
            "кэш, ток.",
        ])];
        for row in sorted_breakdown(rows, metric, side) {
            let key = side.key(row);
            let label = side.label(row);
            let active = match side {
                Side::Provider => key
                    .as_deref()
                    .is_some_and(|k| self.provider.as_deref() == Some(k)),
                Side::Model => key
                    .as_deref()
                    .is_some_and(|k| self.model.as_deref() == Some(k)),
            };
            let clickable = !row.other && key.is_some();
            let success = match success_percent(row.successes, row.requests) {
                Some(rate) => format!("{rate}%"),
                None => "—".to_string(),
            };
            let cells = vec![
                label_cell(label),
                number_cell(format_count(row.requests)),
                number_cell(success),
                number_cell(format_count(row.failures)),
                number_cell(format_optional(row.input_tokens)),
                number_cell(format_optional(row.output_tokens)),
                number_cell(format_optional(row.cache_read_tokens)),
            ];

            let mut line = div()
                .id(theme::element_id(format!(
                    "usage-row:{}:{}",
                    side.column(),
                    key.clone().unwrap_or_else(|| "other".to_string())
                )))
                .w_full()
                .when(active, |row| {
                    row.bg(theme::selected())
                        .border_l_2()
                        .border_color(theme::paper())
                })
                .when(!active, |row| row.bg(theme::panel()));
            if clickable {
                let click_key = key.clone().unwrap_or_default();
                line = line
                    .focusable()
                    .tab_stop(true)
                    .focus(|style| style.shadow(theme::focus_ring()))
                    .cursor(CursorStyle::PointingHand)
                    .hover(|style| style.bg(theme::panel_2()))
                    .on_click(cx.listener(
                        move |view: &mut UsageView,
                              _event: &ClickEvent,
                              _window: &mut Window,
                              cx: &mut Context<UsageView>| {
                            view.toggle_side(side, click_key.clone(), cx);
                        },
                    ));
            }
            rows_out.push(line.child(data_row(cells)).into_any_element());
        }
        panel = panel.child(table_panel(rows_out));

        panel.into_any_element()
    }
}

impl Render for UsageView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let entity = cx.entity();
        let refresh_entity = entity.clone();
        let retry_entity = entity.clone();

        let mut content = div().flex().flex_col().w_full().gap(px(16.0));

        // Heading and the explicit refresh.
        content = content.child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(16.0))
                .child(div().flex_1().min_w(px(0.0)).child(widgets::page_header(
                    "Использование",
                    "Запросы, токены и ошибки, записанные шлюзом за одно окно UTC.",
                )))
                .child(widgets::button(
                    "usage-refresh",
                    "Обновить",
                    move |_, cx: &mut App| {
                        refresh_entity.update(cx, |view, cx| {
                            view.refresh(cx);
                            cx.notify();
                        });
                    },
                )),
        );

        if let Some(message) = self.error.clone() {
            // error_banner carries the margin of the shell's content column;
            // this view pads itself, so cancel that margin again.
            content = content.child(
                div()
                    .mx(px(-theme::CONTENT_PADDING_X))
                    .child(widgets::error_banner(message))
                    .into_any_element(),
            );
        }

        if let Some(stale) = self.stale.clone() {
            content = content.child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(12.0))
                    .p(px(10.0))
                    .px(px(12.0))
                    .rounded(px(theme::RADIUS))
                    .border_1()
                    .border_color(theme::warn())
                    .bg(theme::panel_2())
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .text_size(px(12.0))
                            .text_color(theme::text())
                            .child(stale_message(&stale)),
                    )
                    .child(widgets::button(
                        "usage-retry",
                        "Повторить",
                        move |_, cx: &mut App| {
                            retry_entity.update(cx, |view, cx| {
                                view.refresh(cx);
                                cx.notify();
                            });
                        },
                    ))
                    .into_any_element(),
            );
        }

        content = content.child(
            div()
                .flex()
                .flex_wrap()
                .items_end()
                .gap(px(24.0))
                .child(self.render_window_selector(cx))
                .child(self.render_metric_selector(cx)),
        );
        content = content.child(self.render_filter_chips(cx));

        if self.loading {
            content = content.child(widgets::muted(if self.data.is_some() {
                "обновляем…"
            } else {
                "загружаем…"
            }));
        }

        match self.data.clone() {
            Some(series) => {
                // The snapshot's own window and date, so a kept snapshot is
                // never mistaken for a fresh one.
                content =
                    content.child(div().text_size(px(11.0)).text_color(theme::muted()).child(
                        format!(
                            "Снимок на {} · окно {} → {}",
                            format_utc(series.as_of),
                            format_utc(series.from),
                            format_utc(series.to)
                        ),
                    ));

                if series_is_empty(&series) {
                    content = content.child(widgets::muted(
                        "Запросов в этом окне не записано: нули — измеренные значения, отсутствие измерения — разрыв.",
                    ));
                }
                content = content.child(self.render_summary(&series.totals));
                content = content.child(self.render_timeline(&series, cx));
                content = content.child(self.render_coverage(&series.totals));
                content = content.child(self.render_breakdown(
                    "Запросы по провайдерам",
                    Side::Provider,
                    &series.by_provider,
                    &series.totals,
                    cx,
                ));
                content = content.child(self.render_breakdown(
                    "Запросы по моделям",
                    Side::Model,
                    &series.by_model,
                    &series.totals,
                    cx,
                ));
            }
            None => {
                if !self.loading && self.error.is_none() && self.stale.is_none() {
                    content = content.child(widgets::empty_state("Нет данных об использовании"));
                }
            }
        }

        // The scrollable page: the content keeps its own height so everything
        // below the fold remains reachable.
        let page = div()
            .flex()
            .flex_col()
            .flex_1()
            .w_full()
            .id(theme::element_id("usage-page"))
            .overflow_y_scroll()
            .items_start()
            .child(content);

        div()
            .flex()
            .flex_col()
            .flex_1()
            .w_full()
            .p(px(theme::CONTENT_PADDING_X))
            .child(page)
    }
}

/// Whether a refresh for filter may start while in_flight is set.
///
/// The same filter already loading is left alone; a different filter
/// supersedes it.
fn may_start(in_flight: Option<&Filter>, filter: &Filter) -> bool {
    in_flight != Some(filter)
}

/// Toggle a filter value: clicking the active value clears it.
fn toggle(current: Option<String>, key: String) -> Option<String> {
    if current.as_deref() == Some(key.as_str()) {
        None
    } else {
        Some(key)
    }
}

/// The formatter of integers with a space as the thousands separator.
pub fn format_number(value: i64) -> String {
    let negative = value < 0;
    let digits = value.unsigned_abs().to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3 + 1);
    for (index, ch) in digits.chars().rev().enumerate() {
        if index > 0 && index % 3 == 0 {
            out.push(' ');
        }
        out.push(ch);
    }
    let mut grouped: String = out.chars().rev().collect();
    if negative {
        grouped.insert(0, '-');
    }
    grouped
}

/// An unsigned count with the same grouping.
fn format_count(value: u64) -> String {
    format_number(value as i64)
}

/// A count, or a dash when the gateway does not know it.
fn format_optional(value: Option<u64>) -> String {
    match value {
        Some(value) => format_count(value),
        None => "—".to_string(),
    }
}

/// A latency percentile, or a dash when the gateway has no observation.
fn milliseconds(value: Option<u64>) -> String {
    match value {
        Some(ms) => format!("{} ms", format_count(ms)),
        None => "—".to_string(),
    }
}

/// A success percentage, or None when nothing was recorded.
fn success_percent(successes: u64, requests: u64) -> Option<u64> {
    if requests == 0 {
        return None;
    }
    Some((successes as f64 / requests as f64 * 100.0).round() as u64)
}

/// Whether the whole window is empty.
///
/// An empty window shows an empty state, not 0 spent: zero requests with no
/// token values is absence of data, while a zero inside a non-empty window is
/// a real zero and stays visible.
fn series_is_empty(series: &UsageSeries) -> bool {
    let totals = &series.totals;
    totals.requests == 0
        && totals.successes == 0
        && totals.failures == 0
        && totals.input_tokens.unwrap_or(0) == 0
        && totals.output_tokens.unwrap_or(0) == 0
        && totals.cache_read_tokens.unwrap_or(0) == 0
}

/// How many samples a coverage field has in total.
fn coverage_total(field: &UsageFieldCoverage) -> u64 {
    field
        .reported
        .saturating_add(field.estimated)
        .saturating_add(field.historical)
        .saturating_add(field.unknown)
}

/// Convert Unix seconds to a UTC calendar date.
///
/// Howard Hinnant's civil_from_days; no timezone database is involved, which
/// is exactly what the UTC contract asks for.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (
        if month <= 2 { year + 1 } else { year },
        month as u32,
        day as u32,
    )
}

/// 2026-12-11 05:40 UTC.
fn format_utc(seconds: i64) -> String {
    let days = seconds.div_euclid(86_400);
    let rest = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02} UTC",
        rest / 3_600,
        (rest % 3_600) / 60
    )
}

/// The axis label of one bucket: hour and minute for a one-day window, the
/// date for the longer ones.
fn format_bucket_time(start: i64, bucket_seconds: i64) -> String {
    let days = start.div_euclid(86_400);
    let rest = start.rem_euclid(86_400);
    let (_, month, day) = civil_from_days(days);
    if bucket_seconds < 86_400 {
        format!("{:02}:{:02}", rest / 3_600, (rest % 3_600) / 60)
    } else {
        format!("{month:02}-{day:02}")
    }
}

/// The human label of a bucket size.
fn bucket_label(bucket: u32) -> String {
    match bucket {
        0 | 3_600 => "1 ч".to_string(),
        86_400 => "1 день".to_string(),
        other => format!("{other} с"),
    }
}

/// The label of a window.
fn window_label(days: u32) -> &'static str {
    WINDOWS
        .iter()
        .find(|(value, _)| *value == days)
        .map(|(_, label)| *label)
        .unwrap_or("другое окно")
}

/// The banner text of a kept snapshot.
fn stale_message(snapshot: &StaleSnapshot) -> String {
    format!(
        "Показан снимок ({} окно) по состоянию на {} — обновление не удалось: {}",
        window_label(snapshot.days),
        format_utc(snapshot.as_of),
        snapshot.message
    )
}

/// The compact latency line used by the summary.
fn latency_line(latency: &UsageSeriesLatency) -> String {
    format!(
        "p50 {} · p95 {} · {} замеров",
        milliseconds(latency.p50_ms),
        milliseconds(latency.p95_ms),
        format_count(latency.samples)
    )
}

/// The five values shown in the compact summary for the selected metric.
///
/// The chosen metric is the chart title; the other values stay in one line.
fn summary_items(metric: Metric, totals: &UsageSeriesTotals) -> Vec<(String, String)> {
    let item = |label: &str, value: String| (label.to_string(), value);
    match metric {
        Metric::Requests => vec![
            item("Успешно", format_count(totals.successes)),
            item("Сбои", format_count(totals.failures)),
            item("Вход, ток.", format_optional(totals.input_tokens)),
            item("Выход, ток.", format_optional(totals.output_tokens)),
            item("Кэш, ток.", format_optional(totals.cache_read_tokens)),
        ],
        Metric::Errors => vec![
            item("Запросы", format_count(totals.requests)),
            item("Успешно", format_count(totals.successes)),
            item("Вход, ток.", format_optional(totals.input_tokens)),
            item("Выход, ток.", format_optional(totals.output_tokens)),
            item("Кэш, ток.", format_optional(totals.cache_read_tokens)),
        ],
        Metric::Tokens => vec![
            item("Запросы", format_count(totals.requests)),
            item("Успешно", format_count(totals.successes)),
            item("Сбои", format_count(totals.failures)),
            item("Кэш, ток.", format_optional(totals.cache_read_tokens)),
            item("Задержка", latency_line(&totals.latency)),
        ],
    }
}

/// Aggregate a breakdown into ring slices: the biggest five rows plus Other.
///
/// Rows after the fifth, and the server's own `other` row, are summed into a
/// single "Other" slice. A row with an unknown value is not charted: a slice
/// cannot be sized from a guess; such rows are counted for the caption and
/// stay visible in the table.
fn ring_slices(rows: &[UsageSeriesBreakdown], metric: Metric, side: Side) -> (Vec<RingSlice>, u64) {
    let mut named: Vec<RingSlice> = Vec::new();
    let mut other_sum: u64 = 0;
    let mut unknown_rows: u64 = 0;

    for (index, row) in rows.iter().enumerate() {
        let value = metric.breakdown_value(row);
        if row.other {
            match value {
                Some(value) => other_sum = other_sum.saturating_add(value),
                None => unknown_rows += 1,
            }
            continue;
        }
        let Some(key) = side.key(row) else {
            unknown_rows += 1;
            continue;
        };
        match value {
            Some(value) if value > 0 => {
                named.push(RingSlice::new(
                    key,
                    value as f64,
                    widgets::series_color(index),
                ));
            }
            Some(_) => {}
            None => unknown_rows += 1,
        }
    }

    // Deterministic before the stable fold of `top_with_other`: value
    // descending, then label ascending.
    named.sort_by(|left, right| {
        right
            .value
            .total_cmp(&left.value)
            .then_with(|| left.label.cmp(&right.label))
    });

    let mut folded = widgets::top_with_other(named, TOP_SLICES);
    // The shared widget labels its remainder "Other"; the Russian screen uses
    // one neutral "Другое" slice for both that remainder and the server's row.
    for slice in &mut folded {
        if slice.label.as_ref() == "Other" {
            slice.label = "Другое".into();
        }
    }
    if other_sum > 0 {
        match folded.last_mut() {
            Some(last) if last.label.as_ref() == "Другое" => {
                last.value += other_sum as f64;
            }
            _ => folded.push(RingSlice::new("Другое", other_sum as f64, theme::muted())),
        }
    }

    (folded, unknown_rows)
}

/// Build the chart series for the selected metric.
///
/// The token mode plots input and output separately; the cache reads are a
/// separate KPI and table column and are never added to the input tokens.
/// A bucket whose token value the gateway does not know is a gap, not zero.
fn chart_series_for(series: &UsageSeries, metric: Metric) -> Vec<ChartSeries> {
    let points = &series.points;
    match metric {
        Metric::Requests => vec![
            ChartSeries::new(
                "Запросы",
                theme::paper(),
                points
                    .iter()
                    .map(|point| ChartPoint::new(point.start, point.end, point.requests as f64))
                    .collect(),
            )
            .with_unit("запр."),
        ],
        Metric::Errors => vec![
            ChartSeries::new(
                "Сбои",
                theme::failure(),
                points
                    .iter()
                    .map(|point| ChartPoint::new(point.start, point.end, point.failures as f64))
                    .collect(),
            )
            .with_unit("сбои"),
        ],
        Metric::Tokens => vec![
            ChartSeries::new(
                "Вход",
                theme::paper(),
                points
                    .iter()
                    .map(|point| match point.input_tokens {
                        Some(value) => ChartPoint::new(point.start, point.end, value as f64),
                        None => ChartPoint::gap(point.start, point.end),
                    })
                    .collect(),
            )
            .with_unit("ток."),
            ChartSeries::new(
                "Выход",
                theme::muted(),
                points
                    .iter()
                    .map(|point| match point.output_tokens {
                        Some(value) => ChartPoint::new(point.start, point.end, value as f64),
                        None => ChartPoint::gap(point.start, point.end),
                    })
                    .collect(),
            )
            .with_unit("ток."),
        ],
    }
}

/// The breakdown rows in the order the table shows them.
fn sorted_breakdown(
    rows: &[UsageSeriesBreakdown],
    metric: Metric,
    side: Side,
) -> Vec<&UsageSeriesBreakdown> {
    let mut sorted: Vec<&UsageSeriesBreakdown> = rows.iter().collect();
    sorted.sort_by(|left, right| {
        metric
            .breakdown_value(right)
            .cmp(&metric.breakdown_value(left))
            .then_with(|| side.label(left).cmp(&side.label(right)))
    });
    sorted
}

/// One cell of a text table, aligned like the CSS td.num.
fn cell_text(text: String, numeric: bool) -> AnyElement {
    div()
        .w_full()
        .min_w(px(0.0))
        .text_size(px(13.0))
        .text_color(theme::text())
        .text_align(if numeric {
            TextAlign::Right
        } else {
            TextAlign::Left
        })
        .child(text)
        .into_any_element()
}

/// A left-aligned text cell in the first column.
fn label_cell(text: impl Into<String>) -> AnyElement {
    div()
        .w_full()
        .min_w(px(0.0))
        .truncate()
        .text_size(px(13.0))
        .text_color(theme::text())
        .child(text.into())
        .into_any_element()
}

/// A right-aligned number cell.
fn number_cell(text: String) -> AnyElement {
    cell_text(text, true)
}

/// The header of a text table.
fn data_header(columns: &[&str]) -> AnyElement {
    div()
        .flex()
        .gap_3()
        .w_full()
        .px(px(10.0))
        .py(px(7.0))
        .border_b_1()
        .border_color(theme::border())
        .children(columns.iter().enumerate().map(|(index, column)| {
            div()
                .flex_1()
                .min_w(px(0.0))
                .text_size(px(11.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme::muted())
                .text_align(if index == 0 {
                    TextAlign::Left
                } else {
                    TextAlign::Right
                })
                .child(column.to_string())
        }))
        .into_any_element()
}

/// One row of a text table.
fn data_row(cells: Vec<AnyElement>) -> AnyElement {
    div()
        .flex()
        .gap_3()
        .w_full()
        .px(px(10.0))
        .py(px(6.0))
        .border_b_1()
        .border_color(theme::border())
        .children(
            cells
                .into_iter()
                .map(|cell| div().flex_1().min_w(px(0.0)).child(cell)),
        )
        .into_any_element()
}

/// A bordered table body.
fn table_panel(rows: Vec<AnyElement>) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .w_full()
        .bg(theme::panel())
        .border_1()
        .border_color(theme::border())
        .rounded(px(theme::RADIUS))
        .overflow_hidden()
        .children(rows)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_use_thousands_separators() {
        assert_eq!(format_number(0), "0");
        assert_eq!(format_number(999), "999");
        assert_eq!(format_number(1_000), "1 000");
        assert_eq!(format_number(2_854), "2 854");
        assert_eq!(format_number(24_929), "24 929");
        assert_eq!(format_number(61_081), "61 081");
        assert_eq!(format_number(1_234_567), "1 234 567");
        assert_eq!(format_number(-2_854), "-2 854");
    }

    #[test]
    fn a_missing_latency_is_a_dash() {
        assert_eq!(milliseconds(None), "—");
        assert_eq!(milliseconds(Some(1_234)), "1 234 ms");
        assert_eq!(milliseconds(Some(0)), "0 ms");
    }

    #[test]
    fn a_missing_token_value_is_a_dash_not_zero() {
        assert_eq!(format_optional(None), "—");
        assert_eq!(format_optional(Some(0)), "0");
    }

    #[test]
    fn the_success_rate_needs_requests() {
        assert_eq!(success_percent(0, 0), None);
        assert_eq!(success_percent(3, 4), Some(75));
        assert_eq!(success_percent(0, 5), Some(0));
    }

    #[test]
    fn unix_seconds_render_as_utc() {
        assert_eq!(format_utc(0), "1970-01-01 00:00 UTC");
        // 2026-12-11T00:00:00Z
        assert_eq!(format_utc(1_796_947_200), "2026-12-11 00:00 UTC");
        assert_eq!(
            format_utc(1_796_947_200 + 5 * 3_600 + 40 * 60),
            "2026-12-11 05:40 UTC"
        );
    }

    #[test]
    fn bucket_labels_follow_the_window() {
        let start = 1_796_947_200;
        assert_eq!(format_bucket_time(start, 3_600), "00:00");
        assert_eq!(format_bucket_time(start + 3_600, 3_600), "01:00");
        assert_eq!(format_bucket_time(start, 86_400), "12-11");
        assert_eq!(bucket_label(3_600), "1 ч");
        assert_eq!(bucket_label(86_400), "1 день");
        assert_eq!(bucket_label(90), "90 с");
    }

    #[test]
    fn cache_reads_are_not_added_to_input_tokens() {
        let totals = UsageSeriesTotals {
            input_tokens: Some(100),
            output_tokens: Some(20),
            cache_read_tokens: Some(900),
            ..UsageSeriesTotals::default()
        };
        assert_eq!(Metric::Tokens.totals_value(&totals), Some(120));
    }

    #[test]
    fn an_empty_window_is_empty_not_zero() {
        let mut series = UsageSeries::default();
        assert!(series_is_empty(&series));

        series.totals.requests = 1;
        assert!(!series_is_empty(&series));

        let zero_tokens = UsageSeries {
            totals: UsageSeriesTotals {
                requests: 1,
                input_tokens: Some(0),
                output_tokens: Some(0),
                ..UsageSeriesTotals::default()
            },
            ..UsageSeries::default()
        };
        assert!(!series_is_empty(&zero_tokens));
    }

    #[test]
    fn a_fresh_filter_only_starts_a_new_request() {
        let filter = Filter {
            days: 7,
            provider: Some("openai".to_string()),
            model: None,
        };
        assert!(may_start(None, &filter));
        assert!(!may_start(Some(&filter), &filter));

        let other = Filter {
            days: 1,
            ..filter.clone()
        };
        assert!(may_start(Some(&filter), &other));
    }

    #[test]
    fn clicking_the_active_filter_clears_it() {
        assert_eq!(
            toggle(None, "openai".to_string()),
            Some("openai".to_string())
        );
        assert_eq!(
            toggle(Some("openai".to_string()), "openai".to_string()),
            None
        );
        assert_eq!(
            toggle(Some("openai".to_string()), "groq".to_string()),
            Some("groq".to_string())
        );
    }

    #[test]
    fn the_stale_banner_names_its_date_and_window() {
        let stale = StaleSnapshot {
            as_of: 1_796_947_200,
            days: 1,
            message: "gateway unavailable".to_string(),
        };
        let text = stale_message(&stale);
        assert!(text.contains("24 часа"));
        assert!(text.contains("2026-12-11 00:00 UTC"));
        assert!(text.contains("gateway unavailable"));
    }

    #[test]
    fn coverage_is_known_only_when_it_has_samples() {
        let field = UsageFieldCoverage::default();
        assert_eq!(coverage_total(&field), 0);

        let field = UsageFieldCoverage {
            reported: 3,
            estimated: 1,
            historical: 0,
            unknown: 2,
        };
        assert_eq!(coverage_total(&field), 6);
    }

    fn breakdown(provider: &str, requests: u64) -> UsageSeriesBreakdown {
        UsageSeriesBreakdown {
            provider: Some(provider.to_string()),
            requests,
            successes: requests,
            ..UsageSeriesBreakdown::default()
        }
    }

    #[test]
    fn the_ring_keeps_five_named_slices_and_one_other() {
        let rows = vec![
            breakdown("a", 10),
            breakdown("b", 9),
            breakdown("c", 8),
            breakdown("d", 7),
            breakdown("e", 6),
            breakdown("f", 5),
            UsageSeriesBreakdown {
                other: true,
                requests: 40,
                ..UsageSeriesBreakdown::default()
            },
        ];
        let (ring, unknown) = ring_slices(&rows, Metric::Requests, Side::Provider);
        assert_eq!(ring.len(), 6);
        assert_eq!(ring[0].label.as_ref(), "a");
        assert_eq!(ring[4].label.as_ref(), "e");
        assert_eq!(ring[5].label.as_ref(), "Другое");
        // f (5, below the top five) + the server's own other row (40)
        assert_eq!(ring[5].value, 45.0);
        assert_eq!(unknown, 0);
    }

    #[test]
    fn the_ring_counts_unknown_rows_instead_of_charting_them() {
        let row = UsageSeriesBreakdown {
            provider: Some("a".to_string()),
            requests: 10,
            input_tokens: Some(5),
            output_tokens: None,
            ..UsageSeriesBreakdown::default()
        };
        let (ring, unknown) = ring_slices(&[row], Metric::Tokens, Side::Provider);
        assert!(ring.is_empty());
        assert_eq!(unknown, 1);
    }

    #[test]
    fn token_chart_gaps_follow_each_field() {
        let series = UsageSeries {
            bucket: 3_600,
            points: vec![UsageSeriesPoint {
                start: 0,
                end: 3_600,
                requests: 1,
                input_tokens: None,
                output_tokens: Some(5),
                ..UsageSeriesPoint::default()
            }],
            ..UsageSeries::default()
        };
        let chart = chart_series_for(&series, Metric::Tokens);
        assert_eq!(chart.len(), 2);
        assert!(!chart[0].points[0].present);
        assert!(chart[1].points[0].present);
        assert_eq!(chart[1].points[0].value, 5.0);
    }

    #[test]
    fn a_recorded_zero_stays_a_zero() {
        let series = UsageSeries {
            points: vec![UsageSeriesPoint::default()],
            ..UsageSeries::default()
        };
        let chart = chart_series_for(&series, Metric::Requests);
        assert!(chart[0].points[0].present);
        assert_eq!(chart[0].points[0].value, 0.0);
    }

    #[test]
    fn the_breakdown_order_is_deterministic() {
        let rows = vec![breakdown("b", 5), breakdown("a", 5), breakdown("c", 9)];
        let order: Vec<String> = sorted_breakdown(&rows, Metric::Requests, Side::Provider)
            .into_iter()
            .map(|row| Side::Provider.label(row))
            .collect();
        assert_eq!(order, vec!["c", "a", "b"]);
    }

    #[test]
    fn the_compact_summary_has_five_values_per_metric() {
        let totals = UsageSeriesTotals {
            requests: 10,
            successes: 8,
            failures: 2,
            input_tokens: Some(100),
            output_tokens: Some(20),
            cache_read_tokens: Some(5),
            latency: UsageSeriesLatency {
                p50_ms: Some(12),
                p95_ms: Some(40),
                samples: 7,
            },
            ..UsageSeriesTotals::default()
        };
        for metric in Metric::ALL {
            let items = summary_items(metric, &totals);
            assert_eq!(items.len(), 5, "{metric:?}");
        }
        let tokens = summary_items(Metric::Tokens, &totals);
        assert_eq!(tokens[4].0, "Задержка");
        assert!(tokens[4].1.contains("p50 12 ms"));
        let requests = summary_items(Metric::Requests, &totals);
        assert_eq!(requests[0].0, "Успешно");
        assert_eq!(requests[0].1, "8");
    }

    #[test]
    fn a_zero_bucket_stays_present_for_every_metric() {
        let series = UsageSeries {
            bucket: 86_400,
            points: vec![UsageSeriesPoint {
                start: 0,
                end: 86_400,
                requests: 0,
                successes: 0,
                failures: 0,
                input_tokens: None,
                output_tokens: None,
                cache_read_tokens: None,
            }],
            ..UsageSeries::default()
        };
        for metric in [Metric::Requests, Metric::Errors] {
            let chart = chart_series_for(&series, metric);
            assert!(chart[0].points[0].present);
            assert_eq!(chart[0].points[0].value, 0.0);
        }
        let tokens = chart_series_for(&series, Metric::Tokens);
        assert!(!tokens[0].points[0].present);
    }
}
