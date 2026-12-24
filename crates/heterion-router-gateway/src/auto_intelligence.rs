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
/// client headers are not evidence. Disabled keeps the old input order;
/// General requires the requested score and orders by comparable request cost;
/// unknown costs follow known costs and the local reserve remains last.
pub fn rank_candidates(candidates: &[Candidate<'_>], request: Request<'_>) -> Vec<usize> {
    if !request.enabled {
        return (0..candidates.len()).collect();
    }
    if request.class == TaskClass::General {
        let mut ranked: Vec<_> = candidates
            .iter()
            .enumerate()
            .filter_map(|(i, candidate)| candidate.exclusion(&request).is_none().then_some(i))
            .collect();
        let cost = |candidate: &Candidate<'_>| {
            candidate
                .request_cost
                .filter(|cost| cost.is_finite() && *cost >= 0.0)
        };
        ranked.sort_by(|&a, &b| {
            candidates[a]
                .reserve
                .cmp(&candidates[b].reserve)
                .then_with(|| match (cost(&candidates[a]), cost(&candidates[b])) {
                    (Some(x), Some(y)) => x.total_cmp(&y),
                    (Some(_), None) => Ordering::Less,
                    (None, Some(_)) => Ordering::Greater,
                    (None, None) => Ordering::Equal,
                })
                .then_with(|| a.cmp(&b))
        });
        return ranked;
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
    if let Some(id) = request.sticky_id
        && let Some(pos) = ranked.iter().position(|&i| candidates[i].id == id)
    {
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
    ranked
}

/// W1 measurement identity. All fields are the actual, resolved values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct VariantKey<'a> {
    pub provider: &'a str,
    pub model: &'a str,
    pub version: &'a str,
    pub effort: &'a str,
    pub context_band: &'a str,
    pub protocol: &'a str,
}

/// One exact W1 slice: never pool across variants, categories, suites or sources.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct ProfileKey<'a> {
    pub variant: VariantKey<'a>,
    pub category: &'a str,
    pub suite: &'a str,
    pub source: &'a str,
}

#[derive(Debug, Clone, Copy)]
pub struct BinaryEvidence {
    pub successes: u32,
    /// Valid pass/fail attempts only; quota and transport failures are not quality signals.
    pub valid: u32,
    pub distinct_tasks: u32,
    pub stale: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct SkillWeight<'a> {
    pub weight: f64,
    pub suite: &'a str,
    pub source: &'a str,
}

#[derive(Debug, Clone)]
pub struct B1Policy<'a> {
    /// One positive weight per required TaskDemand skill, summing to one.
    pub weights: std::collections::BTreeMap<&'a str, SkillWeight<'a>>,
    pub min_distinct_tasks: u32,
}

#[derive(Debug, Clone, Copy)]
pub struct AdmittedCandidate<'a> {
    /// None when the actual variant cannot be established; do not infer it from an alias.
    pub variant: Option<VariantKey<'a>>,
    pub reserve: bool,
    pub band: Option<usize>,
    pub cost_class: CostClass,
    pub request_cost: Option<f64>,
    pub seconds_per_task: Option<f64>,
    /// Binding already selected by B0, not a new sticky ticket.
    pub sticky: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case", tag = "reason")]
pub enum B1Reason {
    Baseline,
    InvalidWeights,
    Sticky,
    UnknownVariant,
    MissingProfile,
    StaleProfile,
    InvalidEvidence,
    InsufficientEvidence,
    Scored { quality: f64 },
}

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct B1Ranking {
    /// Permutation of indices into the input B0 order.
    pub order: Vec<usize>,
    /// Indexed by input candidate (not by output position).
    pub reasons: Vec<B1Reason>,
    /// Number of candidates with at least one peer eligible for a quality comparison.
    pub comparable_candidates: usize,
}

fn quality_reason<'a>(
    candidate: AdmittedCandidate<'a>,
    policy: &B1Policy<'a>,
    profiles: &std::collections::BTreeMap<ProfileKey<'a>, BinaryEvidence>,
) -> B1Reason {
    if candidate.sticky {
        return B1Reason::Sticky;
    }
    let Some(variant) = candidate.variant.filter(|v| {
        [
            v.provider,
            v.model,
            v.version,
            v.effort,
            v.context_band,
            v.protocol,
        ]
        .iter()
        .all(|part| !part.trim().is_empty())
    }) else {
        return B1Reason::UnknownVariant;
    };
    let mut quality = 0.0;
    // BTreeMap order defines both the sum and the first reported failing skill.
    for (&category, skill) in &policy.weights {
        let key = ProfileKey {
            variant,
            category,
            suite: skill.suite,
            source: skill.source,
        };
        let Some(ev) = profiles.get(&key) else {
            return B1Reason::MissingProfile;
        };
        if ev.stale {
            return B1Reason::StaleProfile;
        }
        if ev.successes > ev.valid || ev.distinct_tasks > ev.valid {
            return B1Reason::InvalidEvidence;
        }
        if ev.distinct_tasks < policy.min_distinct_tasks.max(2) {
            return B1Reason::InsufficientEvidence;
        }
        quality += skill.weight * (f64::from(ev.successes) + 1.0) / (f64::from(ev.valid) + 2.0);
    }
    B1Reason::Scored { quality }
}

fn same_b0_group(a: AdmittedCandidate<'_>, b: AdmittedCandidate<'_>) -> bool {
    let same_metric = |a: Option<f64>, b| a == b && a.is_none_or(|v| v.is_finite() && v >= 0.0);
    (a.reserve, a.band, a.cost_class) == (b.reserve, b.band, b.cost_class)
        && same_metric(a.request_cost, b.request_cost)
        && same_metric(a.seconds_per_task, b.seconds_per_task)
}

/// Re-rank one pre-Plan snapshot in B0 order. The caller has already checked
/// authorization, privacy, cost, compatibility and TaskDemand sufficiency.
/// None selects B0 (e.g. low classification confidence or explicit user choice).
/// Sticky and unusable evidence anchor B0 positions; only contiguous scored runs
/// with the same protected B0 keys can move. Ties keep the B0 order.
pub fn rank_candidates_b1<'a>(
    candidates: &[AdmittedCandidate<'a>],
    demand: &crate::task_class::TaskDemand,
    policy: Option<&B1Policy<'a>>,
    profiles: &std::collections::BTreeMap<ProfileKey<'a>, BinaryEvidence>,
) -> B1Ranking {
    let mut ranking = B1Ranking {
        order: (0..candidates.len()).collect(),
        reasons: vec![B1Reason::Baseline; candidates.len()],
        comparable_candidates: 0,
    };
    let Some(policy) = policy else { return ranking };
    let weights = &policy.weights;
    if weights.is_empty()
        || weights.len() != demand.scores.len()
        || demand
            .scores
            .keys()
            .any(|skill| !weights.contains_key(skill.as_str()))
        || weights
            .values()
            .any(|skill| !skill.weight.is_finite() || !(0.0 < skill.weight && skill.weight <= 1.0))
        || (weights.values().map(|skill| skill.weight).sum::<f64>() - 1.0).abs() > 1e-12
    {
        ranking.reasons.fill(B1Reason::InvalidWeights);
        return ranking;
    }
    for (reason, &candidate) in ranking.reasons.iter_mut().zip(candidates) {
        *reason = quality_reason(candidate, policy, profiles);
    }
    let quality = |index: usize| match ranking.reasons[index] {
        B1Reason::Scored { quality } => Some(quality),
        _ => None,
    };
    let mut start = 0;
    while start < candidates.len() {
        let mut end = start + 1;
        if quality(start).is_some() {
            while end < candidates.len()
                && quality(end).is_some()
                && same_b0_group(candidates[start], candidates[end])
            {
                end += 1;
            }
        }
        if end - start > 1 {
            ranking.comparable_candidates += end - start;
            ranking.order[start..end].sort_by(|&a, &b| {
                quality(b)
                    .partial_cmp(&quality(a))
                    .unwrap_or(Ordering::Equal)
            });
        }
        start = end;
    }
    ranking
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
    fn general_selects_lowest_price_above_manual_minimum() {
        let mut expensive = c("expensive", Some(80.0), CostClass::Metered);
        expensive.request_cost = Some(0.10);
        let mut cheap = c("cheap", Some(40.0), CostClass::Metered);
        cheap.request_cost = Some(0.01);
        let mut below = c("below", Some(10.0), CostClass::Metered);
        below.request_cost = Some(0.001);
        let ranked = rank_candidates(&[expensive, cheap, below], r(TaskClass::General, 30.0));
        assert_eq!(ranked, [1, 0]);
    }

    #[test]
    fn general_requires_fresh_score_and_sorts_unknown_prices_last() {
        let mut unknown_cost = c("subscription", Some(80.0), CostClass::Subscription);
        unknown_cost.request_cost = None;
        let mut cheap = c("cheap", Some(25.0), CostClass::Free);
        cheap.request_cost = Some(0.0);
        let mut stale = c("stale", Some(90.0), CostClass::Free);
        stale.stale = true;
        let below = c("below", Some(24.9), CostClass::Free);
        let unknown = c("unknown", None, CostClass::Free);
        let cs = [unknown_cost, stale, below, unknown, cheap];
        assert_eq!(rank_candidates(&cs, r(TaskClass::General, 25.0)), [4, 0]);
        assert!(rank_candidates(&cs[1..4], r(TaskClass::General, 25.0)).is_empty());
    }

    #[test]
    fn off_and_general_keep_order() {
        let cs = [
            c("a", Some(20.0), CostClass::Free),
            c("b", Some(80.0), CostClass::Metered),
        ];
        // Equal known prices retain input order after both meet the minimum.
        assert_eq!(rank_candidates(&cs, r(TaskClass::General, 0.0)), [0, 1]);
        let mut req = r(TaskClass::Design, 55.0);
        req.enabled = false;
        assert_eq!(rank_candidates(&cs, req), [0, 1]);
    }
    #[test]
    fn general_keeps_local_reserve_at_the_tail() {
        let mut reserve = c("reserve", Some(90.0), CostClass::Free);
        reserve.reserve = true;
        let cs = [reserve, c("frontier", Some(50.0), CostClass::Free)];
        assert_eq!(rank_candidates(&cs, r(TaskClass::General, 0.0)), [1, 0]);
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

    fn variant(model: &str) -> VariantKey<'_> {
        VariantKey {
            provider: "mock",
            model,
            version: "v1",
            effort: "low",
            context_band: "8k",
            protocol: "chat",
        }
    }

    fn admitted(model: &str) -> AdmittedCandidate<'_> {
        AdmittedCandidate {
            variant: Some(variant(model)),
            reserve: false,
            band: Some(2),
            cost_class: CostClass::Metered,
            request_cost: Some(0.01),
            seconds_per_task: Some(1.0),
            sticky: false,
        }
    }

    fn b1_policy() -> B1Policy<'static> {
        let weight = |weight| SkillWeight {
            weight,
            suite: "bench-v1",
            source: "synthetic",
        };
        B1Policy {
            weights: [("coding", weight(0.25)), ("general", weight(0.75))].into(),
            min_distinct_tasks: 2,
        }
    }

    fn b1_demand() -> crate::task_class::TaskDemand {
        crate::task_class::TaskDemand {
            primary_dimension: Some("general".into()),
            scores: [("coding".into(), 25.0), ("general".into(), 30.0)].into(),
            reasoning: true,
            tools: false,
            vision: false,
        }
    }

    fn profile_key<'a>(model: &'a str, category: &'a str) -> ProfileKey<'a> {
        ProfileKey {
            variant: variant(model),
            category,
            suite: "bench-v1",
            source: "synthetic",
        }
    }

    fn evidence(successes: u32, valid: u32) -> BinaryEvidence {
        BinaryEvidence {
            successes,
            valid,
            distinct_tasks: valid,
            stale: false,
        }
    }

    fn b1_profiles() -> std::collections::BTreeMap<ProfileKey<'static>, BinaryEvidence> {
        [
            (profile_key("a", "general"), evidence(2, 2)),
            (profile_key("a", "coding"), evidence(0, 8)),
            (profile_key("b", "general"), evidence(7, 8)),
            (profile_key("b", "coding"), evidence(0, 2)),
        ]
        .into()
    }

    #[test]
    fn b1_weighted_smoothed_quality_precedes_general_priority() {
        let rows = [admitted("a"), admitted("b")];
        let profiles = b1_profiles();
        let policy = b1_policy();
        let demand = b1_demand();
        let result = rank_candidates_b1(&rows, &demand, Some(&policy), &profiles);
        assert_eq!(result.order, [1, 0]);
        assert_eq!(result.comparable_candidates, 2);
        for (reason, expected) in result.reasons.iter().zip([0.5875, 0.6625]) {
            assert!(
                matches!(reason, B1Reason::Scored { quality } if (quality - expected).abs() < 1e-12)
            );
        }
        assert_eq!(
            result,
            rank_candidates_b1(&rows, &demand, Some(&policy), &profiles)
        );
        assert_eq!(
            rank_candidates_b1(
                &rows,
                &demand,
                Some(&policy),
                &std::collections::BTreeMap::new()
            )
            .order,
            [0, 1]
        );
    }

    #[test]
    fn b1_requires_exact_variant_and_slice_for_every_skill() {
        let rows = [admitted("a"), admitted("b")];
        let key = profile_key("b", "coding");
        let v = key.variant;
        for mismatch in [
            ProfileKey {
                variant: VariantKey {
                    provider: "other",
                    ..v
                },
                ..key
            },
            ProfileKey {
                variant: VariantKey {
                    model: "other",
                    ..v
                },
                ..key
            },
            ProfileKey {
                variant: VariantKey { version: "v2", ..v },
                ..key
            },
            ProfileKey {
                variant: VariantKey {
                    effort: "high",
                    ..v
                },
                ..key
            },
            ProfileKey {
                variant: VariantKey {
                    context_band: "32k",
                    ..v
                },
                ..key
            },
            ProfileKey {
                variant: VariantKey {
                    protocol: "responses",
                    ..v
                },
                ..key
            },
            ProfileKey {
                category: "agentic",
                ..key
            },
            ProfileKey {
                suite: "bench-v2",
                ..key
            },
            ProfileKey {
                source: "w1-measured",
                ..key
            },
        ] {
            let mut profiles = b1_profiles();
            profiles.remove(&key);
            profiles.insert(mismatch, evidence(50, 50));
            let result = rank_candidates_b1(&rows, &b1_demand(), Some(&b1_policy()), &profiles);
            assert_eq!(result.order, [0, 1], "{mismatch:?}");
            assert_eq!(result.reasons[1], B1Reason::MissingProfile, "{mismatch:?}");
            assert_eq!(result.comparable_candidates, 0);
        }
    }

    #[test]
    fn b1_preserves_protected_keys_and_sticky() {
        let a = admitted("a");
        let b = admitted("b");
        let profiles = b1_profiles();
        let policy = b1_policy();
        let demand = b1_demand();
        for protected in [
            AdmittedCandidate { reserve: true, ..b },
            AdmittedCandidate { band: Some(3), ..b },
            AdmittedCandidate {
                cost_class: CostClass::Unknown,
                ..b
            },
            AdmittedCandidate {
                request_cost: Some(0.02),
                ..b
            },
            AdmittedCandidate {
                seconds_per_task: Some(2.0),
                ..b
            },
        ] {
            let result = rank_candidates_b1(&[a, protected], &demand, Some(&policy), &profiles);
            assert_eq!(result.order, [0, 1]);
            assert_eq!(result.comparable_candidates, 0);
        }
        let sticky = AdmittedCandidate { sticky: true, ..a };
        let result = rank_candidates_b1(&[sticky, b], &demand, Some(&policy), &profiles);
        assert_eq!(result.order, [0, 1]);
        assert_eq!(result.reasons[0], B1Reason::Sticky);
    }

    #[test]
    fn b1_insufficient_invalid_and_stale_evidence_leave_b0_positions() {
        let rows = [admitted("a"), admitted("b")];
        let profiles = b1_profiles();
        let policy = b1_policy();
        let demand = b1_demand();
        for (ev, reason) in [
            (evidence(1, 1), B1Reason::InsufficientEvidence),
            (
                BinaryEvidence {
                    distinct_tasks: 1,
                    ..evidence(40, 50)
                },
                B1Reason::InsufficientEvidence,
            ),
            (evidence(3, 2), B1Reason::InvalidEvidence),
            (
                BinaryEvidence {
                    stale: true,
                    ..evidence(50, 50)
                },
                B1Reason::StaleProfile,
            ),
        ] {
            let mut profiles = profiles.clone();
            profiles.insert(profile_key("b", "coding"), ev);
            let result = rank_candidates_b1(&rows, &demand, Some(&policy), &profiles);
            assert_eq!(result.order, [0, 1]);
            assert_eq!(result.reasons[1], reason);
        }
        let unknown = AdmittedCandidate {
            variant: None,
            ..admitted("b")
        };
        let result = rank_candidates_b1(
            &[rows[0], unknown, rows[1]],
            &demand,
            Some(&policy),
            &profiles,
        );
        assert_eq!(result.order, [0, 1, 2]);
        assert_eq!(result.reasons[1], B1Reason::UnknownVariant);
    }

    #[test]
    fn b1_does_not_group_distinct_subscription_prices() {
        let mut cheap = admitted("cheap");
        let mut expensive = admitted("expensive");
        cheap.cost_class = CostClass::Subscription;
        expensive.cost_class = CostClass::Subscription;
        cheap.request_cost = Some(0.01);
        expensive.request_cost = Some(0.10);
        assert!(!same_b0_group(cheap, expensive));
        expensive.request_cost = None;
        assert!(!same_b0_group(cheap, expensive));
    }

    #[test]
    fn b1_unavailable_or_invalid_policy_keeps_b0_and_ties_are_stable() {
        let rows = [admitted("a"), admitted("b")];
        let mut policy = b1_policy();
        let mut profiles = b1_profiles();
        let demand = b1_demand();
        let result = rank_candidates_b1(&rows, &demand, None, &profiles);
        assert_eq!(result.order, [0, 1]);
        assert_eq!(result.reasons, [B1Reason::Baseline; 2]);

        for weight in [0.0, -0.75, f64::NAN, f64::INFINITY, 0.5] {
            policy.weights.get_mut("general").unwrap().weight = weight;
            let result = rank_candidates_b1(&rows, &demand, Some(&policy), &profiles);
            assert_eq!(result.order, [0, 1]);
            assert_eq!(result.reasons, [B1Reason::InvalidWeights; 2]);
        }
        policy = b1_policy();
        let skill = policy.weights.remove("coding").unwrap();
        policy.weights.insert("agentic", skill);
        let result = rank_candidates_b1(&rows, &demand, Some(&policy), &profiles);
        assert_eq!(result.reasons, [B1Reason::InvalidWeights; 2]);

        for dim in ["general", "coding"] {
            let ev = profiles[&profile_key("a", dim)];
            profiles.insert(profile_key("b", dim), ev);
        }
        let result = rank_candidates_b1(&rows, &demand, Some(&b1_policy()), &profiles);
        assert_eq!(result.order, [0, 1]);
        assert_eq!(result.comparable_candidates, 2);
        assert_eq!(result.reasons[0], result.reasons[1]);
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
