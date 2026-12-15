//! Logs — the API call log and the router's application log.
//!
//! Ported from `desktop/ui/src/views/Logs.svelte`: two sources, a row limit
//! and a refresh action. The call log keeps a compact row (time, HTTP code,
//! model, duration, short reason); the selected row opens the cleaned
//! diagnostics below the toolbar. Enter opens the row and Escape returns
//! focus to the list, matching the provider screen.

use gpui::prelude::*;
use gpui::{
    AnyElement, App, Context, CursorStyle, FocusHandle, FontWeight, Hsla, IntoElement,
    KeyDownEvent, Render, SharedString, UniformListScrollHandle, Window, div, px, rems,
    uniform_list,
};

use super::overview::click;
use crate::api::{self, AppLogsResponse, CallLog, LogsResponse};
use crate::theme;
use crate::widgets::{self, ColumnAlign, ColumnDef, ColumnSizing, Tone};

/// Which of the two logs the page shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogSource {
    /// The API call log — one row per call.
    Calls,
    /// The router's own log — one line per entry.
    Application,
}

/// The row counts the limit selector offers.
const LIMITS: [usize; 4] = [25, 50, 100, 250];

/// The row count the view starts with.
const DEFAULT_LIMIT: usize = 50;

/// The height of one row of the call log.
const ROW_HEIGHT: f32 = 32.0;

/// The application log is denser but also has a uniform row height.
const APP_ROW_HEIGHT: f32 = 24.0;

/// The width of the HTTP-code column.
const STATUS_WIDTH: u32 = 72;

/// The width of the duration column.
const DURATION_WIDTH: u32 = 96;

/// The shared column model of the call log table.
///
/// Header and data rows are both built from this definition, so their widths
/// and alignment cannot drift apart.
fn call_log_columns() -> [ColumnDef; 5] {
    [
        ColumnDef {
            label: "Время (UTC)",
            sizing: ColumnSizing::Flex,
            align: ColumnAlign::Left,
        },
        ColumnDef {
            label: "HTTP",
            sizing: ColumnSizing::Fixed(STATUS_WIDTH),
            align: ColumnAlign::Left,
        },
        ColumnDef {
            label: "Модель",
            sizing: ColumnSizing::Flex,
            align: ColumnAlign::Left,
        },
        ColumnDef {
            label: "Задержка, мс",
            sizing: ColumnSizing::Fixed(DURATION_WIDTH),
            align: ColumnAlign::Right,
        },
        ColumnDef {
            label: "Причина",
            sizing: ColumnSizing::GrowBasis(260),
            align: ColumnAlign::Left,
        },
    ]
}

/// The Logs section.
pub struct LogsView {
    /// The loaded payload of the call log.
    pub data: Option<LogsResponse>,
    /// The last failure, rendered as a banner.
    pub error: Option<String>,
    /// Whether a request is in flight.
    pub loading: bool,
    /// How many rows to fetch.
    pub limit: usize,
    /// Which of the two logs is on screen.
    pub source: LogSource,
    /// The application log lines.
    pub app_lines: Vec<String>,
    /// Whether the application log request is in flight.
    pub app_loading: bool,
    /// The last failure of the application log.
    pub app_error: Option<String>,
    /// The call row whose diagnostics are open.
    opened: Option<usize>,
    /// The keyboard cursor in the call table.
    cursor: Option<usize>,
    /// The list owns focus and the arrow keys; Enter opens diagnostics.
    list_focus: FocusHandle,
    /// The diagnostics panel owns focus while it is open; Escape closes it.
    details_focus: FocusHandle,
    /// Keeps the keyboard cursor visible in the virtual list.
    scroll: UniformListScrollHandle,
}

impl LogsView {
    /// Build the view and load the call log.
    pub fn new(cx: &mut Context<Self>) -> Self {
        let mut view = Self {
            data: None,
            error: None,
            loading: true,
            limit: DEFAULT_LIMIT,
            source: LogSource::Calls,
            app_lines: Vec::new(),
            app_loading: false,
            app_error: None,
            opened: None,
            cursor: None,
            list_focus: cx.focus_handle(),
            details_focus: cx.focus_handle(),
            scroll: UniformListScrollHandle::new(),
        };
        view.refresh(cx);
        view
    }

    /// Reload the call log from the gateway.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        let Some(client) = api::session_client(cx) else {
            self.loading = false;
            return;
        };
        self.loading = true;
        let limit = self.limit;
        api::spawn_request(
            cx,
            move || client.get_json::<LogsResponse>(&format!("/api/logs?limit={limit}")),
            |result, view: &mut LogsView, cx| {
                match result {
                    Ok(payload) => {
                        // The gateway reports a failed read in the payload itself.
                        view.error = payload.error.clone();
                        view.data = Some(payload);
                        let count = view.call_count();
                        if count == 0 {
                            view.opened = None;
                            view.cursor = None;
                        } else {
                            if view.opened.is_some_and(|index| index >= count) {
                                view.opened = None;
                            }
                            view.cursor =
                                Some(view.cursor.map(|index| index.min(count - 1)).unwrap_or(0));
                        }
                    }
                    Err(error) => {
                        view.error = Some(error.to_string());
                        crate::app::report_error(cx, &error);
                    }
                }
                view.loading = false;
                cx.notify();
            },
        );
    }

    /// Reload the application log from the gateway.
    pub fn refresh_app(&mut self, cx: &mut Context<Self>) {
        let Some(client) = api::session_client(cx) else {
            self.app_loading = false;
            return;
        };
        self.app_loading = true;
        let limit = self.limit;
        api::spawn_request(
            cx,
            move || client.get_json::<AppLogsResponse>(&format!("/api/logs/app?limit={limit}")),
            |result, view: &mut LogsView, cx| {
                match result {
                    Ok(payload) => {
                        view.app_lines = payload.lines;
                        view.app_error = None;
                    }
                    Err(error) => {
                        view.app_lines.clear();
                        view.app_error = Some(error.to_string());
                        crate::app::report_error(cx, &error);
                    }
                }
                view.app_loading = false;
                cx.notify();
            },
        );
    }

    /// The number of rows in the loaded call log.
    fn call_count(&self) -> usize {
        self.data.as_ref().map_or(0, |payload| payload.logs.len())
    }

    /// Reload whichever log is on screen.
    fn reload(&mut self, cx: &mut Context<Self>) {
        match self.source {
            LogSource::Calls => self.refresh(cx),
            LogSource::Application => self.refresh_app(cx),
        }
    }

    /// Show one of the two logs. The application log is fetched on the way in,
    /// the way the web view does it.
    fn select_source(&mut self, source: LogSource, cx: &mut Context<Self>) {
        self.source = source;
        if source == LogSource::Application {
            self.refresh_app(cx);
        }
        cx.notify();
    }

    /// Change the row limit and reload the log on screen.
    fn set_limit(&mut self, limit: usize, cx: &mut Context<Self>) {
        if self.limit == limit {
            return;
        }
        self.limit = limit;
        self.reload(cx);
        cx.notify();
    }

    /// Open diagnostics for a row, or close them when it is already open.
    fn open_row(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if index >= self.call_count() {
            return;
        }
        if self.opened == Some(index) {
            self.close_details(window, cx);
            return;
        }
        self.opened = Some(index);
        self.cursor = Some(index);
        window.focus(&self.details_focus);
        cx.notify();
    }

    /// Close diagnostics and return focus to the call list.
    fn close_details(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.opened = None;
        window.focus(&self.list_focus);
        cx.notify();
    }

    /// Arrow keys move the cursor, Enter opens the row, Escape closes details.
    fn handle_list_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let count = self.call_count();
        if count == 0 {
            return;
        }
        let current = self.cursor.unwrap_or(0).min(count - 1);
        let key = event.keystroke.key.as_str();
        let next = match key {
            "up" => current.saturating_sub(1),
            "down" => (current + 1).min(count - 1),
            "home" => 0,
            "end" => count - 1,
            "enter" => {
                self.open_row(current, window, cx);
                cx.stop_propagation();
                return;
            }
            "escape" if self.opened.is_some() => {
                self.close_details(window, cx);
                cx.stop_propagation();
                return;
            }
            _ => return,
        };
        self.cursor = Some(next);
        self.scroll.scroll_to_item(next, gpui::ScrollStrategy::Top);
        cx.stop_propagation();
        cx.notify();
    }

    /// The toolbar: the source tabs, the row limit and the refresh action.
    fn render_toolbar(&self, cx: &mut Context<Self>) -> AnyElement {
        let this = cx.entity();

        let mut tabs = Vec::new();
        for (source, label) in [
            (LogSource::Calls, "Вызовы API"),
            (LogSource::Application, "Приложение"),
        ] {
            let this = this.clone();
            let active = self.source == source;
            tabs.push(
                tab_button(label, active, move |_window, cx| {
                    this.update(cx, |view, cx| view.select_source(source, cx));
                })
                .into_any_element(),
            );
        }

        let mut limits = Vec::new();
        for limit in LIMITS {
            let this = this.clone();
            let active = self.limit == limit;
            limits.push(
                limit_button(limit, active, move |_window, cx| {
                    this.update(cx, |view, cx| view.set_limit(limit, cx));
                })
                .into_any_element(),
            );
        }

        let this = cx.entity();
        let refresh = widgets::button("logs-refresh", "Обновить", move |_window, cx| {
            this.update(cx, |view, cx| view.reload(cx));
        });

        div()
            .flex()
            .flex_wrap()
            .flex_shrink_0()
            .items_center()
            .justify_between()
            .gap_2()
            .p_2()
            .rounded(px(theme::RADIUS))
            .border_1()
            .border_color(theme::border())
            .bg(theme::panel())
            .child(filter_group().children(tabs))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .when(self.source == LogSource::Calls, |actions| {
                        actions.child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(widgets::muted("Строк"))
                                .child(filter_group().children(limits)),
                        )
                    })
                    .when(
                        self.source == LogSource::Calls
                            && self.loading
                            && self.data.as_ref().is_some_and(|data| !data.logs.is_empty()),
                        |actions| actions.child(widgets::badge("Обновляем…", Tone::Neutral)),
                    )
                    .child(refresh),
            )
            .into_any_element()
    }

    /// The failure banner of the log on screen.
    fn render_banner(&self) -> Option<AnyElement> {
        let (title, message) = match self.source {
            LogSource::Calls => ("Не удалось загрузить вызовы API", self.error.as_ref()?),
            LogSource::Application => (
                "Не удалось загрузить журнал приложения",
                self.app_error.as_ref()?,
            ),
        };
        Some(
            div()
                .flex()
                .flex_col()
                .flex_shrink_0()
                .gap_1()
                .p(px(9.0))
                .px(px(12.0))
                .rounded(px(theme::RADIUS))
                .border_l_2()
                .border_color(theme::failure())
                .bg(theme::raised())
                .text_size(rems(0.875))
                .line_height(rems(1.25))
                .text_color(theme::paper())
                .child(div().font_weight(FontWeight::SEMIBOLD).child(title))
                .child(clean_diagnostic(message))
                .into_any_element(),
        )
    }

    /// Cleaned diagnostics of the selected call.
    fn render_details(&self, row: &CallLog, cx: &Context<Self>) -> AnyElement {
        let code = status_code(row.status.as_deref());
        let meaning = status_meaning(code);
        let status_value = row
            .status
            .clone()
            .filter(|status| !status.trim().is_empty())
            .unwrap_or_else(|| "—".to_string());
        let model = row
            .model
            .clone()
            .or_else(|| row.requested_model.clone())
            .unwrap_or_else(|| "Нет данных".to_string());
        let requested = row
            .requested_model
            .clone()
            .filter(|requested| row.model.as_deref() != Some(requested.as_str()));
        let provider = row
            .provider
            .clone()
            .unwrap_or_else(|| "Нет данных".to_string());
        let duration = match row.duration_ms {
            Some(value) => format!("{value} мс"),
            None => "Нет данных".to_string(),
        };
        let tokens = format!(
            "Вход: {} · Выход: {}",
            optional_tokens(row.tokens_input),
            optional_tokens(row.tokens_output)
        );
        let cleaned = clean_diagnostic(row.error_summary.as_deref().unwrap_or(""));
        let reason = if cleaned.is_empty() {
            if code.is_some_and(|code| (200..300).contains(&code)) {
                "Запрос завершён успешно".to_string()
            } else {
                meaning.to_string()
            }
        } else {
            cleaned
        };

        let mut fields = vec![
            detail_field(
                "Время (UTC)",
                short_time(row.timestamp.as_deref().unwrap_or_default()),
                true,
                None,
            ),
            detail_field(
                "HTTP-код",
                format!("{status_value} · {meaning}"),
                true,
                Some(status_color(code)),
            ),
            detail_field("Провайдер", provider, true, None),
            detail_field("Модель", model, true, None),
        ];
        if let Some(requested) = requested {
            fields.push(detail_field("Запрошенная модель", requested, true, None));
        }
        if let Some(combo) = row
            .combo_name
            .clone()
            .filter(|combo| !combo.trim().is_empty())
        {
            fields.push(detail_field("Комбо", combo, true, None));
        }
        fields.push(detail_field("Задержка", duration, false, None));
        fields.push(detail_field("Расход", tokens, false, None));
        fields.push(detail_field(
            "Идентификатор запроса",
            "Нет в ответе API /api/logs".to_string(),
            false,
            Some(theme::muted()),
        ));

        div()
            .id("logs-details")
            .track_focus(&self.details_focus)
            .tab_stop(true)
            .flex()
            .flex_col()
            .flex_shrink_0()
            .gap_2()
            .p_3()
            .rounded(px(theme::RADIUS))
            .border_1()
            .border_color(theme::rule())
            .bg(theme::raised())
            .focus(|style| style.shadow(theme::focus_ring()))
            .on_key_down(cx.listener(|view, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" {
                    view.close_details(window, cx);
                    cx.stop_propagation();
                }
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .text_size(rems(0.875))
                            .line_height(rems(1.25))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme::paper())
                            .child("Диагностика вызова"),
                    )
                    .child(widgets::compact_button(
                        "logs-close-details",
                        "Свернуть",
                        true,
                        click(cx, Self::close_details),
                    )),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_x(px(16.0))
                    .gap_y(px(6.0))
                    .children(fields),
            )
            .child(detail_field("Причина", reason, false, None))
            .into_any_element()
    }

    /// The call log: a table of the most recent calls.
    fn render_calls(&self, cx: &mut Context<Self>) -> AnyElement {
        let count = self.call_count();
        let columns = call_log_columns();
        let panel = log_panel().child(widgets::defined_header(&columns));
        if count == 0 {
            let empty = panel
                .child(if self.loading {
                    log_state("Загружаем вызовы API…", None)
                } else if self.error.is_some() {
                    log_state(
                        "Нет данных для показа.",
                        Some("Нажмите «Обновить», чтобы повторить."),
                    )
                } else {
                    log_state(
                        "Вызовы API ещё не записаны.",
                        Some("Новые вызовы появятся здесь после обновления."),
                    )
                })
                .into_any_element();
            return div()
                .id("logs-calls-focus")
                .track_focus(&self.list_focus)
                .tab_stop(true)
                .focus(|style| style.border_color(theme::paper()))
                .border_1()
                .border_color(gpui::transparent_black())
                .rounded(px(theme::RADIUS))
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .w_full()
                .on_key_down(cx.listener(|view, event: &KeyDownEvent, window, cx| {
                    view.handle_list_key(event, window, cx);
                }))
                .child(empty)
                .into_any_element();
        }

        let this = cx.entity();
        let rows = uniform_list(
            theme::element_id("logs-calls-scroll"),
            count,
            move |range, _window, app| {
                let state = this.read(app);
                let columns = call_log_columns();
                range
                    .filter_map(|index| {
                        let row = state.data.as_ref()?.logs.get(index)?;
                        let selected = state.opened == Some(index);
                        let cursor = state.cursor == Some(index);
                        let cells = call_cells(row);
                        let entity = this.clone();
                        Some(
                            div()
                                .id(theme::element_id(format!("logs-row:{index}")))
                                .relative()
                                .w_full()
                                .min_w_0()
                                .cursor(CursorStyle::PointingHand)
                                .when(selected, |row| row.bg(theme::selected()))
                                .when(cursor, |row| {
                                    row.child(
                                        div()
                                            .absolute()
                                            .left_0()
                                            .top_1()
                                            .bottom_1()
                                            .w(px(2.0))
                                            .bg(theme::paper()),
                                    )
                                })
                                .hover(|style| style.bg(theme::raised()))
                                .on_click(move |_event, window, cx| {
                                    entity.update(cx, |view, cx| {
                                        view.open_row(index, window, cx);
                                    });
                                })
                                .child(widgets::defined_row(&columns, cells, ROW_HEIGHT)),
                        )
                    })
                    .collect::<Vec<_>>()
            },
        )
        .track_scroll(self.scroll.clone())
        .flex_1()
        .min_h_0()
        .w_full();

        div()
            .id("logs-calls-focus")
            .track_focus(&self.list_focus)
            .tab_stop(true)
            .focus(|style| style.shadow(theme::focus_ring()))
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .w_full()
            .on_key_down(cx.listener(|view, event: &KeyDownEvent, window, cx| {
                view.handle_list_key(event, window, cx);
            }))
            .child(panel.child(rows))
            .into_any_element()
    }

    /// The application log: one mono line per entry.
    fn render_application(&self, cx: &mut Context<Self>) -> AnyElement {
        let panel = log_panel();
        if self.app_loading || self.app_lines.is_empty() {
            return panel
                .child(if self.app_loading {
                    log_state("Загружаем журнал приложения…", None)
                } else if self.app_error.is_some() {
                    log_state(
                        "Нет данных для показа.",
                        Some("Нажмите «Обновить», чтобы повторить."),
                    )
                } else {
                    log_state(
                        "Записей журнала приложения пока нет.",
                        Some("Нажмите «Обновить», чтобы проверить новые записи."),
                    )
                })
                .into_any_element();
        }

        let this = cx.entity();
        let lines = uniform_list(
            theme::element_id("logs-app-scroll"),
            self.app_lines.len(),
            move |range, _window, cx| {
                this.read(cx)
                    .app_lines
                    .iter()
                    .skip(range.start)
                    .take(range.len())
                    .map(|line| application_line(line))
                    .collect::<Vec<_>>()
            },
        )
        .flex_1()
        .min_h_0()
        .w_full();
        panel.child(lines).into_any_element()
    }
}

impl Render for LogsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let details = if self.source == LogSource::Calls && self.opened.is_some() {
            self.data
                .as_ref()
                .and_then(|data| self.opened.and_then(|index| data.logs.get(index)))
                .map(|row| self.render_details(row, cx))
        } else {
            None
        };
        div()
            .flex()
            .flex_col()
            .p_6()
            .gap_3()
            .size_full()
            .min_h_0()
            .overflow_hidden()
            .child(widgets::page_header(
                "Журнал",
                "Последние вызовы API и журнал приложения.",
            ))
            .child(self.render_toolbar(cx))
            .children(self.render_banner())
            .children(details)
            .child(match self.source {
                LogSource::Calls => self.render_calls(cx),
                LogSource::Application => self.render_application(cx),
            })
            .child(log_note())
            .into_any_element()
    }
}

fn log_panel() -> gpui::Div {
    widgets::table_panel(std::iter::empty::<AnyElement>())
        .flex_1()
        .min_h_0()
}

/// Keep load and empty messages inside the same panel as the rows.
fn log_state(title: &'static str, detail: Option<&'static str>) -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .items_center()
        .gap_1()
        .p_6()
        .text_center()
        .text_color(theme::text())
        .text_size(px(13.0))
        .child(div().font_weight(FontWeight::SEMIBOLD).child(title))
        .children(detail.map(widgets::muted))
}

/// Parse the textual HTTP code sent by the gateway.
fn status_code(status: Option<&str>) -> Option<i64> {
    status.and_then(|status| status.trim().parse::<i64>().ok())
}

/// What a status code means to the operator — 429 is a limit, 5xx a failure.
fn status_meaning(code: Option<i64>) -> &'static str {
    match code {
        Some(429) => "Ограничение",
        Some(code) if code >= 500 => "Сбой",
        Some(code) if code >= 400 => "Ошибка запроса",
        Some(code) if (200..300).contains(&code) => "Успех",
        Some(code) if (300..400).contains(&code) => "Перенаправление",
        _ => "Нет кода",
    }
}

/// Colour the code by role: lime only for a confirmed 2xx of this call.
fn status_color(code: Option<i64>) -> Hsla {
    match code {
        Some(429) => theme::limit(),
        Some(code) if code >= 500 => theme::failure(),
        Some(code) if (200..300).contains(&code) => theme::signal(),
        _ => theme::muted(),
    }
}

/// Shorten a timestamp: `2026-11-09T01:44:00.123Z` becomes
/// `2026-11-09 01:44:00`.
fn short_time(value: &str) -> String {
    let mut text = value.replacen('T', " ", 1);
    if let Some(dot) = text.rfind('.') {
        let tail = text[dot + 1..]
            .strip_suffix('Z')
            .unwrap_or(&text[dot + 1..]);
        if !tail.is_empty() && tail.chars().all(|character| character.is_ascii_digit()) {
            text.truncate(dot);
        }
    }
    text
}

/// Remove terminal escapes, control characters and secret-like fragments.
fn clean_diagnostic(text: &str) -> String {
    let stripped = widgets::strip_ansi(text);
    let collapsed: String = stripped
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let collapsed = collapsed.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out: Vec<String> = Vec::new();
    let mut hide_next = false;
    for word in collapsed.split(' ') {
        if word.is_empty() {
            continue;
        }
        if hide_next {
            hide_next = false;
            out.push("[скрыто]".to_string());
            continue;
        }
        if word.eq_ignore_ascii_case("bearer") {
            out.push(word.to_string());
            hide_next = true;
            continue;
        }
        out.push(redact_word(word));
    }
    out.join(" ")
}

fn redact_word(word: &str) -> String {
    let lower = word.to_ascii_lowercase();
    for prefix in ["sk-", "oc_sk_", "sk-ant-", "ghp_", "xoxb-", "eyj"] {
        if lower.starts_with(prefix) {
            return "[скрыто]".to_string();
        }
    }
    if let Some((key, _)) = word.split_once('=') {
        let key_lower = key.to_ascii_lowercase();
        if [
            "api_key",
            "apikey",
            "key",
            "token",
            "secret",
            "password",
            "authorization",
        ]
        .contains(&key_lower.as_str())
        {
            return format!("{key}=[скрыто]");
        }
    }
    word.to_string()
}

fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut shortened: String = text.chars().take(max).collect();
    shortened.push('…');
    shortened
}

fn optional_tokens(value: Option<i64>) -> String {
    value
        .map(|value| value.to_string())
        .unwrap_or_else(|| "—".to_string())
}

/// The short reason in the row: the status meaning plus the cleaned summary.
fn short_reason(row: &CallLog) -> String {
    let code = status_code(row.status.as_deref());
    let meaning = status_meaning(code);
    let summary = truncate_chars(
        &clean_diagnostic(row.error_summary.as_deref().unwrap_or("")),
        96,
    );
    match (summary.is_empty(), code) {
        (false, Some(code)) if (200..300).contains(&code) => summary,
        (false, _) => format!("{meaning} · {summary}"),
        (true, Some(code)) if (200..300).contains(&code) => "—".to_string(),
        (true, _) => meaning.to_string(),
    }
}

/// One cell of the diagnostics panel.
fn detail_field(label: &'static str, value: String, mono: bool, color: Option<Hsla>) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .gap_1()
        .min_w(px(160.0))
        .max_w(px(360.0))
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
                .text_color(color.unwrap_or_else(theme::paper))
                .when(mono, |line| line.font(gpui::font(theme::MONO_FAMILY)))
                .whitespace_normal()
                .child(value),
        )
        .into_any_element()
}

/// Build the cells of one call-log row.
fn call_cells(row: &CallLog) -> Vec<AnyElement> {
    let model = row
        .model
        .clone()
        .or_else(|| row.requested_model.clone())
        .unwrap_or_else(|| "—".to_string());
    let time = short_time(row.timestamp.as_deref().unwrap_or_default());
    let duration = row
        .duration_ms
        .map(|value| value.to_string())
        .unwrap_or_else(|| "—".to_string());
    let code = status_code(row.status.as_deref());
    let status = row
        .status
        .clone()
        .filter(|status| !status.trim().is_empty())
        .unwrap_or_else(|| "—".to_string());
    vec![
        mono_text(time, true).into_any_element(),
        div()
            .w_full()
            .min_w_0()
            .truncate()
            .font(gpui::font(theme::MONO_FAMILY))
            .text_size(rems(0.75))
            .line_height(rems(1.0))
            .text_color(status_color(code))
            .child(status)
            .into_any_element(),
        mono_text(model, false).into_any_element(),
        mono_text(duration, false).into_any_element(),
        muted_text(short_reason(row)).into_any_element(),
    ]
}

/// Monospaced cell text that truncates instead of forcing the column wider.
fn mono_text(text: impl Into<SharedString>, muted: bool) -> gpui::Div {
    div()
        .w_full()
        .min_w_0()
        .font(gpui::font(theme::MONO_FAMILY))
        .text_size(px(12.0))
        .text_color(if muted { theme::muted() } else { theme::text() })
        .truncate()
        .child(text.into())
}

/// Muted cell text for the reason column.
fn muted_text(text: impl Into<SharedString>) -> gpui::Div {
    div()
        .w_full()
        .min_w_0()
        .text_size(px(13.0))
        .text_color(theme::muted())
        .truncate()
        .child(text.into())
}

/// One line of the application log with ANSI escapes removed.
fn application_line(line: &str) -> AnyElement {
    div()
        .flex()
        .items_center()
        .w_full()
        .min_w_0()
        .h(px(APP_ROW_HEIGHT))
        .px_3()
        .border_b_1()
        .border_color(theme::border())
        .hover(|style| style.bg(theme::panel_2()))
        .child(mono_text(widgets::strip_ansi(line), false))
        .into_any_element()
}

fn filter_group() -> gpui::Div {
    div()
        .flex()
        .items_center()
        .gap_1()
        .p_1()
        .rounded(px(theme::RADIUS))
        .bg(theme::bg())
}

/// A tab of the source switch.
fn tab_button(
    label: impl Into<SharedString>,
    active: bool,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let label = label.into();
    filter_button(format!("log-tab:{label}"), active, on_click).child(label)
}

/// One option of the row limit selector.
fn limit_button(
    limit: usize,
    active: bool,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
) -> impl IntoElement {
    filter_button(format!("log-limit:{limit}"), active, on_click)
        .min_w(px(40.0))
        .font_family(theme::MONO_FAMILY)
        .child(limit.to_string())
}

fn filter_button(
    id: String,
    active: bool,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(theme::element_id(id))
        .focusable()
        .tab_stop(true)
        .focus(|style| style.shadow(theme::focus_ring()))
        .flex()
        .items_center()
        .justify_center()
        .flex_none()
        .min_h(rems(1.75))
        .px_2()
        .rounded(px(theme::RADIUS_SM))
        .border_b_2()
        .border_color(if active {
            theme::paper()
        } else {
            gpui::transparent_black()
        })
        .text_size(rems(0.75))
        .line_height(rems(1.0))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(if active {
            theme::paper()
        } else {
            theme::muted()
        })
        .hover(move |style| {
            if active {
                style.text_color(theme::paper())
            } else {
                style.bg(theme::selected()).text_color(theme::paper())
            }
        })
        .cursor(CursorStyle::PointingHand)
        .on_click(move |_event, window, cx| on_click(window, cx))
}

/// The note under the logs.
fn log_note() -> AnyElement {
    div()
        .flex()
        .flex_wrap()
        .flex_shrink_0()
        .items_center()
        .gap_1()
        .child(
            div()
                .text_size(px(13.0))
                .text_color(theme::muted())
                .child("Журнал приложения пишется в"),
        )
        .child(
            div()
                .font(gpui::font(theme::MONO_FAMILY))
                .text_size(px(12.0))
                .text_color(theme::muted())
                .child("gateway.log"),
        )
        .child(
            div()
                .text_size(px(13.0))
                .text_color(theme::muted())
                .child("в каталоге данных (уровень RUST_LOG)."),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_timestamp_loses_its_fraction() {
        assert_eq!(
            short_time("2026-11-09T01:44:00.123456Z"),
            "2026-11-09 01:44:00"
        );
        assert_eq!(short_time("2026-11-09T01:44:00Z"), "2026-11-09 01:44:00Z");
        assert_eq!(short_time("2026-11-09 01:44:00"), "2026-11-09 01:44:00");
        assert_eq!(short_time(""), "");
    }

    #[test]
    fn a_429_limit_and_a_502_failure_stay_apart() {
        assert_eq!(status_meaning(status_code(Some("429"))), "Ограничение");
        assert_eq!(status_meaning(status_code(Some("502"))), "Сбой");
        assert_eq!(status_color(status_code(Some("429"))), theme::limit());
        assert_eq!(status_color(status_code(Some("502"))), theme::failure());
        assert_eq!(status_meaning(status_code(Some("404"))), "Ошибка запроса");
        assert_eq!(status_color(status_code(Some("404"))), theme::muted());
        assert_eq!(status_meaning(status_code(Some("200"))), "Успех");
        assert_eq!(status_color(status_code(Some("200"))), theme::signal());
        assert_eq!(status_meaning(status_code(Some("nonsense"))), "Нет кода");
    }

    #[test]
    fn diagnostics_are_cleaned_of_ansi_and_secrets() {
        let raw = "\u{1b}[31mupstream\u{1b}[0m failed Bearer secret123 sk-live-abc api_key=XYZ";
        let cleaned = clean_diagnostic(raw);
        assert!(cleaned.contains("upstream failed"), "{cleaned}");
        assert!(!cleaned.contains("secret123"), "{cleaned}");
        assert!(!cleaned.contains("sk-live-abc"), "{cleaned}");
        assert!(!cleaned.contains("XYZ"), "{cleaned}");
        assert!(cleaned.contains("[скрыто]"), "{cleaned}");
        assert!(!cleaned.contains('\u{1b}'));
    }

    #[test]
    fn a_short_reason_keeps_the_limit_and_failure_words() {
        let base = || CallLog {
            timestamp: None,
            model: Some("combo-a".to_string()),
            requested_model: None,
            provider: None,
            status: Some("429".to_string()),
            duration_ms: None,
            tokens_input: None,
            tokens_output: None,
            combo_name: None,
            error_summary: None,
        };
        assert_eq!(short_reason(&base()), "Ограничение");
        let mut limited = base();
        limited.error_summary = Some("too many requests".to_string());
        assert_eq!(short_reason(&limited), "Ограничение · too many requests");
        let mut failed = base();
        failed.status = Some("502".to_string());
        assert_eq!(short_reason(&failed), "Сбой");
        let mut ok = base();
        ok.status = Some("200".to_string());
        assert_eq!(short_reason(&ok), "—");
    }

    #[test]
    fn a_numeric_status_decodes_into_the_contract() {
        // The gateway serializes `call_logs.status` as a number, so the typed
        // contract has to take a number — and to show it as text.
        let payload: LogsResponse = serde_json::from_str(
            r#"{"logs":[{"status":200,"model":"gpt-5.6-sol"},{"status":null}]}"#,
        )
        .expect("the payload decodes");

        assert_eq!(payload.logs.len(), 2);
        assert_eq!(payload.logs[0].status.as_deref(), Some("200"));
        assert_eq!(payload.logs[0].model.as_deref(), Some("gpt-5.6-sol"));
        assert_eq!(payload.logs[1].status, None);
    }

    #[test]
    fn the_typed_contract_also_takes_a_status_written_as_text() {
        let payload = r#"{"logs":[{"status":"200"}]}"#;
        let decoded: LogsResponse = serde_json::from_str(payload).expect("the payload decodes");
        assert_eq!(decoded.logs[0].status.as_deref(), Some("200"));
    }

    #[test]
    fn call_log_columns_are_a_single_shared_definition() {
        let columns = call_log_columns();
        let labels: Vec<&str> = columns.iter().map(|c| c.label).collect();
        assert_eq!(
            labels,
            vec!["Время (UTC)", "HTTP", "Модель", "Задержка, мс", "Причина"]
        );
        assert_eq!(columns[0].sizing, ColumnSizing::Flex);
        assert_eq!(columns[1].sizing, ColumnSizing::Fixed(72));
        assert_eq!(columns[2].sizing, ColumnSizing::Flex);
        assert_eq!(
            columns[3],
            ColumnDef {
                label: "Задержка, мс",
                sizing: ColumnSizing::Fixed(96),
                align: ColumnAlign::Right
            }
        );
        assert_eq!(
            columns[4],
            ColumnDef {
                label: "Причина",
                sizing: ColumnSizing::GrowBasis(260),
                align: ColumnAlign::Left
            }
        );
    }
}
