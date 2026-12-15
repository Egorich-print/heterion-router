//! Read-only dashboard history from accounted client requests.

use std::collections::BTreeMap;

use rusqlite::{Connection, params};
use serde::Serialize;

use crate::Result;

#[derive(Debug, Default, PartialEq, Eq, Serialize)]
pub struct Counts {
    pub requests: u64,
    pub successes: u64,
    pub failures: u64,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cache_read_tokens: Option<u64>,
}

impl Counts {
    fn add(&mut self, other: &Self) {
        self.requests += other.requests;
        self.successes += other.successes;
        self.failures += other.failures;
        for (total, value) in [
            (&mut self.input_tokens, other.input_tokens),
            (&mut self.output_tokens, other.output_tokens),
            (&mut self.cache_read_tokens, other.cache_read_tokens),
        ] {
            if let Some(value) = value {
                *total = Some(total.unwrap_or_default().saturating_add(value));
            }
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq, Serialize)]
pub struct FieldCoverage {
    pub reported: u64,
    pub estimated: u64,
    pub historical: u64,
    pub unknown: u64,
}

impl FieldCoverage {
    fn observe(&mut self, raw: Option<i64>, source: Option<&str>) -> Option<u64> {
        let value = raw.and_then(|n| u64::try_from(n).ok());
        match (value, source) {
            (Some(_), Some("reported")) => self.reported += 1,
            (Some(_), Some("estimated")) => self.estimated += 1,
            (Some(n), None) => {
                self.historical += 1;
                // The old schema filled missing values with zero.
                return (n != 0).then_some(n);
            }
            _ => {
                self.unknown += 1;
                return None;
            }
        }
        value
    }
}

#[derive(Debug, Default, PartialEq, Eq, Serialize)]
pub struct Coverage {
    pub input_tokens: FieldCoverage,
    pub output_tokens: FieldCoverage,
    pub cache_read_tokens: FieldCoverage,
}

#[derive(Debug, Default, PartialEq, Eq, Serialize)]
pub struct Latency {
    pub p50_ms: Option<u64>,
    pub p95_ms: Option<u64>,
    pub samples: u64,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Point {
    pub start: i64,
    pub end: i64,
    #[serde(flatten)]
    pub counts: Counts,
}

#[derive(Debug, Default, PartialEq, Eq, Serialize)]
pub struct Totals {
    #[serde(flatten)]
    pub counts: Counts,
    pub latency: Latency,
    pub coverage: Coverage,
}

#[derive(Debug, Default, PartialEq, Eq, Serialize)]
pub struct Breakdown {
    pub provider: Option<String>,
    pub model: Option<String>,
    pub other: bool,
    #[serde(flatten)]
    pub counts: Counts,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Series {
    /// Inclusive start and exclusive end, expressed as UTC Unix seconds.
    pub from: i64,
    pub to: i64,
    pub as_of: i64,
    /// Duration of one bucket in seconds.
    pub bucket: u32,
    pub points: Vec<Point>,
    pub totals: Totals,
    pub by_provider: Vec<Breakdown>,
    pub by_model: Vec<Breakdown>,
}

// Each branch uses a raw timestamp range on idx_uh_timestamp. Ranges can
// overlap across days; the separator predicates make the branches disjoint.
// Parse only matching rows, at second precision (the bounds are whole seconds).
const WINDOW: &str = "
    SELECT unixepoch(substr(timestamp,1,19)), provider, model, success, latency_ms,
        tokens_input, tokens_output, tokens_cache_read,
        tokens_input_provenance, tokens_output_provenance, tokens_cache_read_provenance
    FROM usage_history
    WHERE ((timestamp >= datetime(?1,'unixepoch') AND timestamp < datetime(?2,'unixepoch')
            AND substr(timestamp,11,1) = ' ')
       OR (timestamp >= strftime('%Y-%m-%dT%H:%M:%S',?1,'unixepoch')
           AND timestamp < strftime('%Y-%m-%dT%H:%M:%S',?2,'unixepoch')
           AND substr(timestamp,11,1) = 'T'))
      AND (?3 IS NULL OR provider = ?3) AND (?4 IS NULL OR model = ?4)";

fn top(groups: BTreeMap<(Option<String>, Option<String>), Counts>) -> Vec<Breakdown> {
    let mut groups: Vec<_> = groups.into_iter().collect();
    groups.sort_by(|(a, x), (b, y)| y.requests.cmp(&x.requests).then_with(|| a.cmp(b)));
    let mut rows = Vec::new();
    let mut other = Counts::default();
    let keep = if groups.len() > 10 { 9 } else { 10 };
    for (i, ((provider, model), counts)) in groups.into_iter().enumerate() {
        if i < keep {
            rows.push(Breakdown {
                provider,
                model,
                other: false,
                counts,
            });
        } else {
            other.add(&counts);
        }
    }
    if other.requests > 0 {
        rows.push(Breakdown {
            other: true,
            counts: other,
            ..Default::default()
        });
    }
    rows
}

/// Aggregate one SQLite statement snapshot, without reading call attempts.
pub fn read(
    conn: &Connection,
    days: u32,
    to: i64,
    provider: Option<&str>,
    model: Option<&str>,
) -> Result<Series> {
    let (bucket, count) = match days {
        1 => (3_600, 24),
        7 | 30 | 90 => (86_400, days),
        _ => return Err(rusqlite::Error::InvalidParameterName("days".into()).into()),
    };
    let from = to
        .checked_sub(i64::from(bucket) * i64::from(count))
        .ok_or_else(|| rusqlite::Error::InvalidParameterName("to".into()))?;
    let mut series = Series {
        from,
        to,
        as_of: to,
        bucket,
        points: (0..count)
            .map(|i| {
                let start = from + i64::from(i) * i64::from(bucket);
                Point {
                    start,
                    end: start + i64::from(bucket),
                    counts: Counts::default(),
                }
            })
            .collect(),
        totals: Totals::default(),
        by_provider: Vec::new(),
        by_model: Vec::new(),
    };
    let mut providers: BTreeMap<_, Counts> = BTreeMap::new();
    let mut models: BTreeMap<_, Counts> = BTreeMap::new();
    let mut latencies = Vec::new();
    let mut statement = conn.prepare(WINDOW)?;
    let mut rows = statement.query(params![from, to, provider, model])?;
    while let Some(row) = rows.next()? {
        let Some(timestamp) = row
            .get::<_, Option<i64>>(0)?
            .filter(|t| (from..to).contains(t))
        else {
            continue;
        };
        let provider: Option<String> = row.get(1)?;
        let model: Option<String> = row.get(2)?;
        let succeeded = row.get::<_, Option<i64>>(3)? == Some(1);
        if let Some(latency) = row.get::<_, Option<i64>>(4)?.filter(|n| *n > 0) {
            latencies.push(latency as u64);
        }
        let coverage = &mut series.totals.coverage;
        let counts = Counts {
            requests: 1,
            successes: u64::from(succeeded),
            failures: u64::from(!succeeded),
            input_tokens: coverage
                .input_tokens
                .observe(row.get(5)?, row.get::<_, Option<String>>(8)?.as_deref()),
            output_tokens: coverage
                .output_tokens
                .observe(row.get(6)?, row.get::<_, Option<String>>(9)?.as_deref()),
            cache_read_tokens: coverage
                .cache_read_tokens
                .observe(row.get(7)?, row.get::<_, Option<String>>(10)?.as_deref()),
        };
        let index = ((timestamp - from) / i64::from(bucket)) as usize;
        series.points[index].counts.add(&counts);
        series.totals.counts.add(&counts);
        providers
            .entry((provider.clone(), None))
            .or_default()
            .add(&counts);
        models.entry((provider, model)).or_default().add(&counts);
    }
    latencies.sort_unstable();
    let percentile = |p: usize| {
        latencies
            .get((latencies.len() * p).div_ceil(100).saturating_sub(1))
            .copied()
    };
    series.totals.latency = Latency {
        p50_ms: percentile(50),
        p95_ms: percentile(95),
        samples: latencies.len() as u64,
    };
    series.by_provider = top(providers);
    series.by_model = top(models);
    Ok(series)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Db;
    use rusqlite::params;

    const TO: i64 = 1_767_312_000; // 2026-01-02 00:00:00 UTC

    #[test]
    fn both_bounds_use_the_timestamp_index_and_other_keeps_exact_counts() {
        let db = Db::open_in_memory().unwrap();
        let mut conn = db.connection();
        crate::migrate::migrate(&mut conn).unwrap();
        conn.execute_batch("WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<12000)
            INSERT INTO usage_history(timestamp, provider, model, tokens_input, tokens_input_provenance)
            SELECT CASE WHEN i % 2 = 0 THEN datetime(1767312000-i*3600,'unixepoch')
                        ELSE strftime('%Y-%m-%dT%H:%M:%fZ',1767312000-i*3600,'unixepoch') END,
                   printf('p%02d',i%12), 'm', 0, 'reported' FROM n;
            ANALYZE;").unwrap();
        let mut stmt = conn
            .prepare(&format!("EXPLAIN QUERY PLAN {WINDOW}"))
            .unwrap();
        let plan: Vec<String> = stmt
            .query_map(
                params![TO - 90 * 86_400, TO, None::<String>, None::<String>],
                |row| row.get(3),
            )
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            plan.iter()
                .filter(
                    |row| row.contains("SEARCH usage_history USING INDEX idx_uh_timestamp")
                        && row.contains("timestamp>? AND timestamp<?")
                )
                .count(),
            2,
            "{plan:?}"
        );
        let result = read(&conn, 90, TO, None, None).unwrap();
        assert_eq!(result.points.len(), 90);
        assert_eq!(result.totals.counts.requests, 2160);
        assert_eq!(result.totals.counts.input_tokens, Some(0));
        assert_eq!(result.totals.coverage.input_tokens.reported, 2160);
        assert_eq!(result.by_provider.len(), 10);
        assert_eq!(result.by_provider[0].provider.as_deref(), Some("p00"));
        let other = result.by_provider.last().unwrap();
        assert!(other.other);
        assert_eq!(other.counts.requests, 540);
        assert_eq!(result.by_model.len(), 10);
        assert_eq!(
            result
                .by_model
                .iter()
                .map(|row| row.counts.requests)
                .sum::<u64>(),
            2160
        );
    }

    #[test]
    fn shared_desktop_fixture_matches_the_actual_aggregation() {
        let db = Db::open_in_memory().unwrap();
        db.migrate().unwrap();
        let conn = db.connection();
        conn.execute_batch(
            "INSERT INTO usage_history
            (provider,model,success,tokens_input,tokens_input_provenance,timestamp)
            VALUES ('p','m+x/å',1,0,'reported','2026-01-01 23:00:00'),
                   ('p','m+x/å',0,0,NULL,'2026-01-01 23:30:00');",
        )
        .unwrap();
        let result = read(&conn, 1, TO, Some("p"), Some("m+x/å")).unwrap();
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../desktop/shared-fixtures/usage-series.json"
        ))
        .unwrap();
        assert_eq!(serde_json::to_value(result).unwrap(), fixture);
    }

    #[test]
    fn half_open_utc_window_counts_requests_not_attempts() {
        let db = Db::open_in_memory().unwrap();
        let mut conn = db.connection();
        crate::migrate::migrate(&mut conn).unwrap();
        for (timestamp, success, tokens, latency) in [
            ("2025-12-31T23:59:59.999Z", 1, 100, 100),
            ("2026-01-01 00:00:00", 1, 12, 8),
            ("2026-01-01T01:00:00.001Z", 0, 0, 0),
            ("2026-01-02T00:00:00.000Z", 1, 100, 100),
        ] {
            conn.execute(
                "INSERT INTO usage_history(timestamp, provider, model, success, tokens_input, latency_ms)
                 VALUES (?1, 'p', 'm', ?2, ?3, ?4)",
                params![timestamp, success, tokens, latency],
            ).unwrap();
        }
        for id in ["attempt1", "attempt2"] {
            conn.execute(
                "INSERT INTO call_logs(id, timestamp, method, path, status, model, provider)
                 VALUES (?1, '2026-01-01 00:00:00', 'POST', '/v1/chat/completions', 500, 'm', 'p')",
                [id],
            )
            .unwrap();
        }
        let series = read(&conn, 1, TO, Some("p"), Some("m")).unwrap();
        assert_eq!(series.points.len(), 24);
        assert_eq!(series.points[0].counts.requests, 1);
        assert_eq!(series.points[1].counts.failures, 1);
        assert_eq!(series.points[2].counts.requests, 0);
        assert_eq!(series.totals.counts.requests, 2);
        assert_eq!(series.totals.counts.input_tokens, Some(12));
        assert_eq!(series.totals.counts.cache_read_tokens, None);
        assert_eq!(series.totals.latency.samples, 1);
        assert_eq!(series.totals.latency.p95_ms, Some(8));
        assert_eq!(series.totals.coverage.input_tokens.historical, 2);
        let empty = read(&conn, 90, TO, Some("other"), None).unwrap();
        assert_eq!(empty.points.len(), 90);
        assert_eq!(empty.totals.counts.requests, 0);
        assert_eq!(empty.totals.counts.input_tokens, None);
        assert_eq!(empty.totals.latency.p50_ms, None);
    }
}
