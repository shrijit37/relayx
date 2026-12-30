//! Admin adapter / application use-case / composition boundary tests.
//!
//! Pins the gateway's composition contract:
//! - the `/run` use case executes through the transport injected by the
//!   composition root (no per-request HTTP client construction)
//! - `composition::compose` wires the shared client/transport into the admin
//!   router so published LLM workflows reach the provider through it
//! - missing configuration, missing snapshot, and unknown workflows map to the
//!   expected application errors
//! - pure-proxy composition exposes no workflow routes
//! - `server` no longer depends on `proxy` (the module cycle is broken)

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use axum::body::Body;
use http::{Request, StatusCode};
use http_body_util::BodyExt;
use mock_upstream::{MockConfig, MockMode, spawn_mock};
use relay_gateway::application::publication::{
    PublicationState, WireLane, WireSnapshot, WireWorkflow,
};
use relay_gateway::application::run::WorkflowRunner;
use relay_gateway::composition;
use relay_gateway::config::GatewayConfig;
use relay_gateway::credentials::{EnvCredentialProvider, SharedCredentialProvider};
use relay_gateway::errors::GatewayError;
use relay_gateway::lanes::HyperPoolBuilder;
use relay_gateway::observability;
use tower::ServiceExt;
use workflow_runtime::{
    InMemoryPublisher, TransportError, UpstreamBody, UpstreamRequest, UpstreamResponse,
    UpstreamTransport,
};
use workflow_schema::*;

fn openai_json_body() -> &'static str {
    r#"{
        "id": "chatcmpl-composition",
        "object": "chat.completion",
        "created": 0,
        "model": "test-model",
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": "hello from injected transport"},
            "finish_reason": "stop"
        }],
        "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
    }"#
}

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

fn llm_workflow() -> Workflow {
    Workflow {
        id: "llm-wf".into(),
        name: "llm".into(),
        version: 3,
        nodes: vec![
            input_node(),
            Node {
                id: "llm".into(),
                kind: NodeKind::Llm,
                config: NodeConfig::Llm(LlmConfig {
                    protocol: None,
                    model: Some("test-model".into()),
                    temperature: None,
                    max_tokens: None,
                    stream: false,
                    lane_id: Some("mock".into()),
                }),
                inputs: vec![PortDef {
                    name: "in".into(),
                    port_type: PortType::Message,
                }],
                outputs: vec![PortDef {
                    name: "out".into(),
                    port_type: PortType::Message,
                }],
            },
            output_node(),
        ],
        edges: vec![
            Edge {
                source_node: "in".into(),
                source_port: "out".into(),
                target_node: "llm".into(),
                target_port: "in".into(),
                condition: None,
            },
            Edge {
                source_node: "llm".into(),
                source_port: "out".into(),
                target_node: "out".into(),
                target_port: "in".into(),
                condition: None,
            },
        ],
    }
}

fn test_credentials(vars: HashMap<String, String>) -> SharedCredentialProvider {
    Arc::new(EnvCredentialProvider::from_vars(vars))
}

fn publication_with_llm_workflow(
    base_url: &str,
    snapshot_version: u64,
    credential_ref: Option<&str>,
    credentials: SharedCredentialProvider,
) -> Arc<PublicationState> {
    let publication = Arc::new(PublicationState::new(
        Arc::new(InMemoryPublisher::new()),
        Default::default(),
        Box::new(HyperPoolBuilder::new(Duration::from_secs(90), 16)),
        credentials,
    ));
    let wire = WireSnapshot {
        snapshot_version,
        extensions: vec![],
        workflows: vec![WireWorkflow {
            id: "llm-wf".into(),
            workflow: llm_workflow(),
            version: 3,
            lanes: HashMap::from([(
                "mock".into(),
                WireLane {
                    base_url: base_url.into(),
                    credential_ref: credential_ref.map(str::to_owned),
                },
            )]),
        }],
    };
    publication
        .publish_workflows(wire)
        .expect("publish llm workflow");
    publication
}

struct StaticBody {
    bytes: Vec<u8>,
}

#[async_trait]
impl UpstreamBody for StaticBody {
    async fn collect(&mut self) -> Result<Vec<u8>, TransportError> {
        Ok(self.bytes.clone())
    }

    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, TransportError> {
        Ok(None)
    }
}

struct SpyTransport {
    calls: Arc<AtomicUsize>,
    body: Vec<u8>,
}

#[async_trait]
impl UpstreamTransport for SpyTransport {
    async fn send(&self, _request: UpstreamRequest) -> Result<UpstreamResponse, TransportError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(UpstreamResponse {
            status: 200,
            body: Box::new(StaticBody {
                bytes: self.body.clone(),
            }),
        })
    }
}

fn server_config() -> (GatewayConfig, Arc<relay_gateway::config::ConfigSnapshot>) {
    let raw = GatewayConfig::from_toml_str(
        r#"
snapshot_version = 1

[server]
listen = "127.0.0.1:0"
admin_listen = "127.0.0.1:0"
total_timeout_ms = 5000
graceful_shutdown_ms = 500

[[routes]]
id = "workflow-route"
path_prefix = "/v1/workflow"
methods = ["POST"]
workflow_id = "llm-wf"
"#,
    )
    .expect("valid composition config");
    let compiled = Arc::new(raw.compile().expect("config compiles"));
    (raw, compiled)
}

fn run_request() -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri("/run")
        .header("content-type", "application/json")
        .body(Body::from(
            r#"{"workflow_id":"llm-wf","body":{"messages":[{"role":"user","content":"hi"}]}}"#,
        ))
        .expect("build run request")
}

#[tokio::test]
async fn runner_executes_prepared_run_on_injected_transport() {
    let calls = Arc::new(AtomicUsize::new(0));
    let transport = Arc::new(SpyTransport {
        calls: calls.clone(),
        body: openai_json_body().as_bytes().to_vec(),
    });
    let publication = publication_with_llm_workflow(
        "http://127.0.0.1:1",
        7,
        None,
        test_credentials(HashMap::new()),
    );
    let runner = WorkflowRunner::new(Some(publication), transport);

    let prepared = runner
        .prepare(
            "llm-wf",
            &serde_json::json!({
                "messages": [{"role": "user", "content": "hi"}]
            }),
        )
        .expect("prepare run");
    assert_eq!(prepared.workflow_id, "llm-wf");
    assert_eq!(prepared.workflow_version, 3);
    assert_eq!(prepared.snapshot_version, 7);
    assert!(!prepared.plan_hash.is_empty());

    let envelope = runner
        .run_buffered(prepared)
        .await
        .expect("buffered run succeeds");
    assert_eq!(envelope["status"], "ok");
    assert_eq!(envelope["workflow_id"], "llm-wf");
    assert_eq!(envelope["workflow_version"], 3);
    assert_eq!(envelope["snapshot_version"], 7);
    let rendered = envelope["output"].to_string();
    assert!(
        rendered.contains("hello from injected transport"),
        "unexpected run output: {rendered}"
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "the injected transport must handle the run — no hidden per-request client"
    );
}

#[tokio::test]
async fn runner_prepare_maps_configuration_and_not_found_errors() {
    let transport = Arc::new(SpyTransport {
        calls: Arc::new(AtomicUsize::new(0)),
        body: openai_json_body().as_bytes().to_vec(),
    });

    let unconfigured = WorkflowRunner::new(None, transport.clone());
    match unconfigured.prepare("llm-wf", &serde_json::json!({})) {
        Err(GatewayError::Internal(msg)) => {
            assert!(
                msg.contains("not configured"),
                "unexpected unconfigured error: {msg}"
            );
        }
        _ => panic!("expected Internal(not configured) when no publication exists"),
    }

    let empty = Arc::new(PublicationState::new(
        Arc::new(InMemoryPublisher::new()),
        Default::default(),
        Box::new(HyperPoolBuilder::new(Duration::from_secs(90), 16)),
        Arc::new(relay_gateway::credentials::EnvCredentialProvider::from_env()),
    ));
    let no_snapshot = WorkflowRunner::new(Some(empty), transport.clone());
    match no_snapshot.prepare("llm-wf", &serde_json::json!({})) {
        Err(GatewayError::Internal(msg)) => {
            assert!(
                msg.contains("no published snapshot"),
                "unexpected empty-snapshot error: {msg}"
            );
        }
        _ => panic!("expected Internal(no published snapshot) before any publish"),
    }

    let publication = publication_with_llm_workflow(
        "http://127.0.0.1:1",
        1,
        None,
        test_credentials(HashMap::new()),
    );
    let runner = WorkflowRunner::new(Some(publication), transport);
    match runner.prepare("missing-wf", &serde_json::json!({})) {
        Err(GatewayError::InvalidRequest { status, message }) => {
            assert_eq!(status, StatusCode::NOT_FOUND);
            assert!(
                message.contains("missing-wf"),
                "unexpected message: {message}"
            );
        }
        _ => panic!("expected InvalidRequest/404 for an unpublished workflow"),
    }
}

#[tokio::test]
async fn compose_admin_run_uses_shared_upstream_client() {
    let mock = spawn_mock(MockConfig {
        mode: MockMode::Json,
        json_body: openai_json_body().into(),
        ..Default::default()
    })
    .await
    .expect("spawn mock upstream");
    let lane_url = format!("http://{}", mock.addr);

    let credentials = test_credentials(HashMap::from([(
        "COMPOSED_KEY".into(),
        "sk-composed-secret".into(),
    )]));
    let publication =
        publication_with_llm_workflow(&lane_url, 11, Some("env:COMPOSED_KEY"), credentials.clone());
    let (raw, compiled) = server_config();
    let metrics_handle = observability::install_metrics().expect("install metrics recorder");
    let wiring = composition::compose(
        compiled,
        raw.server(),
        metrics_handle,
        None,
        Some(publication),
        credentials,
    );

    let response = wiring
        .admin_router
        .clone()
        .oneshot(run_request())
        .await
        .expect("admin /run response");
    assert_eq!(response.status(), StatusCode::OK);
    let body = response
        .into_body()
        .collect()
        .await
        .expect("read admin response body")
        .to_bytes();
    let envelope: serde_json::Value = serde_json::from_slice(&body).expect("run envelope JSON");
    assert_eq!(envelope["status"], "ok");
    assert_eq!(envelope["workflow_id"], "llm-wf");
    assert_eq!(envelope["workflow_version"], 3);
    assert_eq!(envelope["snapshot_version"], 11);
    assert!(
        envelope["output"]
            .to_string()
            .contains("hello from injected transport"),
        "unexpected composed run output: {}",
        envelope["output"]
    );
    assert!(
        mock.state.requests_served.load(Ordering::Relaxed) >= 1,
        "the composed admin run must reach the mock provider through the shared client"
    );
    let headers = mock
        .state
        .last_request_headers
        .lock()
        .expect("headers lock")
        .clone()
        .expect("mock captured headers");
    assert_eq!(
        headers.get("authorization").map(|v| v.as_str()),
        Some("Bearer sk-composed-secret"),
        "the composed shared transport resolves the lane's opaque credential reference"
    );
}

#[tokio::test]
async fn compose_without_publication_exposes_no_workflow_routes() {
    let (raw, compiled) = server_config();
    let metrics_handle = observability::install_metrics().expect("install metrics recorder");
    let wiring = composition::compose(
        compiled,
        raw.server(),
        metrics_handle,
        None,
        None,
        test_credentials(HashMap::new()),
    );

    let health = Request::builder()
        .uri("/healthz")
        .body(Body::empty())
        .expect("build health request");
    let response = wiring
        .admin_router
        .clone()
        .oneshot(health)
        .await
        .expect("health response");
    assert_eq!(response.status(), StatusCode::OK);

    let response = wiring
        .admin_router
        .clone()
        .oneshot(run_request())
        .await
        .expect("run response");
    assert_eq!(
        response.status(),
        StatusCode::NOT_FOUND,
        "pure-proxy deployments must not expose workflow admin routes"
    );
}

#[test]
fn server_and_proxy_modules_do_not_depend_on_each_other() {
    let server = include_str!("../src/server/mod.rs");
    let proxy = include_str!("../src/proxy/mod.rs");
    assert!(
        !server.contains("crate::proxy"),
        "server must not depend on proxy; compose wires the proxy router"
    );
    assert!(
        !proxy.contains("crate::server"),
        "proxy must consume AppState from state.rs, not server"
    );
}
