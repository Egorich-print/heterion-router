use std::collections::HashMap;

use heterion_router_core::{StreamChunk, Usage};
use serde_json::{Value, json};

use crate::ids;

pub(super) struct ResponsesSse {
    id: String,
    model: String,
    created_at: i64,
    sequence: usize,
    text_index: Option<usize>,
    tool_indices: HashMap<u64, usize>,
    output: Vec<OutputItem>,
    store: bool,
}

enum OutputItem {
    Text(String),
    Call {
        call_id: String,
        name: String,
        arguments: String,
        added: bool,
    },
}

impl ResponsesSse {
    pub(super) fn new(model: String, store: bool) -> Self {
        Self {
            id: format!("resp_{}", ids::completion_id()),
            model,
            created_at: ids::unix_seconds(),
            sequence: 0,
            text_index: None,
            tool_indices: HashMap::new(),
            output: Vec::new(),
            store,
        }
    }

    fn response(&self, status: &str, output: Vec<Value>, usage: Option<Usage>) -> Value {
        json!({
            "id": self.id, "object": "response", "created_at": self.created_at,
            "status": status, "model": self.model, "output": output, "store": self.store,
            "usage": usage.map(|usage| json!({
                "input_tokens": usage.prompt_tokens, "output_tokens": usage.completion_tokens,
                "total_tokens": usage.total_tokens,
            })),
        })
    }

    fn begin(&self) -> Vec<Value> {
        if self.sequence == 0 {
            vec![json!({"type": "response.created",
                "response": self.response("in_progress", Vec::new(), None)})]
        } else {
            Vec::new()
        }
    }

    fn sequence(&mut self, mut events: Vec<Value>) -> Vec<Value> {
        for event in &mut events {
            event["sequence_number"] = json!(self.sequence);
            self.sequence += 1;
        }
        events
    }

    fn failed(&self, error: Value) -> Value {
        let mut response = self.response("failed", Vec::new(), None);
        response["error"] = error.clone();
        // Both client contracts share one terminal frame.
        json!({"type": "response.failed", "error": error, "response": response})
    }

    pub(super) fn error_events(&mut self, error: Value) -> Vec<Value> {
        let mut events = self.begin();
        events.push(self.failed(error));
        self.sequence(events)
    }

    pub(super) fn events(&mut self, chunk: &StreamChunk, usage: Usage) -> Vec<Value> {
        let mut events = self.begin();
        if let Some(reasoning) = &chunk.reasoning {
            events.push(json!({"type": "response.reasoning_text.delta", "delta": reasoning}));
        }
        if let Some(content) = &chunk.content {
            let index = *self.text_index.get_or_insert_with(|| {
                let index = self.output.len();
                self.output.push(OutputItem::Text(String::new()));
                events.push(
                    json!({"type": "response.output_item.added", "output_index": index,
                    "item": message(&self.id, "in_progress", Vec::new())}),
                );
                events.push(
                    json!({"type": "response.content_part.added", "output_index": index,
                    "item_id": message_id(&self.id), "content_index": 0, "part": text_part("")}),
                );
                index
            });
            if let OutputItem::Text(text) = &mut self.output[index] {
                text.push_str(content);
            }
            events.push(json!({"type": "response.output_text.delta", "output_index": index,
                "item_id": message_id(&self.id), "content_index": 0, "delta": content, "logprobs": []}));
        }
        if let Some(calls) = chunk.tool_calls.as_ref().and_then(Value::as_array) {
            for (position, delta) in calls.iter().enumerate() {
                let tool_index = delta
                    .get("index")
                    .and_then(Value::as_u64)
                    .unwrap_or(position as u64);
                let index = *self.tool_indices.entry(tool_index).or_insert_with(|| {
                    let index = self.output.len();
                    self.output.push(OutputItem::Call {
                        call_id: String::new(),
                        name: String::new(),
                        arguments: String::new(),
                        added: false,
                    });
                    index
                });
                let OutputItem::Call {
                    call_id,
                    name,
                    arguments,
                    added,
                } = &mut self.output[index]
                else {
                    unreachable!("tool index must refer to a call");
                };
                if !*added {
                    if let Some(id) = delta
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|id| !id.is_empty())
                    {
                        id.clone_into(call_id);
                    }
                    if let Some(part) = delta
                        .pointer("/function/name")
                        .and_then(Value::as_str)
                        .filter(|name| !name.is_empty())
                    {
                        part.clone_into(name);
                    }
                }
                let part = delta
                    .pointer("/function/arguments")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                arguments.push_str(part);
                let item_id = function_id(&self.id, index);
                if *added {
                    arguments_delta(&mut events, index, &item_id, part);
                } else if !call_id.is_empty() && !name.is_empty() {
                    add_call(
                        &mut events,
                        index,
                        tool_index,
                        &item_id,
                        call_id,
                        name,
                        arguments,
                    );
                    *added = true;
                }
            }
        }
        if let Some(finish) = &chunk.finish_reason {
            let incomplete = match finish.as_str() {
                "length" => Some("max_output_tokens"),
                "content_filter" => Some("content_filter"),
                _ => None,
            };
            // A synthesized stop only proves the stream ended, not that the
            // argument fragments form a complete JSON value.
            if incomplete.is_none()
                && self.output.iter().any(|item| match item {
                    OutputItem::Call {
                        added, arguments, ..
                    } => !added || serde_json::from_str::<Value>(arguments).is_err(),
                    OutputItem::Text(_) => false,
                })
            {
                events.push(self.failed(json!({"code": "server_error", "message": "upstream returned an incomplete tool call"})));
                return self.sequence(events);
            }
            let status = if incomplete.is_some() {
                "incomplete"
            } else {
                "completed"
            };
            let mut output = Vec::with_capacity(self.output.len());
            for (index, item) in self.output.drain(..).enumerate() {
                let item = match item {
                    OutputItem::Text(text) => {
                        let item_id = message_id(&self.id);
                        let part = text_part(&text);
                        events.push(
                            json!({"type": "response.output_text.done", "output_index": index,
                            "item_id": item_id, "content_index": 0, "text": text, "logprobs": []}),
                        );
                        events.push(
                            json!({"type": "response.content_part.done", "output_index": index,
                            "item_id": item_id, "content_index": 0, "part": part}),
                        );
                        message(&self.id, status, vec![part])
                    }
                    OutputItem::Call {
                        call_id,
                        name,
                        arguments,
                        ..
                    } => {
                        if incomplete.is_some() {
                            // Even an identified call can have truncated arguments.
                            continue;
                        }
                        let item_id = function_id(&self.id, index);
                        events.push(json!({"type": "response.function_call_arguments.done",
                            "output_index": index, "item_id": item_id, "name": name, "arguments": arguments}));
                        function(&item_id, &call_id, &name, &arguments, status)
                    }
                };
                events.push(json!({"type": "response.output_item.done", "output_index": index, "item": item}));
                output.push(item);
            }
            let mut response = self.response(status, output, Some(usage));
            if let Some(reason) = incomplete {
                response["incomplete_details"] = json!({"reason": reason});
            }
            events.push(json!({"type": format!("response.{status}"),
                "response": response, "finish_reason": finish}));
        }
        self.sequence(events)
    }
}

fn message_id(response_id: &str) -> String {
    format!("msg_{response_id}")
}

fn message(response_id: &str, status: &str, content: Vec<Value>) -> Value {
    json!({"type": "message", "id": message_id(response_id), "role": "assistant",
        "status": status, "content": content})
}

fn text_part(text: &str) -> Value {
    json!({"type": "output_text", "text": text, "annotations": []})
}

fn function_id(response_id: &str, index: usize) -> String {
    format!("fc_{response_id}_{index}")
}

fn function(item_id: &str, call_id: &str, name: &str, arguments: &str, status: &str) -> Value {
    json!({"type": "function_call", "id": item_id, "call_id": call_id, "name": name,
        "arguments": arguments, "status": status})
}

fn add_call(
    events: &mut Vec<Value>,
    index: usize,
    tool_index: u64,
    item_id: &str,
    call_id: &str,
    name: &str,
    arguments: &str,
) {
    let mut item = function(item_id, call_id, name, "", "in_progress");
    // Legacy readers see the call start, never arguments they could dispatch.
    item["tool_calls"] = json!([{
        "index": tool_index, "id": call_id, "type": "function",
        "function": {"name": name, "arguments": ""},
    }]);
    events.push(json!({"type": "response.output_item.added", "output_index": index, "item": item}));
    arguments_delta(events, index, item_id, arguments);
}

fn arguments_delta(events: &mut Vec<Value>, index: usize, item_id: &str, delta: &str) {
    if !delta.is_empty() {
        events.push(
            json!({"type": "response.function_call_arguments.delta", "output_index": index,
            "item_id": item_id, "delta": delta}),
        );
    }
}
