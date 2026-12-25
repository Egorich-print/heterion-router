//! Detects request-side tool loops in the tail of one conversation.

use crate::cache::canonical_json;
use heterion_router_core::{ChatCompletionRequest, ChatMessage};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;

/// How many consecutive repetitions of a one- or two-turn pattern make a loop.
pub const LOOP_REPEAT_LIMIT: usize = 5;

/// How far back the history is scanned, in messages.
const LOOKBACK_MESSAGES: usize = 160;

type Turn<'a> = (&'a str, [u8; 32]);

/// A detected loop, with no raw arguments or tool output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoopSignal {
    /// First tool in the most recent turn of the loop.
    pub tool: String,
    /// How many complete repetitions of the pattern were seen.
    pub repeats: usize,
    /// Short, non-reversible fingerprint of the pattern.
    pub fingerprint: String,
}

/// Detect a repeated pattern of completed tool turns in the request history.
pub fn detect(request: &ChatCompletionRequest) -> Option<LoopSignal> {
    let start = request.messages.len().saturating_sub(LOOKBACK_MESSAGES);
    let mut history = &request.messages[start..];
    let mut turns = Vec::new();
    while history.last().is_some_and(|m| m.role == "tool") {
        let Some(index) = history.iter().rposition(|m| m.role != "tool") else {
            break;
        };
        let (before, group) = history.split_at(index);
        let Some(turn) = completed_turn(group) else {
            break;
        };
        turns.push(turn);
        history = before;
    }

    for period in [1, 2] {
        let Some(pattern) = turns.get(..period) else {
            continue;
        };
        if period == 2 && pattern[0] == pattern[1] {
            continue;
        }
        let repeats = turns
            .chunks_exact(period)
            .take_while(|cycle| *cycle == pattern)
            .count();
        if repeats >= LOOP_REPEAT_LIMIT {
            // A/B and B/A are the same cycle, regardless of where the tail ends.
            let mut hashes: Vec<_> = pattern.iter().map(|(_, hash)| hash).collect();
            hashes.sort_unstable();
            let mut digest = Sha256::new();
            for hash in hashes {
                digest.update(hash);
            }
            return Some(LoopSignal {
                tool: pattern[0].0.to_owned(),
                repeats,
                fingerprint: hex::encode(&digest.finalize()[..8]),
            });
        }
    }
    None
}

fn completed_turn(group: &[ChatMessage]) -> Option<Turn<'_>> {
    let (assistant, results) = group.split_first()?;
    let calls = assistant.tool_calls.as_ref()?.as_array()?;
    if assistant.role != "assistant" || calls.len() != results.len() {
        return None;
    }
    let mut by_id: HashMap<_, _> = results
        .iter()
        .map(|result| (result.tool_call_id.as_deref(), result))
        .collect();
    let mut digest = Sha256::new();
    let mut first_tool = None;
    for call in calls {
        let id = call["id"].as_str().filter(|id| !id.trim().is_empty())?;
        let name = call["function"]["name"].as_str()?;
        if name.trim().is_empty()
            || matches!(name, "skill" | "task_query" | "task_output" | "get_goal")
        {
            return None;
        }
        // Matching every call exactly once (and equal counts) rejects orphan,
        // duplicate or missing results, regardless of their arrival order.
        let result = by_id.remove(&Some(id))?.content.as_ref()?;
        let arguments = call["function"].get("arguments")?;
        let arguments = match arguments.as_str() {
            Some(raw) => serde_json::from_str(raw)
                .map(|value| canonical_json(&value))
                .unwrap_or_else(|_| raw.to_owned()),
            None => canonical_json(arguments),
        };
        let result = match result
            .as_str()
            .and_then(|raw| serde_json::from_str(raw).ok())
        {
            Some(value @ (Value::Object(_) | Value::Array(_))) => {
                Value::String(canonical_json(&value)).to_string()
            }
            _ => canonical_json(result),
        };
        first_tool.get_or_insert(name);
        for part in [name, &arguments, &result] {
            digest.update((part.len() as u64).to_le_bytes());
            digest.update(part.as_bytes());
        }
    }
    Some((first_tool?, digest.finalize().into()))
}

#[cfg(test)]
mod tests {
    use super::*;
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
    fn w0_parallel_batch_is_one_turn() {
        let mut req = request_with(5, "{}", |_| "same".into());
        assert_eq!(detect(&req).unwrap().repeats, 5);
        let calls: Vec<_> = req
            .messages
            .iter()
            .filter_map(|m| Some(m.tool_calls.as_ref()?[0].clone()))
            .collect();
        req.messages[1].tool_calls = Some(Value::Array(calls));
        let mut batch = req.messages.drain(..2).collect::<Vec<_>>();
        batch.extend(req.messages.into_iter().rev().filter(|m| m.role == "tool"));
        req.messages = batch;
        assert!(detect(&req).is_none());
    }

    #[test]
    fn w0_alternating_loop() {
        let req = request_with(10, "{}", |i| (i % 2).to_string());
        assert!(detect(&req).is_some());
    }

    #[test]
    fn alternating_tools_need_five_complete_cycles() {
        let mut req = request_with(11, "{}", |_| "same".into());
        for (i, turn) in req.messages[1..].chunks_mut(2).enumerate() {
            turn[0].tool_calls.as_mut().unwrap()[0]["function"]["name"] =
                json!(if i % 2 == 0 { "read" } else { "search" });
        }
        let shifted = detect(&req).unwrap();
        assert_eq!((shifted.tool.as_str(), shifted.repeats), ("read", 5));
        req.messages.truncate(21);
        let signal = detect(&req).unwrap();
        assert_eq!((signal.tool.as_str(), signal.repeats), ("search", 5));
        assert_eq!(signal.fingerprint, shifted.fingerprint);
        req.messages.truncate(19);
        assert!(detect(&req).is_none());
    }

    #[test]
    fn normalizes_json_without_changing_values_or_array_order() {
        let mut req = request_with(5, r#"{"b":0,"a":[{"z":2,"y":1},3]}"#, |_| {
            r#"{"ok":true,"meta":{"b":2,"a":1}}"#.into()
        });
        let baseline = detect(&req).unwrap();
        for pair in req.messages[1..].chunks_mut(2).step_by(2) {
            pair[0].tool_calls.as_mut().unwrap()[0]["function"]["arguments"] =
                json!(r#"{ "a": [ {"y": 1, "z": 2}, 3 ], "b": 0 }"#);
            pair[1].content = Some(json!(r#"{ "meta": {"a": 1, "b": 2}, "ok": true }"#));
        }
        assert_eq!(detect(&req), Some(baseline));
        let arguments =
            &mut req.messages[9].tool_calls.as_mut().unwrap()[0]["function"]["arguments"];
        *arguments = json!({"b":0,"a":[3,{"z":2,"y":1}]});
        assert!(detect(&req).is_none());
    }

    #[test]
    fn pagination_and_structured_progress_are_not_loops() {
        let mut pages = request_with(10, "{}", |_| "same".into());
        let mut progress = pages.clone();
        for (index, (page, step)) in pages.messages[1..]
            .chunks_mut(2)
            .zip(progress.messages[1..].chunks_mut(2))
            .enumerate()
        {
            page[0].tool_calls.as_mut().unwrap()[0]["function"]["arguments"] =
                json!({"cursor": index});
            step[1].content = Some(json!([{"type": "data", "value": index}]));
        }
        assert!(detect(&pages).is_none());
        assert!(detect(&progress).is_none());
    }

    #[test]
    fn distinct_dialogues_do_not_share_repeats() {
        let first = request_with(4, "{}", |_| "same".into());
        let second = request_with(4, "{}", |_| "same".into());
        assert!(detect(&first).is_none());
        assert!(detect(&second).is_none());
    }

    #[test]
    fn repeated_parallel_turns_match_by_id_and_require_all_results() {
        let mut req = request_with(5, "{}", |_| "same".into());
        let mut messages = vec![req.messages.remove(0)];
        for (i, pair) in req.messages.chunks(2).enumerate() {
            let mut assistant = pair[0].clone();
            let mut first = pair[1].clone();
            let mut second = ChatMessage::plain("tool", "second");
            second.tool_call_id = Some(format!("other_{i}"));
            assistant
                .tool_calls
                .as_mut()
                .unwrap()
                .as_array_mut()
                .unwrap()
                .push(json!({
                    "id": second.tool_call_id,
                    "function": { "name": "search", "arguments": {} }
                }));
            if i % 2 == 0 {
                std::mem::swap(&mut first, &mut second);
            }
            messages.extend([assistant, first, second]);
        }
        req.messages = messages;
        assert_eq!(detect(&req).unwrap().repeats, 5);
        req.messages.last_mut().unwrap().tool_call_id = req.messages[14].tool_call_id.clone();
        assert!(detect(&req).is_none());
        req.messages.pop();
        assert!(detect(&req).is_none());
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
