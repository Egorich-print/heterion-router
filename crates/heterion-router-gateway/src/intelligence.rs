//! Reloadable, immutable intelligence snapshots; never a source of credentials.

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use heterion_router_db::{Db, Result, repos::IntelligenceRow};
use serde::Serialize;

const TTL: u64 = 90 * 86_400;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Freshness {
    Fresh,
    Stale,
    Unknown,
}

#[derive(Debug, Clone, Serialize)]
pub struct Observation {
    pub provider: String,
    pub model_id: String,
    pub dimension: String,
    pub score: Option<f64>,
    pub source: String,
    pub source_url: String,
    pub as_of: String,
    pub confidence: Option<String>,
    pub time_per_task_min: Option<f64>,
    #[serde(skip)]
    as_of_unix: u64,
}

impl Observation {
    fn new(row: IntelligenceRow, as_of_unix: u64) -> Self {
        Self {
            provider: row.provider,
            model_id: row.model_id,
            dimension: row.dimension,
            score: row.score,
            source: row.source,
            source_url: row.source_url,
            as_of: row.as_of,
            confidence: row.confidence,
            time_per_task_min: row.time_per_task_min,
            as_of_unix,
        }
    }

    pub fn freshness(&self, now: u64) -> Freshness {
        // Daily snapshots have date precision, so compare UTC days instead of
        // declaring the 90th day stale at midnight plus one second.
        let day = self.as_of_unix / 86_400;
        let today = now / 86_400;
        if day > today {
            Freshness::Unknown
        } else if today - day > TTL / 86_400 {
            Freshness::Stale
        } else if self.score.is_none() {
            Freshness::Unknown
        } else {
            Freshness::Fresh
        }
    }
}

pub(crate) type Dimensions = BTreeMap<String, Observation>;
type Models = BTreeMap<String, Dimensions>;

#[derive(Debug, Default)]
pub struct Snapshot(BTreeMap<String, Models>);

impl Snapshot {
    pub fn get(&self, provider: &str, model: &str, dimension: &str) -> Option<&Observation> {
        self.dimensions(provider, model)?.get(dimension)
    }

    pub(crate) fn dimensions(&self, provider: &str, model: &str) -> Option<&Dimensions> {
        self.0.get(provider)?.get(model)
    }

    pub fn observations(&self) -> impl Iterator<Item = &Observation> {
        self.0
            .values()
            .flat_map(Models::values)
            .flat_map(Dimensions::values)
    }
}

#[derive(Debug, Default)]
pub struct IntelligenceStore(RwLock<Arc<Snapshot>>);

impl IntelligenceStore {
    pub fn load(db: &Db) -> Self {
        let store = Self::default();
        if let Err(error) = store.reload(db) {
            tracing::warn!("intelligence snapshot unavailable: {error}");
        }
        store
    }

    pub fn snapshot(&self) -> Arc<Snapshot> {
        self.0
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn reload(&self, db: &Db) -> Result<Arc<Snapshot>> {
        let guard = db.connection();
        let mut next = Snapshot::default();
        let mut date = guard
            .prepare("SELECT CASE WHEN date(?1) = substr(?1,1,10) THEN unixepoch(date(?1)) END")?;
        for row in heterion_router_db::repos::latest_intelligence(&guard)? {
            if !row.source_url.starts_with("https://") && !row.source_url.starts_with("http://") {
                continue;
            }
            let Some(as_of_unix) = date
                .query_row([&row.as_of], |r| r.get::<_, Option<i64>>(0))?
                .and_then(|n| u64::try_from(n).ok())
            else {
                continue;
            };
            let observation = Observation::new(row, as_of_unix);
            next.0
                .entry(observation.provider.clone())
                .or_default()
                .entry(observation.model_id.clone())
                .or_default()
                .insert(observation.dimension.clone(), observation);
        }
        let next = Arc::new(next);
        // Publish under the DB guard to keep concurrent reloads in read order.
        *self
            .0
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = next.clone();
        Ok(next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reload_publishes_atomically_and_preserves_stale_unknown_and_zero() {
        let db = Db::open_in_memory().unwrap();
        db.migrate().unwrap();
        let store = IntelligenceStore::load(&db);
        let original = store.snapshot();
        db.connection().execute_batch(r#"
            INSERT INTO model_intelligence(provider,model_id,dimension,score,as_of,source,source_url)
            VALUES ('free','rated','general',0,'2026-01-01','aa','https://example.test/a'),
                   ('free','rated','coding',NULL,'2026-01-01','aa','https://example.test/a'),
                   ('free','synthetic','general',100,'2026-01-01','aa','synthetic:fixture');
        "#).unwrap();
        let next = store.reload(&db).unwrap();
        assert_eq!(original.observations().count(), 0);
        assert_eq!(next.observations().count(), 2);
        let rated = next.get("free", "rated", "general").unwrap();
        let unknown = next.get("free", "rated", "coding").unwrap();
        let now = 1_767_225_600;
        assert_eq!(rated.score, Some(0.0));
        assert_eq!(rated.freshness(now + TTL + 86_399), Freshness::Fresh);
        assert_eq!(rated.freshness(now + TTL + 86_400), Freshness::Stale);
        assert_eq!(rated.freshness(now - 1), Freshness::Unknown);
        assert_eq!(unknown.score, None);
        assert_eq!(unknown.freshness(now), Freshness::Unknown);
        db.connection()
            .execute_batch("DROP TABLE model_intelligence")
            .unwrap();
        assert!(store.reload(&db).is_err());
        assert!(Arc::ptr_eq(&next, &store.snapshot()));
    }
}
