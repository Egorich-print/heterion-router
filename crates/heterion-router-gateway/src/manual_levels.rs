//! Operator-owned manual capability levels for Auto task classes (T07/T09).
//!
//! Replaces the Artificial-Analysis dimension minimum gate (including the
//! General `general >= 25` floor) with a deterministic table: each class maps
//! known route patterns to a capability level (`band`) and assigns
//! `default_level` to every remaining admitted route. Rank order is
//! `(reserve, band ASC, cost_class ASC, request_cost, effective DESC, id)`:
//! cheaper sufficient tier first, Free before Subscription, local reserve last.
//! Escalation (`escalate_rows`) promotes on failures to a strictly higher `band`.

use std::collections::HashMap;

use serde::Deserialize;

use crate::task_class::TaskClass;

pub const MANUAL_LEVELS_ENV: &str = "HETERION_ROUTER_MANUAL_LEVELS";
pub const MANUAL_LEVELS_PATH_ENV: &str = "HETERION_ROUTER_MANUAL_LEVELS_PATH";

#[derive(Debug, Clone, Deserialize)]
pub struct ManualLevelsFile {
    pub version: u64,
    pub classes: HashMap<String, ClassLevels>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ClassLevels {
    pub default_level: usize,
    #[serde(default)]
    pub rules: Vec<LevelRule>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct LevelRule {
    pub pattern: String,
    pub level: usize,
}

impl ManualLevelsFile {
    pub fn from_json(raw: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(raw)
    }

    /// Capability band for `(provider, model)` in `class`. Returns `None` only
    /// when the table has no entry for that class at all; otherwise every
    /// candidate receives at least `default_level` (never below 1).
    pub fn band_for(&self, class: TaskClass, provider: &str, model: &str) -> Option<usize> {
        let levels = self.classes.get(class.as_str())?;
        let route = format!("{provider}/{model}").to_ascii_lowercase();
        let bare = model.to_ascii_lowercase();
        for rule in &levels.rules {
            let needle = rule.pattern.to_ascii_lowercase();
            if route.contains(&needle) || bare.contains(&needle) {
                return Some(rule.level.max(1));
            }
        }
        Some(levels.default_level.max(1))
    }
}

pub fn enabled_from_value(value: Option<&str>) -> bool {
    !matches!(
        value.map(|v| v.trim().to_ascii_lowercase()).as_deref(),
        Some("0" | "false" | "no" | "off")
    )
}

pub fn enabled_from_env() -> bool {
    enabled_from_value(std::env::var(MANUAL_LEVELS_ENV).ok().as_deref())
}

pub fn load_manual_levels() -> Option<ManualLevelsFile> {
    static TABLE: std::sync::OnceLock<Option<ManualLevelsFile>> = std::sync::OnceLock::new();
    TABLE
        .get_or_init(|| {
            let parsed = if let Some(path) = std::env::var_os(MANUAL_LEVELS_PATH_ENV) {
                std::fs::read_to_string(path)
                    .ok()
                    .and_then(|raw| ManualLevelsFile::from_json(&raw).ok())
            } else {
                ManualLevelsFile::from_json(include_str!(
                    "../../../docs/research/intelligence/manual_levels.json"
                ))
                .ok()
            };
            if parsed.is_none() {
                tracing::warn!(
                    "manual Auto levels table unavailable; falling back to AA demand gates"
                );
            }
            parsed
        })
        .clone()
}

/// Deterministic cost key: known non-negative costs before unknown costs.
pub fn cost_sort_key(cost: Option<f64>) -> (u8, f64) {
    match cost.filter(|c| c.is_finite() && *c >= 0.0) {
        Some(value) => (0, value),
        None => (1, 0.0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_table_covers_all_nine_classes_and_assigns_defaults() {
        let table = load_manual_levels().expect("embedded manual levels parse");
        assert_eq!(table.version, 1);
        for class in TaskClass::ALL {
            let band = table.band_for(class, "fixture", "unlisted-model-xyz");
            assert!(
                band.is_some_and(|b| b >= 1),
                "{class:?} must get a default band"
            );
        }
        let edit = table
            .band_for(TaskClass::Edit, "codex", "gpt-6.3-astra")
            .unwrap();
        let flash = table
            .band_for(TaskClass::Edit, "zai", "glm-5.3-flash")
            .unwrap();
        assert!(
            edit > flash,
            "flagship rule precedes flash light-tier rule: {edit} vs {flash}"
        );
        assert_eq!(
            table.band_for(TaskClass::Mechanical, "x", "gpt-6.3-astra"),
            Some(1)
        );
    }

    #[test]
    fn flag_parsing_and_cost_key() {
        assert!(enabled_from_value(None));
        assert!(!enabled_from_value(Some(" off ")));
        assert_eq!(cost_sort_key(Some(0.0)), (0, 0.0));
        assert_eq!(cost_sort_key(None).0, 1);
    }
}
