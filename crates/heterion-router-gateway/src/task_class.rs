//! What an incoming request *asks the model to do*, for the Auto ladder.
//!
//! A request carries a class of action — reading, editing, running a test,
//! recovering from a failure — and the ladder needs it before it can decide
//! how much model the action deserves. The class is deliberately not a
//! difficulty score: "hard" is a property of the work, and the class names the
//! work. Requirements per class (score floors, tools, vision) belong to
//! `task_demand`, not to this module: nothing here decides a tier, a price or
//! a candidate.
//!
//! The allowlist is plan 2026-12 §3: `mechanical`, `io`, `edit`, `test`,
//! `debug`, `design`, `review`, `vision`, `general`. The last one is the
//! absence of a hint and keeps the old Auto behaviour.
//!
//! Three sources, in this order:
//!
//! 1. the explicit `x-heterion-task-class` header (the client knows what it
//!    is doing);
//! 2. the explicit `metadata.task_class` body field (same hint, for clients
//!    that cannot set a header);
//! 3. a deterministic heuristic over the tool calls in the history, the
//!    system prompt and the inspector's [`AgentStage`], which never claims
//!    more than its signals support.
//!
//! An explicit value is validated: trimmed, at most [`MAX_EXPLICIT_LEN`]
//! bytes, no control characters, and one of the allowlisted names. Anything
//! else is ignored — a typo in a hint must not fail the request, and it must
//! not be mistaken for the nearest class either.
//!
//! # Where the class travels
//!
//! The class is stamped into a private [`ChatCompletionRequest::extra`] field
//! ([`TASK_CLASS_FIELD`]), exactly like the sticky identity and the
//! attribution token, and [`strip`] removes it again before any upstream call.
//! This is what keeps the new selector from touching anything else: the field
//! is written by the entry point, read only by the Auto selector, and removed
//! in `routing::attempt`, so direct `provider/model` calls, explicit combos
//! and the Codex executor never see it — they do not call this module at all,
//! and a request they build never carries the field.
//!
//! [`AgentStage`]: crate::inspector::AgentStage

use heterion_router_core::ChatCompletionRequest;
use serde_json::Value;

use crate::inspector::{AgentStage, RequestInspection, inspect_request};

/// Header carrying the client's own class hint.
pub const TASK_CLASS_HEADER: &str = "x-heterion-task-class";

/// Private request field the class rides in between the entry point and the
/// Auto selector. The underscore prefix matches the other internal fields
/// (sticky session/tenant, attribution) that must be stripped upstream.
pub const TASK_CLASS_FIELD: &str = "_heterion_router_task_class";

/// Longest accepted explicit value, in bytes. The longest allowlisted name is
/// `mechanical`; the limit leaves room for a client mistake without letting an
/// unbounded string in.
pub const MAX_EXPLICIT_LEN: usize = 32;

/// Messages scanned for tool calls, mirroring the loop guard's lookback.
const HISTORY_MESSAGES: usize = 160;

/// A class of action from plan 2026-12 §3.
///
/// The variant order is not the severity order — see
/// [`TaskClass::demand_rank`], which is what the heuristic combines signals
/// with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TaskClass {
    /// Move, rename, copy, format, plain listing: the cheapest reliable model.
    Mechanical,
    /// Read, list, search, collect files.
    Io,
    /// A bounded edit of code or text.
    Edit,
    /// Run a test and make it pass.
    Test,
    /// Root cause, crash, regression.
    Debug,
    /// Architecture, multi-file design, evidence.
    Design,
    /// Audit, independent check, defect hunting.
    Review,
    /// Images and screenshots.
    Vision,
    /// No hint, or nothing recognised: the old Auto behaviour.
    General,
}

impl TaskClass {
    /// Every class, in allowlist form.
    pub const ALL: [TaskClass; 9] = [
        TaskClass::Mechanical,
        TaskClass::Io,
        TaskClass::Edit,
        TaskClass::Test,
        TaskClass::Debug,
        TaskClass::Design,
        TaskClass::Review,
        TaskClass::Vision,
        TaskClass::General,
    ];

    /// The header and wire name of the class.
    pub const fn as_str(self) -> &'static str {
        match self {
            TaskClass::Mechanical => "mechanical",
            TaskClass::Io => "io",
            TaskClass::Edit => "edit",
            TaskClass::Test => "test",
            TaskClass::Debug => "debug",
            TaskClass::Design => "design",
            TaskClass::Review => "review",
            TaskClass::Vision => "vision",
            TaskClass::General => "general",
        }
    }

    /// Validate an explicit value against the allowlist.
    ///
    /// `None` means "not a class": the caller ignores that source instead of
    /// failing the request. Case and surrounding whitespace are not
    /// significant; anything else is.
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || raw.len() > MAX_EXPLICIT_LEN {
            return None;
        }
        if trimmed.chars().any(char::is_control) {
            return None;
        }
        let lowered = trimmed.to_ascii_lowercase();
        Self::ALL
            .into_iter()
            .find(|class| class.as_str() == lowered)
    }

    /// How much the class asks of the model, used to combine two signals.
    ///
    /// The order is the plan's class list read from the cheapest action to the
    /// most demanding one; `general` sits at the bottom because it is the
    /// absence of a claim, not a claim of simplicity.
    const fn demand_rank(self) -> u8 {
        match self {
            TaskClass::General => 0,
            TaskClass::Mechanical => 1,
            TaskClass::Io => 2,
            TaskClass::Vision => 3,
            TaskClass::Edit => 4,
            TaskClass::Test => 5,
            TaskClass::Review => 6,
            TaskClass::Debug => 7,
            TaskClass::Design => 8,
        }
    }

    /// The more demanding of two signals; a tie keeps the left one.
    fn higher(self, other: Self) -> Self {
        if other.demand_rank() > self.demand_rank() {
            other
        } else {
            self
        }
    }
}

/// Where a [`Classification`] came from, for the plan/debug report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// The `x-heterion-task-class` header.
    Header,
    /// The `metadata.task_class` body field.
    Metadata,
    /// The heuristic over tools, system prompt and stage.
    Heuristic,
    /// Nothing recognised; the request is `general`.
    Default,
}

/// A class together with the evidence that produced it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Classification {
    /// The class the ladder should judge the request against.
    pub class: TaskClass,
    /// Which source decided it.
    pub source: Source,
}

/// Validate a header value as a class hint.
pub fn from_header_value(value: Option<&str>) -> Option<TaskClass> {
    value.and_then(TaskClass::parse)
}

/// Validate `metadata.task_class` as a class hint.
pub fn from_metadata(metadata: Option<&Value>) -> Option<TaskClass> {
    metadata
        .and_then(|metadata| metadata.get("task_class"))
        .and_then(Value::as_str)
        .and_then(TaskClass::parse)
}

/// The explicit hint, header first, then metadata.
///
/// The header wins because it is per request and written by the client that
/// knows the action; metadata is the same hint for clients that only speak
/// JSON. A rejected header does not poison the metadata: each source is
/// validated on its own.
pub fn explicit(
    request: &ChatCompletionRequest,
    header: Option<&str>,
) -> Option<(TaskClass, Source)> {
    if let Some(class) = from_header_value(header) {
        return Some((class, Source::Header));
    }
    from_metadata(request.metadata.as_ref()).map(|class| (class, Source::Metadata))
}

/// Classify without an explicit hint.
///
/// `has_images` carries the one fact a class alone would lose: a request with
/// an image cannot be served at all by a model that cannot see it, so the
/// class reports the capability before the effort. Among vision models the
/// existing ladder order (tier, priority, score) still decides who is
/// strongest, so a screenshot taken while debugging does not land on the
/// weakest vision candidate by construction.
pub fn heuristic(
    request: &ChatCompletionRequest,
    stage: AgentStage,
    has_images: bool,
) -> TaskClass {
    if has_images {
        return TaskClass::Vision;
    }
    stage_signal(stage)
        .higher(tool_signal(request))
        .higher(system_signal(request))
}

/// The full decision: an explicit hint, otherwise the heuristic.
///
/// Callers that already ran [`inspect_request`] pass that inspection in rather
/// than paying for a second pass over the request.
pub fn classify_with_inspection(
    request: &ChatCompletionRequest,
    header: Option<&str>,
    inspection: &RequestInspection,
) -> Classification {
    if let Some((class, source)) = explicit(request, header) {
        return Classification { class, source };
    }
    let class = heuristic(request, inspection.stage, inspection.has_images);
    let source = if class == TaskClass::General {
        Source::Default
    } else {
        Source::Heuristic
    };
    Classification { class, source }
}

/// The full decision, inspecting the request here.
pub fn classify(request: &ChatCompletionRequest, header: Option<&str>) -> Classification {
    classify_with_inspection(request, header, &inspect_request(request))
}

/// Stamp the class for the Auto selector to read.
pub fn stamp(request: &mut ChatCompletionRequest, class: TaskClass) {
    request.extra.insert(
        TASK_CLASS_FIELD.to_string(),
        Value::String(class.as_str().to_string()),
    );
}

/// Read a stamped class without consuming it.
///
/// A value that is not on the allowlist reads as "no class": the field is a
/// private channel, and a stale or foreign value must not be trusted.
pub fn peek(request: &ChatCompletionRequest) -> Option<TaskClass> {
    request
        .extra
        .get(TASK_CLASS_FIELD)
        .and_then(Value::as_str)
        .and_then(TaskClass::parse)
}

/// Remove the stamped class. Must run where the other internal fields are
/// removed (`routing::attempt`), before any upstream call: `extra` is
/// flattened into the serialized body, and strict providers reject unknown
/// fields.
pub fn strip(request: &mut ChatCompletionRequest) {
    request.extra.remove(TASK_CLASS_FIELD);
}

/// Classify and stamp in one call — the entry point's whole integration.
///
/// Stamping only writes the private field; messages, tools and metadata are
/// left untouched, which is what keeps the class invisible to every path that
/// does not read it.
pub fn classify_and_stamp(
    request: &mut ChatCompletionRequest,
    header: Option<&str>,
) -> Classification {
    let classification = classify(request, header);
    stamp(request, classification.class);
    classification
}

/// What the stage alone justifies.
///
/// `Planning` is the state of *every* first turn, including "hello", so it says
/// nothing and must not lift a class. `MechanicalToolLoop` proves a tool loop
/// without proving which tool, so it floors the class at `io`. Only
/// `ErrorRecovery` names work that the stage itself proves: recovering from a
/// failure is root-cause work.
fn stage_signal(stage: AgentStage) -> TaskClass {
    match stage {
        AgentStage::Planning => TaskClass::General,
        AgentStage::MechanicalToolLoop => TaskClass::Io,
        AgentStage::ErrorRecovery => TaskClass::Debug,
    }
}

/// What the tools in the request justify.
///
/// The calls in the history come first: they are what the agent actually did.
/// The declared toolset is the fallback and speaks only when every declared
/// tool lands in the same bucket — a mixed toolset describes what the client
/// is *able* to do, and nearly every coding agent declares read, write and run
/// at once, which would otherwise classify every request as an edit.
fn tool_signal(request: &ChatCompletionRequest) -> TaskClass {
    let mut class = TaskClass::General;
    for name in history_tool_names(request) {
        class = class.higher(classify_tool_name(name));
    }
    if class != TaskClass::General {
        return class;
    }
    declared_tool_signal(request)
}

/// The class a uniform declared toolset implies; `general` for a mixed one.
fn declared_tool_signal(request: &ChatCompletionRequest) -> TaskClass {
    let Some(Value::Array(tools)) = request.tools.as_ref() else {
        return TaskClass::General;
    };
    let mut decided: Option<TaskClass> = None;
    for tool in tools {
        let Some(name) = tool.pointer("/function/name").and_then(Value::as_str) else {
            return TaskClass::General;
        };
        let class = classify_tool_name(name);
        match decided {
            None => decided = Some(class),
            Some(previous) if previous == class => {}
            Some(_) => return TaskClass::General,
        }
    }
    match decided {
        Some(class) if class != TaskClass::General => class,
        _ => TaskClass::General,
    }
}

/// Tool names of the calls made in the scanned history, oldest first.
fn history_tool_names(request: &ChatCompletionRequest) -> Vec<&str> {
    let start = request.messages.len().saturating_sub(HISTORY_MESSAGES);
    let mut names = Vec::new();
    for message in &request.messages[start..] {
        if message.role != "assistant" {
            continue;
        }
        let Some(Value::Array(calls)) = message.tool_calls.as_ref() else {
            continue;
        };
        for call in calls {
            if let Some(name) = call.pointer("/function/name").and_then(Value::as_str) {
                names.push(name);
            }
        }
    }
    names
}

/// Buckets of tool-name words, most specific first; the first bucket that
/// matches a name decides it.
///
/// Words are matched as whole tokens after splitting camelCase, so
/// `run_tests`, `RunTests` and `runTests` are one name while `latest` is not
/// `test`. A name that matches nothing is `general`: an unrecognised tool is
/// not evidence of an easy action.
const TOOL_BUCKETS: [(TaskClass, &[&str]); 5] = [
    (
        TaskClass::Test,
        &[
            "test", "tests", "testing", "pytest", "unittest", "exec", "execute",
        ],
    ),
    (
        TaskClass::Edit,
        &[
            "edit", "edits", "write", "writes", "patch", "patches", "replace",
        ],
    ),
    (
        TaskClass::Mechanical,
        &[
            "move", "moves", "rename", "renames", "copy", "copies", "format", "fmt", "mkdir",
        ],
    ),
    (
        TaskClass::Vision,
        &[
            "screenshot",
            "screenshots",
            "browser",
            "browse",
            "image",
            "images",
            "capture",
            "camera",
        ],
    ),
    (
        TaskClass::Io,
        &[
            "read",
            "reads",
            "list",
            "lists",
            "ls",
            "glob",
            "grep",
            "search",
            "searches",
            "find",
            "stat",
            "cat",
            "head",
            "tail",
            "view",
            "fetch",
            "dir",
            "directory",
        ],
    ),
];

/// Bookkeeping tools that must not be read as an edit of the code.
const TOOL_IGNORED_WORDS: [&str; 1] = ["todo"];

/// Classify one tool name.
fn classify_tool_name(name: &str) -> TaskClass {
    let tokens = normalized_tokens(name);
    if tokens
        .iter()
        .any(|token| TOOL_IGNORED_WORDS.contains(&token.as_str()))
    {
        return TaskClass::General;
    }
    for (class, words) in TOOL_BUCKETS {
        if mentions(&tokens, words) {
            return class;
        }
    }
    TaskClass::General
}

/// Lowercased words of a tool name: `TodoWrite` and `todo_write` agree.
fn normalized_tokens(name: &str) -> Vec<String> {
    let mut spaced = String::with_capacity(name.len() + 8);
    let mut previous: Option<char> = None;
    for ch in name.chars() {
        if ch.is_ascii_uppercase()
            && previous.is_some_and(|p| p.is_ascii_lowercase() || p.is_ascii_digit())
        {
            spaced.push(' ');
        }
        spaced.push(ch.to_ascii_lowercase());
        previous = Some(ch);
    }
    spaced
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|token| !token.is_empty())
        .map(str::to_string)
        .collect()
}

fn mentions(tokens: &[String], words: &[&str]) -> bool {
    tokens.iter().any(|token| words.contains(&token.as_str()))
}

/// Phrases in the system prompt that name an assignment.
///
/// Only phrases, never bare words: an agent's standing system prompt
/// describes its tools ("run the test suite") without being a request to run
/// one, and a single word such as `debug` appears in half of them. The list is
/// a seed like the score floors in `task_demand` — to be calibrated in M1
/// against real traffic, not tuned by eye.
const SYSTEM_PHRASES: [(TaskClass, &str); 17] = [
    (TaskClass::Design, "system design"),
    (TaskClass::Design, "design document"),
    (TaskClass::Design, "design doc"),
    (TaskClass::Design, "software architecture"),
    (TaskClass::Debug, "root cause"),
    (TaskClass::Debug, "stack trace"),
    (TaskClass::Debug, "stacktrace"),
    (TaskClass::Debug, "segfault"),
    (TaskClass::Review, "code review"),
    (TaskClass::Review, "review the"),
    (TaskClass::Review, "audit the"),
    (TaskClass::Review, "find defects"),
    (TaskClass::Test, "run the tests"),
    (TaskClass::Test, "fix the failing test"),
    (TaskClass::Test, "failing test"),
    (TaskClass::Test, "make the test pass"),
    (TaskClass::Test, "unit tests"),
];

/// What the system prompt justifies.
///
/// Only `system` and `developer` turns count: the user's own words describe
/// the conversation, not the standing assignment, and scanning them would let
/// a pasted document set the class.
fn system_signal(request: &ChatCompletionRequest) -> TaskClass {
    let mut class = TaskClass::General;
    for message in &request.messages {
        if message.role != "system" && message.role != "developer" {
            continue;
        }
        let text = message.text().to_ascii_lowercase();
        for (hint, phrase) in SYSTEM_PHRASES {
            if text.contains(phrase) {
                class = class.higher(hint);
            }
        }
    }
    class
}

#[cfg(test)]
mod tests {
    use super::*;
    use heterion_router_core::ChatMessage;
    use serde_json::{Value, json};

    fn request() -> ChatCompletionRequest {
        ChatCompletionRequest {
            model: "auto".to_string(),
            ..Default::default()
        }
    }

    fn with_user(text: &str) -> ChatCompletionRequest {
        let mut request = request();
        request.messages.push(ChatMessage::plain("user", text));
        request
    }

    fn tool_call_turn(names: &[&str]) -> ChatMessage {
        let calls: Vec<Value> = names
            .iter()
            .map(|name| {
                json!({
                    "id": format!("call_{name}"),
                    "type": "function",
                    "function": {"name": name, "arguments": "{}"},
                })
            })
            .collect();
        ChatMessage {
            role: "assistant".to_string(),
            content: None,
            reasoning_content: None,
            tool_calls: Some(Value::Array(calls)),
            tool_call_id: None,
            name: None,
        }
    }

    fn with_calls(names: &[&str]) -> ChatCompletionRequest {
        let mut request = with_user("go");
        request.messages.push(tool_call_turn(names));
        request
    }

    fn declared(names: &[&str]) -> Value {
        Value::Array(
            names
                .iter()
                .map(|name| json!({"type": "function", "function": {"name": name}}))
                .collect(),
        )
    }

    fn planning() -> RequestInspection {
        RequestInspection {
            estimated_tokens: 0,
            has_tools: false,
            has_images: false,
            stage: AgentStage::Planning,
        }
    }

    fn at_stage(stage: AgentStage) -> RequestInspection {
        RequestInspection {
            stage,
            ..planning()
        }
    }

    fn seen(request: &ChatCompletionRequest) -> Classification {
        classify_with_inspection(request, None, &planning())
    }

    #[test]
    fn the_allowlist_holds_exactly_the_nine_planned_classes() {
        assert_eq!(TaskClass::ALL.len(), 9);
        let names: Vec<&str> = TaskClass::ALL.iter().map(|class| class.as_str()).collect();
        for expected in [
            "mechanical",
            "io",
            "edit",
            "test",
            "debug",
            "design",
            "review",
            "vision",
            "general",
        ] {
            assert!(
                names.contains(&expected),
                "missing class {expected} in {names:?}"
            );
        }
    }

    #[test]
    fn every_class_round_trips_through_its_own_name() {
        for class in TaskClass::ALL {
            assert_eq!(TaskClass::parse(class.as_str()), Some(class));
        }
    }

    #[test]
    fn an_explicit_value_is_trimmed_and_case_insensitive() {
        assert_eq!(TaskClass::parse(" design "), Some(TaskClass::Design));
        assert_eq!(TaskClass::parse("DESIGN"), Some(TaskClass::Design));
        assert_eq!(TaskClass::parse("\tTest\n"), Some(TaskClass::Test));
    }

    #[test]
    fn an_unknown_empty_control_or_oversized_value_is_rejected() {
        assert_eq!(TaskClass::parse("bogus"), None);
        assert_eq!(TaskClass::parse(""), None);
        assert_eq!(TaskClass::parse("   "), None);
        assert_eq!(TaskClass::parse("de sign"), None);
        assert_eq!(TaskClass::parse("design\u{1}"), None);
        assert_eq!(TaskClass::parse(&"x".repeat(MAX_EXPLICIT_LEN + 1)), None);
        let padded = format!("{}io", " ".repeat(MAX_EXPLICIT_LEN));
        assert_eq!(TaskClass::parse(&padded), None);
    }

    #[test]
    fn the_header_outranks_the_metadata_hint() {
        let mut request = request();
        request.metadata = Some(json!({"task_class": "io"}));
        assert_eq!(
            explicit(&request, Some("debug")),
            Some((TaskClass::Debug, Source::Header))
        );
    }

    #[test]
    fn a_rejected_header_falls_through_to_the_metadata_hint() {
        let mut request = request();
        request.metadata = Some(json!({"task_class": "edit"}));
        assert_eq!(
            explicit(&request, Some("not-a-class")),
            Some((TaskClass::Edit, Source::Metadata))
        );
        assert_eq!(
            explicit(&request, None),
            Some((TaskClass::Edit, Source::Metadata))
        );
    }

    #[test]
    fn metadata_without_a_string_hint_is_not_a_class() {
        let mut request = request();
        request.metadata = Some(json!({"task_class": 7}));
        assert_eq!(from_metadata(request.metadata.as_ref()), None);
        request.metadata = Some(json!({"other": "design"}));
        assert_eq!(from_metadata(request.metadata.as_ref()), None);
        assert_eq!(from_header_value(Some("")), None);
    }

    #[test]
    fn an_empty_request_is_general_with_no_hint() {
        let request = request();
        assert_eq!(
            seen(&request),
            Classification {
                class: TaskClass::General,
                source: Source::Default,
            }
        );
    }

    #[test]
    fn an_explicit_class_survives_a_heuristic_disagreement() {
        let request = with_calls(&["run_tests"]);
        let got = classify_with_inspection(&request, Some("mechanical"), &planning());
        assert_eq!(
            got,
            Classification {
                class: TaskClass::Mechanical,
                source: Source::Header,
            }
        );
    }

    #[test]
    fn history_tool_calls_name_the_action() {
        assert_eq!(
            seen(&with_calls(&["read_file", "grep"])).class,
            TaskClass::Io
        );
        assert_eq!(seen(&with_calls(&["apply_patch"])).class, TaskClass::Edit);
        assert_eq!(seen(&with_calls(&["run_tests"])).class, TaskClass::Test);
        assert_eq!(
            seen(&with_calls(&["move_file"])).class,
            TaskClass::Mechanical
        );
        assert_eq!(seen(&with_calls(&["screenshot"])).class, TaskClass::Vision);
        assert_eq!(seen(&with_calls(&["frobnicate"])).class, TaskClass::General);
        assert_eq!(seen(&with_calls(&["read_file"])).source, Source::Heuristic);
    }

    #[test]
    fn camel_case_tool_names_are_split_into_words() {
        assert_eq!(seen(&with_calls(&["Write"])).class, TaskClass::Edit);
        assert_eq!(seen(&with_calls(&["MultiEdit"])).class, TaskClass::Edit);
        assert_eq!(seen(&with_calls(&["NotebookEdit"])).class, TaskClass::Edit);
        assert_eq!(seen(&with_calls(&["WebFetch"])).class, TaskClass::Io);
        assert_eq!(seen(&with_calls(&["Grep"])).class, TaskClass::Io);
        assert_eq!(seen(&with_calls(&["TodoWrite"])).class, TaskClass::General);
    }

    #[test]
    fn a_declared_toolset_speaks_only_when_it_describes_one_action() {
        let mut uniform = request();
        uniform.tools = Some(declared(&["read_file", "list_dir"]));
        assert_eq!(seen(&uniform).class, TaskClass::Io);

        let mut mixed = request();
        mixed.tools = Some(declared(&["read_file", "write_file"]));
        assert_eq!(seen(&mixed).class, TaskClass::General);

        let mut unknown = request();
        unknown.tools = Some(declared(&["read_file", "frobnicate"]));
        assert_eq!(seen(&unknown).class, TaskClass::General);
    }

    #[test]
    fn history_outranks_a_declared_toolset() {
        let mut request = with_calls(&["apply_patch"]);
        request.tools = Some(declared(&["read_file", "list_dir"]));
        assert_eq!(seen(&request).class, TaskClass::Edit);
    }

    #[test]
    fn an_image_makes_the_request_a_vision_one() {
        let request = with_calls(&["run_tests"]);
        let inspection = RequestInspection {
            has_images: true,
            ..planning()
        };
        let got = classify_with_inspection(&request, None, &inspection);
        assert_eq!(got.class, TaskClass::Vision);
    }

    #[test]
    fn the_stage_sets_a_floor_but_planning_sets_none() {
        let unknown = with_calls(&["frobnicate"]);
        let recovering =
            classify_with_inspection(&unknown, None, &at_stage(AgentStage::ErrorRecovery));
        assert_eq!(recovering.class, TaskClass::Debug);
        let looping =
            classify_with_inspection(&unknown, None, &at_stage(AgentStage::MechanicalToolLoop));
        assert_eq!(looping.class, TaskClass::Io);
        let fresh = classify_with_inspection(&unknown, None, &at_stage(AgentStage::Planning));
        assert_eq!(fresh.class, TaskClass::General);
    }

    #[test]
    fn a_harder_signal_wins_over_a_softer_one() {
        let mut review = with_calls(&["read_file"]);
        review.messages.insert(
            0,
            ChatMessage::plain("system", "You do a code review of the diff."),
        );
        assert_eq!(seen(&review).class, TaskClass::Review);

        let failing = with_calls(&["run_tests"]);
        let recovering =
            classify_with_inspection(&failing, None, &at_stage(AgentStage::ErrorRecovery));
        assert_eq!(recovering.class, TaskClass::Debug);
    }

    #[test]
    fn system_words_count_only_in_system_turns() {
        let mut developer = with_user("please do a code review of this");
        developer
            .messages
            .push(ChatMessage::plain("developer", "root cause it"));
        assert_eq!(seen(&developer).class, TaskClass::Debug);

        let plain_user = with_user("please do a code review of this");
        assert_eq!(seen(&plain_user).class, TaskClass::General);
    }

    #[test]
    fn the_class_is_stamped_in_a_private_field_and_stripped_again() {
        let mut request = with_user("hello");
        request
            .extra
            .insert("conversation_id".to_string(), json!("c1"));
        stamp(&mut request, TaskClass::Test);
        assert_eq!(request.extra.get(TASK_CLASS_FIELD), Some(&json!("test")));
        assert_eq!(peek(&request), Some(TaskClass::Test));
        strip(&mut request);
        assert_eq!(peek(&request), None);
        assert_eq!(request.extra.get("conversation_id"), Some(&json!("c1")));
        assert_eq!(request.extra.len(), 1);
    }

    #[test]
    fn a_foreign_value_in_the_private_field_is_not_a_class() {
        let mut request = with_user("hello");
        request
            .extra
            .insert(TASK_CLASS_FIELD.to_string(), json!("brand-new-class"));
        assert_eq!(peek(&request), None);
        request
            .extra
            .insert(TASK_CLASS_FIELD.to_string(), json!(42));
        assert_eq!(peek(&request), None);
    }

    #[test]
    fn classify_and_stamp_reports_the_source_and_leaves_the_body_alone() {
        let mut request = with_calls(&["read_file"]);
        let tools_before = request.tools.clone();
        let turns_before = request.messages.len();
        let got = classify_and_stamp(&mut request, Some("REVIEW"));
        assert_eq!(
            got,
            Classification {
                class: TaskClass::Review,
                source: Source::Header,
            }
        );
        assert_eq!(peek(&request), Some(TaskClass::Review));
        assert_eq!(request.tools, tools_before);
        assert_eq!(request.messages.len(), turns_before);
    }

    #[test]
    fn the_same_request_is_classified_the_same_way_every_time() {
        let request = with_calls(&["read_file", "apply_patch", "run_tests"]);
        let first = seen(&request);
        for _ in 0..8 {
            assert_eq!(seen(&request), first);
        }
        assert_eq!(first.class, TaskClass::Test);
    }
}
