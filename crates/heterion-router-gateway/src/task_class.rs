//! Auto task hints, classification and score requirements.
use crate::inspector::{AgentStage, RequestInspection};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeMap, fs, path::Path};

pub const TASK_CLASS_HEADER: &str = "x-heterion-task-class";
pub const TASK_DEMAND_VERSION: u32 = 1;
pub(crate) const TASK_CLASS_FIELD: &str = "_heterion_router_task_class";

// Internal markers never come from the client. Only carry a normalized enum
// through the backend; attempt() strips it before dispatch.
pub(crate) fn stamp_task_class(
    req: &mut crate::ChatCompletionRequest,
    headers: &axum::http::HeaderMap,
) {
    req.extra.remove(TASK_CLASS_FIELD);
    if !crate::routing::is_auto_model(&req.model) {
        return;
    }
    let metadata_hint = req
        .metadata
        .as_mut()
        .and_then(Value::as_object_mut)
        .and_then(|m| m.remove("task_class"));
    if metadata_hint.is_some()
        && req
            .metadata
            .as_ref()
            .and_then(Value::as_object)
            .is_some_and(serde_json::Map::is_empty)
    {
        req.metadata = None;
    }
    let header = headers
        .get(TASK_CLASS_HEADER)
        .map(|h| h.to_str().unwrap_or_default());
    if let Some(hint) = header.or_else(|| {
        metadata_hint
            .as_ref()
            .map(|v| v.as_str().unwrap_or_default())
    }) {
        let class = TaskClass::parse_hint(hint).unwrap_or(TaskClass::General);
        req.extra
            .insert(TASK_CLASS_FIELD.into(), Value::from(class.as_str()));
    }
}

pub(crate) fn request_task_class(req: &crate::ChatCompletionRequest) -> Option<TaskClass> {
    req.extra
        .get(TASK_CLASS_FIELD)?
        .as_str()
        .and_then(TaskClass::parse_hint)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskClass {
    Mechanical,
    Io,
    Edit,
    Test,
    Debug,
    Design,
    Review,
    Vision,
    General,
}
impl TaskClass {
    pub const ALL: [Self; 9] = [
        Self::Mechanical,
        Self::Io,
        Self::Edit,
        Self::Test,
        Self::Debug,
        Self::Design,
        Self::Review,
        Self::Vision,
        Self::General,
    ];
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Mechanical => "mechanical",
            Self::Io => "io",
            Self::Edit => "edit",
            Self::Test => "test",
            Self::Debug => "debug",
            Self::Design => "design",
            Self::Review => "review",
            Self::Vision => "vision",
            Self::General => "general",
        }
    }
    pub fn parse_hint(value: &str) -> Option<Self> {
        if value.len() > 32 {
            return None;
        }
        Self::ALL
            .into_iter()
            .find(|c| c.as_str().eq_ignore_ascii_case(value.trim()))
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClassSource {
    Header,
    Metadata,
    Heuristic,
    Fallback,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskClassification {
    pub class: TaskClass,
    pub source: ClassSource,
}

/// Header is authoritative. An invalid supplied header resolves safely to general.
pub fn classify_task(
    header: Option<&str>,
    metadata: Option<&Value>,
    system_prompt: &str,
    tool_names: &[&str],
    inspection: &RequestInspection,
) -> TaskClassification {
    if let Some(value) = header {
        return TaskClassification {
            class: TaskClass::parse_hint(value).unwrap_or(TaskClass::General),
            source: ClassSource::Header,
        };
    }
    if let Some(value) = metadata.and_then(|m| m.get("task_class")) {
        let class = value
            .as_str()
            .and_then(TaskClass::parse_hint)
            .unwrap_or(TaskClass::General);
        return TaskClassification {
            class,
            source: ClassSource::Metadata,
        };
    }
    infer_task(system_prompt, tool_names, inspection).map_or(
        TaskClassification {
            class: TaskClass::General,
            source: ClassSource::Fallback,
        },
        |class| TaskClassification {
            class,
            source: ClassSource::Heuristic,
        },
    )
}
fn infer_task(prompt: &str, tools: &[&str], i: &RequestInspection) -> Option<TaskClass> {
    if i.has_images {
        return Some(TaskClass::Vision);
    }
    let names = tools.join(" ").to_ascii_lowercase();
    let text = prompt.to_ascii_lowercase();
    let has = |s: &str, terms: &[&str]| terms.iter().any(|term| s.contains(term));
    if i.stage == AgentStage::ErrorRecovery || has(&names, &["debug", "fix_error", "failure"]) {
        return Some(TaskClass::Debug);
    }
    if has(&names, &["test", "cargo_test", "pytest"])
        || has(&text, &["run tests", "test suite", "test failure"])
    {
        return Some(TaskClass::Test);
    }
    if has(&names, &["screenshot", "browser", "image"]) {
        return Some(TaskClass::Vision);
    }
    if has(&names, &["apply_patch", "patch", "write_file", "edit_file"]) {
        return Some(TaskClass::Edit);
    }
    if has(&names, &["rename", "move_file", "copy_file", "format"]) {
        return Some(TaskClass::Mechanical);
    }
    if has(&names, &["read", "list", "search", "grep", "find", "glob"]) {
        return Some(TaskClass::Io);
    }
    if has(
        &text,
        &[
            "architecture",
            "design",
            "root cause",
            "multi-file",
            "trade-off",
        ],
    ) {
        return Some(TaskClass::Design);
    }
    if has(&text, &["review", "audit", "inspect for defects"]) {
        return Some(TaskClass::Review);
    }
    if i.stage == AgentStage::MechanicalToolLoop && i.has_tools {
        return Some(TaskClass::Io);
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskComplexity {
    Low,
    Medium,
    High,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskConfidence {
    Low,
    Medium,
    High,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskRisk {
    Low,
    Elevated,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RequiredCapabilities {
    pub reasoning: bool,
    pub tools: bool,
    pub vision: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskAssessment {
    pub class: TaskClass,
    pub source: ClassSource,
    pub complexity: TaskComplexity,
    pub confidence: TaskConfidence,
    pub required: RequiredCapabilities,
    pub risk: TaskRisk,
}

impl TaskAssessment {
    /// None means leave the B0 order unchanged, not apply the General profile.
    pub fn class_for_routing(&self) -> Option<TaskClass> {
        (self.confidence != TaskConfidence::Low).then_some(self.class)
    }
}

/// Assess a new task for opt-in routing, without changing the B0 classifier.
/// Pass hints before ingress consumes them (an invalid header is Some(""),
/// not None). The first supplied hint wins; malformed hints keep B0.
/// Pass only the active user turn: None for tool/assistant continuations,
/// Some("") for a new non-text turn. Tool output and system text are not cues.
/// The result contains no request text and does not grant capabilities.
pub fn classify_routing_task(
    header: Option<&str>,
    metadata: Option<&Value>,
    user_task: Option<&str>,
    inspection: &RequestInspection,
) -> TaskAssessment {
    use TaskClass::*;

    let hint = header
        .map(|value| (TaskClass::parse_hint(value), ClassSource::Header))
        .or_else(|| {
            let value = metadata?.get("task_class")?;
            Some((
                value.as_str().and_then(TaskClass::parse_hint),
                ClassSource::Metadata,
            ))
        });
    let (class, source, confidence) = match hint {
        Some((Some(class), source)) => (class, source, TaskConfidence::High),
        Some((None, source)) => (General, source, TaskConfidence::Low),
        None => match user_task.and_then(|task| infer_routing_task(task, inspection.has_images)) {
            Some(class) => (class, ClassSource::Heuristic, TaskConfidence::Medium),
            None => (General, ClassSource::Fallback, TaskConfidence::Low),
        },
    };
    let complexity = match class {
        Mechanical | Io => TaskComplexity::Low,
        Edit | Test | Vision => TaskComplexity::Medium,
        Debug | Design | Review => TaskComplexity::High,
        General => TaskComplexity::Unknown,
    };
    // Task-level risk estimate, not the request's privacy or authorization policy.
    let risk = match class {
        Mechanical | Edit | Test | Debug | Design | Review => TaskRisk::Elevated,
        Io | Vision => TaskRisk::Low,
        General => TaskRisk::Unknown,
    };
    TaskAssessment {
        class,
        source,
        complexity,
        confidence,
        required: RequiredCapabilities {
            reasoning: matches!(class, Debug | Design | Review),
            tools: inspection.has_tools,
            vision: inspection.has_images || class == Vision,
        },
        risk,
    }
}

fn infer_routing_task(task: &str, has_images: bool) -> Option<TaskClass> {
    use TaskClass::*;

    // ponytail: short EN/RU lexical cues only; expand from offline fixtures.
    // Don't scan a partial prompt: a later cue could make it ambiguous.
    if task.len() > 4096 {
        return None;
    }
    let mut text = String::from(" ");
    for word in task
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|w| !w.is_empty())
    {
        text.push_str(&word.to_lowercase());
        text.push(' ');
    }
    let cues: [(TaskClass, &[&str]); 8] = [
        (Mechanical, &[" rename ", " move file ", " переименуй "]),
        (Io, &[" find the symbol ", " search for ", " найди символ "]),
        (Edit, &[" edit the file ", " apply patch ", " измени файл "]),
        (Test, &[" run tests ", " test suite ", " запусти тесты "]),
        (Debug, &[" debug ", " root cause ", " отладь "]),
        (Design, &[" architecture ", " trade off ", " архитектуру "]),
        (Review, &[" code review ", " review the code ", " ревью "]),
        (
            Vision,
            &[" describe the image ", " ocr ", " опиши изображение "],
        ),
    ];
    let mut classes = cues.into_iter().filter_map(|(class, terms)| {
        terms
            .iter()
            .any(|term| text.contains(term))
            .then_some(class)
    });
    match (classes.next(), classes.next()) {
        (Some(class), None) => Some(class),
        (None, None) if has_images && task.trim().is_empty() => Some(Vision),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskDemandsFile {
    pub version: u32,
    pub tasks: BTreeMap<String, TaskDemand>,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskDemand {
    #[serde(default)]
    pub primary_dimension: Option<String>,
    #[serde(default)]
    pub scores: BTreeMap<String, f64>,
    #[serde(default)]
    pub reasoning: bool,
    #[serde(default)]
    pub tools: bool,
    #[serde(default)]
    pub vision: bool,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DemandError {
    Io(String),
    Json(String),
    UnsupportedVersion(u32),
    Invalid(String),
}
pub fn load_task_demands(path: &Path) -> Result<TaskDemandsFile, DemandError> {
    let input = fs::read_to_string(path).map_err(|e| DemandError::Io(e.to_string()))?;
    parse_task_demands(&input)
}
pub fn parse_task_demands(input: &str) -> Result<TaskDemandsFile, DemandError> {
    let file: TaskDemandsFile =
        serde_json::from_str(input).map_err(|e| DemandError::Json(e.to_string()))?;
    if file.version != TASK_DEMAND_VERSION {
        return Err(DemandError::UnsupportedVersion(file.version));
    }
    for class in TaskClass::ALL {
        let demand = file.tasks.get(class.as_str()).ok_or_else(|| {
            DemandError::Invalid(format!("missing task class {}", class.as_str()))
        })?;
        if let Some(primary) = &demand.primary_dimension
            && !demand.scores.contains_key(primary)
        {
            return Err(DemandError::Invalid(format!(
                "primary dimension {primary} has no threshold"
            )));
        }
        for (dim, score) in &demand.scores {
            if !matches!(dim.as_str(), "general" | "coding" | "agentic" | "vision") {
                return Err(DemandError::Invalid(format!("unknown dimension {dim}")));
            }
            if !score.is_finite() || !(0.0..=100.0).contains(score) {
                return Err(DemandError::Invalid(format!("invalid score for {dim}")));
            }
        }
    }
    if file.tasks.len() != TaskClass::ALL.len() {
        return Err(DemandError::Invalid("unexpected task class".into()));
    }
    Ok(file)
}

#[derive(Debug, Clone, PartialEq)]
pub struct ScoredCandidate<'a> {
    pub id: &'a str,
    pub scores: BTreeMap<String, Option<f64>>,
    pub reasoning: bool,
    pub tools: bool,
    pub vision: bool,
}
/// Select the minimum sufficient known candidate; input order is deterministic tie-break.
pub fn nearest_sufficient<'a>(
    demand: &TaskDemand,
    candidates: &'a [ScoredCandidate<'a>],
) -> Option<&'a ScoredCandidate<'a>> {
    candidates
        .iter()
        .enumerate()
        .filter(|(_, c)| {
            (c.reasoning || !demand.reasoning)
                && (c.tools || !demand.tools)
                && (c.vision || !demand.vision)
        })
        .filter(|(_, c)| {
            demand.scores.iter().all(|(dim, min)| {
                c.scores
                    .get(dim)
                    .and_then(|v| *v)
                    .is_some_and(|score| score >= *min)
            })
        })
        .min_by(|(ai, a), (bi, b)| {
            let dim = demand.primary_dimension.as_ref();
            let sa = dim.and_then(|d| a.scores.get(d).and_then(|s| *s));
            let sb = dim.and_then(|d| b.scores.get(d).and_then(|s| *s));
            sa.partial_cmp(&sb)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| ai.cmp(bi))
        })
        .map(|(_, candidate)| candidate)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn insp(stage: AgentStage, tools: bool, images: bool) -> RequestInspection {
        RequestInspection {
            estimated_tokens: 10,
            has_tools: tools,
            has_images: images,
            stage,
        }
    }
    #[test]
    fn ingress_only_consumes_auto_hints_and_preserves_sibling_metadata() {
        let mut req: crate::ChatCompletionRequest = serde_json::from_value(serde_json::json!({
            "model": "auto", "messages": [], "metadata": {"task_class": "edit", "keep": "opaque"}
        }))
        .unwrap();
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(TASK_CLASS_HEADER, "Review".parse().unwrap());
        stamp_task_class(&mut req, &headers);
        assert_eq!(request_task_class(&req), Some(TaskClass::Review));
        assert_eq!(req.metadata, Some(serde_json::json!({"keep":"opaque"})));
        headers.clear();
        stamp_task_class(&mut req, &headers);
        assert_eq!(request_task_class(&req), None);
        req.model = "heterion-router/auto".into();
        req.metadata = Some(serde_json::json!({"task_class":42}));
        stamp_task_class(&mut req, &headers);
        assert_eq!(request_task_class(&req), Some(TaskClass::General));
        assert_eq!(req.metadata, None);
        req.model = "vendor/model".into();
        req.metadata = Some(serde_json::json!({"task_class":"debug"}));
        stamp_task_class(&mut req, &headers);
        assert_eq!(request_task_class(&req), None);
        assert_eq!(req.metadata.unwrap()["task_class"], "debug");
    }

    #[test]
    fn responses_metadata_reaches_auto_classifier() {
        let mut req = crate::responses_to_chat(&serde_json::json!({
            "model":"auto", "input":"hello", "metadata":{"task_class":"design"}
        }))
        .unwrap();
        stamp_task_class(&mut req, &axum::http::HeaderMap::new());
        assert_eq!(request_task_class(&req), Some(TaskClass::Design));
    }

    #[test]
    fn explicit_hint_priority_invalid_falls_back_general() {
        let metadata = serde_json::json!({"task_class":"debug"});
        let c = classify_task(
            Some("edit"),
            Some(&metadata),
            "",
            &[],
            &insp(AgentStage::Planning, false, false),
        );
        assert_eq!((c.class, c.source), (TaskClass::Edit, ClassSource::Header));
        assert_eq!(
            classify_task(
                Some("bad"),
                Some(&metadata),
                "",
                &[],
                &insp(AgentStage::Planning, false, false)
            )
            .class,
            TaskClass::General
        );
    }
    #[test]
    fn metadata_heuristic_and_safe_fallback() {
        let metadata = serde_json::json!({"task_class":"review"});
        assert_eq!(
            classify_task(
                None,
                Some(&metadata),
                "",
                &[],
                &insp(AgentStage::Planning, false, false)
            )
            .class,
            TaskClass::Review
        );
        assert_eq!(
            classify_task(
                None,
                None,
                "",
                &["grep_search"],
                &insp(AgentStage::Planning, true, false)
            )
            .class,
            TaskClass::Io
        );
        assert_eq!(
            classify_task(
                None,
                None,
                "ambiguous",
                &[],
                &insp(AgentStage::Planning, false, false)
            )
            .class,
            TaskClass::General
        );
        assert_eq!(
            classify_task(
                None,
                None,
                "",
                &[],
                &insp(AgentStage::Planning, false, true)
            )
            .class,
            TaskClass::Vision
        );
    }
    #[test]
    fn routing_header_then_metadata_then_local_and_explicit_general() {
        let i = insp(AgentStage::Planning, false, false);
        let metadata = serde_json::json!({"task_class": "review"});
        let task = Some("Design the architecture for concurrent workers");
        for (header, metadata, class, source, confidence) in [
            (
                Some(" EDIT "),
                Some(&metadata),
                TaskClass::Edit,
                ClassSource::Header,
                TaskConfidence::High,
            ),
            (
                None,
                Some(&metadata),
                TaskClass::Review,
                ClassSource::Metadata,
                TaskConfidence::High,
            ),
            (
                None,
                None,
                TaskClass::Design,
                ClassSource::Heuristic,
                TaskConfidence::Medium,
            ),
            (
                Some("general"),
                Some(&metadata),
                TaskClass::General,
                ClassSource::Header,
                TaskConfidence::High,
            ),
        ] {
            let a = classify_routing_task(header, metadata, task, &i);
            assert_eq!(
                (a.class, a.source, a.confidence),
                (class, source, confidence)
            );
            assert_eq!(a.class_for_routing(), Some(class));
        }
    }

    #[test]
    fn routing_invalid_hint_stops_precedence_and_keeps_b0() {
        let i = insp(AgentStage::Planning, false, true);
        let good = serde_json::json!({"task_class": "review"});
        let bad = serde_json::json!({"task_class": 42});
        for (header, metadata, source) in [
            (Some("not-a-class"), &good, ClassSource::Header),
            (None, &bad, ClassSource::Metadata),
        ] {
            let a = classify_routing_task(header, Some(metadata), Some("Run tests"), &i);
            assert_eq!((a.class, a.source), (TaskClass::General, source));
            assert_eq!(a.confidence, TaskConfidence::Low);
            assert_eq!(a.class_for_routing(), None);
            assert!(a.required.vision);
        }
    }

    #[test]
    fn routing_ambiguous_or_tool_continuation_keeps_b0() {
        let active = insp(AgentStage::Planning, true, false);
        let recovery = insp(AgentStage::ErrorRecovery, true, false);
        for (task, i) in [
            (Some("Run tests and design the architecture"), &active),
            (Some("Please help"), &active),
            (None, &recovery),
        ] {
            let a = classify_routing_task(None, None, task, i);
            assert_eq!(
                (a.class, a.source),
                (TaskClass::General, ClassSource::Fallback)
            );
            assert_eq!(
                (a.complexity, a.risk),
                (TaskComplexity::Unknown, TaskRisk::Unknown)
            );
            assert_eq!(a.confidence, TaskConfidence::Low);
            assert_eq!(a.class_for_routing(), None);
            assert!(a.required.tools);
        }
    }

    #[test]
    fn routing_same_tools_different_user_task_and_capabilities() {
        let i = insp(AgentStage::Planning, true, false);
        let lookup = classify_routing_task(None, None, Some("Find the symbol Widget"), &i);
        let design = classify_routing_task(None, None, Some("Design the architecture"), &i);
        assert_eq!(lookup.class_for_routing(), Some(TaskClass::Io));
        assert_eq!(design.class_for_routing(), Some(TaskClass::Design));
        assert_eq!(
            (lookup.complexity, lookup.risk),
            (TaskComplexity::Low, TaskRisk::Low)
        );
        assert_eq!(
            (design.complexity, design.risk),
            (TaskComplexity::High, TaskRisk::Elevated)
        );
        assert_eq!(
            design.required,
            RequiredCapabilities {
                reasoning: true,
                tools: true,
                vision: false,
            },
        );
    }

    #[test]
    fn routing_images_keep_vision_even_with_explicit_nonvision_class() {
        let i = insp(AgentStage::Planning, false, true);
        let image_only = classify_routing_task(None, None, Some(""), &i);
        assert_eq!(image_only.class_for_routing(), Some(TaskClass::Vision));
        let unknown = classify_routing_task(None, None, Some("Please help"), &i);
        assert_eq!(unknown.class_for_routing(), None);
        assert!(unknown.required.vision);
        let hinted = classify_routing_task(Some("review"), None, Some(""), &i);
        assert_eq!(hinted.class_for_routing(), Some(TaskClass::Review));
        assert!(hinted.required.vision);
    }

    #[test]
    fn json_seed_loads_and_version_is_checked() {
        let file = parse_task_demands(include_str!(
            "../../../docs/research/intelligence/tasks.json"
        ))
        .unwrap();
        assert_eq!(file.version, 1);
        assert!(parse_task_demands(r#"{"version":2,"tasks":{}}"#).is_err());
    }
    #[test]
    fn picks_nearest_known_sufficient_candidate() {
        let d = TaskDemand {
            primary_dimension: Some("coding".into()),
            scores: BTreeMap::from([("coding".into(), 45.0)]),
            reasoning: true,
            tools: true,
            vision: false,
        };
        let cs = [
            ScoredCandidate {
                id: "under",
                scores: BTreeMap::from([("coding".into(), Some(40.0))]),
                reasoning: true,
                tools: true,
                vision: false,
            },
            ScoredCandidate {
                id: "unknown",
                scores: BTreeMap::from([("coding".into(), None)]),
                reasoning: true,
                tools: true,
                vision: false,
            },
            ScoredCandidate {
                id: "high",
                scores: BTreeMap::from([("coding".into(), Some(70.0))]),
                reasoning: true,
                tools: true,
                vision: false,
            },
            ScoredCandidate {
                id: "near",
                scores: BTreeMap::from([("coding".into(), Some(46.0))]),
                reasoning: true,
                tools: true,
                vision: false,
            },
        ];
        assert_eq!(nearest_sufficient(&d, &cs).unwrap().id, "near");
    }
    #[test]
    fn hard_requirement_never_degrades_below_threshold() {
        let d = TaskDemand {
            primary_dimension: Some("general".into()),
            scores: BTreeMap::from([("general".into(), 55.0)]),
            reasoning: true,
            tools: false,
            vision: false,
        };
        let cs = [ScoredCandidate {
            id: "weak",
            scores: BTreeMap::from([("general".into(), Some(54.0))]),
            reasoning: true,
            tools: true,
            vision: false,
        }];
        assert!(nearest_sufficient(&d, &cs).is_none());
    }
}
