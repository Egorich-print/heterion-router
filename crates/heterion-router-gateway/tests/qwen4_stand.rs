//! R4/A8 — the local reserve stand on a synthetic llama-server.
//!
//! The stand proves the router path the real qwen4 must pass:
//! - a structured tool loop reaches the model and comes back as tool_calls;
//! - the image part reaches the model intact and the vision relay is not
//!   borrowed (the model declares vision);
//! - attribution names the actual model/backend;
//! - an unloaded llama-swap model is still listed, and a local listing probe
//!   never sends a generation request.
//!
//! IMAGE token accounting is not invented here: llama-server has to report it
//! or the strict O-1 stays BLOCKED.

use async_trait::async_trait;
use heterion_router_core::{
    ChatChoice, ChatCompletionRequest, ChatCompletionResponse, ChatMessage, GatewayError, Usage,
};
use heterion_router_db::{Db, repos::ModelCapabilityRow};
use heterion_router_gateway::{
    backend::{ChatBackend, ChunkStream, stamp_attribution},
    capabilities::CapabilityStore,
    free_routes::{ConnectionScope, FreeEvidence, FreeGate, ModelScope},
    provider_sync::{SyncTarget, fetch_catalog, sync_connection},
    routing::RoutingBackend,
};
use heterion_router_providers::ProviderRegistry;
use heterion_router_routing::Router;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

struct QwenMock {
    calls: AtomicUsize,
    last: Mutex<Option<ChatCompletionRequest>>,
}

impl QwenMock {
    fn new() -> Self {
        Self {
            calls: AtomicUsize::new(0),
            last: Mutex::new(None),
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::Relaxed)
    }
}

#[async_trait]
impl ChatBackend for QwenMock {
    fn name(&self) -> &'static str {
        "qwen4-stand"
    }

    async fn complete(
        &self,
        request: ChatCompletionRequest,
    ) -> Result<ChatCompletionResponse, GatewayError> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        let has_tools = request.tools.is_some();
        let has_image = request.messages.iter().any(|message| {
            message
                .content
                .as_ref()
                .is_some_and(|content| content.to_string().contains("image_url"))
        });
        *self.last.lock().unwrap() = Some(request.clone());

        let (message, finish) = if has_tools {
            let mut message = ChatMessage::assistant_text(String::new());
            message.content = None;
            message.tool_calls = Some(serde_json::json!([{
                "id": "call_stand_1",
                "type": "function",
                "function": {
                    "name": "read_file",
                    "arguments": "{\"path\":\"/tmp/x\"}"
                }
            }]));
            (message, "tool_calls")
        } else if has_image {
            (
                ChatMessage::assistant_text("vision-answer".to_string()),
                "stop",
            )
        } else {
            (ChatMessage::assistant_text("ok".to_string()), "stop")
        };

        Ok(ChatCompletionResponse {
            id: "qwen4-stand".into(),
            object: "chat.completion",
            created: 1,
            model: request.model.clone(),
            usage: Usage {
                prompt_tokens: 100,
                completion_tokens: 10,
                total_tokens: 110,
            },
            choices: vec![ChatChoice {
                index: 0,
                message,
                finish_reason: finish.into(),
            }],
            raw: None,
        })
    }

    fn stream(&self, _request: ChatCompletionRequest) -> ChunkStream {
        Box::pin(futures::stream::once(async {
            Err(GatewayError::Upstream("qwen4 stand stream unused".into()))
        }))
    }
}

struct VisionMock {
    calls: AtomicUsize,
}

impl VisionMock {
    fn calls(&self) -> usize {
        self.calls.load(Ordering::Relaxed)
    }
}

#[async_trait]
impl ChatBackend for VisionMock {
    fn name(&self) -> &'static str {
        "vision-stand"
    }

    async fn complete(
        &self,
        request: ChatCompletionRequest,
    ) -> Result<ChatCompletionResponse, GatewayError> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        Ok(ChatCompletionResponse {
            id: "vision".into(),
            object: "chat.completion",
            created: 1,
            model: request.model.clone(),
            usage: Usage::default(),
            choices: vec![ChatChoice {
                index: 0,
                message: ChatMessage::assistant_text("borrowed description".to_string()),
                finish_reason: "stop".into(),
            }],
            raw: None,
        })
    }

    fn stream(&self, _request: ChatCompletionRequest) -> ChunkStream {
        Box::pin(futures::stream::once(async {
            Err(GatewayError::Upstream("vision stand stream unused".into()))
        }))
    }
}

fn local_capabilities() -> CapabilityStore {
    CapabilityStore::from_rows(&[ModelCapabilityRow {
        provider: "heterion-qwen4".to_string(),
        model_id: "qwen4-iq2s-256k".to_string(),
        tool_call: Some(true),
        reasoning: Some(true),
        attachment: Some(true),
        limit_context: Some(262_144),
        limit_output: Some(32_768),
        family: Some("qwen4".to_string()),
        real_context: None,
        tier: Some("fast".to_string()),
    }])
}

fn stand(qwen: Arc<QwenMock>, vision: Arc<VisionMock>) -> RoutingBackend {
    stand_with_relay(qwen, vision)
        // Only the local fixture is eligible for free Auto. Gemini must not
        // randomly win a primary request intended to exercise the local path.
        .with_free_gate(FreeGate::with_evidence(vec![FreeEvidence {
            provider: "heterion-qwen4",
            models: ModelScope::Only(&["qwen4-iq2s-256k"]),
            connections: ConnectionScope::FreePool,
            source: "local test fixture",
            expires_unix: None,
        }]))
}

fn stand_with_relay(qwen: Arc<QwenMock>, vision: Arc<VisionMock>) -> RoutingBackend {
    let db = Arc::new(Db::open_in_memory().unwrap());
    let mut backends: HashMap<String, Arc<dyn ChatBackend>> = HashMap::new();
    backends.insert("heterion-qwen4".to_string(), qwen as Arc<dyn ChatBackend>);
    backends.insert("gemini".to_string(), vision as Arc<dyn ChatBackend>);
    let mut catalog: HashMap<String, Vec<String>> = HashMap::new();
    catalog.insert(
        "heterion-qwen4".to_string(),
        vec!["qwen4-iq2s-256k".to_string()],
    );
    RoutingBackend::new(backends, Router::new(vec![], vec![]))
        .with_combo_source(db, Arc::new(ProviderRegistry::load()))
        .with_catalog_cache(Arc::new(std::sync::RwLock::new(catalog)))
        .with_capabilities(Arc::new(local_capabilities()))
}

fn tools_request() -> ChatCompletionRequest {
    serde_json::from_value(serde_json::json!({
        "model": "heterion-router/auto",
        "messages": [{ "role": "user", "content": "read /tmp/x" }],
        "tools": [{
            "type": "function",
            "function": {
                "name": "read_file",
                "description": "reads a file",
                "parameters": { "type": "object", "properties": { "path": { "type": "string" } } }
            }
        }]
    }))
    .unwrap()
}

fn vision_request() -> ChatCompletionRequest {
    serde_json::from_value(serde_json::json!({
        "model": "heterion-router/auto",
        "messages": [{
            "role": "user",
            "content": [
                { "type": "text", "text": "what is on the picture" },
                { "type": "image_url", "image_url": { "url": "data:image/png;base64,iVBORw0KGgo=" } }
            ]
        }]
    }))
    .unwrap()
}

#[tokio::test]
async fn the_local_reserve_returns_a_structured_tool_call() {
    let qwen = Arc::new(QwenMock::new());
    let vision = Arc::new(VisionMock {
        calls: AtomicUsize::new(0),
    });
    let routing = stand(qwen.clone(), vision.clone());

    let mut request = tools_request();
    let token = stamp_attribution(&mut request);
    let response = routing
        .complete(request)
        .await
        .expect("the local model answers");

    let choice = &response.choices[0];
    assert_eq!(choice.finish_reason, "tool_calls");
    assert!(
        choice.message.tool_calls.is_some(),
        "a structured tool call must survive the local path"
    );
    let attribution = routing.attribution(&token);
    assert_eq!(attribution.provider.as_deref(), Some("heterion-qwen4"));
    assert_eq!(attribution.model.as_deref(), Some("qwen4-iq2s-256k"));
    let seen = qwen
        .last
        .lock()
        .unwrap()
        .clone()
        .expect("the model saw the request");
    assert!(seen.tools.is_some(), "the tool schemas reached the model");
    assert_eq!(qwen.calls(), 1);
    assert_eq!(vision.calls(), 0);
}

#[tokio::test]
async fn local_vision_does_not_borrow_even_when_gemini_is_eligible() {
    let qwen = Arc::new(QwenMock::new());
    let vision = Arc::new(VisionMock {
        calls: AtomicUsize::new(0),
    });
    let routing = stand_with_relay(qwen.clone(), vision.clone());
    let mut request = vision_request();
    request.model = "heterion-qwen4/qwen4-iq2s-256k".into();
    let response = routing.complete(request).await.unwrap();
    assert_eq!(response.choices[0].message.text(), "vision-answer");
    assert_eq!(vision.calls(), 0);
    assert_eq!(qwen.calls(), 1);
}

#[tokio::test]
async fn the_image_reaches_the_local_model_and_the_relay_is_not_called() {
    let qwen = Arc::new(QwenMock::new());
    let vision = Arc::new(VisionMock {
        calls: AtomicUsize::new(0),
    });
    let routing = stand(qwen.clone(), vision.clone());

    let mut request = vision_request();
    let token = stamp_attribution(&mut request);
    let response = routing
        .complete(request)
        .await
        .expect("the local model sees the picture");

    assert_eq!(
        response.choices[0].message.text(),
        "vision-answer",
        "the answer must be the local fixture"
    );
    let attribution = routing.attribution(&token);
    assert_eq!(attribution.provider.as_deref(), Some("heterion-qwen4"));
    let seen = qwen
        .last
        .lock()
        .unwrap()
        .clone()
        .expect("the model saw the request");
    let carries_image = seen.messages.iter().any(|message| {
        message
            .content
            .as_ref()
            .is_some_and(|content| content.to_string().contains("data:image/png;base64"))
    });
    assert!(carries_image, "the image part must reach the model intact");
    assert_eq!(qwen.calls(), 1);
    assert_eq!(
        vision.calls(),
        0,
        "a model that declares vision must not borrow a description"
    );
}

#[tokio::test]
async fn an_unloaded_llama_swap_model_is_still_listed() {
    let upstream = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"data":[{"id":"qwen4-iq2s-256k","status":{"value":"loaded"}},{"id":"qwen4-iq2xs","status":{"value":"unloaded"}}]}"#,
        ))
        .mount(&upstream)
        .await;
    let http = reqwest::Client::new();
    let catalog = fetch_catalog(
        &http,
        "heterion-qwen4",
        Some("openai"),
        &format!("{}/v1", upstream.uri()),
        "",
    )
    .await
    .expect("the listing answers");
    let ids: Vec<&str> = catalog.iter().map(|model| model.id.as_str()).collect();
    assert!(ids.contains(&"qwen4-iq2s-256k"));
    assert!(
        ids.contains(&"qwen4-iq2xs"),
        "unloaded means listed, not hidden"
    );
}

#[tokio::test]
async fn a_local_listing_probe_sends_no_generation_request() {
    let upstream = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(
            ResponseTemplate::new(200).set_body_string(r#"{"data":[{"id":"qwen4-iq2s-256k"}]}"#),
        )
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"id":"x","choices":[]}"#))
        .mount(&upstream)
        .await;

    let http = reqwest::Client::new();
    let target = SyncTarget {
        provider: "heterion-qwen4".to_string(),
        format: "openai".to_string(),
        base_url: format!("{}/v1", upstream.uri()),
        model: Some("qwen4-iq2s-256k".to_string()),
        connection_id: "qwen4-stand".to_string(),
        token: String::new(),
        proxy_url: None,
        free_only: false,
    };
    let outcome = sync_connection(&http, &target).await;
    assert_eq!(outcome.catalog.len(), 1);
    assert!(outcome.quota.is_none());
    let posts = upstream
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|request| request.url.path() == "/v1/chat/completions")
        .count();
    assert_eq!(posts, 0, "the local reserve is listed, not generated");
}
