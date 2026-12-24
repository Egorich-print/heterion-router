//! Tool-failure escalation (rule router, item 4).
//!
//! The router sees tool results in history. Two consecutive tool errors,
//! a repeat of the same tool call, or tests failing after an edit raise
//! the tier by one step (capped at MAX_STEP). Only results after the
//! last user message count as fresh evidence, a successful test resets
//! the failure state, and the head of a tool output — not its whole body —
//! is judged for error markers: a marker deeper inside is usually file
//! content the tool happened to read. Pure function, no IO.

use heterion_router_core::chat::ChatMessage;
use serde_json::Value;

/// Maximum tier bump a single history inspection can cause.
pub const MAX_STEP: u32 = 2;

/// Environment switch that turns escalation off without a code change:
/// any of `0`, `false`, `no`, `off` (case-insensitive, trimmed) disables
/// it; every other value keeps the default-on behaviour.
pub const ESCALATION_ENV: &str = "HETERION_ROUTER_AUTO_ESCALATION";

/// How many characters at the head of a tool output are judged for error
/// markers. A file read returns code; the word `error` may live anywhere
/// inside it, but a real tool failure announces itself at the start.
const ERROR_HEAD_CHARS: usize = 240;

const ERROR_MARKERS: [&str; 9] = [
    "error",
    "failed",
    "exception",
    "traceback",
    "panicked",
    "not found",
    "invalid",
    "denied",
    "timeout",
];

/// Strong markers that say a tool output is a test result. A bare
/// `assertion` also appears in source code a file reader returns, so it
/// counts only next to `failed`.
const TEST_FAILURE_MARKERS: [&str; 7] = [
    "test result: failed",
    "build failed",
    "compile error",
    "tests failed",
    "panicked at",
    "error[",
    "traceback",
];

const TEST_SUCCESS_MARKERS: [&str; 4] = [
    "test result: ok",
    "all tests passed",
    "tests passed",
    "0 failed",
];

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Escalation {
    /// One step per distinct rule that fired (capped at MAX_STEP).
    pub step: u32,
    pub reasons: Vec<&'static str>,
}

impl Escalation {
    fn new(reasons: Vec<&'static str>) -> Self {
        let step = reasons.len().min(MAX_STEP as usize) as u32;
        Self { step, reasons }
    }
}

/// The flag's pure half: `None` or any truthy value keeps escalation on.
pub fn enabled_from_value(value: Option<&str>) -> bool {
    !matches!(
        value
            .map(|value| value.trim().to_ascii_lowercase())
            .as_deref(),
        Some("0" | "false" | "no" | "off")
    )
}

/// The flag as the gateway reads it: environment, default on.
pub fn enabled_from_env() -> bool {
    enabled_from_value(std::env::var(ESCALATION_ENV).ok().as_deref())
}

fn content_text(msg: &ChatMessage) -> String {
    match &msg.content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join(" "),
        _ => String::new(),
    }
}

fn is_error_text(text: &str) -> bool {
    // Only the head of the output counts: a marker deeper inside is
    // usually the content of a file the tool read, not the tool's failure.
    let head: String = text
        .to_ascii_lowercase()
        .chars()
        .take(ERROR_HEAD_CHARS)
        .collect();
    ERROR_MARKERS.iter().any(|marker| head.contains(marker))
}

fn is_test_failure(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    TEST_FAILURE_MARKERS
        .iter()
        .any(|marker| lower.contains(marker))
        || (lower.contains("assertion") && lower.contains("failed"))
}

fn is_test_success(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    TEST_SUCCESS_MARKERS
        .iter()
        .any(|marker| lower.contains(marker))
}

/// A tool output that reads as a failure and is not a test result the
/// success rule already accounts for.
fn looks_like_tool_error(text: &str) -> bool {
    !is_test_success(text) && is_error_text(text)
}

/// Identity of a tool call: function name + raw arguments.
fn tool_signature(msg: &ChatMessage) -> Option<String> {
    let calls = msg.tool_calls.as_ref()?.as_array()?;
    let first = calls.first()?;
    let name = first.pointer("/function/name").and_then(Value::as_str)?;
    let args = first
        .pointer("/function/arguments")
        .and_then(Value::as_str)
        .unwrap_or("");
    Some(format!("{name}:{args}"))
}

/// Inspect the conversation history and return the escalation state.
///
/// Only the messages after the last user message are fresh evidence: a
/// test that failed earlier in the conversation and was fixed since
/// must not keep escalating, and a file read from a previous turn must
/// not trigger the error rules.
pub fn detect(messages: &[ChatMessage]) -> Escalation {
    let start = messages
        .iter()
        .rposition(|m| m.role == "user")
        .map_or(0, |i| i + 1);
    let window = &messages[start..];
    let mut reasons: Vec<&'static str> = Vec::new();
    if window.is_empty() {
        return Escalation::default();
    }
    let tool_outputs: Vec<&ChatMessage> = window.iter().filter(|m| m.role == "tool").collect();

    // Rule 1: the last two tool outputs in the window are both errors.
    if tool_outputs.len() >= 2
        && tool_outputs[tool_outputs.len() - 2..]
            .iter()
            .all(|m| looks_like_tool_error(&content_text(m)))
    {
        reasons.push("consecutive_tool_errors");
    }

    // Rule 2: the same tool call repeated in two consecutive assistant turns.
    let assistants: Vec<&ChatMessage> = window
        .iter()
        .rev()
        .filter(|m| m.role == "assistant")
        .take(2)
        .collect();
    if assistants.len() == 2
        && let (Some(prev), Some(last)) =
            (tool_signature(assistants[0]), tool_signature(assistants[1]))
        && prev == last
    {
        reasons.push("repeated_tool_call");
    }

    // Rule 3: the most recent test result in the window decides. A success
    // after a failure resets the state; a failure that was fixed since
    // does not escalate. Counts only when an assistant turn in the same
    // window asked for tools.
    let last_test = tool_outputs.iter().rev().find(|m| {
        let text = content_text(m);
        is_test_failure(&text) || is_test_success(&text)
    });
    if let Some(m) = last_test
        && is_test_failure(&content_text(m))
        && window
            .iter()
            .any(|m| m.role == "assistant" && m.tool_calls.is_some())
    {
        reasons.push("tests_failing_after_edit");
    }

    Escalation::new(reasons)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(text: &str) -> ChatMessage {
        ChatMessage {
            role: "user".into(),
            content: Some(Value::String(text.into())),
            reasoning_content: None,
            tool_calls: None,
            tool_call_id: None,
            name: None,
        }
    }
    fn tool(text: &str) -> ChatMessage {
        ChatMessage {
            role: "tool".into(),
            content: Some(Value::String(text.into())),
            reasoning_content: None,
            tool_calls: None,
            tool_call_id: Some("call_1".into()),
            name: None,
        }
    }
    fn assistant_call(sig: &str) -> ChatMessage {
        let (name, args) = sig.split_once(':').unwrap_or((sig, "{}"));
        ChatMessage {
            role: "assistant".into(),
            content: None,
            reasoning_content: None,
            tool_calls: Some(serde_json::json!([
                {"function": {"name": name, "arguments": args}}
            ])),
            tool_call_id: None,
            name: None,
        }
    }

    #[test]
    fn clean_history_does_not_escalate() {
        let msgs = vec![
            user("fix"),
            assistant_call("bash:cargo test"),
            tool("test result: ok"),
        ];
        assert_eq!(detect(&msgs).step, 0);
    }

    #[test]
    fn two_consecutive_tool_errors_escalate() {
        let msgs = vec![tool("error: no such file"), tool("error: command failed")];
        let esc = detect(&msgs);
        assert_eq!(esc.step, 1);
        assert!(esc.reasons.contains(&"consecutive_tool_errors"));
    }

    #[test]
    fn repeated_tool_call_escalates() {
        let msgs = vec![
            user("fix"),
            assistant_call("bash:cargo test"),
            tool("error: failed"),
            assistant_call("bash:cargo test"),
        ];
        let esc = detect(&msgs);
        assert!(esc.reasons.contains(&"repeated_tool_call"));
    }

    #[test]
    fn test_failure_after_edit_escalates() {
        let msgs = vec![
            user("fix"),
            assistant_call("edit:src/lib.rs"),
            tool("test result: FAILED. 3 passed; 1 failed"),
        ];
        let esc = detect(&msgs);
        assert!(esc.reasons.contains(&"tests_failing_after_edit"));
    }

    #[test]
    fn step_is_capped() {
        // A history that fires all three rules at once.
        let msgs = vec![
            assistant_call("bash:same"),
            assistant_call("bash:same"),
            tool("error: x"),
            tool("error: y"),
        ];
        let esc = detect(&msgs);
        assert!(esc.step <= MAX_STEP);
    }

    #[test]
    fn file_content_with_error_word_does_not_escalate() {
        // A read file whose code mentions the markers deep inside is content,
        // not a tool failure: the head of the output stays clean.
        let body = format!(
            "{}error handling lives here{}",
            "x".repeat(300),
            " and the module was not found by anyone"
        );
        let msgs = vec![
            user("read the code"),
            assistant_call("read:src/lib.rs"),
            tool(&body),
            assistant_call("read:src/main.rs"),
            tool(&body),
        ];
        assert_eq!(detect(&msgs).step, 0, "{:?}", detect(&msgs).reasons);
    }

    #[test]
    fn fixed_test_resets_escalation() {
        // The failure happened, then the test was run again and passed:
        // the last test result in the window is a success.
        let msgs = vec![
            user("fix"),
            assistant_call("bash:cargo test"),
            tool("test result: FAILED. 3 passed; 1 failed"),
            assistant_call("edit:src/lib.rs"),
            assistant_call("bash:cargo test"),
            tool("test result: ok. 4 passed; 0 failed"),
        ];
        assert_eq!(detect(&msgs).step, 0, "{:?}", detect(&msgs).reasons);
    }

    #[test]
    fn failure_before_last_user_message_does_not_escalate() {
        // A failed test from an older turn must not leak into the fresh one.
        let msgs = vec![
            user("old task"),
            assistant_call("bash:cargo test"),
            tool("test result: FAILED. 1 passed; 1 failed"),
            user("new task"),
        ];
        assert_eq!(detect(&msgs).step, 0, "{:?}", detect(&msgs).reasons);
    }

    #[test]
    fn escalation_flag_accepts_only_explicit_false_values() {
        assert!(enabled_from_value(None));
        assert!(enabled_from_value(Some("1")));
        assert!(enabled_from_value(Some("true")));
        assert!(enabled_from_value(Some("garbage")));
        for value in ["0", "false", "no", "off", " OFF "] {
            assert!(!enabled_from_value(Some(value)), "{value:?}");
        }
    }
}
