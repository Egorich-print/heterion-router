//! Tool-failure escalation (rule router, item 4).
//!
//! The router sees tool results in history. Two consecutive tool errors,
//! a repeat of the same tool call, or tests failing after an edit raise
//! the tier by one step (capped at MAX_STEP). Only results after the
//! last user message count as fresh evidence, a successful test resets
//! the failure state. Tool failures require structured evidence; test results
//! must belong to a test command. Pure function, no IO.

use heterion_router_core::chat::ChatMessage;
use serde_json::Value;

/// Maximum tier bump a single history inspection can cause.
pub const MAX_STEP: u32 = 2;

/// Environment switch that turns escalation off without a code change:
/// any of `0`, `false`, `no`, `off` (case-insensitive, trimmed) disables
/// it; every other value keeps the default-on behaviour.
pub const ESCALATION_ENV: &str = "HETERION_ROUTER_AUTO_ESCALATION";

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

fn structured_result(msg: &ChatMessage) -> Option<Value> {
    match msg.content.as_ref()? {
        Value::Object(_) => msg.content.clone(),
        Value::String(s) => serde_json::from_str::<Value>(s)
            .ok()
            .filter(Value::is_object),
        _ => None,
    }
}

fn tool_error(result: &Value) -> bool {
    result
        .get("exit_code")
        .and_then(Value::as_i64)
        .is_some_and(|code| code != 0)
        || result.get("is_error").and_then(Value::as_bool) == Some(true)
        || result
            .get("status")
            .and_then(Value::as_str)
            .is_some_and(|status| {
                matches!(
                    status.to_ascii_lowercase().as_str(),
                    "error" | "failed" | "failure"
                )
            })
}

fn test_result(msg: &ChatMessage) -> Option<bool> {
    let structured = structured_result(msg);
    if let Some(code) = structured
        .as_ref()
        .and_then(|v| v.get("exit_code"))
        .and_then(Value::as_i64)
    {
        return Some(code != 0);
    }
    let text = if let Some(v) = structured.as_ref() {
        v.get("stdout")
            .or_else(|| v.get("output"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned()
    } else {
        msg.text()
    };
    let lower = text.to_ascii_lowercase();
    let words: Vec<_> = lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|s| !s.is_empty())
        .collect();
    let counts: Vec<_> = words
        .windows(2)
        .filter_map(|pair| {
            (pair[1] == "failed")
                .then(|| pair[0].parse::<u64>().ok())
                .flatten()
        })
        .collect();
    if !counts.is_empty() {
        return Some(counts.iter().any(|&count| count != 0));
    }
    // Compilers and cargo test abort before printing a "N failed" summary line.
    // Only called on output of a matched test command, so file text is excluded.
    (lower.contains("could not compile") || lower.contains("error: test failed")).then_some(true)
}

fn is_exec_tool_name(name: &str) -> bool {
    matches!(
        name.trim().to_ascii_lowercase().as_str(),
        "bash" | "shell" | "exec" | "terminal" | "run_command"
    )
}

fn call_arguments(call: &Value) -> Value {
    match call.pointer("/function/arguments") {
        Some(Value::String(raw)) => {
            serde_json::from_str::<Value>(raw).unwrap_or_else(|_| Value::String(raw.clone()))
        }
        Some(Value::Object(_)) => call.pointer("/function/arguments").unwrap().clone(),
        _ => Value::Null,
    }
}

fn command_words(call: &Value) -> Vec<String> {
    let args = call_arguments(call);
    let command_text = match args.get("command") {
        Some(Value::String(cmd)) => cmd.clone(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(" "),
        _ => args.as_str().unwrap_or_default().to_owned(),
    };
    command_text
        .split_whitespace()
        .map(|word| {
            word.trim_matches(|c| c == '"' || c == '\'' || c == '`')
                .to_owned()
        })
        .filter(|word| !word.is_empty())
        .collect()
}

fn is_test_call(call: &Value) -> bool {
    let Some(name) = call.pointer("/function/name").and_then(Value::as_str) else {
        return false;
    };
    is_exec_tool_name(name) && {
        let words = command_words(call);
        words.iter().enumerate().any(|(i, word)| {
            let rest: Vec<&str> = words[i + 1..].iter().map(String::as_str).collect();
            match word.as_str() {
                "cargo" | "netac-cargo" => {
                    let rest = if rest.first().is_some_and(|s| s.starts_with('+')) {
                        &rest[1..]
                    } else {
                        &rest[..]
                    };
                    rest.first() == Some(&"test") || rest.starts_with(&["nextest", "run"])
                }
                "npm" | "pnpm" | "yarn" => {
                    rest.first() == Some(&"test")
                        || (rest.len() >= 3 && rest[0] == "--prefix" && rest[2] == "test")
                }
                "pytest" | "nextest" => true,
                _ => false,
            }
        })
    }
}

fn result_is_from_exec_tool(window: &[ChatMessage], index: usize) -> bool {
    let id = window[index].tool_call_id.as_deref();
    for msg in window[..index]
        .iter()
        .rev()
        .filter(|m| m.role == "assistant")
    {
        let Some(calls) = msg.tool_calls.as_ref().and_then(Value::as_array) else {
            continue;
        };
        if let Some(id) = id {
            if let Some(call) = calls
                .iter()
                .find(|call| call.get("id").and_then(Value::as_str) == Some(id))
            {
                return call
                    .pointer("/function/name")
                    .and_then(Value::as_str)
                    .is_some_and(is_exec_tool_name);
            }
        } else {
            return calls.len() == 1
                && calls[0].get("id").is_none()
                && call_name_is_exec(&calls[0]);
        }
    }
    false
}

fn call_name_is_exec(call: &Value) -> bool {
    call.pointer("/function/name")
        .and_then(Value::as_str)
        .is_some_and(is_exec_tool_name)
}

fn result_is_from_test(window: &[ChatMessage], index: usize) -> bool {
    let id = window[index].tool_call_id.as_deref();
    for msg in window[..index]
        .iter()
        .rev()
        .filter(|m| m.role == "assistant")
    {
        let Some(calls) = msg.tool_calls.as_ref().and_then(Value::as_array) else {
            continue;
        };
        if let Some(id) = id {
            if let Some(call) = calls
                .iter()
                .find(|call| call.get("id").and_then(Value::as_str) == Some(id))
            {
                return is_test_call(call);
            }
        } else {
            // Without a result ID only the nearest, single ID-less call is safe.
            return calls.len() == 1 && calls[0].get("id").is_none() && is_test_call(&calls[0]);
        }
    }
    false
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

    // Rule 1: object content is a structured status. A JSON string is accepted
    // as a status envelope ONLY when the matching tool call is an execution
    // tool (bash/shell/...); for read/edit tools a JSON string can be file text
    // (`{"status":"failed"}` inside a source file) and must not count.
    // Transport-level flags (e.g. Anthropic is_error dropped by client adapters)
    // remain a client-schema limitation; this rule never guesses from file text.
    let tool_indices: Vec<usize> = window
        .iter()
        .enumerate()
        .filter(|(_, m)| m.role == "tool")
        .map(|(i, _)| i)
        .collect();
    if tool_indices.len() >= 2
        && tool_indices[tool_indices.len() - 2..].iter().all(|&i| {
            let m = &window[i];
            match m.content.as_ref() {
                Some(v) if v.is_object() => tool_error(v),
                Some(Value::String(_)) => {
                    structured_result(m).is_some_and(|v| tool_error(&v))
                        && result_is_from_exec_tool(window, i)
                }
                _ => false,
            }
        })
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
    // A completed successful retry is not evidence of a stuck test loop.
    let last_retry_succeeded = window
        .iter()
        .rposition(|m| m.role == "assistant")
        .is_some_and(|i| {
            let Some(calls) = window[i].tool_calls.as_ref().and_then(Value::as_array) else {
                return false;
            };
            let [call] = calls.as_slice() else {
                return false;
            };
            if !is_test_call(call) {
                return false;
            }
            let call_id = call.get("id").and_then(Value::as_str);
            window[i + 1..]
                .iter()
                .rev()
                .find(|m| m.role == "tool" && m.tool_call_id.as_deref() == call_id)
                .is_some_and(|m| test_result(m) == Some(false))
        });
    if !last_retry_succeeded
        && assistants.len() == 2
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
    // A test result must be tied to the command that produced it.
    let last_test = window
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, m)| m.role == "tool")
        .find_map(|(i, m)| {
            result_is_from_test(window, i)
                .then(|| test_result(m))
                .flatten()
        });
    if last_test == Some(true) {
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
            tool_call_id: None,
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
    fn regression_mismatched_id_never_uses_legacy_fallback() {
        let mut output = tool("10 failed");
        output.tool_call_id = Some("unmatched".into());
        let history = [user("fix"), assistant_call("bash:cargo test"), output];
        assert!(
            !detect(&history)
                .reasons
                .contains(&"tests_failing_after_edit")
        );
    }

    #[test]
    fn regression_no_id_stops_at_ambiguous_nearest_call() {
        let mut ambiguous = assistant_call("bash:cargo test");
        ambiguous.tool_calls = Some(serde_json::json!([
            {"function":{"name":"read", "arguments":"src/lib.rs"}},
            {"function":{"name":"bash", "arguments":"cargo test"}}
        ]));
        let mut output = tool("10 failed");
        output.tool_call_id = None;
        let history = [
            user("fix"),
            assistant_call("bash:cargo test"),
            ambiguous,
            output,
        ];
        assert!(
            !detect(&history)
                .reasons
                .contains(&"tests_failing_after_edit")
        );
    }

    #[test]
    fn regression_project_test_command_variants_use_exit_code() {
        for command in [
            "cargo +1.100.1 test --workspace",
            "netac-cargo test --workspace",
            "cargo nextest run",
            "npm --prefix desktop/ui test",
        ] {
            let mut output = tool("");
            output.tool_call_id = None;
            output.content = Some(serde_json::json!({"exit_code": 1, "stdout": "0 failed"}));
            let history = [
                user("fix"),
                assistant_call(&format!("bash:{command}")),
                output,
            ];
            assert!(
                detect(&history)
                    .reasons
                    .contains(&"tests_failing_after_edit"),
                "{command}"
            );
        }
    }

    #[test]
    fn regression_json_file_content_is_not_a_structured_tool_error() {
        let history = [
            user("read files"),
            assistant_call("read:first.json"),
            tool(r#"{"status":"failed"}"#),
            assistant_call("read:second.json"),
            tool(r#"{"status":"failed"}"#),
        ];
        assert!(
            !detect(&history)
                .reasons
                .contains(&"consecutive_tool_errors")
        );

        let mut failure = tool("");
        failure.content = Some(serde_json::json!({"status":"failed"}));
        let history = [
            user("read files"),
            assistant_call("read:first.json"),
            failure.clone(),
            assistant_call("read:second.json"),
            failure,
        ];
        assert!(
            detect(&history)
                .reasons
                .contains(&"consecutive_tool_errors")
        );
    }

    #[test]
    fn regression_structured_errors_only() {
        let msgs = vec![tool("error: a source line"), tool("failed: another line")];
        assert_eq!(detect(&msgs).step, 0);
        let mut a = tool("");
        a.content = Some(serde_json::json!({"status":"failed"}));
        let mut b = tool("");
        b.content = Some(serde_json::json!({"exit_code":1}));
        assert!(detect(&[a, b]).reasons.contains(&"consecutive_tool_errors"));
    }

    #[test]
    fn regression_test_results_require_test_call_and_numeric_count() {
        let msgs = vec![
            user("fix"),
            assistant_call("bash:cargo test"),
            tool("10 failed"),
        ];
        assert!(detect(&msgs).reasons.contains(&"tests_failing_after_edit"));
        let msgs = vec![
            user("read"),
            assistant_call("read:src/lib.rs"),
            tool("test result: FAILED. 10 failed"),
        ];
        assert_eq!(detect(&msgs).step, 0);
    }

    #[test]
    fn regression_repeated_test_success_resets_without_hiding_errors() {
        let mut failure = tool("");
        failure.content = Some(serde_json::json!({"exit_code": 1}));
        let mut success = tool("");
        success.content = Some(serde_json::json!({"exit_code": 0}));
        let mut history = vec![
            user("fix"),
            assistant_call("bash:cargo test"),
            failure.clone(),
            assistant_call("bash:cargo test"),
        ];
        assert!(detect(&history).reasons.contains(&"repeated_tool_call"));
        history.push(success);
        assert_eq!(detect(&history), Escalation::default());
        *history.last_mut().unwrap() = failure;
        let escalation = detect(&history);
        assert!(escalation.reasons.contains(&"consecutive_tool_errors"));
        assert!(escalation.reasons.contains(&"tests_failing_after_edit"));
        assert!(escalation.reasons.contains(&"repeated_tool_call"));
    }

    #[test]
    fn regression_successful_test_does_not_hide_later_tool_errors() {
        let mut failure = tool("");
        failure.content = Some(serde_json::json!({"exit_code": 1}));
        let mut success = tool("");
        success.tool_call_id = Some("test2".into());
        success.content = Some(serde_json::json!({"exit_code": 0}));
        let mut call = assistant_call("bash:cargo test");
        call.tool_calls.as_mut().unwrap()[0]["id"] = Value::String("test2".into());
        let mut other_error = failure.clone();
        other_error.tool_call_id = Some("other".into());
        let history = [
            user("fix"),
            assistant_call("bash:cargo test"),
            failure,
            call,
            success,
            other_error.clone(),
            other_error,
        ];
        let escalation = detect(&history);
        assert!(escalation.reasons.contains(&"consecutive_tool_errors"));
        assert!(!escalation.reasons.contains(&"repeated_tool_call"));
        assert!(!escalation.reasons.contains(&"tests_failing_after_edit"));
    }

    #[test]
    fn regression_unrelated_success_does_not_clear_repeated_test_call() {
        let mut output = tool("");
        output.tool_call_id = Some("other".into());
        output.content = Some(serde_json::json!({"exit_code": 0}));
        let history = [
            user("fix"),
            assistant_call("bash:cargo test"),
            tool("1 failed"),
            assistant_call("bash:cargo test"),
            output,
        ];
        assert!(detect(&history).reasons.contains(&"repeated_tool_call"));
    }

    #[test]
    fn regression_test_exit_code_precedes_output_and_success_resets() {
        let mut fail = tool("");
        fail.content = Some(serde_json::json!({"exit_code": 1, "stdout": "0 failed"}));
        let mut pass = tool("");
        pass.content = Some(serde_json::json!({"exit_code": 0, "stdout": "10 failed"}));
        let msgs = vec![user("fix"), assistant_call("bash:cargo test"), fail.clone()];
        assert!(detect(&msgs).reasons.contains(&"tests_failing_after_edit"));
        let msgs = vec![
            user("fix"),
            assistant_call("bash:cargo test"),
            fail,
            assistant_call("bash:cargo test"),
            pass,
        ];
        assert!(!detect(&msgs).reasons.contains(&"tests_failing_after_edit"));
    }

    #[test]
    fn regression_call_ids_and_numeric_success() {
        let mut calls = assistant_call("bash:cargo test");
        calls.tool_calls = Some(serde_json::json!([
            {"id":"test", "function":{"name":"bash", "arguments":"cargo test"}},
            {"id":"read", "function":{"name":"read", "arguments":"src/lib.rs"}}
        ]));
        let mut read = tool("10 failed");
        read.tool_call_id = Some("read".into());
        let mut failed = tool("10 failed");
        failed.tool_call_id = Some("test".into());
        let mut passed = tool("0 failed");
        passed.tool_call_id = Some("test".into());
        assert_eq!(detect(&[user("fix"), calls.clone(), read]).step, 0);
        assert!(
            detect(&[user("fix"), calls.clone(), failed.clone()])
                .reasons
                .contains(&"tests_failing_after_edit")
        );
        assert!(
            !detect(&[user("fix"), calls, failed, passed])
                .reasons
                .contains(&"tests_failing_after_edit")
        );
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
        let mut a = tool("");
        a.content = Some(serde_json::json!({"status": "error"}));
        let mut b = tool("");
        b.content = Some(serde_json::json!({"exit_code": 1}));
        let msgs = vec![a, b];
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
            assistant_call("bash:cargo test"),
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

    fn assistant_call_id(id: &str, name: &str, args: Value) -> ChatMessage {
        ChatMessage {
            role: "assistant".into(),
            content: None,
            reasoning_content: None,
            tool_calls: Some(serde_json::json!([
                {"id": id, "function": {"name": name, "arguments": args}}
            ])),
            tool_call_id: None,
            name: None,
        }
    }

    fn tool_for(id: &str, content: Value) -> ChatMessage {
        let mut m = tool("");
        m.tool_call_id = Some(id.into());
        m.content = Some(content);
        m
    }

    #[test]
    fn t03_test_call_handles_case_object_args_arrays_and_quotes() {
        let cases = [
            ("Bash", serde_json::json!({"command": "cargo test"})),
            ("bash", serde_json::json!({"command": ["cargo", "test"]})),
            (
                "BASH",
                Value::String(r#"{"command":"\"cargo\" +1.100.1 \"test\""}"#.into()),
            ),
            (
                "shell",
                serde_json::json!({"command": ["npm", "--prefix", "ui", "test"]}),
            ),
        ];
        for (name, args) in cases {
            let history = [
                user("fix"),
                assistant_call_id("c1", name, args.clone()),
                tool_for("c1", serde_json::json!({"exit_code": 1, "stdout": ""})),
            ];
            assert!(
                detect(&history)
                    .reasons
                    .contains(&"tests_failing_after_edit"),
                "{name} {args}"
            );
        }
        let ls = [
            user("fix"),
            assistant_call_id("c1", "Bash", serde_json::json!({"command": "ls -la"})),
            tool_for("c1", serde_json::json!({"exit_code": 1})),
        ];
        assert!(!detect(&ls).reasons.contains(&"tests_failing_after_edit"));
    }

    #[test]
    fn t05_compiler_failure_banner_counts_and_green_run_resets() {
        let fail = [
            user("fix"),
            assistant_call_id("c1", "Bash", serde_json::json!({"command": "cargo test"})),
            tool_for(
                "c1",
                Value::String("error: could not compile `foo` due to 1 previous error".into()),
            ),
        ];
        assert!(detect(&fail).reasons.contains(&"tests_failing_after_edit"));
        let banner2 = [
            user("fix"),
            assistant_call_id("c1", "Bash", serde_json::json!({"command": "pytest"})),
            tool_for(
                "c1",
                Value::String("error: test failed, to rerun pass".into()),
            ),
        ];
        assert!(
            detect(&banner2)
                .reasons
                .contains(&"tests_failing_after_edit")
        );
        let fixed = [
            fail[0].clone(),
            fail[1].clone(),
            fail[2].clone(),
            assistant_call_id("c2", "Bash", serde_json::json!({"command": "cargo test"})),
            tool_for(
                "c2",
                Value::String("test result: ok. 5 passed; 0 failed".into()),
            ),
        ];
        assert!(!detect(&fixed).reasons.contains(&"tests_failing_after_edit"));
    }

    #[test]
    fn t04_json_string_error_from_bash_escalates_but_from_read_does_not() {
        let bash_hist = [
            user("run"),
            assistant_call_id("a", "Bash", serde_json::json!({"command": "make"})),
            tool_for("a", Value::String(r#"{"exit_code":1}"#.into())),
            assistant_call_id("b", "Bash", serde_json::json!({"command": "make"})),
            tool_for("b", Value::String(r#"{"exit_code":1}"#.into())),
        ];
        assert!(
            detect(&bash_hist)
                .reasons
                .contains(&"consecutive_tool_errors")
        );
        let read_hist = [
            user("read"),
            assistant_call_id("a", "Read", serde_json::json!({"file_path": "a.json"})),
            tool_for("a", Value::String(r#"{"status":"failed"}"#.into())),
            assistant_call_id("b", "read_file", serde_json::json!({"path": "b.json"})),
            tool_for("b", Value::String(r#"{"status":"failed"}"#.into())),
        ];
        assert!(
            !detect(&read_hist)
                .reasons
                .contains(&"consecutive_tool_errors")
        );
    }
}
