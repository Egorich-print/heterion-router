//! The request-side tool-loop guard.
//!
//! A model can fall into a loop where every turn repeats the same tool call
//! and receives the same result. The response guard cannot see this: each
//! answer is a valid one-token tool call. The loop is visible in the request
//! history — the same (call, result) pair repeating — and it is stopped here,
//! before the ladder spends another context of tokens.

use heterion_router_core::ChatCompletionRequest;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;

/// How many identical (call, result) pairs make a loop.
pub const LOOP_REPEAT_LIMIT: usize = 5;

/// How far back the history is scanned, in messages.
const LOOKBACK_MESSAGES: usize = 160;

/// A detected loop, with no raw arguments or tool output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoopSignal {
    /// Tool name that kept repeating.
    pub tool: String,
    /// How many identical pairs were seen.
    pub repeats: usize,
    /// Short, non-reversible fingerprint of the call and its result.
    pub fingerprint: String,
}

/// Detect a repeated (call, result) pair in the request history.
pub fn detect(request: &ChatCompletionRequest) -> Option<LoopSignal> {
    let start = request.messages.len().saturating_sub(LOOKBACK_MESSAGES);
    let mut pending = HashMap::new();
    let mut tail = None;
    let mut repeats = 0;

    for message in &request.messages[start..] {
        if message.role == "assistant"
            && let Some(Value::Array(calls)) = message.tool_calls.as_ref()
            && !calls.is_empty()
        {
            pending.clear();
            for call in calls {
                let Some(id) = call["id"].as_str().filter(|id| !id.is_empty()) else {
                    continue;
                };
                let Some(name) = call["function"]["name"].as_str() else {
                    continue;
                };
                if matches!(
                    name,
                    "" | "skill" | "task_query" | "task_output" | "get_goal"
                ) {
                    continue;
                }
                let args = &call["function"]["arguments"];
                let arguments = args
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| args.to_string());
                pending.insert(id, (name, format!("{name}\x1f{arguments}")));
            }
            continue;
        }
        if message.role == "tool"
            && let Some((name, signature)) =
                pending.remove(message.tool_call_id.as_deref().unwrap_or_default())
        {
            let result_hash = hex::encode(&Sha256::digest(message.text().as_bytes())[..8]);
            let pair = (name, signature, result_hash);
            repeats = if tail.as_ref() == Some(&pair) {
                repeats + 1
            } else {
                1
            };
            tail = Some(pair);
        } else {
            // A new turn, poll or unmatched result breaks the run.
            if message.role != "tool" {
                pending.clear();
            }
            tail = None;
        }
    }
    if repeats < LOOP_REPEAT_LIMIT || request.messages.last()?.role != "tool" {
        return None;
    }
    let (name, signature, result_hash) = tail?;
    let tool = name.to_owned();
    let fingerprint =
        hex::encode(&Sha256::digest(format!("{signature}\x1f{result_hash}").as_bytes())[..8]);
    Some(LoopSignal {
        tool,
        repeats,
        fingerprint,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use heterion_router_core::ChatMessage;
    use serde_json::json;

    fn request_with(
        pairs: usize,
        arguments: &str,
        result_for: impl Fn(usize) -> String,
    ) -> ChatCompletionRequest {
        let mut messages = vec![ChatMessage::plain("user", "run the check")];
        for index in 0..pairs {
            let mut assistant = ChatMessage::assistant_text(String::new());
            assistant.content = None;
            assistant.tool_calls = Some(json!([{
                "id": format!("call_{index}"),
                "type": "function",
                "function": { "name": "run_code", "arguments": arguments }
            }]));
            messages.push(assistant);
            let mut tool = ChatMessage::plain("tool", result_for(index));
            tool.tool_call_id = Some(format!("call_{index}"));
            messages.push(tool);
        }
        ChatCompletionRequest {
            model: "heterion-router/auto".into(),
            messages,
            ..Default::default()
        }
    }

    #[test]
    fn five_identical_pairs_are_a_loop() {
        let request = request_with(5, "{\"code\":\"cargo test\"}", |_| "same".into());
        let signal = detect(&request).expect("the loop is detected");
        assert_eq!(signal.tool, "run_code");
        assert_eq!(signal.repeats, 5);
        assert_eq!(signal.fingerprint.len(), 16);
    }

    #[test]
    fn an_old_loop_does_not_lock_the_next_turn() {
        let mut request = request_with(5, "{}", |_| "same".into());
        request.messages.push(ChatMessage::plain("user", "stop"));
        assert!(detect(&request).is_none());
        request.messages.extend(
            request_with(1, "{}", |_| "same".into())
                .messages
                .into_iter()
                .skip(1),
        );
        assert!(detect(&request).is_none());
        let changed = request_with(6, "{}", |i| if i == 5 { "done" } else { "same" }.into());
        assert!(detect(&changed).is_none());
    }

    #[test]
    fn unchanged_polls_are_not_loops() {
        for name in ["skill", "task_output", "task_query", "get_goal"] {
            let mut request = request_with(6, "{}", |_| "running".into());
            for call in request
                .messages
                .iter_mut()
                .filter_map(|m| m.tool_calls.as_mut())
            {
                call[0]["function"]["name"] = json!(name);
            }
            assert!(detect(&request).is_none(), "{name}");
        }
    }

    #[test]
    fn four_identical_pairs_are_below_the_threshold() {
        let request = request_with(4, "{\"code\":\"cargo test\"}", |_| "same".into());
        assert!(detect(&request).is_none());
    }

    #[test]
    fn a_poll_whose_result_changes_is_not_a_loop() {
        let request = request_with(6, "{\"code\":\"status\"}", |index| format!("step {index}"));
        assert!(detect(&request).is_none());
    }

    #[test]
    fn a_different_call_is_not_the_same_pair() {
        let mut first = request_with(4, "{\"code\":\"one\"}", |_| "same".into());
        let second = request_with(1, "{\"code\":\"two\"}", |_| "same".into());
        first.messages.extend(second.messages.into_iter().skip(1));
        assert!(
            detect(&first).is_none(),
            "three one-call and two another are not five of one"
        );
    }
}
