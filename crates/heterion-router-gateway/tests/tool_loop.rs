//! Request-side tool-loop guard.
//!
//! Contracts:
//! 1. a_repeated_tool_call_is_refused_before_dispatch — five identical
//!    (call, result) pairs are refused with 409 and the model is not called.
//! 2. four_repeats_still_dispatch — below the threshold the request passes.
//! 3. different_results_are_not_a_loop — a poll whose output changes is not
//!    a loop and keeps working.

use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use heterion_router_db::Db;
use heterion_router_gateway::{AppState, backend::EchoBackend, build_router_with_state};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use std::sync::Arc;
use tower::ServiceExt;

fn body(pairs: usize, result_for: impl Fn(usize) -> String) -> Value {
    let mut messages = vec![json!({ "role": "user", "content": "run the check" })];
    for index in 0..pairs {
        messages.push(json!({
            "role": "assistant",
            "content": null,
            "tool_calls": [{
                "id": format!("call_{index}"),
                "type": "function",
                "function": {
                    "name": "run_code",
                    "arguments": "{\"code\":\"cargo test --test sticky\"}"
                }
            }]
        }));
        messages.push(json!({
            "role": "tool",
            "tool_call_id": format!("call_{index}"),
            "content": result_for(index)
        }));
    }
    json!({ "model": "echo", "messages": messages })
}

async fn send(payload: Value) -> (StatusCode, Value) {
    let db = Arc::new(Db::open_in_memory().unwrap());
    db.migrate().unwrap();
    let app = build_router_with_state(AppState::with_db(Arc::new(EchoBackend), db));
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("content-type", "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, body)
}

#[tokio::test]
async fn a_repeated_tool_call_is_refused_before_dispatch() {
    let (status, body) = send(body(5, |_| "same output".to_string())).await;
    assert_eq!(status, StatusCode::CONFLICT, "got {body}");
    assert_eq!(body["error"]["code"], "tool_loop_detected");
    assert!(
        body["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("run_code")),
        "the refusal names the tool without exposing its arguments: {body}"
    );
}

#[tokio::test]
async fn four_repeats_still_dispatch() {
    let (status, body) = send(body(4, |_| "same output".to_string())).await;
    assert_eq!(status, StatusCode::OK, "got {body}");
}

#[tokio::test]
async fn different_results_are_not_a_loop() {
    let (status, body) = send(body(5, |index| format!("run {index} output"))).await;
    assert_eq!(status, StatusCode::OK, "got {body}");
}
