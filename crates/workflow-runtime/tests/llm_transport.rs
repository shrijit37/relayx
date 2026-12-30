//! LLM node ↔ transport port contract tests.
//!
//! These run entirely in-memory through the runtime's `UpstreamTransport`
//! port, proving the node sends protocol-correct requests, streams chunks
//! through the parser/accumulator, forwards canonical token deltas to the
//! sink, and maps transport failures to typed node errors.

use std::sync::{Arc, Mutex};

use workflow_runtime::context::{ExecutionContext, LaneEntry, LaneRegistry, TokenSink};
use workflow_runtime::execution::{ExecutionPlan, NodeRuntime};
use workflow_runtime::nodes::{NodeInput, RuntimeValue};
use workflow_runtime::transport::{
    TransportError, UpstreamBody, UpstreamRequest, UpstreamResponse, UpstreamTransport,
};
use workflow_schema::*;

// ─── Test doubles ───────────────────────────────────────────────────────────

struct FakeBody {
    chunks: Vec<Vec<u8>>,
    index: usize,
}

impl FakeBody {
    fn new(chunks: Vec<Vec<u8>>) -> Self {
        Self { chunks, index: 0 }
    }
}

#[async_trait::async_trait]
impl UpstreamBody for FakeBody {
    async fn collect(&mut self) -> Result<Vec<u8>, TransportError> {
        let mut all = Vec::new();
        while let Some(chunk) = self.next_chunk().await? {
            all.extend(chunk);
        }
        Ok(all)
    }

    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, TransportError> {
        if self.index >= self.chunks.len() {
            return Ok(None);
        }
        let chunk = self.chunks[self.index].clone();
        self.index += 1;
        Ok(Some(chunk))
    }
}

type Responder =
    Box<dyn Fn(&UpstreamRequest) -> Result<UpstreamResponse, TransportError> + Send + Sync>;

struct FakeTransport {
    requests: Mutex<Vec<UpstreamRequest>>,
    responder: Responder,
}

impl FakeTransport {
    fn new(
        responder: impl Fn(&UpstreamRequest) -> Result<UpstreamResponse, TransportError>
        + Send
        + Sync
        + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            requests: Mutex::new(Vec::new()),
            responder: Box::new(responder),
        })
    }

    fn requests(&self) -> Vec<UpstreamRequest> {
        self.requests.lock().expect("request lock poisoned").clone()
    }
}

#[async_trait::async_trait]
impl UpstreamTransport for FakeTransport {
    async fn send(&self, request: UpstreamRequest) -> Result<UpstreamResponse, TransportError> {
        self.requests
            .lock()
            .expect("request lock poisoned")
            .push(request.clone());
        (self.responder)(&request)
    }
}

#[derive(Default)]
struct RecordingSink {
    deltas: Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl TokenSink for RecordingSink {
    async fn emit_token(&self, delta: &str) {
        self.deltas
            .lock()
            .expect("sink lock poisoned")
            .push(delta.to_owned());
    }
}

// ─── Workflow helpers ───────────────────────────────────────────────────────

fn input_node() -> Node {
    Node {
        id: "in".into(),
        kind: NodeKind::Input,
        config: NodeConfig::Input(InputConfig::default()),
        inputs: vec![],
        outputs: vec![PortDef {
            name: "out".into(),
            port_type: PortType::Message,
        }],
    }
}

fn output_node() -> Node {
    Node {
        id: "out".into(),
        kind: NodeKind::Output,
        config: NodeConfig::Output(OutputConfig::default()),
        inputs: vec![PortDef {
            name: "in".into(),
            port_type: PortType::Message,
        }],
        outputs: vec![],
    }
}

fn llm_node(protocol: &str, stream: bool) -> Node {
    Node {
        id: "llm".into(),
        kind: NodeKind::Llm,
        config: NodeConfig::Llm(LlmConfig {
            protocol: Some(protocol.into()),
            model: Some("gpt-test".into()),
            temperature: None,
            max_tokens: Some(64),
            stream,
            lane_id: Some("lane-a".into()),
        }),
        inputs: vec![PortDef {
            name: "in".into(),
            port_type: PortType::Message,
        }],
        outputs: vec![PortDef {
            name: "out".into(),
            port_type: PortType::Message,
        }],
    }
}

fn edge(source: &str, target: &str) -> Edge {
    Edge {
        source_node: source.into(),
        source_port: "out".into(),
        target_node: target.into(),
        target_port: "in".into(),
        condition: None,
    }
}

fn plan(protocol: &str, stream: bool) -> ExecutionPlan {
    let wf = Workflow {
        id: "wf-transport".into(),
        name: "transport".into(),
        version: 1,
        nodes: vec![input_node(), llm_node(protocol, stream), output_node()],
        edges: vec![edge("in", "llm"), edge("llm", "out")],
    };
    ExecutionPlan::compile(&wf).expect("compile failed")
}

fn lanes(credential_ref: Option<&str>) -> Arc<LaneRegistry> {
    let mut registry = LaneRegistry::new();
    registry.register(LaneEntry {
        id: "lane-a".into(),
        base_url: url::Url::parse("http://127.0.0.1:9001").expect("valid url"),
        credential_ref: credential_ref.map(str::to_owned),
    });
    Arc::new(registry)
}

fn messages_input() -> NodeInput {
    NodeInput::message(RuntimeValue::Json(serde_json::json!({
        "messages": [{"role": "user", "content": "Hello!"}]
    })))
}

fn text_response() -> UpstreamResponse {
    let body = r#"{"id":"chatcmpl-1","object":"chat.completion","created":1,"model":"gpt-test","choices":[{"index":0,"message":{"role":"assistant","content":"Hello from fake!"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":4,"total_tokens":7}}"#;
    UpstreamResponse {
        status: 200,
        body: Box::new(FakeBody::new(vec![body.as_bytes().to_vec()])),
    }
}

// ─── Tests ──────────────────────────────────────────────────────────────────

#[tokio::test]
async fn llm_node_uses_transport_port_and_propagates_credential_reference() {
    let transport = FakeTransport::new(|_| Ok(text_response()));
    let ctx_lanes = lanes(Some("env:LANE_API_KEY"));
    let mut ctx = ExecutionContext::new("wf-transport".into(), "run-1".into(), ctx_lanes);
    ctx.upstream_transport = Some(transport.clone());

    let rt = NodeRuntime::new(plan("openai_chat", false));
    let output = rt.execute(&ctx, messages_input()).await.expect("execute");

    let requests = transport.requests();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.method, "POST");
    assert_eq!(request.url.path(), "/v1/chat/completions");
    assert_eq!(
        request
            .headers
            .iter()
            .find(|(name, _)| name == "content-type")
            .map(|(_, value)| value.as_str()),
        Some("application/json")
    );
    assert_eq!(
        request.credential_ref.as_deref(),
        Some("env:LANE_API_KEY"),
        "the runtime forwards only the opaque credential reference"
    );
    assert!(
        !request
            .headers
            .iter()
            .any(|(name, _)| name == "authorization"),
        "the runtime must not resolve credentials or attach a bearer token"
    );
    assert!(
        !request
            .headers
            .iter()
            .any(|(name, _)| name == "anthropic-version")
    );
    let sent: serde_json::Value = serde_json::from_slice(&request.body).expect("request body JSON");
    assert_eq!(sent["model"], "gpt-test");

    match output.value {
        RuntimeValue::Json(json) => {
            assert_eq!(json["id"], "chatcmpl-1");
            assert_eq!(json["model"], "gpt-test");
        }
        other => panic!("expected canonical JSON response, got {other:?}"),
    }
}

#[tokio::test]
async fn llm_node_streams_through_transport_and_forwards_token_deltas() {
    let wire = concat!(
        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"model\":\"claude-3\",\"role\":\"assistant\",\"content\":[],\"stop_reason\":null,\"usage\":{\"input_tokens\":1,\"output_tokens\":0}}}\n\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hel\"}}\n\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"lo\"}}\n\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    );
    let chunks: Vec<Vec<u8>> = wire.as_bytes().chunks(37).map(|c| c.to_vec()).collect();
    let transport = FakeTransport::new(move |_| {
        Ok(UpstreamResponse {
            status: 200,
            body: Box::new(FakeBody::new(chunks.clone())),
        })
    });

    let sink = Arc::new(RecordingSink::default());
    let mut ctx = ExecutionContext::new("wf-transport".into(), "run-stream".into(), lanes(None));
    ctx.upstream_transport = Some(transport.clone());
    ctx.token_sink = Some(sink.clone());

    let rt = NodeRuntime::new(plan("anthropic_messages", true));
    let output = rt.execute(&ctx, messages_input()).await.expect("execute");

    let requests = transport.requests();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.url.path(), "/v1/messages");
    assert_eq!(
        request
            .headers
            .iter()
            .find(|(name, _)| name == "anthropic-version")
            .map(|(_, value)| value.as_str()),
        Some("2023-06-01")
    );

    let deltas = sink.deltas.lock().expect("sink lock").clone();
    assert_eq!(deltas, vec!["Hel", "lo"]);

    match output.value {
        RuntimeValue::Json(json) => {
            assert_eq!(json["id"], "msg_1");
            assert!(
                json.to_string().contains("Hello"),
                "folded Anthropic response should contain Hello, got {json}"
            );
        }
        other => panic!("expected canonical JSON response, got {other:?}"),
    }
}

#[tokio::test]
async fn llm_node_surfaces_provider_error_status_and_body() {
    let transport = FakeTransport::new(|_| {
        Ok(UpstreamResponse {
            status: 429,
            body: Box::new(FakeBody::new(vec![b"rate limited".to_vec()])),
        })
    });
    let mut ctx = ExecutionContext::new("wf-transport".into(), "run-3".into(), lanes(None));
    ctx.upstream_transport = Some(transport);

    let rt = NodeRuntime::new(plan("openai_chat", false));
    let err = rt
        .execute(&ctx, messages_input())
        .await
        .expect_err("non-2xx must fail");
    let message = err.to_string();
    assert!(
        message.contains("provider returned 429: rate limited"),
        "unexpected error: {message}"
    );
}

#[tokio::test]
async fn llm_node_maps_transport_request_failure() {
    let transport = FakeTransport::new(|_| Err(TransportError::Request("boom".into())));
    let mut ctx = ExecutionContext::new("wf-transport".into(), "run-4".into(), lanes(None));
    ctx.upstream_transport = Some(transport);

    let rt = NodeRuntime::new(plan("openai_chat", false));
    let err = rt
        .execute(&ctx, messages_input())
        .await
        .expect_err("transport failure must fail");
    let message = err.to_string();
    assert!(
        message.contains("upstream request failed: boom"),
        "unexpected error: {message}"
    );
}
