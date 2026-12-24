use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use heterion_router_core::{ChatCompletionRequest, ChatCompletionResponse, GatewayError};
use heterion_router_gateway::{
    backend::{ChatBackend, ChunkStream, EchoBackend},
    build_router,
    context_pruner::model_context_limit_for,
    routing::RoutingBackend,
};
use heterion_router_routing::Router;
use serde_json::{Value, json};
use tower::ServiceExt;

struct Capture {
    name: &'static str,
    sent: Mutex<Vec<ChatCompletionRequest>>,
}

#[async_trait::async_trait]
impl ChatBackend for Capture {
    fn name(&self) -> &'static str {
        self.name
    }

    async fn complete(
        &self,
        request: ChatCompletionRequest,
    ) -> Result<ChatCompletionResponse, GatewayError> {
        self.sent.lock().unwrap().push(request.clone());
        EchoBackend.complete(request).await
    }

    fn stream(&self, request: ChatCompletionRequest) -> ChunkStream {
        self.sent.lock().unwrap().push(request.clone());
        EchoBackend.stream(request)
    }
}

async fn capture_budget_attempt(provider: &'static str, stream: bool) -> ChatCompletionRequest {
    let backend = Arc::new(Capture {
        name: provider,
        sent: Mutex::default(),
    });
    let routing = RoutingBackend::new(
        HashMap::from([(
            provider.to_string(),
            backend.clone() as Arc<dyn ChatBackend>,
        )]),
        Router::new(vec![], vec![]),
    );
    let model = "explicit-model";
    let body = json!({
        "model": format!("{provider}/{model}"),
        "stream": stream,
        "store": false,
        "instructions": "Keep this instruction",
        "max_output_tokens": model_context_limit_for(provider, model) - 1024,
        "tools": [{"type":"function", "name":"lookup", "parameters":{"type":"object"}}],
        "input": [
            {"role":"user", "content":"question"},
            {"type":"reasoning", "encrypted_content":"native-only"},
            {"type":"function_call", "name":"lookup", "call_id":"call_left", "arguments":"{}"},
            {"type":"function_call", "name":"lookup", "call_id":"call_right", "arguments":"{}"},
            {"type":"function_call_output", "call_id":"call_right", "output":"kept verbatim"},
            {"type":"function_call_output", "call_id":"call_left", "output":"x".repeat(20_000)},
        ],
    });
    let response = build_router(Arc::new(routing))
        .oneshot(
            Request::post("/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let mut sent = backend.sent.lock().unwrap();
    assert_eq!(sent.len(), 1);
    let request = sent.pop().unwrap();
    assert_eq!(request.model, model);
    assert_eq!(
        request.tools.as_ref().unwrap()[0]["function"]["name"],
        "lookup"
    );
    request
}

#[tokio::test]
async fn responses_chat_attempt_sends_budgeted_messages() {
    for stream in [false, true] {
        let request = capture_budget_attempt("fixture-chat", stream).await;
        let body = json!({"messages": request.messages});
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages[0]["content"], "Keep this instruction");
        assert_eq!(messages[2]["tool_calls"][0]["id"], "call_left");
        assert_eq!(messages[2]["tool_calls"][1]["id"], "call_right");
        assert_eq!(messages[3]["tool_call_id"], "call_right");
        assert_eq!(messages[3]["content"], "kept verbatim");
        assert_eq!(messages[4]["tool_call_id"], "call_left");
        let output = messages[4]["content"].as_str().unwrap();
        assert!(
            output.len() < 1024 && output.starts_with("[Tool Output Digest: id=call_left"),
            "stream={stream}: the Chat payload still has the original tool output"
        );
    }
}

#[tokio::test]
async fn responses_codex_attempt_keeps_budgeted_native_input() {
    for stream in [false, true] {
        let request = capture_budget_attempt("codex", stream).await;
        let input = request
            .responses_input
            .as_ref()
            .and_then(Value::as_array)
            .unwrap();
        assert_eq!(input[1]["encrypted_content"], "native-only");
        assert_eq!(input[2]["call_id"], "call_left");
        assert_eq!(input[3]["call_id"], "call_right");
        assert_eq!(input[4]["output"], "kept verbatim");
        assert_eq!(input[5]["call_id"], "call_left");
        let output = input[5]["output"].as_str().unwrap();
        assert!(output.len() < 1024 && output.starts_with("[Tool Output Digest: id=call_left"));
    }
}
