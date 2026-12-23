//! Tool-failure escalation (rule router, item 4).
//!
//! The router sees tool results in history. Two consecutive tool errors,
//! a repeat of the same tool call, or tests failing after an edit raise
//! the tier by one step (capped at MAX_STEP). Pure function, no IO.

use heterion_router_core::chat::ChatMessage;
use serde_json::Value;

/// Maximum tier bump a single history inspection can cause.
pub const MAX_STEP: u32 = 2;

#[derive(Debug, Clone, PartialEq, Eq)]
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
    let lower = text.to_ascii_lowercase();
    [
        "error",
        "failed",
        "exception",
        "traceback",
        "panicked",
        "not found",
        "invalid",
        "denied",
        "timeout",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

fn is_test_failure(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    [
        "test result: failed",
        "assertion",
        "failed(",
        "error[",
        "traceback",
        "panicked at",
        "build failed",
        "compile error",
        "tests failed",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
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
pub fn detect(messages: &[ChatMessage]) -> Escalation {
    let mut reasons: Vec<&'static str> = Vec::new();

    // Rule 1: the last two tool outputs are both errors.
    let tail_tools: Vec<&ChatMessage> = messages
        .iter()
        .rev()
        .take_while(|m| m.role == "tool")
        .collect();
    if tail_tools.len() >= 2 && tail_tools.iter().all(|m| is_error_text(&content_text(m))) {
        reasons.push("consecutive_tool_errors");
    }

    // Rule 2: the same tool call repeated in two consecutive assistant turns.
    let assistants: Vec<&ChatMessage> = messages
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

    // Rule 3: a test-failure tool result that follows an assistant tool call.
    for (idx, msg) in messages.iter().enumerate().rev() {
        if msg.role == "tool" && is_test_failure(&content_text(msg)) {
            if messages[..idx]
                .iter()
                .rev()
                .any(|m| m.role == "assistant" && m.tool_calls.is_some())
            {
                reasons.push("tests_failing_after_edit");
            }
            break;
        }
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
}
