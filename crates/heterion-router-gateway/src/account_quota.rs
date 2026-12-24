//! Cached Codex account quota readings.
//!
//! The usage payload and the x-codex-* response headers report the same two
//! windows in different shapes: a short (5-hour) window and a weekly window.
//! The cache keeps the last reading per connection so callers can share a
//! measurement without probing the upstream on every request.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use heterion_router_db::{Db, repos};
use reqwest::header::HeaderMap;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// How long a reading stays fresh, in seconds.
const FRESH_TTL_SECS: u64 = 660;
/// Windows at least this long are bucketed as weekly; shorter ones are short.
/// Codex publishes 5-hour (18 000 s) and 7-day (604 800 s) windows.
const WEEKLY_WINDOW_MIN_SECS: u64 = 24 * 60 * 60;

/// One account's remaining quota, measured at a point in time.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Reading {
    /// Remaining share of the weekly window, in percent.
    pub weekly_remaining_pct: Option<f64>,
    /// Remaining share of the short (5-hour) window, in percent.
    pub short_remaining_pct: Option<f64>,
    /// Unix second when the weekly window resets.
    pub weekly_reset_at: Option<u64>,
    /// Unix second when the short window resets.
    pub short_reset_at: Option<u64>,
    /// Unix second when this reading was taken.
    pub checked_at: u64,
}

impl Reading {
    /// Whether the reading is still inside its 660-second TTL at now.
    ///
    /// A reading checked at t is fresh from t through t+659 and stale from
    /// t+660, matching the gateway's other freshness checks.
    pub fn fresh(&self, now: u64) -> bool {
        now.checked_sub(self.checked_at)
            .is_some_and(|age| age < FRESH_TTL_SECS)
            && self.weekly_reset_at.is_none_or(|reset| reset > now)
            && self.short_reset_at.is_none_or(|reset| reset > now)
    }
}

const STORAGE_NAMESPACE: &str = "codex_account_quota";

#[derive(Clone, Copy, Debug, PartialEq, Deserialize, Serialize)]
pub(crate) struct Window {
    pub(crate) remaining_pct: f64,
    pub(crate) reset_at: Option<u64>,
    pub(crate) checked_at: u64,
}

impl Window {
    pub(crate) fn fresh(self, now: u64) -> bool {
        now.checked_sub(self.checked_at)
            .is_some_and(|age| age < FRESH_TTL_SECS)
            && self.reset_at.is_none_or(|reset| reset > now)
    }

    fn blocks(self, now: u64, reserve: f64) -> bool {
        self.remaining_pct <= reserve
            && (self.fresh(now)
                || (self.checked_at <= now && self.reset_at.is_some_and(|reset| reset > now)))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Deserialize, Serialize)]
pub(crate) struct Windows {
    pub(crate) weekly: Option<Window>,
    pub(crate) short: Option<Window>,
}

impl Windows {
    fn from_reading(reading: Reading) -> Self {
        let window = |remaining_pct: Option<f64>, reset_at| {
            remaining_pct
                .filter(|pct| pct.is_finite())
                .map(|remaining_pct| Window {
                    remaining_pct,
                    reset_at,
                    checked_at: reading.checked_at,
                })
        };
        Self {
            weekly: window(reading.weekly_remaining_pct, reading.weekly_reset_at),
            short: window(reading.short_remaining_pct, reading.short_reset_at),
        }
    }

    pub(crate) fn reading(self) -> Reading {
        Reading {
            weekly_remaining_pct: self.weekly.map(|w| w.remaining_pct),
            short_remaining_pct: self.short.map(|w| w.remaining_pct),
            weekly_reset_at: self.weekly.and_then(|w| w.reset_at),
            short_reset_at: self.short.and_then(|w| w.reset_at),
            // Legacy consumers see a conservative timestamp for the pair.
            checked_at: [self.weekly, self.short]
                .into_iter()
                .flatten()
                .map(|w| w.checked_at)
                .min()
                .unwrap_or_default(),
        }
    }

    pub(crate) fn blocks(self, now: u64, short_reserve: f64) -> bool {
        self.weekly.is_some_and(|w| w.blocks(now, 0.0))
            || self.short.is_some_and(|w| w.blocks(now, short_reserve))
    }
}

/// Shared last successful quota measurements, optionally backed by the existing KV table.
#[derive(Clone, Default)]
pub struct QuotaCache {
    entries: Arc<Mutex<HashMap<String, Windows>>>,
    db: Option<Arc<Db>>,
}

impl std::fmt::Debug for QuotaCache {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("QuotaCache").finish_non_exhaustive()
    }
}

impl QuotaCache {
    /// Restore the original measurement clocks, never the time the gateway started.
    pub fn from_db(db: Arc<Db>) -> Self {
        let entries = {
            let guard = db.connection();
            repos::list_connections(&guard)
                .unwrap_or_default()
                .into_iter()
                .filter(|row| row.provider == "codex")
                .filter_map(|row| {
                    let value = repos::kv_get(&guard, STORAGE_NAMESPACE, &row.id).ok()??;
                    let windows = serde_json::from_str(&value).ok()?;
                    Some((row.id, windows))
                })
                .collect()
        };
        Self {
            entries: Arc::new(Mutex::new(entries)),
            db: Some(db),
        }
    }

    /// Merge windows without overwriting a newer observation or re-dating an absent one.
    pub fn put(&self, id: &str, reading: Reading) {
        self.merge(id, None, Windows::from_reading(reading));
    }

    /// Late polls cannot replace windows published while they were waiting on I/O,
    /// even when the timestamps match. Independently updated windows can still merge.
    pub(crate) fn put_if_unchanged(&self, id: &str, previous: Windows, reading: Reading) {
        self.merge(id, Some(previous), Windows::from_reading(reading));
    }

    fn merge(&self, id: &str, previous: Option<Windows>, incoming: Windows) {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut current = entries.get(id).copied().unwrap_or_default();
        let old = current;
        let update = |slot: &mut Option<Window>, expected, new: Option<Window>| {
            if let Some(new) = new
                && previous.is_none_or(|_| *slot == expected)
                && slot.is_none_or(|slot| slot.checked_at <= new.checked_at)
            {
                *slot = Some(new);
            }
        };
        update(
            &mut current.weekly,
            previous.and_then(|w| w.weekly),
            incoming.weekly,
        );
        update(
            &mut current.short,
            previous.and_then(|w| w.short),
            incoming.short,
        );
        if old == current {
            return;
        }
        entries.insert(id.to_owned(), current);
        // Serialize publication and persistence so two writers cannot leave an older
        // value on disk. Readers must not take the DB lock before the cache lock.
        if let Some(db) = &self.db
            && let Ok(value) = serde_json::to_string(&current)
            && let Err(error) = repos::kv_set(&db.connection(), STORAGE_NAMESPACE, id, &value)
        {
            tracing::warn!(%error, "codex quota measurement was not persisted");
        }
    }

    pub(crate) fn windows(&self, id: &str) -> Option<Windows> {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(id)
            .copied()
    }

    /// Return the last reading, including stale windows.
    pub fn get(&self, id: &str) -> Option<Reading> {
        self.windows(id).map(Windows::reading)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Slot {
    Weekly,
    Short,
}

#[derive(Clone, Copy)]
struct ParsedWindow {
    remaining_pct: f64,
    reset_at: Option<u64>,
    duration_secs: Option<u64>,
}

fn remaining_pct(used_percent: f64) -> Option<f64> {
    if !used_percent.is_finite() {
        return None;
    }
    Some((100.0 - used_percent).clamp(0.0, 100.0))
}

fn slot_for_duration_secs(seconds: u64) -> Option<Slot> {
    if seconds == 0 {
        None
    } else if seconds >= WEEKLY_WINDOW_MIN_SECS {
        Some(Slot::Weekly)
    } else {
        Some(Slot::Short)
    }
}

fn assemble(
    now: u64,
    primary: Option<ParsedWindow>,
    secondary: Option<ParsedWindow>,
) -> Option<Reading> {
    let mut reading = Reading {
        checked_at: now,
        ..Reading::default()
    };
    let mut placed = false;

    // Duration-classified windows win over the name-based fallback if the two
    // windows ever disagree about which bucket they belong to.
    for require_duration in [true, false] {
        for (fallback, window) in [(Slot::Short, primary), (Slot::Weekly, secondary)] {
            let Some(window) = window else { continue };
            let classified = window.duration_secs.and_then(slot_for_duration_secs);
            if classified.is_some() != require_duration {
                continue;
            }
            let slot = classified.unwrap_or(fallback);
            match slot {
                Slot::Short if reading.short_remaining_pct.is_none() => {
                    reading.short_remaining_pct = Some(window.remaining_pct);
                    reading.short_reset_at = window.reset_at;
                    placed = true;
                }
                Slot::Weekly if reading.weekly_remaining_pct.is_none() => {
                    reading.weekly_remaining_pct = Some(window.remaining_pct);
                    reading.weekly_reset_at = window.reset_at;
                    placed = true;
                }
                _ => {}
            }
        }
    }

    placed.then_some(reading)
}

fn parse_usage_window(value: &Value) -> Option<ParsedWindow> {
    let object = value.as_object()?;
    let used_percent = object.get("used_percent")?.as_f64()?;
    let remaining_pct = remaining_pct(used_percent)?;
    let reset_at = object
        .get("reset_at")
        .and_then(Value::as_u64)
        .filter(|&at| at > 0);
    let duration_secs = object
        .get("limit_window_seconds")
        .and_then(Value::as_u64)
        .filter(|&seconds| seconds > 0);
    Some(ParsedWindow {
        remaining_pct,
        reset_at,
        duration_secs,
    })
}

/// Parse the /wham/usage response body into a reading.
///
/// The reference schema is rate_limit.primary_window for the 5-hour window and
/// rate_limit.secondary_window for the weekly one, each with used_percent and
/// reset_at. When limit_window_seconds is present it classifies the window by
/// duration instead of trusting the primary/secondary names.
pub fn parse_usage(body: &Value, now: u64) -> Option<Reading> {
    let limit = body.get("rate_limit")?.as_object()?;
    let primary = limit.get("primary_window").and_then(parse_usage_window);
    let secondary = limit.get("secondary_window").and_then(parse_usage_window);
    assemble(now, primary, secondary)
}

fn header_u64(headers: &HeaderMap, name: &str) -> Option<u64> {
    let value = headers
        .get(name)?
        .to_str()
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()?;
    (value > 0).then_some(value)
}

fn parse_header_window(
    headers: &HeaderMap,
    used_header: &str,
    window_header: &str,
    reset_header: &str,
) -> Option<ParsedWindow> {
    let used_percent = headers
        .get(used_header)?
        .to_str()
        .ok()?
        .trim()
        .parse::<f64>()
        .ok()?;
    let remaining_pct = remaining_pct(used_percent)?;
    let duration_secs =
        header_u64(headers, window_header).and_then(|minutes| minutes.checked_mul(60));
    let reset_at = header_u64(headers, reset_header);
    Some(ParsedWindow {
        remaining_pct,
        reset_at,
        duration_secs,
    })
}

/// Parse the x-codex-* rate-limit headers into a reading.
///
/// Reads x-codex-primary-{used-percent,window-minutes,reset-at} and the
/// matching x-codex-secondary-* headers. The window-minutes value decides
/// which bucket a window belongs to; without it primary maps to short and
/// secondary to weekly, matching the usage payload.
pub fn parse_headers(headers: &HeaderMap, now: u64) -> Option<Reading> {
    let primary = parse_header_window(
        headers,
        "x-codex-primary-used-percent",
        "x-codex-primary-window-minutes",
        "x-codex-primary-reset-at",
    );
    let secondary = parse_header_window(
        headers,
        "x-codex-secondary-used-percent",
        "x-codex-secondary-window-minutes",
        "x-codex-secondary-reset-at",
    );
    assemble(now, primary, secondary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
    use serde_json::{Value, json};
    use std::thread;

    const NOW: u64 = 1_700_000_000;

    fn header_map(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for &(name, value) in pairs {
            headers.insert(
                HeaderName::from_bytes(name.as_bytes()).expect("valid header name"),
                HeaderValue::from_str(value).expect("valid header value"),
            );
        }
        headers
    }

    #[test]
    fn reading_serializes_public_fields() {
        let reading = Reading {
            weekly_remaining_pct: Some(23.5),
            short_remaining_pct: Some(100.0),
            weekly_reset_at: Some(NOW + 500_000),
            short_reset_at: Some(NOW + 1_000),
            checked_at: NOW,
        };
        let value = serde_json::to_value(&reading).expect("reading serializes");
        assert_eq!(value["weekly_remaining_pct"].as_f64(), Some(23.5));
        assert_eq!(value["short_remaining_pct"].as_f64(), Some(100.0));
        assert_eq!(value["weekly_reset_at"].as_u64(), Some(NOW + 500_000));
        assert_eq!(value["short_reset_at"].as_u64(), Some(NOW + 1_000));
        assert_eq!(value["checked_at"].as_u64(), Some(NOW));

        let empty = serde_json::to_value(Reading::default()).expect("default serializes");
        assert_eq!(empty["weekly_remaining_pct"], Value::Null);
        assert_eq!(empty["short_remaining_pct"], Value::Null);
        assert_eq!(empty["weekly_reset_at"], Value::Null);
        assert_eq!(empty["short_reset_at"], Value::Null);
        assert_eq!(empty["checked_at"].as_u64(), Some(0));
    }

    #[test]
    fn cache_round_trip_merge_and_shared_clone() {
        let cache = QuotaCache::default();
        assert_eq!(cache.get("conn-a"), None);

        let first = Reading {
            short_remaining_pct: Some(50.0),
            checked_at: NOW,
            ..Reading::default()
        };
        cache.put("conn-a", first.clone());
        assert_eq!(cache.get("conn-a"), Some(first));

        let shared = cache.clone();
        let second = Reading {
            weekly_remaining_pct: Some(10.0),
            checked_at: NOW + 1,
            ..Reading::default()
        };
        shared.put("conn-b", second.clone());
        assert_eq!(cache.get("conn-b"), Some(second.clone()));

        cache.put("conn-a", second.clone());
        let merged = shared.get("conn-a").unwrap();
        assert_eq!(merged.weekly_remaining_pct, second.weekly_remaining_pct);
        assert_eq!(merged.short_remaining_pct, Some(50.0));
        assert_eq!(cache.get("missing"), None);
        assert!(format!("{cache:?}").starts_with("QuotaCache"));
    }

    #[test]
    fn quota_rotation_keeps_last_successful_window_with_its_original_time() {
        let cache = QuotaCache::default();
        let mut reading = parse_headers(
            &header_map(&[("x-codex-secondary-used-percent", "20")]),
            NOW,
        )
        .unwrap();
        cache.put("conn-a", reading.clone());
        reading = parse_headers(
            &header_map(&[("x-codex-primary-used-percent", "90")]),
            NOW + 660,
        )
        .unwrap();
        cache.put("conn-a", reading);
        let last = cache.get("conn-a").unwrap();
        assert_eq!(last.weekly_remaining_pct, Some(80.0));
        assert_eq!(last.short_remaining_pct, Some(10.0));
        assert!(!last.fresh(NOW + 660), "the older window cannot look fresh");
    }

    #[test]
    fn quota_rotation_restores_window_timestamps_from_existing_kv_storage() {
        let db = Arc::new(Db::open_in_memory().unwrap());
        db.migrate().unwrap();
        db.connection()
            .execute_batch(
                "INSERT INTO provider_connections (id, provider, auth_type, is_active, created_at, updated_at)
                 VALUES ('conn-a', 'codex', 'oauth', 1, datetime('now'), datetime('now'));",
            )
            .unwrap();
        let cache = QuotaCache::from_db(db.clone());
        cache.put(
            "conn-a",
            parse_headers(
                &header_map(&[("x-codex-secondary-used-percent", "20")]),
                NOW,
            )
            .unwrap(),
        );
        cache.put(
            "conn-a",
            parse_headers(
                &header_map(&[
                    ("x-codex-primary-used-percent", "96"),
                    ("x-codex-primary-reset-at", "1700002000"),
                ]),
                NOW + 660,
            )
            .unwrap(),
        );
        drop(cache);

        let restored = QuotaCache::from_db(db).windows("conn-a").unwrap();
        let (weekly, short) = (restored.weekly.unwrap(), restored.short.unwrap());
        assert_eq!((weekly.remaining_pct, weekly.checked_at), (80.0, NOW));
        assert_eq!((short.remaining_pct, short.checked_at), (4.0, NOW + 660));
        assert!(!weekly.fresh(NOW + 660));
        assert!(short.fresh(NOW + 660));
        assert!(
            restored.blocks(NOW + 1320, 5.0),
            "reserve lasts until reset, not TTL"
        );
        assert!(
            !restored.blocks(NOW + 2000, 5.0),
            "an elapsed window does not block"
        );
    }

    #[test]
    fn cache_is_shared_between_threads() {
        let cache = QuotaCache::default();
        let mut handles = Vec::new();
        for index in 0..8u64 {
            let cache = cache.clone();
            handles.push(thread::spawn(move || {
                let reading = Reading {
                    short_remaining_pct: Some(index as f64),
                    checked_at: NOW,
                    ..Reading::default()
                };
                cache.put(&format!("conn-{index}"), reading);
            }));
        }
        for handle in handles {
            handle.join().expect("cache writer joins");
        }
        for index in 0..8u64 {
            let reading = cache.get(&format!("conn-{index}")).expect("stored reading");
            assert_eq!(reading.short_remaining_pct, Some(index as f64));
            assert_eq!(reading.checked_at, NOW);
        }
    }

    #[test]
    fn reading_freshness_uses_660_second_ttl() {
        let reading = Reading {
            checked_at: 1_000,
            ..Reading::default()
        };
        assert!(reading.fresh(1_000));
        assert!(reading.fresh(1_659));
        assert!(!reading.fresh(1_660));
        assert!(!reading.fresh(1_661));
        assert!(!reading.fresh(999), "a future timestamp is not usable");
    }

    #[test]
    fn stale_cache_entry_is_still_returned_and_not_fresh() {
        let cache = QuotaCache::default();
        let reading = Reading {
            short_remaining_pct: Some(40.0),
            checked_at: NOW,
            ..Reading::default()
        };
        cache.put("conn-stale", reading.clone());

        let cached = cache.get("conn-stale").expect("stored reading");
        assert_eq!(cached, reading);
        assert!(cached.fresh(NOW + 659));
        assert!(!cached.fresh(NOW + 660));
        assert_eq!(
            cache.get("conn-stale"),
            Some(reading),
            "get() returns stale readings too; fresh() decides validity"
        );
    }

    #[test]
    fn parse_usage_maps_5h_primary_and_week_secondary() {
        let body = json!({
            "plan_type": "plus",
            "rate_limit": {
                "allowed": true,
                "limit_reached": false,
                "primary_window": {
                    "used_percent": 25,
                    "limit_window_seconds": 18_000,
                    "reset_after_seconds": 1_000,
                    "reset_at": NOW + 1_000
                },
                "secondary_window": {
                    "used_percent": 77.5,
                    "limit_window_seconds": 604_800,
                    "reset_after_seconds": 500_000,
                    "reset_at": NOW + 500_000
                }
            }
        });
        let reading = parse_usage(&body, NOW).expect("usage reading");
        assert_eq!(
            reading,
            Reading {
                weekly_remaining_pct: Some(22.5),
                short_remaining_pct: Some(75.0),
                weekly_reset_at: Some(NOW + 500_000),
                short_reset_at: Some(NOW + 1_000),
                checked_at: NOW,
            }
        );
    }

    #[test]
    fn parse_usage_classifies_windows_by_duration_even_when_swapped() {
        let body = json!({
            "rate_limit": {
                "primary_window": {
                    "used_percent": 10,
                    "limit_window_seconds": 604_800,
                    "reset_at": NOW + 500_100
                },
                "secondary_window": {
                    "used_percent": 60,
                    "limit_window_seconds": 18_000,
                    "reset_at": NOW + 2_000
                }
            }
        });
        let reading = parse_usage(&body, NOW).expect("usage reading");
        assert_eq!(
            reading,
            Reading {
                weekly_remaining_pct: Some(90.0),
                short_remaining_pct: Some(40.0),
                weekly_reset_at: Some(NOW + 500_100),
                short_reset_at: Some(NOW + 2_000),
                checked_at: NOW,
            }
        );
    }

    #[test]
    fn parse_usage_without_durations_falls_back_to_reference_roles() {
        let body = json!({
            "rate_limit": {
                "primary_window": {
                    "used_percent": 20,
                    "reset_at": NOW + 1_100
                },
                "secondary_window": {
                    "used_percent": 80,
                    "reset_at": NOW + 2_200
                }
            }
        });
        let reading = parse_usage(&body, NOW).expect("usage reading");
        assert_eq!(reading.short_remaining_pct, Some(80.0));
        assert_eq!(reading.short_reset_at, Some(NOW + 1_100));
        assert_eq!(reading.weekly_remaining_pct, Some(20.0));
        assert_eq!(reading.weekly_reset_at, Some(NOW + 2_200));
        assert_eq!(reading.checked_at, NOW);
    }

    #[test]
    fn parse_usage_classifies_a_single_window_by_duration() {
        let weekly_only = json!({
            "rate_limit": {
                "primary_window": {
                    "used_percent": 12,
                    "limit_window_seconds": 604_800,
                    "reset_at": NOW + 9_000
                }
            }
        });
        let reading = parse_usage(&weekly_only, NOW).expect("weekly reading");
        assert_eq!(reading.weekly_remaining_pct, Some(88.0));
        assert_eq!(reading.weekly_reset_at, Some(NOW + 9_000));
        assert_eq!(reading.short_remaining_pct, None);
        assert_eq!(reading.short_reset_at, None);

        let short_only = json!({
            "rate_limit": {
                "secondary_window": {
                    "used_percent": 40,
                    "limit_window_seconds": 18_000
                }
            }
        });
        let reading = parse_usage(&short_only, NOW).expect("short reading");
        assert_eq!(reading.short_remaining_pct, Some(60.0));
        assert_eq!(reading.short_reset_at, None);
        assert_eq!(reading.weekly_remaining_pct, None);
        assert_eq!(reading.weekly_reset_at, None);
        assert_eq!(reading.checked_at, NOW);
    }

    #[test]
    fn parse_usage_clamps_and_keeps_fractional_remaining_percent() {
        let body = json!({
            "rate_limit": {
                "primary_window": {
                    "used_percent": 150,
                    "limit_window_seconds": 18_000
                },
                "secondary_window": {
                    "used_percent": -12.5,
                    "limit_window_seconds": 604_800
                }
            }
        });
        let reading = parse_usage(&body, NOW).expect("clamped reading");
        assert_eq!(reading.short_remaining_pct, Some(0.0));
        assert_eq!(reading.weekly_remaining_pct, Some(100.0));

        let fractional = json!({
            "rate_limit": {
                "primary_window": {
                    "used_percent": 12.5,
                    "limit_window_seconds": 18_000
                }
            }
        });
        let reading = parse_usage(&fractional, NOW).expect("fractional reading");
        assert_eq!(reading.short_remaining_pct, Some(87.5));
    }

    #[test]
    fn parse_usage_returns_none_for_unusable_payloads() {
        let cases = [
            json!(null),
            json!([]),
            json!("rate_limit"),
            json!({}),
            json!({"rate_limit": null}),
            json!({"rate_limit": []}),
            json!({"rate_limit": {}}),
            json!({"rate_limit": {"primary_window": {}, "secondary_window": null}}),
            json!({"rate_limit": {
                "primary_window": {"used_percent": "25"},
                "secondary_window": {"used_percent": false}
            }}),
            json!({"rate_limit": {
                "primary_window": {"used_percent": null},
                "secondary_window": {"used_percent": "oops"}
            }}),
            json!({"rate_limit": {
                "primary_window": {"reset_at": 100},
                "secondary_window": {"reset_at": 200}
            }}),
            json!({"rate_limit": {"primary_window": 42, "secondary_window": "weekly"}}),
        ];
        for body in cases {
            assert_eq!(
                parse_usage(&body, NOW),
                None,
                "payload should be rejected: {body}"
            );
        }
    }

    #[test]
    fn parse_usage_keeps_percent_when_reset_is_missing_or_invalid() {
        for reset in [
            Value::Null,
            json!("1700000000"),
            json!(-5),
            json!(0),
            json!(1.5),
        ] {
            let body = json!({
                "rate_limit": {
                    "primary_window": {
                        "used_percent": 30,
                        "limit_window_seconds": 18_000,
                        "reset_at": reset
                    }
                }
            });
            let reading = parse_usage(&body, NOW).expect("percent still usable");
            assert_eq!(reading.short_remaining_pct, Some(70.0));
            assert_eq!(reading.short_reset_at, None);
            assert_eq!(reading.weekly_remaining_pct, None);
        }

        let missing = json!({
            "rate_limit": {
                "primary_window": {"used_percent": 30}
            }
        });
        let reading = parse_usage(&missing, NOW).expect("reset is optional");
        assert_eq!(reading.short_remaining_pct, Some(70.0));
        assert_eq!(reading.short_reset_at, None);
    }

    #[test]
    fn parse_headers_maps_5h_primary_and_week_secondary() {
        let headers = header_map(&[
            ("x-codex-primary-used-percent", "20"),
            ("x-codex-primary-window-minutes", "300"),
            ("x-codex-primary-reset-at", "1700001000"),
            ("x-codex-secondary-used-percent", "55.5"),
            ("x-codex-secondary-window-minutes", "10080"),
            ("x-codex-secondary-reset-at", "1700500000"),
        ]);
        let reading = parse_headers(&headers, NOW).expect("header reading");
        assert_eq!(
            reading,
            Reading {
                weekly_remaining_pct: Some(44.5),
                short_remaining_pct: Some(80.0),
                weekly_reset_at: Some(1_700_500_000),
                short_reset_at: Some(1_700_001_000),
                checked_at: NOW,
            }
        );
    }

    #[test]
    fn parse_headers_classifies_windows_by_duration_even_when_swapped() {
        let headers = header_map(&[
            ("x-codex-primary-used-percent", "10"),
            ("x-codex-primary-window-minutes", "10080"),
            ("x-codex-primary-reset-at", "1700500100"),
            ("x-codex-secondary-used-percent", "30"),
            ("x-codex-secondary-window-minutes", "300"),
            ("x-codex-secondary-reset-at", "1700002000"),
        ]);
        let reading = parse_headers(&headers, NOW).expect("header reading");
        assert_eq!(
            reading,
            Reading {
                weekly_remaining_pct: Some(90.0),
                short_remaining_pct: Some(70.0),
                weekly_reset_at: Some(1_700_500_100),
                short_reset_at: Some(1_700_002_000),
                checked_at: NOW,
            }
        );
    }

    #[test]
    fn parse_headers_without_window_minutes_falls_back_to_reference_roles() {
        let headers = header_map(&[
            ("x-codex-primary-used-percent", "15"),
            ("x-codex-primary-reset-at", "1700001500"),
            ("x-codex-secondary-used-percent", "60"),
            ("x-codex-secondary-reset-at", "1700600000"),
        ]);
        let reading = parse_headers(&headers, NOW).expect("header reading");
        assert_eq!(reading.short_remaining_pct, Some(85.0));
        assert_eq!(reading.short_reset_at, Some(1_700_001_500));
        assert_eq!(reading.weekly_remaining_pct, Some(40.0));
        assert_eq!(reading.weekly_reset_at, Some(1_700_600_000));
        assert_eq!(reading.checked_at, NOW);
    }

    #[test]
    fn parse_headers_accepts_partial_windows_and_classifies_lone_window_by_duration() {
        let short_only = header_map(&[("x-codex-primary-used-percent", "25")]);
        let reading = parse_headers(&short_only, NOW).expect("short header reading");
        assert_eq!(
            reading,
            Reading {
                short_remaining_pct: Some(75.0),
                checked_at: NOW,
                ..Reading::default()
            }
        );

        let weekly_only = header_map(&[
            ("x-codex-primary-used-percent", "12.5"),
            ("x-codex-primary-window-minutes", "10080"),
        ]);
        let reading = parse_headers(&weekly_only, NOW).expect("weekly header reading");
        assert_eq!(
            reading,
            Reading {
                weekly_remaining_pct: Some(87.5),
                checked_at: NOW,
                ..Reading::default()
            }
        );
    }

    #[test]
    fn parse_headers_returns_none_for_missing_or_unusable_percentages() {
        assert_eq!(parse_headers(&HeaderMap::new(), NOW), None);

        let invalid = header_map(&[
            ("x-codex-primary-used-percent", "not-a-number"),
            ("x-codex-primary-reset-at", "1700001000"),
            ("x-codex-secondary-used-percent", "NaN"),
            ("x-codex-secondary-window-minutes", "10080"),
            ("x-codex-secondary-reset-at", "1700600000"),
        ]);
        assert_eq!(parse_headers(&invalid, NOW), None);

        let infinite = header_map(&[("x-codex-primary-used-percent", "inf")]);
        assert_eq!(parse_headers(&infinite, NOW), None);

        let whitespace = header_map(&[("x-codex-primary-used-percent", "   ")]);
        assert_eq!(parse_headers(&whitespace, NOW), None);
    }

    #[test]
    fn parse_headers_ignores_invalid_reset_and_window_duration_with_safe_fallback() {
        let headers = header_map(&[
            ("x-codex-primary-used-percent", " 25 "),
            ("x-codex-primary-window-minutes", "not-minutes"),
            ("x-codex-primary-reset-at", "tomorrow"),
            ("x-codex-secondary-used-percent", "40"),
            ("x-codex-secondary-window-minutes", "10080"),
            ("x-codex-secondary-reset-at", "0"),
        ]);
        let reading = parse_headers(&headers, NOW).expect("header reading");
        assert_eq!(reading.short_remaining_pct, Some(75.0));
        assert_eq!(reading.short_reset_at, None);
        assert_eq!(reading.weekly_remaining_pct, Some(60.0));
        assert_eq!(reading.weekly_reset_at, None);
        assert_eq!(reading.checked_at, NOW);
    }

    #[test]
    fn parse_headers_clamps_remaining_percent() {
        let headers = header_map(&[
            ("x-codex-primary-used-percent", "-5"),
            ("x-codex-secondary-used-percent", "150"),
        ]);
        let reading = parse_headers(&headers, NOW).expect("header reading");
        assert_eq!(reading.short_remaining_pct, Some(100.0));
        assert_eq!(reading.weekly_remaining_pct, Some(0.0));
    }
}
