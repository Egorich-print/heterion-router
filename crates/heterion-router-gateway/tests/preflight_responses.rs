use std::sync::{Arc, Mutex};

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use heterion_router_core::{
    ChatCompletionRequest, ChatCompletionResponse, GatewayError, StreamChunk, Usage,
};
use heterion_router_db::{
    Db,
    repos::{ApiKeyRow, insert_api_key},
};
use heterion_router_gateway::{
    AppState,
    backend::{ChatBackend, ChunkStream, EchoBackend},
    build_router_with_state,
    sticky::{STICKY_SESSION_FIELD, STICKY_TENANT_FIELD},
};
use serde_json::{Value, json};
use tower::ServiceExt;

const OWNER: &str = "fixture-owner";
const OTHER: &str = "fixture-other";

#[derive(Default)]
struct Capture(Mutex<Vec<ChatCompletionRequest>>);

#[async_trait::async_trait]
impl ChatBackend for Capture {
    fn name(&self) -> &'static str {
        "responses-fixture"
    }

    async fn complete(
        &self,
        request: ChatCompletionRequest,
    ) -> Result<ChatCompletionResponse, GatewayError> {
        self.0.lock().unwrap().push(request.clone());
        let model = request.model.clone();
        let mut response = EchoBackend.complete(request).await?;
        if model == "fixture/short-output" {
            response.choices[0].message.content = Some(json!("short reply"));
        }
        if matches!(response.model.as_str(), "auto" | "heterion-router/auto") {
            response.model = "fixture/served".into();
        }
        Ok(response)
    }

    fn stream(&self, request: ChatCompletionRequest) -> ChunkStream {
        let model = request.model.clone();
        self.0.lock().unwrap().push(request);
        let calls = |value| StreamChunk {
            tool_calls: Some(value),
            ..Default::default()
        };
        if model == "fixture/stream-error" {
            return Box::pin(futures::stream::iter([
                Ok(calls(
                    json!([{ "index": 0, "id": "call_red", "function": {"name": "look", "arguments": "{"}}]),
                )),
                Err(GatewayError::Upstream("fixture-only diagnostic".into())),
            ]));
        }
        if model == "fixture/stream-sentinel" {
            // These are the chunks the upstream pump emits for a tool delta
            // followed by [DONE], without needing a network listener.
            return Box::pin(futures::stream::iter([
                Ok(calls(
                    json!([{ "index": 0, "id": "call_red", "function": {"name": "look", "arguments": "{"}}]),
                )),
                Ok(StreamChunk::done("stop")),
            ]));
        }
        if model == "fixture/stream-length" {
            return Box::pin(futures::stream::iter([
                Ok(calls(
                    json!([{ "index": 0, "function": {"arguments": "{"}}]),
                )),
                Ok(StreamChunk::done("length")),
            ]));
        }
        Box::pin(futures::stream::iter([
            StreamChunk::content("Checking"),
            calls(json!([
                {"index": 0, "id": "call_left", "function": {"name": "look", "arguments": "{"}},
                {"index": 1, "function": {"arguments": "["}}
            ])),
            calls(json!([
                {"index": 1, "id": "call_right", "function": {"name": "count", "arguments": "1]"}},
                {"index": 0, "function": {"arguments": "\"city\":"}}
            ])),
            calls(json!([{ "index": 0, "function": {"arguments": "\"SF\"}"}}])),
            StreamChunk {
                usage: Some(Usage { prompt_tokens: 3, completion_tokens: 4, total_tokens: 7 }),
                ..Default::default()
            },
            StreamChunk::done("tool_calls"),
        ].into_iter().map(Ok)))
    }
}

fn fixture() -> (Arc<Capture>, Arc<Db>) {
    let db = Db::open_in_memory().unwrap();
    db.migrate().unwrap();
    (Arc::new(Capture::default()), Arc::new(db))
}

fn key(db: &Db, id: &str, models: &str) {
    insert_api_key(
        &db.connection(),
        &ApiKeyRow {
            id: id.into(),
            name: id.into(),
            key: id.into(),
            allowed_models: models.into(),
            no_log: false,
        },
    )
    .unwrap();
}

fn router(backend: &Arc<Capture>, db: &Arc<Db>) -> axum::Router {
    build_router_with_state(AppState::with_db(backend.clone(), db.clone()))
}

async fn call(
    router: &axum::Router,
    method: &str,
    path: &str,
    body: Value,
    auth: Option<&str>,
    session: Option<&str>,
) -> (StatusCode, String) {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json");
    if let Some(auth) = auth {
        request = request.header("authorization", format!("Bearer {auth}"));
    }
    if let Some(session) = session {
        request = request.header("x-heterion-session", session);
    }
    let response = router
        .clone()
        .oneshot(request.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, String::from_utf8(body.to_vec()).unwrap())
}

async fn post(router: &axum::Router, body: Value, auth: Option<&str>) -> Value {
    let (status, body) = call(router, "POST", "/v1/responses", body, auth, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    serde_json::from_str(&body).unwrap()
}

#[tokio::test]
async fn streaming_reassembles_interleaved_function_calls() {
    let (backend, db) = fixture();
    let (status, body) = call(
        &router(&backend, &db),
        "POST",
        "/v1/responses",
        json!({"model": "fixture", "input": "start", "stream": true}),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let events: Vec<Value> = body
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        events
            .iter()
            .filter(|e| e["type"] == "response.completed")
            .count(),
        1
    );
    let terminal = events.last().unwrap();
    assert_eq!(terminal["type"], "response.completed");
    let output = terminal["response"]["output"]
        .as_array()
        .expect("terminal output");
    assert_eq!(output.len(), 3);
    assert_eq!(output[0]["content"][0]["text"], "Checking");
    assert_eq!(terminal["response"]["usage"]["total_tokens"], 7);
    assert_ne!(output[1]["id"], output[2]["id"]);
    for (index, call_id, name, args) in [
        (1, "call_left", "look", r#"{"city":"SF"}"#),
        (2, "call_right", "count", "[1]"),
    ] {
        let item = &output[index];
        assert_eq!(item["call_id"], call_id);
        assert_eq!(item["name"], name);
        assert_eq!(item["arguments"], args);
        assert_eq!(item["status"], "completed");
        assert!(item["id"].as_str().is_some_and(|id| !id.is_empty()));
        let at_index: Vec<_> = events
            .iter()
            .filter(|e| e["output_index"] == index)
            .collect();
        let added = at_index.first().unwrap();
        assert_eq!(added["type"], "response.output_item.added");
        assert_eq!(added["item"]["id"], item["id"]);
        assert_eq!(added["item"]["call_id"], call_id);
        let deltas: String = at_index
            .iter()
            .filter(|e| e["type"] == "response.function_call_arguments.delta")
            .map(|e| {
                assert_eq!(e["item_id"], item["id"]);
                e["delta"].as_str().unwrap()
            })
            .collect();
        assert_eq!(deltas, args);
        assert_eq!(
            at_index.last().unwrap()["type"],
            "response.output_item.done"
        );
        assert_eq!(&at_index.last().unwrap()["item"], item);
    }
}

#[tokio::test]
async fn three_turn_chain_replays_effective_input_and_inherited_tools() {
    let (backend, db) = fixture();
    let first = post(
        &router(&backend, &db),
        json!({"model": "fixture", "input": "A",
        "tools": [{"type": "function", "name": "lookup"}]}),
        None,
    )
    .await;
    let second = post(
        &router(&backend, &db),
        json!({"model": "fixture", "input": "B",
        "previous_response_id": first["id"]}),
        None,
    )
    .await;
    post(
        &router(&backend, &db),
        json!({"model": "fixture", "input": "C",
        "previous_response_id": second["id"]}),
        None,
    )
    .await;
    let seen = backend.0.lock().unwrap();
    let third = &seen[2];
    let turns: Vec<_> = third
        .messages
        .iter()
        .map(|m| (m.role.as_str(), m.text()))
        .collect();
    let answer = |turn: &Value| {
        turn["output"][0]["content"][0]["text"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert_eq!(
        turns,
        [
            ("user", "A".into()),
            ("assistant", answer(&first)),
            ("user", "B".into()),
            ("assistant", answer(&second)),
            ("user", "C".into())
        ]
    );
    assert_eq!(
        third
            .responses_input
            .as_ref()
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        5
    );
    assert_eq!(third.tools, seen[0].tools);
    assert!(!third.extra.contains_key("previous_response_id"));
}

#[tokio::test]
async fn parallel_input_calls_share_one_assistant_turn() {
    let (backend, db) = fixture();
    post(
        &router(&backend, &db),
        json!({"model": "fixture", "input": [
            {"role": "user", "content": "start"},
            {"type": "function_call", "name": "lookup", "call_id": "call_left", "arguments": "{}"},
            {"type": "function_call", "name": "count", "call_id": "call_right", "arguments": "[]"},
            {"type": "function_call_output", "call_id": "call_right", "output": "4"},
            {"type": "function_call_output", "call_id": "call_left", "output": "found"},
            {"type": "function_call", "name": "another", "call_id": "call_next", "arguments": "{}"},
            {"type": "function_call_output", "call_id": "call_next", "output": "done"}
        ]}),
        None,
    )
    .await;
    let seen = backend.0.lock().unwrap();
    let messages = &seen[0].messages;
    assert_eq!(
        messages.iter().map(|m| m.role.as_str()).collect::<Vec<_>>(),
        ["user", "assistant", "tool", "tool", "assistant", "tool"]
    );
    let calls = messages[1].tool_calls.as_ref().unwrap().as_array().unwrap();
    assert_eq!(calls[0]["id"], "call_left");
    assert_eq!(calls[1]["id"], "call_right");
    assert_eq!(messages[2].tool_call_id.as_deref(), Some("call_right"));
    assert_eq!(messages[3].tool_call_id.as_deref(), Some("call_left"));
}

#[tokio::test]
async fn responses_stamps_authenticated_sticky_identity_for_both_modes() {
    let (backend, db) = fixture();
    key(&db, OWNER, r#"["fixture"]"#);
    key(&db, OTHER, r#"["fixture"]"#);
    let router = router(&backend, &db);
    for (auth, stream, header) in [(OWNER, false, Some("header-id")), (OTHER, true, None)] {
        let (status, _) = call(
            &router,
            "POST",
            "/v1/responses",
            json!({"model": "fixture", "input": "hi", "stream": stream,
                "conversation_id": "body-id", (STICKY_TENANT_FIELD): "untrusted"}),
            Some(auth),
            header,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }
    let seen = backend.0.lock().unwrap();
    assert_eq!(seen[0].extra[STICKY_TENANT_FIELD], OWNER);
    assert_eq!(seen[1].extra[STICKY_TENANT_FIELD], OTHER);
    assert_eq!(seen[0].extra[STICKY_SESSION_FIELD], "header-id");
    assert_eq!(seen[1].extra[STICKY_SESSION_FIELD], "body-id");
}

#[tokio::test]
async fn stored_auto_response_authorizes_requested_alias_not_served_model() {
    let (backend, db) = fixture();
    key(&db, OWNER, r#"["auto"]"#);
    key(&db, OTHER, r#"["*"]"#);
    let router = router(&backend, &db);
    let created = post(
        &router,
        json!({"model": "heterion-router/auto", "input": "hi"}),
        Some(OWNER),
    )
    .await;
    assert_eq!(created["model"], "fixture/served");
    let path = format!("/v1/responses/{}", created["id"].as_str().unwrap());
    for method in ["GET", "DELETE"] {
        assert_eq!(
            call(&router, method, &path, Value::Null, Some(OTHER), None)
                .await
                .0,
            StatusCode::NOT_FOUND
        );
    }
    let (status, body) = call(&router, "GET", &path, Value::Null, Some(OWNER), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(serde_json::from_str::<Value>(&body).unwrap(), created);

    let follow_up = json!({"model": "heterion-router/auto", "input": "next", "store": false,
        "previous_response_id": created["id"]});
    post(&router, follow_up.clone(), Some(OWNER)).await;
    post(&router, follow_up, Some(OTHER)).await;
    {
        let seen = backend.0.lock().unwrap();
        assert_eq!(seen[1].messages.len(), 3);
        assert_eq!(seen[2].messages.len(), 1);
        assert_eq!(seen[2].messages[0].text(), "next");
        assert!(!seen[2].extra.contains_key("previous_response_id"));
    }

    db.connection()
        .execute(
            "UPDATE api_keys SET allowed_models = ?1 WHERE id = ?2",
            (r#"["fixture/served"]"#, OWNER),
        )
        .unwrap();
    for method in ["GET", "DELETE"] {
        assert_eq!(
            call(&router, method, &path, Value::Null, Some(OWNER), None)
                .await
                .0,
            StatusCode::NOT_FOUND
        );
    }
    post(
        &router,
        json!({"model": "fixture/served", "input": "after revocation", "store": false,
        "previous_response_id": created["id"]}),
        Some(OWNER),
    )
    .await;
    let seen = backend.0.lock().unwrap();
    assert_eq!(seen[3].messages.len(), 1);
    assert!(!seen[3].extra.contains_key("previous_response_id"));
}

async fn sse(router: &axum::Router, body: Value, auth: Option<&str>) -> (String, Vec<Value>) {
    let (status, wire) = call(router, "POST", "/v1/responses", body, auth, None).await;
    assert_eq!(status, StatusCode::OK);
    let events = wire
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    (wire, events)
}

#[tokio::test]
async fn audit_followup_streamed_call_can_be_resumed_by_owner_only() {
    let (backend, db) = fixture();
    key(&db, OWNER, r#"["fixture"]"#);
    key(&db, OTHER, r#"["fixture"]"#);
    let router = router(&backend, &db);
    let (_, events) = sse(
        &router,
        json!({"model": "fixture", "input": "start", "stream": true}),
        Some(OWNER),
    )
    .await;
    let response = &events.last().unwrap()["response"];
    assert_eq!(response["status"], "completed");
    assert_eq!(response["id"], events[0]["response"]["id"]);
    let path = format!("/v1/responses/{}", response["id"].as_str().unwrap());
    let (status, body) = call(&router, "GET", &path, Value::Null, Some(OWNER), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(&serde_json::from_str::<Value>(&body).unwrap(), response);
    for method in ["GET", "DELETE"] {
        assert_eq!(
            call(&router, method, &path, Value::Null, Some(OTHER), None)
                .await
                .0,
            StatusCode::NOT_FOUND
        );
    }
    let follow_up = json!({"model": "fixture", "previous_response_id": response["id"], "store": false, "input": [
        {"type": "function_call_output", "call_id": "call_left", "output": "found"},
        {"type": "function_call_output", "call_id": "call_right", "output": "4"}
    ]});
    post(&router, follow_up.clone(), Some(OWNER)).await;
    post(&router, follow_up, Some(OTHER)).await;
    {
        let seen = backend.0.lock().unwrap();
        assert_eq!(seen.len(), 3);
        let messages = &seen[1].messages;
        assert_eq!(
            messages.iter().map(|m| m.role.as_str()).collect::<Vec<_>>(),
            ["user", "assistant", "tool", "tool"]
        );
        assert_eq!(
            messages[1].tool_calls.as_ref().unwrap()[0]["id"],
            "call_left"
        );
        assert_eq!(
            messages[1].tool_calls.as_ref().unwrap()[1]["id"],
            "call_right"
        );
        assert_eq!(messages[2].tool_call_id.as_deref(), Some("call_left"));
        assert_eq!(seen[2].messages.len(), 2);
        assert!(!seen[2].extra.contains_key("previous_response_id"));
    }
    let (_, events) = sse(
        &router,
        json!({"model": "fixture", "input": "do not store", "stream": true, "store": false}),
        Some(OWNER),
    )
    .await;
    let response = &events.last().unwrap()["response"];
    assert_eq!(response["store"], false);
    let path = format!("/v1/responses/{}", response["id"].as_str().unwrap());
    assert_eq!(
        call(&router, "GET", &path, Value::Null, Some(OWNER), None)
            .await
            .0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn audit_followup_tool_delta_then_error_terminates_with_same_response_id() {
    let (backend, db) = fixture();
    let router = router(&backend, &db);
    let (wire, events) = sse(
        &router,
        json!({"model": "fixture/stream-error", "input": "start", "stream": true}),
        None,
    )
    .await;
    assert!(
        events
            .iter()
            .any(|e| e["type"] == "response.function_call_arguments.delta")
    );
    assert!(!wire.contains("fixture-only diagnostic"));
    assert!(wire.contains("event: response.failed\n"), "{wire}");
    let terminal = events.last().unwrap();
    assert_eq!(terminal["type"], "response.failed");
    assert_eq!(terminal["response"]["status"], "failed");
    assert_eq!(terminal["response"]["id"], events[0]["response"]["id"]);
    assert_eq!(
        terminal["response"]["error"]["message"],
        "upstream request failed"
    );
    assert!(!events.iter().any(|e| matches!(
        e["type"].as_str(),
        Some("response.completed" | "response.output_item.done")
    )));
    let path = format!(
        "/v1/responses/{}",
        terminal["response"]["id"].as_str().unwrap()
    );
    assert_eq!(
        call(&router, "GET", &path, Value::Null, None, None).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(backend.0.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn audit_followup_length_does_not_invent_or_complete_a_tool_call() {
    let (backend, db) = fixture();
    let router = router(&backend, &db);
    let (_, events) = sse(
        &router,
        json!({"model": "fixture/stream-length", "input": "start", "stream": true}),
        None,
    )
    .await;
    let terminal = events.last().unwrap();
    assert_eq!(terminal["type"], "response.incomplete");
    assert_eq!(terminal["response"]["status"], "incomplete");
    assert_eq!(terminal["response"]["id"], events[0]["response"]["id"]);
    assert_eq!(
        terminal["response"]["incomplete_details"]["reason"],
        "max_output_tokens"
    );
    assert_eq!(terminal["response"]["output"], json!([]));
    assert!(!events.iter().any(|e| e["item"]["type"] == "function_call"
        || e["type"] == "response.function_call_arguments.done"));
    assert_eq!(backend.0.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn audit_followup_over_budget_history_keeps_latest_complete_turn() {
    let (backend, db) = fixture();
    let router = router(&backend, &db);
    let model = "fixture/short-output";
    let a = "a".repeat(140 * 1024);
    let b = "b".repeat(140 * 1024);
    let first = post(&router, json!({"model": model, "input": a}), None).await;
    let second = post(
        &router,
        json!({"model": model, "input": b, "previous_response_id": first["id"]}),
        None,
    )
    .await;
    post(
        &router,
        json!({"model": model, "input": "C", "previous_response_id": second["id"], "store": false}),
        None,
    )
    .await;
    let seen = backend.0.lock().unwrap();
    assert_eq!(seen[1].messages.len(), 3);
    assert_eq!(seen[2].messages.len(), 3);
    assert_eq!(seen[2].messages[0].text(), b);
    assert_eq!(seen[2].messages[1].text(), "short reply");
    assert_eq!(seen[2].messages[2].text(), "C");
    assert_eq!(
        seen[2]
            .responses_input
            .as_ref()
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        3
    );
    drop(seen);
    let connection = db.connection();
    let size: i64 = connection.query_row("SELECT length(CAST(value AS BLOB)) FROM key_value WHERE namespace = 'responses' AND key = ?1",
        [second["id"].as_str().unwrap()], |row| row.get(0)).unwrap();
    assert!(size <= 256 * 1024);
}

#[tokio::test]
async fn audit_final_synthetic_stop_does_not_finalize_invalid_tool_json() {
    let (backend, db) = fixture();
    let router = router(&backend, &db);
    let (_, events) = sse(
        &router,
        json!({"model": "fixture/stream-sentinel", "input": "start", "stream": true}),
        None,
    )
    .await;
    assert!(
        events
            .iter()
            .any(|e| e["type"] == "response.function_call_arguments.delta" && e["delta"] == "{")
    );
    assert!(!events.iter().any(|e| matches!(
        e["type"].as_str(),
        Some(
            "response.completed"
                | "response.output_item.done"
                | "response.function_call_arguments.done"
        )
    )));
    let terminal = events.last().unwrap();
    assert_eq!(terminal["type"], "response.failed");
    assert_eq!(terminal["response"]["id"], events[0]["response"]["id"]);
    assert_eq!(terminal["response"]["output"], json!([]));
    let path = format!(
        "/v1/responses/{}",
        terminal["response"]["id"].as_str().unwrap()
    );
    assert_eq!(
        call(&router, "GET", &path, Value::Null, None, None).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(backend.0.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn audit_final_over_budget_fallback_replays_self_contained_tool_pairs() {
    let (backend, db) = fixture();
    let model = "fixture/short-output";
    key(&db, OWNER, r#"["fixture/short-output"]"#);
    key(&db, OTHER, r#"["*"]"#);
    let router = router(&backend, &db);
    let a = "a".repeat(140 * 1024);
    let b = "b".repeat(140 * 1024);
    let first = post(&router, json!({"model": model, "input": a}), Some(OWNER)).await;
    let current = json!([
        {"type": "function_call", "name": "lookup", "call_id": "local_left", "arguments": "{}"},
        {"type": "function_call", "name": "count", "call_id": "local_right", "arguments": "[]"},
        {"type": "function_call_output", "call_id": "local_right", "output": "4"},
        {"type": "function_call_output", "call_id": "local_left", "output": b}
    ]);
    let second = post(
        &router,
        json!({"model": model, "input": current, "previous_response_id": first["id"]}),
        Some(OWNER),
    )
    .await;
    let path = format!("/v1/responses/{}", second["id"].as_str().unwrap());
    let (status, fetched) = call(&router, "GET", &path, Value::Null, Some(OWNER), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        serde_json::from_str::<Value>(&fetched).unwrap()["status"],
        "completed"
    );
    assert_eq!(
        call(&router, "GET", &path, Value::Null, Some(OTHER), None)
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    let follow_up =
        json!({"model": model, "input": "C", "previous_response_id": second["id"], "store": false});
    let unstored = post(&router, follow_up.clone(), Some(OWNER)).await;
    post(&router, follow_up, Some(OTHER)).await;
    let path = format!("/v1/responses/{}", unstored["id"].as_str().unwrap());
    assert_eq!(
        call(&router, "GET", &path, Value::Null, Some(OWNER), None)
            .await
            .0,
        StatusCode::NOT_FOUND
    );

    {
        let seen = backend.0.lock().unwrap();
        assert_eq!(seen[1].messages[0].text(), a);
        let replayed = &seen[2];
        assert_eq!(
            replayed
                .messages
                .iter()
                .map(|m| m.role.as_str())
                .collect::<Vec<_>>(),
            ["assistant", "tool", "tool", "assistant", "user"]
        );
        let calls = replayed.messages[0].tool_calls.as_ref().unwrap();
        assert_eq!(calls[0]["id"], "local_left");
        assert_eq!(calls[1]["id"], "local_right");
        assert_eq!(
            replayed.messages[1].tool_call_id.as_deref(),
            Some("local_right")
        );
        assert_eq!(
            replayed.messages[2].tool_call_id.as_deref(),
            Some("local_left")
        );
        assert_eq!(replayed.messages[2].text(), b);
        assert_eq!(
            &replayed
                .responses_input
                .as_ref()
                .unwrap()
                .as_array()
                .unwrap()[..4],
            current.as_array().unwrap()
        );
        assert_eq!(seen[3].messages.len(), 1);
        assert!(!seen[3].extra.contains_key("previous_response_id"));
    }
    let size: i64 = db.connection().query_row("SELECT length(CAST(value AS BLOB)) FROM key_value WHERE namespace = 'responses' AND key = ?1",
        [second["id"].as_str().unwrap()], |row| row.get(0)).unwrap();
    assert!(size <= 256 * 1024);

    let mut broken = current;
    broken[3]["call_id"] = json!("missing");
    let orphan = post(
        &router,
        json!({"model": model, "input": broken, "previous_response_id": first["id"]}),
        Some(OWNER),
    )
    .await;
    let path = format!("/v1/responses/{}", orphan["id"].as_str().unwrap());
    let (status, fetched) = call(&router, "GET", &path, Value::Null, Some(OWNER), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        serde_json::from_str::<Value>(&fetched).unwrap()["status"],
        "incomplete"
    );
    post(&router, json!({"model": model, "input": "after orphan", "previous_response_id": orphan["id"], "store": false}), Some(OWNER)).await;
    assert_eq!(backend.0.lock().unwrap().last().unwrap().messages.len(), 1);
}
