//! Task-specific admission thresholds loaded without provider or account data.
use std::collections::BTreeMap;
use std::path::Path;

use serde::Deserialize;

use crate::intelligence::{Freshness, Observation, Snapshot};
use crate::task_class::TaskClass;

const DEFAULT: &str = include_str!("../../../docs/research/intelligence/tasks.json");

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskDemand {
    pub min: BTreeMap<String, f64>,
    #[serde(default)]
    pub tools: bool,
    #[serde(default)]
    pub vision: bool,
    #[serde(default)]
    pub reasoning: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskDemands {
    version: u8,
    pub source: String,
    pub as_of: String,
    tasks: BTreeMap<String, TaskDemand>,
}

impl TaskDemands {
    pub fn parse(json: &str) -> Result<Self, String> {
        let data: Self = serde_json::from_str(json).map_err(|error| error.to_string())?;
        let valid = data.version == 1
            && !data.source.trim().is_empty()
            && !data.as_of.trim().is_empty()
            && data.tasks.len() == TaskClass::ALL.len()
            && TaskClass::ALL.into_iter().all(|class| {
                let Some(task) = data.tasks.get(class.as_str()) else {
                    return false;
                };
                if class == TaskClass::General {
                    return task.min.is_empty() && !task.tools && !task.vision && !task.reasoning;
                }
                !task.min.is_empty()
                    && task.min.iter().all(|(dimension, score)| {
                        matches!(
                            dimension.as_str(),
                            "general" | "coding" | "agentic" | "vision"
                        ) && (0.0..=100.0).contains(score)
                    })
            });
        if !valid {
            return Err("invalid task demand schema".into());
        }
        Ok(data)
    }

    pub fn load(override_path: Option<&Path>) -> Result<Self, String> {
        match override_path {
            Some(path) => {
                let text = std::fs::read_to_string(path).map_err(|error| error.to_string())?;
                Self::parse(&text)
            }
            None => Self::parse(DEFAULT),
        }
    }

    /// Number of calibrated rungs above this task's minimum in a dimension.
    pub fn band(&self, dimension: &str, minimum: f64, score: f64) -> usize {
        let mut cutoffs: Vec<_> = self
            .tasks
            .values()
            .filter_map(|task| task.min.get(dimension).copied())
            .filter(|cutoff| *cutoff > minimum && *cutoff <= score)
            .collect();
        cutoffs.sort_by(f64::total_cmp);
        cutoffs.dedup();
        cutoffs.len()
    }

    pub fn get(&self, class: TaskClass) -> Option<&TaskDemand> {
        self.tasks.get(class.as_str())
    }
}

#[derive(Debug)]
pub enum Assessment<'a> {
    Unconstrained,
    Unknown,
    Stale,
    BelowMinimum,
    Meets {
        observation: &'a Observation,
        excess: f64,
    },
}

impl TaskDemand {
    /// A task requiring coding AND agentic evidence never passes on one score.
    /// Use the largest surplus to measure distance from the minimum envelope.
    pub fn assess<'a>(
        &self,
        snapshot: &'a Snapshot,
        provider: &str,
        model: &str,
        now: u64,
    ) -> Assessment<'a> {
        let mut closest: Option<(&Observation, f64)> = None;
        let mut unknown = false;
        let mut stale = false;
        for (dimension, minimum) in &self.min {
            let Some(observation) = snapshot.get(provider, model, dimension) else {
                unknown = true;
                continue;
            };
            match observation.freshness(now) {
                Freshness::Stale => stale = true,
                Freshness::Unknown => unknown = true,
                Freshness::Fresh => {
                    let Some(score) = observation.score else {
                        unknown = true;
                        continue;
                    };
                    if score < *minimum {
                        return Assessment::BelowMinimum;
                    }
                    let excess = score - minimum;
                    if closest.is_none_or(|(_, prior)| excess > prior) {
                        closest = Some((observation, excess));
                    }
                }
            }
        }
        match (stale, unknown, closest) {
            (true, _, _) => Assessment::Stale,
            (_, true, _) => Assessment::Unknown,
            (_, _, Some((observation, excess))) => Assessment::Meets {
                observation,
                excess,
            },
            _ => Assessment::Unconstrained,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_thresholds_match_database_seed() {
        let policy = TaskDemands::load(None).unwrap();
        let db = heterion_router_db::Db::open_in_memory().unwrap();
        db.migrate().unwrap();
        let from_db = heterion_router_db::repos::list_task_demand(&db.connection());
        assert_eq!(from_db.len(), TaskClass::ALL.len());
        for row in from_db {
            let task = policy
                .get(TaskClass::parse(&row.task_class).unwrap())
                .unwrap();
            let requirements: BTreeMap<_, _> = row
                .requirements
                .into_iter()
                .map(|r| (r.dimension, r.min_score))
                .collect();
            assert_eq!(task.min, requirements);
            assert_eq!(task.tools, row.needs_tools.unwrap_or_default());
            assert_eq!(task.vision, row.needs_vision.unwrap_or_default());
            assert_eq!(task.reasoning, row.needs_reasoning.unwrap_or_default());
        }
    }

    #[test]
    fn hard_classes_require_every_dimension_and_never_lower_a_threshold() {
        let policy = TaskDemands::load(None).unwrap();
        let task = policy.get(TaskClass::Debug).unwrap();
        let db = heterion_router_db::Db::open_in_memory().unwrap();
        db.migrate().unwrap();
        db.connection().execute_batch(r#"
            INSERT INTO model_intelligence(provider,model_id,dimension,score,as_of,source,source_url)
            VALUES ('free','rated','coding',48,'2026-01-01','fixture','https://example.test/benchmark'),
                   ('free','rated','agentic',43,'2026-01-01','fixture','https://example.test/benchmark'),
                   ('free','incomplete','coding',65,'2026-01-01','fixture','https://example.test/benchmark'),
                   ('free','insufficient','coding',44,'2026-01-01','fixture','https://example.test/benchmark');
        "#).unwrap();
        let store = crate::intelligence::IntelligenceStore::load(&db);
        let snap = store.snapshot();
        let now = 1_767_225_600;
        assert!(matches!(
            task.assess(&snap, "free", "rated", now),
            Assessment::Meets { excess: 3.0, .. }
        ));
        assert!(matches!(
            task.assess(&snap, "free", "incomplete", now),
            Assessment::Unknown
        ));
        assert!(matches!(
            task.assess(&snap, "free", "insufficient", now),
            Assessment::BelowMinimum
        ));
        assert!(matches!(
            task.assess(&snap, "free", "rated", now + 91 * 86_400),
            Assessment::Stale
        ));
    }
}
