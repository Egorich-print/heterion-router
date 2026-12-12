//! Overview — the last 24 hours of requests, gateway identity and row counts.
//!
//! Ported from `desktop/ui/src/views/Overview.svelte`; the requests panel is
//! the visual centre of the screen (mission plan §6.3): the 24-hour request
//! count, the success share of the same window and the series itself, with the
//! gateway identity and the row counts as compact secondary information.
//!
//! Only a visible screen polls the gateway, once every 60 seconds: one request
//! is in flight at a time, and a reply of a request that has been superseded
//! is dropped. A failed series refresh keeps the previous snapshot on screen,
//! labelled with its age, instead of passing old numbers off as current ones.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gpui::prelude::*;
use gpui::{
    AnyElement, App, Context, Entity, FontWeight, IntoElement, Render, SharedString, Window, div,
    px,
};

use crate::api::{self, ApiError, Overview, QuotaResponse, UsageSeries};
use crate::theme;
use crate::widgets::{self, Tone};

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
    /// The last failure of the overview request, rendered as a banner.
    pub error: Option<String>,
    /// The last failure of the series request.
    ///
    /// The previous series stays on screen and carries the failure: a failed
    /// refresh must not pass the old numbers off as the current window.
    pub series_error: Option<String>,
    /// Whether a request is in flight.
    pub loading: bool,
    /// Whether the screen is on top. Only a visible screen polls.
    active: bool,
    /// Cancellable timer for the visible screen.
    poller: Option<gpui::Task<()>>,
    quota: Option<QuotaResponse>,
    quota_error: bool,
    pending_visible_refresh: bool,
    /// The sequence of the newest request.
    ///
    /// Every refresh, and every poll, takes the next number; a reply that
    /// belongs to an older request is dropped, so two requests in a row never
    /// show the older answer last.
    sequence: u64,
    /// The newest sequence that has been applied.
    applied: u64,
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
            error: None,
            series_error: None,
            loading: true,
            active: false,
            poller: None,
            quota: None,
            quota_error: false,
            pending_visible_refresh: false,
            sequence: 0,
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
            self.pending_visible_refresh = self.loading;
            self.refresh(cx);
            self.start_poller(cx);
        } else {
            self.poller = None;
            self.pending_visible_refresh = false;
        }
        cx.notify();
    }

    /// Reload the data from the gateway.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        let Some(client) = api::session_client(cx) else {
            return;
        };
        if self.active && self.loading && self.sequence != 0 {
            return;
        }
        self.loading = true;
        self.sequence += 1;
        let sequence = self.sequence;
        // The series is only read for a screen the operator is looking at: a
        // screen that has never been shown gets the identity alone.
        let with_series = self.active;
        api::spawn_request(
            cx,
            move || Ok::<Payload, ApiError>(fetch(&client, with_series)),
            move |payload, view: &mut OverviewView, cx| view.apply(sequence, payload, cx),
        );
    }

    /// One cancellable timer while visible; all reads use the same refresh gate.
    fn start_poller(&mut self, cx: &mut Context<Self>) {
        self.poller = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(POLL_INTERVAL).await;
                if this.update(cx, |view, cx| view.refresh(cx)).is_err() {
                    break;
                }
            }
        }));
    }

    /// Take one answer of the gateway.
    fn apply(&mut self, sequence: u64, result: Result<Payload, ApiError>, cx: &mut Context<Self>) {
        // A reply for a request that has been superseded must not overwrite
        // the newer one.
        if sequence <= self.applied {
            return;
        }
        self.applied = sequence;
        self.loading = false;

        let payload = match result {
            Ok(payload) => payload,
            Err(error) => {
                self.error = Some(error.to_string());
                crate::app::report_error(cx, &error);
                cx.notify();
                return;
            }
        };

        match payload.overview {
            Ok(data) => {
                self.data = Some(data);
                self.error = None;
            }
            Err(error) => {
                self.error = Some(error.to_string());
                crate::app::report_error(cx, &error);
            }
        }

        match payload.series {
            Ok(Some(series)) => {
                self.series = Some(series);
                self.series_error = None;
            }
            // Not a visible screen: nothing was asked for, nothing to take.
            Ok(None) => {}
            Err(error) => {
                // Keep the previous snapshot; its age is shown next to it and
                // the panel offers a Retry.
                self.series_error = Some(error.to_string());
                crate::app::report_error(cx, &error);
            }
        }
        match payload.quota {
            Ok(Some(quota)) => {
                self.quota = Some(quota);
                self.quota_error = false;
            }
            Ok(None) => {}
            Err(error) => {
                self.quota_error = true;
                crate::app::report_error(cx, &error);
            }
        }
        if std::mem::take(&mut self.pending_visible_refresh) && self.active {
            self.refresh(cx);
        }
        cx.notify();
    }

    /// The requests panel — the visual centre of the screen.
    fn requests_panel(&self, entity: Entity<Self>) -> AnyElement {
        let refresh = refresh_action(entity);
        let now = unix_now();

        let mut panel = div()
            .flex()
            .flex_col()
            .gap(px(12.0))
            .w_full()
            .p(px(16.0))
            .bg(theme::panel())
            .border_1()
            .border_color(theme::border())
            .rounded(px(theme::RADIUS));

        let mut head = div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(12.0))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(
                        div()
                            .text_size(px(15.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme::text())
                            .child("Requests"),
                    )
                    .child(widgets::muted("last 24 hours · UTC")),
            );
        if let Some(series) = self.series.as_ref() {
            head = head.child(widgets::muted(format!(
                "snapshot {}",
                age_label(series.as_of, now)
            )));
        }
        panel = panel.child(head);

        let requests = self.series.as_ref().map(|series| series.totals.requests);
        let failures = self.series.as_ref().map(|series| series.totals.failures);
        let share = self
            .series
            .as_ref()
            .map(|series| share_percent(series.totals.successes, series.totals.requests));

        panel = panel.child(
            div()
                .flex()
                .items_end()
                .gap(px(32.0))
                .child(big_metric(
                    requests
                        .map(format_count)
                        .unwrap_or_else(|| "—".to_string()),
                    "requests",
                ))
                .child(big_metric(
                    share.map(format_share).unwrap_or_else(|| "—".to_string()),
                    "success share",
                ))
                .child(big_metric(
                    failures
                        .map(format_count)
                        .unwrap_or_else(|| "—".to_string()),
                    "failures",
                )),
        );

        if let Some(error) = self.series_error.as_ref() {
            let message = match self.series.as_ref() {
                Some(series) => format!(
                    "series unavailable — showing the snapshot from {}: {error}",
                    age_label(series.as_of, now)
                ),
                None => format!("series unavailable: {error}"),
            };
            panel = panel.child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(theme::warn())
                            .child(message),
                    )
                    .child(widgets::button(
                        "overview-series-retry",
                        "Retry",
                        move |_: &mut Window, cx: &mut App| refresh(cx),
                    )),
            );
        }

        panel
            .child(chart_slot(self.series.as_ref()))
            .into_any_element()
    }
}

/// One fetch of a refresh: the identity and, on a visible screen, the series.
struct Payload {
    /// `GET /api/overview`.
    overview: Result<Overview, ApiError>,
    /// `GET /api/usage/series`; `None` when the screen is not visible.
    series: Result<Option<UsageSeries>, ApiError>,
    quota: Result<Option<QuotaResponse>, ApiError>,
}

/// Read the gateway once.
///
/// The series follows the identity in the same worker on purpose: one refresh
/// produces one snapshot, and the two requests never race each other.
fn fetch(client: &api::ApiClient, with_series: bool) -> Payload {
    let overview = client.get_json::<Overview>("/api/overview");
    let series = if with_series {
        let path = api::usage_series_path(1, None, None);
        client.get_json::<UsageSeries>(&path).map(Some)
    } else {
        Ok(None)
    };
    let quota = if with_series {
        client
            .get_json::<QuotaResponse>("/api/providers/quota")
            .map(Some)
    } else {
        Ok(None)
    };
    Payload {
        overview,
        series,
        quota,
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
fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or_default()
}

/// How old a snapshot is, in the words the panel uses.
fn age_label(as_of: i64, now: i64) -> String {
    let seconds = (now - as_of).max(0);
    if seconds < 60 {
        "just now".to_string()
    } else if seconds < 3600 {
        format!("{} min ago", seconds / 60)
    } else if seconds < 86_400 {
        format!("{} h ago", seconds / 3600)
    } else {
        format!("{} d ago", seconds / 86_400)
    }
}

/// The UTC hour a bucket starts at, e.g. `07:00`.
fn hour_label(start: i64) -> String {
    let hour = (start / 3600).rem_euclid(24);
    format!("{hour:02}:00")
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

/// The plot frame of the 24-hour series.
///
/// The chart renderer is mounted here by the chart work; until then the frame
/// carries the text equivalent of the series, which is what an operator needs
/// to read the numbers without the drawing.
fn chart_slot(series: Option<&UsageSeries>) -> AnyElement {
    let frame = div()
        .id(theme::element_id("overview-requests-chart"))
        .flex()
        .items_center()
        .justify_center()
        .w_full()
        .h(px(160.0))
        .rounded(px(theme::RADIUS_SM))
        .bg(theme::panel_2())
        .border_1()
        .border_color(theme::border());

    match series {
        None => frame
            .child(widgets::muted("no request history yet"))
            .into_any_element(),
        Some(series) if series.totals.requests == 0 => frame
            .child(widgets::muted("no requests recorded in the last 24 hours"))
            .into_any_element(),
        Some(series) => {
            let values: Vec<u64> = series.points.iter().map(|point| point.requests).collect();
            let peak = busiest_index(&values).map(|index| {
                let start = series.from + (index as i64) * i64::from(series.bucket);
                (hour_label(start), values[index])
            });
            let summary = match peak {
                Some((hour, requests)) => format!(
                    "{} buckets · peak {hour} UTC · {} requests",
                    series.points.len(),
                    format_count(requests)
                ),
                None => format!("{} buckets", series.points.len()),
            };
            frame
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap(px(4.0))
                        .child(widgets::mono(summary))
                        .child(widgets::muted("hourly requests, as text")),
                )
                .into_any_element()
        }
    }
}

/// A big number with its label underneath.
fn big_metric(value: impl Into<SharedString>, label: &'static str) -> impl IntoElement {
    div()
        .flex()
        .flex_col()
        .gap(px(2.0))
        .child(
            div()
                .text_size(px(30.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme::text())
                .child(value.into()),
        )
        .child(
            div()
                .text_size(px(12.0))
                .text_color(theme::muted())
                .child(label),
        )
}

/// Pick the singular or plural form for `count`.
fn pluralize(count: usize, singular: &str, plural: &str) -> String {
    if count == 1 {
        singular.to_string()
    } else {
        plural.to_string()
    }
}

/// A non-interactive chip sized like a secondary button, so it sits evenly
/// next to action buttons in the same row.
fn info_chip(label: impl Into<SharedString>) -> impl IntoElement {
    div()
        .flex()
        .items_center()
        .px(px(12.0))
        .py(px(6.0))
        .rounded(px(theme::RADIUS_SM))
        .border_1()
        .border_color(theme::border())
        .bg(theme::panel())
        .text_size(px(13.0))
        .text_color(theme::text())
        .child(label.into())
}

impl Render for OverviewView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let entity = cx.entity();
        let refresh = refresh_action(entity.clone());

        // The page, inside the content area: the content padding of the CSS
        // bundle (`.content { padding: 22px 26px }`).
        let mut root = div()
            .flex()
            .flex_col()
            .p(px(theme::CONTENT_PADDING_X))
            .gap(px(16.0));

        if let Some(error) = self.error.clone() {
            // `error_banner` carries the margin of the shell's content column;
            // this view pads itself, so cancel that margin again.
            root = root.child(
                div()
                    .mx(px(-theme::CONTENT_PADDING_X))
                    .mt(px(-theme::CONTENT_PADDING_Y))
                    .child(widgets::error_banner(error)),
            );
        }

        // The scrollable page.
        //
        // `items_start` keeps the content column at its own height: gpui takes
        // the scroll range from the child's box, so a stretched child would
        // hide everything below the fold.
        let page = div()
            .flex()
            .flex_col()
            .flex_1()
            .w_full()
            .id(theme::element_id("overview-page"))
            .overflow_y_scroll()
            .items_start();

        let mut content = div().flex().flex_col().w_full().gap(px(16.0));

        // The heading, the name of the backend the gateway runs and the
        // actions: refresh, Usage on the same window, Models & Limits.
        let mut actions = div().flex().items_center().gap(px(8.0)).flex_none();
        if let Some(data) = self.data.as_ref() {
            actions = actions
                .child(widgets::muted("gateway"))
                .child(info_chip(data.backend.clone()));
        }

        let open_usage = self.navigate_usage.clone();
        let leave = entity.clone();
        actions = actions.child(widgets::button(
            "overview-open-usage",
            "Usage · 24 h",
            move |_: &mut Window, cx: &mut App| {
                leave.update(cx, |view, cx| view.set_visible(false, cx));
                if let Some(callback) = open_usage.as_ref() {
                    callback(cx);
                }
            },
        ));

        let open_models = self.navigate_models.clone();
        let leave = entity.clone();
        actions = actions.child(widgets::button(
            "overview-open-models",
            "Models & Limits",
            move |_: &mut Window, cx: &mut App| {
                leave.update(cx, |view, cx| view.set_visible(false, cx));
                if let Some(callback) = open_models.as_ref() {
                    callback(cx);
                }
            },
        ));

        actions = actions.child(widgets::button(
            "overview-refresh",
            "Refresh",
            move |_: &mut Window, cx: &mut App| refresh(cx),
        ));

        content = content.child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(16.0))
                .child(div().flex_1().min_w_0().child(widgets::page_header(
                    "Overview",
                    "The last 24 hours of requests, the gateway's identity and what it can serve right now.",
                )))
                .child(actions),
        );

        // A request in flight never hides the data we already have.
        if self.loading {
            content = content.child(widgets::muted("loading…"));
        }

        // The visual centre: the 24-hour requests, their success share and
        // the series. It stays on screen even while the row counts are
        // loading or failing: it is loaded independently.
        content = content.child(self.requests_panel(entity.clone()));

        let quota_summary = self.quota.as_ref().map(|quota| {
            let rows: Vec<_> = super::models_limits::quota_rows(quota)
                .into_iter()
                .filter(|row| !row.stale)
                .collect();
            super::models_limits::quota_summary(&rows)
        });
        let (quota_label, quota_tone) = match quota_summary {
            Some(summary) if summary.exhausted + summary.credits > 0 => (
                format!(
                    "{} exhausted or need credits",
                    summary.exhausted + summary.credits
                ),
                Tone::Warn,
            ),
            Some(summary) if summary.available > 0 => (
                format!(
                    "{} available · {} unknown",
                    summary.available, summary.unknown
                ),
                Tone::Ok,
            ),
            _ => ("Unknown".to_string(), Tone::Neutral),
        };
        content = content.child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(8.0))
                .child(widgets::muted("quota"))
                .child(widgets::badge(quota_label, quota_tone))
                .when(self.quota_error, |row| {
                    row.child(widgets::muted("previous reading · refresh failed"))
                }),
        );

        let Some(data) = self.data.as_ref() else {
            if !self.loading && self.error.is_none() {
                content = content.child(widgets::empty_state("no overview data"));
            }
            return root.child(page.child(content));
        };

        // The secondary metric cards — the same four, in the same order, as
        // the Svelte view.
        let counts = &data.counts;
        let live = data.backends.len();
        content = content.child(widgets::section_title("Inventory"));
        let cards = div()
            .flex()
            .flex_wrap()
            .gap(px(12.0))
            .child(stat(
                pluralize(live, "live backend", "live backends"),
                live.to_string(),
            ))
            .child(stat(
                pluralize(counts.combos, "combo", "combos"),
                counts.combos.to_string(),
            ))
            .child(stat(
                "connections active",
                format!("{}/{}", counts.connections_active, counts.connections_total),
            ))
            .child(stat(
                pluralize(counts.api_keys, "API key", "API keys"),
                counts.api_keys.to_string(),
            ));
        content = content.child(cards);

        content = content.child(widgets::section_title("Live backends"));
        content = content.child(widgets::muted(
            "A provider lands here only when it has an active connection with a usable credential (or needs none) and an executor for its wire format.",
        ));

        if data.backends.is_empty() {
            content = content.child(widgets::empty_state("no live backends"));
        } else {
            let mut tags = div().flex().flex_wrap().items_center().gap(px(8.0));
            for backend in &data.backends {
                tags = tags.child(widgets::badge(backend.clone(), Tone::Ok));
            }
            content = content.child(tags);
        }

        root.child(page.child(content))
    }
}

/// One metric card that shares its row evenly, like the `minmax(150px, 1fr)`
/// grid of the CSS bundle.
fn stat(label: impl Into<SharedString>, value: String) -> impl IntoElement {
    div()
        .flex_1()
        .min_w(px(150.0))
        .child(widgets::stat_card(label, value))
}

#[cfg(test)]
mod tests {
    use super::{
        age_label, busiest_index, format_count, format_share, hour_label, pluralize, share_percent,
    };

    #[test]
    fn counters_use_the_singular_form_for_one() {
        assert_eq!(pluralize(1, "API key", "API keys"), "API key");
        assert_eq!(pluralize(1, "combo", "combos"), "combo");
        assert_eq!(
            pluralize(1, "live backend", "live backends"),
            "live backend"
        );
    }

    #[test]
    fn counters_use_the_plural_form_for_zero_and_many() {
        assert_eq!(pluralize(0, "API key", "API keys"), "API keys");
        assert_eq!(pluralize(2, "API key", "API keys"), "API keys");
        assert_eq!(pluralize(15, "combo", "combos"), "combos");
    }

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
        assert_eq!(age_label(1_000, 1_000), "just now");
        assert_eq!(age_label(941, 1_000), "just now");
        assert_eq!(age_label(940, 1_000), "1 min ago");
        assert_eq!(age_label(1_000 - 3_599, 1_000), "59 min ago");
        assert_eq!(age_label(1_000 - 3_600, 1_000), "1 h ago");
        assert_eq!(age_label(1_000 - 86_400, 1_000), "1 d ago");
        // A clock that runs behind must not produce a negative age.
        assert_eq!(age_label(1_100, 1_000), "just now");
    }

    #[test]
    fn a_bucket_is_labelled_with_its_utc_hour() {
        assert_eq!(hour_label(0), "00:00");
        assert_eq!(hour_label(7 * 3600 + 59 * 60), "07:00");
        assert_eq!(hour_label(24 * 3600), "00:00");
        assert_eq!(hour_label(-3600), "23:00");
    }

    #[test]
    fn the_busiest_bucket_is_the_first_peak() {
        assert_eq!(busiest_index(&[3, 9, 9, 2]), Some(1));
        assert_eq!(busiest_index(&[0, 0]), Some(0));
        assert_eq!(busiest_index(&[]), None);
    }
}
