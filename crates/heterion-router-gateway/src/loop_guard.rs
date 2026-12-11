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
    let mut pending: HashMap<String, (String, String)> = HashMap::new();
    let mut counts: HashMap<(String, String), usize> = HashMap::new();
    let mut names: HashMap<String, String> = HashMap::new();

    for message in &request.messages[start..] {
        if message.role == "assistant" {
            let Some(Value::Array(calls)) = message.tool_calls.as_ref() else {
                continue;
            };
            for call in calls {
                let id = call.get("id").and_then(Value::as_str).unwrap_or_default();
                let name = call
                    .pointer("/function/name")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if id.is_empty() || name.is_empty() {
                    continue;
                }
                // Arguments are a JSON string in the OpenAI dialect; an object
                // is accepted as well, so the signature covers both shapes.
                let arguments = call
                    .pointer("/function/arguments")
                    .map(|value| match value {
                        Value::String(text) => text.clone(),
                        other => other.to_string(),
                    })
                    .unwrap_or_default();
                let signature = format!("{name}\x1f{arguments}");
                names.insert(signature.clone(), name.to_string());
                pending.insert(id.to_string(), (name.to_string(), signature));
            }
        } else if message.role == "tool" {
            let id = message.tool_call_id.as_deref().unwrap_or_default();
            let Some((_name, signature)) = pending.remove(id) else {
                continue;
            };
            let result = message.text();
            let result_hash = hex::encode(&Sha256::digest(result.as_bytes())[..8]);
            *counts.entry((signature, result_hash)).or_insert(0) += 1;
        }
    }

    let ((signature, result_hash), repeats) = counts.into_iter().max_by_key(|(_, count)| *count)?;
    if repeats < LOOP_REPEAT_LIMIT {
        return None;
    }
    let tool = names
        .get(&signature)
        .cloned()
        .unwrap_or_else(|| "tool".to_string());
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
