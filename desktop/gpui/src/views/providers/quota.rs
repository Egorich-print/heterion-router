//! Per-account quota column for the connections table.
//!
//! GET /api/accounts/quota lists one row per connection with its latest cached
//! reading: the short (5-hour) window and the weekly window. The column shows
//! both remaining shares when a reading exists and falls back to the gateway's
//! own status word (unknown, unsupported, disabled, needs_key) when it does
//! not. A failure to load the readings is informational: the connections table
//! stays usable and the error is shown next to it.

use gpui::prelude::*;
use gpui::{AnyElement, Context, IntoElement, div, px};

use crate::api::{self, AccountQuota, AccountQuotas, QuotaReadingAccount};
use crate::theme;
use crate::widgets::Tone;

use super::ProvidersView;

impl ProvidersView {
    /// Load the per-account quota readings.
    pub(super) fn load_quota(&mut self, cx: &mut Context<Self>) {
        let Some(client) = api::session_client(cx) else {
            return;
        };
        api::spawn_request(
            cx,
            move || client.get_json::<AccountQuotas>("/api/accounts/quota"),
            |result, view: &mut ProvidersView, cx| {
                match result {
                    Ok(quotas) => {
                        view.quota_error = quotas.connection_error.clone();
                        view.quotas = Some(quotas);
                    }
                    Err(error) => {
                        view.quota_error = Some(error.to_string());
                        crate::app::report_error(cx, &error);
                    }
                }
                cx.notify();
            },
        );
    }

    /// The quota row of a connection, when the gateway reported one.
    pub(super) fn quota_for(&self, connection_id: &str) -> Option<&AccountQuota> {
        self.quotas.as_ref().and_then(|quotas| {
            quotas
                .accounts
                .iter()
                .find(|account| account.connection_id == connection_id)
        })
    }
}

/// The cell of the quota column for one connection.
pub(super) fn quota_cell(quota: Option<&AccountQuota>) -> AnyElement {
    let (text, tone) = quota_summary(quota);
    div()
        .w_full()
        .min_w_0()
        .font(gpui::font(theme::MONO_FAMILY))
        .text_size(px(12.0))
        .text_color(tone.color())
        .truncate()
        .child(text)
        .into_any_element()
}

/// The text and tone the quota column shows for one account.
fn quota_summary(quota: Option<&AccountQuota>) -> (String, Tone) {
    let Some(quota) = quota else {
        return ("—".to_string(), Tone::Neutral);
    };
    let status = quota.status.trim();
    let note = (!status.is_empty() && !is_healthy_status(status)).then_some(status);
    let reading = quota
        .reading
        .as_ref()
        .map(reading_summary)
        .filter(|(text, _)| !text.is_empty());
    match (reading, note) {
        (Some((text, reading_tone)), Some(status)) => (
            format!("{text} · {status}"),
            worse_tone(reading_tone, status_tone(status)),
        ),
        (Some((text, reading_tone)), None) => (text, reading_tone),
        (None, Some(status)) => (status.to_string(), status_tone(status)),
        (None, None) => ("—".to_string(), Tone::Neutral),
    }
}

/// The two windows of a reading, in the order short then weekly.
///
/// A window the platform did not report is omitted, never shown as zero.
fn reading_summary(reading: &QuotaReadingAccount) -> (String, Tone) {
    let mut parts = Vec::new();
    let mut lowest: Option<f64> = None;
    if let Some(pct) = reading.short_remaining_pct {
        parts.push(format!("5h {pct:.0}%"));
        lowest = Some(lowest.map_or(pct, |current| current.min(pct)));
    }
    if let Some(pct) = reading.weekly_remaining_pct {
        parts.push(format!("wk {pct:.0}%"));
        lowest = Some(lowest.map_or(pct, |current| current.min(pct)));
    }
    if parts.is_empty() {
        return (String::new(), Tone::Neutral);
    }
    let tone = lowest.map_or(Tone::Neutral, remaining_tone);
    (parts.join(" · "), tone)
}

/// The tone of a remaining percentage: below 20 % is a warning and under 2 %
/// is effectively empty (the router pauses an account at 5 % left in the
/// short window, so a 4 % reading is still a warning, not a hard failure).
fn remaining_tone(pct: f64) -> Tone {
    if pct >= 20.0 {
        Tone::Ok
    } else if pct >= 2.0 {
        Tone::Warn
    } else {
        Tone::Bad
    }
}

/// Whether the gateway's status word means a healthy reading.
fn is_healthy_status(status: &str) -> bool {
    ["fresh", "ok", "available", "active", "ready", "connected"]
        .iter()
        .any(|healthy| status.eq_ignore_ascii_case(healthy))
}

/// The tone of a non-healthy status word.
fn status_tone(status: &str) -> Tone {
    let lower = status.to_ascii_lowercase();
    let lower = lower.as_str();
    if [
        "stale",
        "needs_key",
        "soft_stop",
        "cooldown",
        "warning",
        "warn",
        "pending",
    ]
    .contains(&lower)
    {
        Tone::Warn
    } else if [
        "error",
        "failed",
        "failure",
        "expired",
        "needs_relogin",
        "exhausted",
        "limited",
        "rate_limited",
        "dead",
    ]
    .contains(&lower)
    {
        Tone::Bad
    } else if is_healthy_status(lower) {
        Tone::Ok
    } else {
        Tone::Neutral
    }
}

/// The worse of two tones, with Neutral < Ok < Warn < Bad.
fn worse_tone(a: Tone, b: Tone) -> Tone {
    if tone_rank(b) > tone_rank(a) { b } else { a }
}

fn tone_rank(tone: Tone) -> u8 {
    match tone {
        Tone::Neutral => 0,
        Tone::Ok => 1,
        Tone::Warn => 2,
        Tone::Bad => 3,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reading(short: Option<f64>, weekly: Option<f64>) -> QuotaReadingAccount {
        QuotaReadingAccount {
            weekly_remaining_pct: weekly,
            short_remaining_pct: short,
            weekly_reset_at: None,
            short_reset_at: None,
            checked_at: 0,
        }
    }

    fn account(status: &str, reading: Option<QuotaReadingAccount>) -> AccountQuota {
        AccountQuota {
            connection_id: "conn-1".to_string(),
            provider: "codex".to_string(),
            is_active: true,
            status: status.to_string(),
            reading,
        }
    }

    #[test]
    fn a_fresh_reading_shows_both_windows_and_the_lowest_tone() {
        let row = account("fresh", Some(reading(Some(75.0), Some(23.0))));
        assert_eq!(
            quota_summary(Some(&row)),
            ("5h 75% · wk 23%".to_string(), Tone::Ok)
        );

        let row = account("fresh", Some(reading(Some(4.0), Some(54.0))));
        assert_eq!(
            quota_summary(Some(&row)),
            ("5h 4% · wk 54%".to_string(), Tone::Warn)
        );

        let row = account("fresh", Some(reading(Some(0.0), Some(54.0))));
        assert_eq!(
            quota_summary(Some(&row)),
            ("5h 0% · wk 54%".to_string(), Tone::Bad)
        );
    }

    #[test]
    fn a_missing_window_is_omitted_not_zero() {
        let row = account("fresh", Some(reading(None, Some(100.0))));
        assert_eq!(quota_summary(Some(&row)), ("wk 100%".to_string(), Tone::Ok));
    }

    #[test]
    fn a_stale_or_problem_status_is_not_hidden_behind_the_numbers() {
        let row = account("stale", Some(reading(Some(90.0), Some(23.0))));
        assert_eq!(
            quota_summary(Some(&row)),
            ("5h 90% · wk 23% · stale".to_string(), Tone::Warn)
        );

        let row = account("needs_relogin", Some(reading(Some(100.0), Some(100.0))));
        assert_eq!(
            quota_summary(Some(&row)),
            ("5h 100% · wk 100% · needs_relogin".to_string(), Tone::Bad)
        );
    }

    #[test]
    fn a_row_without_a_reading_shows_its_status_or_a_dash() {
        assert_eq!(
            quota_summary(Some(&account("unknown", None))),
            ("unknown".to_string(), Tone::Neutral)
        );
        assert_eq!(
            quota_summary(Some(&account("needs_key", None))),
            ("needs_key".to_string(), Tone::Warn)
        );
        assert_eq!(quota_summary(None), ("—".to_string(), Tone::Neutral));
    }
}
