//! Pure per-request ordering for already admitted Auto candidates.
//! No discovery, authorization, dispatch, or budget admission is performed.
use crate::task_class::TaskClass;
use std::cmp::Ordering;

/// Opt-in switch for intelligence-based Auto ordering. Missing or invalid
/// values keep the legacy plan unchanged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Config {
    pub enabled: bool,
    pub cost_scope: CostScope,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CostScope {
    Free,
    #[default]
    FreeAndSubscription,
    All,
}

impl CostScope {
    pub const ENV: &'static str = "HETERION_ROUTER_AUTO_COST_SCOPE";

    pub fn from_value(value: Option<&str>) -> Self {
        match value.map(str::trim) {
            None | Some("free_and_subscription") => Self::FreeAndSubscription,
            Some("all") => Self::All,
            // An explicit unrecognized value must not expand the scope.
            _ => Self::Free,
        }
    }
}

impl Config {
    pub const ENV: &'static str = "HETERION_ROUTER_INTELLIGENCE_ROUTING";

    pub fn from_value(value: Option<&str>) -> Self {
        Self {
            enabled: value.is_some_and(|value| {
                matches!(
                    value.trim().to_ascii_lowercase().as_str(),
                    "1" | "true" | "yes" | "on"
                )
            }),
            ..Self::default()
        }
    }

    pub fn from_env() -> Self {
        let mut config = Self::from_value(std::env::var(Self::ENV).ok().as_deref());
        config.cost_scope = CostScope::from_value(
            std::env::var_os(CostScope::ENV)
                .as_deref()
                .map(|value| value.to_str().unwrap_or("")),
        );
        config
    }

    pub fn allows_subscription(self) -> bool {
        self.enabled && self.cost_scope != CostScope::Free
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CostClass {
    Free,
    Subscription,
    #[allow(dead_code)] // Not admitted at the gateway until M3b accounting exists.
    Metered,
    Unknown,
}

#[derive(Debug, Clone)]
pub struct Candidate<'a> {
    pub id: &'a str,
    /// Measured scores by dimension. Stale scores are never used here.
    pub scores: Vec<(String, Option<f64>)>,
    pub stale: bool,
    pub cost_class: CostClass,
    pub request_cost: Option<f64>,
    pub seconds_per_task: Option<f64>,
    pub priority: f64,
    pub qualified_unknown_mechanical: bool,
    pub reserve: bool,
}

#[derive(Debug, Clone)]
pub struct Request<'a> {
    pub enabled: bool,
    pub class: TaskClass,
    /// All dimensions that must meet their hard minimum.
    pub required_scores: Vec<(String, f64)>,
    pub primary_dimension: Option<&'a str>,
    pub band_thresholds: &'a [f64],
    pub sticky_id: Option<&'a str>,
}

impl Candidate<'_> {
    fn score(&self, dimension: &str) -> Option<f64> {
        self.scores
            .iter()
            .find(|(name, _)| name == dimension)
            .and_then(|(_, score)| *score)
            .filter(|score| score.is_finite() && (0.0..=100.0).contains(score))
    }

    pub fn exclusion(&self, request: &Request<'_>) -> Option<&'static str> {
        if self.cost_class == CostClass::Unknown {
            Some("unknown_cost_class")
        } else if self.stale {
            Some("stale_intelligence")
        } else if self.qualified_unknown_mechanical
            && request.class == TaskClass::Mechanical
            && self.cost_class == CostClass::Free
            && !request.required_scores.is_empty()
            && request.required_scores.iter().all(|(dimension, _)| {
                !self
                    .scores
                    .iter()
                    .any(|(name, value)| name == dimension && value.is_some())
            })
        {
            None
        } else if request.required_scores.is_empty()
            || request
                .required_scores
                .iter()
                .any(|(dimension, _)| self.score(dimension).is_none())
        {
            Some("unknown_intelligence")
        } else if request
            .required_scores
            .iter()
            .any(|(dimension, minimum)| self.score(dimension).is_some_and(|score| score < *minimum))
        {
            Some("below_intelligence_minimum")
        } else {
            None
        }
    }

    pub fn band(&self, request: &Request<'_>) -> Option<usize> {
        let score = self.score(request.primary_dimension?)?;
        Some(
            request
                .band_thresholds
                .iter()
                .filter(|t| t.is_finite() && score >= **t)
                .count(),
        )
    }
}

/// Sort candidates that the caller has already authorized and qualified.
/// Metered eligibility requires explicit trusted budget evidence upstream;
/// client headers are not evidence. General/off retains the old input order.
pub fn rank_candidates(candidates: &[Candidate<'_>], request: Request<'_>) -> Vec<usize> {
    if !request.enabled || request.class == TaskClass::General {
        return (0..candidates.len()).collect();
    }
    let mut ranked: Vec<usize> = candidates
        .iter()
        .enumerate()
        .filter_map(|(i, candidate)| candidate.exclusion(&request).is_none().then_some(i))
        .collect();
    let band = |c: &Candidate<'_>| c.band(&request).unwrap_or(usize::MAX);
    ranked.sort_by(|&a, &b| {
        let x = &candidates[a];
        let y = &candidates[b];
        x.reserve
            .cmp(&y.reserve)
            .then_with(|| band(x).cmp(&band(y)))
            .then_with(|| x.cost_class.cmp(&y.cost_class))
            .then_with(|| match (x.cost_class, x.request_cost, y.request_cost) {
                (CostClass::Metered, Some(a), Some(b)) => {
                    a.partial_cmp(&b).unwrap_or(Ordering::Equal)
                }
                (CostClass::Metered, Some(_), None) => Ordering::Less,
                (CostClass::Metered, None, Some(_)) => Ordering::Greater,
                _ => Ordering::Equal,
            })
            .then_with(|| match (x.seconds_per_task, y.seconds_per_task) {
                (Some(a), Some(b)) => a.partial_cmp(&b).unwrap_or(Ordering::Equal),
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                _ => Ordering::Equal,
            })
            .then_with(|| {
                y.priority
                    .partial_cmp(&x.priority)
                    .unwrap_or(Ordering::Equal)
            })
            .then_with(|| x.id.cmp(y.id))
            .then_with(|| a.cmp(&b))
    });
    if let Some(id) = request.sticky_id {
        if let Some(pos) = ranked.iter().position(|&i| candidates[i].id == id) {
            let key = (
                candidates[ranked[pos]].reserve,
                band(&candidates[ranked[pos]]),
                candidates[ranked[pos]].cost_class,
            );
            if let Some(start) = ranked.iter().position(|&i| {
                (
                    candidates[i].reserve,
                    band(&candidates[i]),
                    candidates[i].cost_class,
                ) == key
            }) {
                let selected = ranked.remove(pos);
                ranked.insert(start, selected);
            }
        }
    }
    ranked
}

#[cfg(test)]
mod tests {
    use super::*;
    const BANDS: &[f64] = &[0.0, 20.0, 25.0, 30.0, 45.0, 55.0, 65.0];

    #[test]
    fn intelligence_routing_flag_defaults_off_and_requires_explicit_truthy_value() {
        assert!(!Config::from_value(None).enabled);
        assert!(!Config::from_value(Some("")).enabled);
        assert!(!Config::from_value(Some("false")).enabled);
        assert!(!Config::from_value(Some("garbage")).enabled);
        for value in ["1", "true", "yes", "on", " TRUE "] {
            assert!(Config::from_value(Some(value)).enabled, "{value:?}");
        }
    }
    fn c(id: &'static str, score: Option<f64>, cost_class: CostClass) -> Candidate<'static> {
        Candidate {
            id,
            scores: score
                .map(|value| vec![("general".to_owned(), Some(value))])
                .unwrap_or_default(),
            stale: false,
            cost_class,
            request_cost: Some(0.01),
            seconds_per_task: Some(10.0),
            priority: 0.0,
            qualified_unknown_mechanical: false,
            reserve: false,
        }
    }
    fn r(class: TaskClass, min: f64) -> Request<'static> {
        Request {
            enabled: true,
            class,
            required_scores: vec![("general".to_owned(), min)],
            primary_dimension: Some("general"),
            band_thresholds: BANDS,
            sticky_id: None,
        }
    }
    #[test]
    fn off_and_general_keep_order() {
        let cs = [
            c("b", Some(80.0), CostClass::Metered),
            c("a", Some(20.0), CostClass::Free),
        ];
        assert_eq!(rank_candidates(&cs, r(TaskClass::General, 0.0)), [0, 1]);
        let mut req = r(TaskClass::Design, 55.0);
        req.enabled = false;
        assert_eq!(rank_candidates(&cs, req), [0, 1]);
    }
    #[test]
    fn nearest_band_then_cost_and_deterministic_keys() {
        let cs = [
            c("frontier", Some(60.0), CostClass::Free),
            c("near-paid", Some(30.0), CostClass::Metered),
            c("near-free", Some(30.0), CostClass::Free),
        ];
        assert_eq!(rank_candidates(&cs, r(TaskClass::Design, 20.0)), [2, 1, 0]);
        let mut a = c("a", Some(56.0), CostClass::Metered);
        a.request_cost = Some(0.03);
        let mut b = c("b", Some(56.0), CostClass::Metered);
        b.request_cost = Some(0.01);
        let mut fast = c("fast", Some(56.0), CostClass::Metered);
        fast.request_cost = Some(0.01);
        fast.seconds_per_task = Some(1.0);
        assert_eq!(
            rank_candidates(&[a, b, fast], r(TaskClass::Design, 55.0)),
            [2, 1, 0]
        );
    }
    #[test]
    fn unknown_and_stale_paid_are_not_used() {
        let mut stale_paid = c("stale-paid", Some(60.0), CostClass::Subscription);
        stale_paid.stale = true;
        let mut stale_free = c("stale-free", Some(56.0), CostClass::Free);
        stale_free.stale = true;
        let cs = [
            c("fresh", Some(56.0), CostClass::Metered),
            stale_paid,
            stale_free,
            c("unknown", None, CostClass::Free),
        ];
        assert_eq!(rank_candidates(&cs, r(TaskClass::Design, 55.0)), [0]);
    }
    #[test]
    fn mechanical_unknown_and_reserve_are_explicit() {
        let mut unknown = c("qualified-unknown", None, CostClass::Free);
        unknown.qualified_unknown_mechanical = true;
        let mut reserve = c("reserve", Some(10.0), CostClass::Free);
        reserve.reserve = true;
        let cs = [unknown, reserve, c("known", Some(5.0), CostClass::Free)];
        assert_eq!(
            rank_candidates(&cs, r(TaskClass::Mechanical, 0.0)),
            [2, 0, 1]
        );
        assert!(rank_candidates(&cs, r(TaskClass::Edit, 25.0)).is_empty());
    }
    #[test]
    fn stale_scores_cannot_meet_hard_minimum() {
        let mut stale = c("stale", Some(80.0), CostClass::Free);
        stale.stale = true;
        assert!(rank_candidates(&[stale], r(TaskClass::Design, 55.0)).is_empty());
    }

    #[test]
    fn test_requires_each_dimension_and_rejects_mismatch() {
        let mut partial = c("partial", Some(40.0), CostClass::Free);
        partial.scores.push(("agentic".to_owned(), Some(20.0)));
        let mut req = r(TaskClass::Test, 30.0);
        req.required_scores.push(("agentic".to_owned(), 25.0));
        assert!(rank_candidates(&[partial], req.clone()).is_empty());
        let mut full = c("full", Some(40.0), CostClass::Free);
        full.scores.push(("agentic".to_owned(), Some(25.0)));
        assert_eq!(rank_candidates(&[full], req), [0]);
        let mut wrong = c("wrong", Some(80.0), CostClass::Free);
        wrong.scores[0].0 = "coding".to_owned();
        assert!(rank_candidates(&[wrong], r(TaskClass::Design, 55.0)).is_empty());
    }

    #[test]
    fn unknown_mechanical_requires_free_evidence_and_accepts_explicit_null() {
        let mut unknown = c("qualified", None, CostClass::Free);
        unknown.scores.push(("general".into(), None));
        unknown.qualified_unknown_mechanical = true;
        let mut subscription = unknown.clone();
        subscription.cost_class = CostClass::Subscription;
        assert_eq!(
            rank_candidates(&[subscription, unknown], r(TaskClass::Mechanical, 0.0)),
            [1]
        );
    }

    #[test]
    fn sticky_cannot_cross_reserve_boundary() {
        let mut reserve = c("reserve", Some(56.0), CostClass::Free);
        reserve.reserve = true;
        let cs = [reserve, c("remote", Some(56.0), CostClass::Free)];
        let mut req = r(TaskClass::Design, 55.0);
        req.sticky_id = Some("reserve");
        assert_eq!(rank_candidates(&cs, req), [1, 0]);
    }

    #[test]
    fn sticky_stays_within_band_and_cost() {
        let cs = [
            c("sticky", Some(70.0), CostClass::Free),
            c("near", Some(56.0), CostClass::Free),
            c("sub", Some(56.0), CostClass::Subscription),
        ];
        let mut req = r(TaskClass::Design, 55.0);
        req.sticky_id = Some("sticky");
        assert_eq!(rank_candidates(&cs, req.clone()), [1, 2, 0]);
        req.sticky_id = Some("sub");
        assert_eq!(rank_candidates(&cs, req), [1, 2, 0]);
    }
}
