//! Admin workflow run use case.
//!
//! Resolves the ACTIVE published plan, executes it through the gateway ↔
//! runtime bridge with the shared upstream transport, and produces
//! application-level results (a buffered envelope or a stream of canonical
//! run events). HTTP parsing, auth, and SSE wire framing stay in the admin
//! adapter.

use std::sync::Arc;
use std::time::Duration;

use http::StatusCode;
use workflow_runtime::{RuntimeSnapshot, TokenSink, UpstreamTransport, execution::ExecutionPlan};

use crate::application::publication::PublicationState;
use crate::errors::GatewayError;

/// Hard deadline for admin-triggered runs — prevents orphaned workflow
/// executions from running indefinitely.
const ADMIN_RUN_TIMEOUT: Duration = Duration::from_secs(120);

/// Application-level events produced by a streaming run.
#[derive(Debug)]
pub enum RunStreamEvent {
    /// Canonical text delta from the LLM.
    Token(String),
    /// Completed run envelope (`done` event payload).
    Done(serde_json::Value),
    /// Run failed (`error` event payload).
    Error(String),
}

/// A validated run request bound to the active published plan.
pub struct PreparedRun {
    /// Request correlation id.
    pub request_id: String,
    /// Workflow id being executed.
    pub workflow_id: String,
    /// ACTIVE workflow version the snapshot plan was compiled from.
    pub workflow_version: u64,
    /// Snapshot version that supplied the plan.
    pub snapshot_version: u64,
    /// Deterministic plan hash.
    pub plan_hash: String,
    /// Active runtime snapshot (kept alive for the run).
    pub snapshot: Arc<RuntimeSnapshot>,
    /// Compiled plan to execute.
    pub plan: Arc<ExecutionPlan>,
    /// JSON request body encoded for the runtime.
    pub body: bytes::Bytes,
}

impl PreparedRun {
    /// Build the common run envelope payload for `output`.
    pub fn envelope(&self, output: serde_json::Value) -> serde_json::Value {
        serde_json::json!({
            "request_id": self.request_id,
            "workflow_id": self.workflow_id,
            "workflow_version": self.workflow_version,
            "snapshot_version": self.snapshot_version,
            "plan_hash": self.plan_hash,
            "output": output,
        })
    }
}

/// Executes published workflows for the admin `/run` contract.
#[derive(Clone)]
pub struct WorkflowRunner {
    publication: Option<Arc<PublicationState>>,
    transport: Arc<dyn UpstreamTransport>,
}

impl WorkflowRunner {
    /// Create a runner over the shared publication state and upstream
    /// transport (both injected by the composition root).
    pub fn new(
        publication: Option<Arc<PublicationState>>,
        transport: Arc<dyn UpstreamTransport>,
    ) -> Self {
        Self {
            publication,
            transport,
        }
    }

    /// Resolve the active snapshot/plan and encode the run request.
    ///
    /// A request for a workflow that is not in the snapshot (unpublished or
    /// unknown) is a 404; a missing runtime is a configuration error.
    pub fn prepare(
        &self,
        workflow_id: &str,
        body: &serde_json::Value,
    ) -> Result<PreparedRun, GatewayError> {
        let publication = self
            .publication
            .as_ref()
            .ok_or_else(|| GatewayError::Internal("workflow execution not configured".into()))?;
        let snapshot = publication
            .snapshot()
            .ok_or_else(|| GatewayError::Internal("no published snapshot".into()))?;
        let plan = snapshot.get_plan(workflow_id).cloned().ok_or_else(|| {
            GatewayError::InvalidRequest {
                status: StatusCode::NOT_FOUND,
                message: format!("no published workflow named '{workflow_id}'"),
            }
        })?;

        // Encode the JSON body exactly as `workflow_route_request` does so the
        // run path observes identical bytes.
        let body_bytes: bytes::Bytes = serde_json::to_vec(body)
            .map_err(|e| GatewayError::InvalidRequest {
                status: StatusCode::BAD_REQUEST,
                message: format!("invalid request body json: {e}"),
            })?
            .into();

        Ok(PreparedRun {
            request_id: uuid::Uuid::new_v4().to_string(),
            workflow_id: workflow_id.to_owned(),
            workflow_version: snapshot.workflow_version_for(workflow_id).unwrap_or(0),
            snapshot_version: snapshot.version(),
            plan_hash: snapshot
                .plan_hash_for(workflow_id)
                .unwrap_or_default()
                .to_owned(),
            snapshot,
            plan,
            body: body_bytes,
        })
    }

    /// Execute the prepared run and return the complete buffered response
    /// envelope, or map a runtime failure through the gateway error type.
    pub async fn run_buffered(
        &self,
        prepared: PreparedRun,
    ) -> Result<serde_json::Value, GatewayError> {
        let envelope = self
            .execute(&prepared, None, tokio_util::sync::CancellationToken::new())
            .await?;
        // Convert the common envelope to the buffered HTTP response shape.
        let mut response = envelope;
        if let Some(obj) = response.as_object_mut() {
            obj.insert(
                "status".to_owned(),
                serde_json::Value::String("ok".to_owned()),
            );
        }
        Ok(response)
    }

    /// Start a streaming run. Returns a receiver of application-level events
    /// (`Token`, then terminal `Done` or `Error`).
    ///
    /// Dropping the receiver (e.g. the HTTP client disconnected) cancels the
    /// in-flight workflow execution and upstream provider request.
    pub fn start_streaming(
        &self,
        prepared: PreparedRun,
    ) -> tokio::sync::mpsc::Receiver<RunStreamEvent> {
        let (tx, rx) = tokio::sync::mpsc::channel::<RunStreamEvent>(64);
        let runner = self.clone();
        let cancel = tokio_util::sync::CancellationToken::new();
        let cancel_run = cancel.clone();

        tokio::spawn(async move {
            let token_sink: Arc<dyn TokenSink> = Arc::new(ChannelTokenSink { tx: tx.clone() });
            let result = tokio::select! {
                r = runner.execute(&prepared, Some(token_sink), cancel_run) => r,
                _ = tx.closed() => {
                    cancel.cancel();
                    return;
                }
            };
            let event = match result {
                Ok(envelope) => RunStreamEvent::Done(envelope),
                Err(e) => RunStreamEvent::Error(e.to_string()),
            };
            let _ = tx.send(event).await;
        });

        rx
    }

    /// Execute the prepared plan and return the common run envelope.
    async fn execute(
        &self,
        prepared: &PreparedRun,
        token_sink: Option<Arc<dyn TokenSink>>,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<serde_json::Value, GatewayError> {
        let extension_registry = self
            .publication
            .as_ref()
            .and_then(|publication| publication.current_extensions());
        let deadline = Some(tokio::time::Instant::now() + ADMIN_RUN_TIMEOUT);

        let response = crate::execution::execute_workflow(
            &prepared.snapshot,
            &prepared.plan,
            prepared.body.clone(),
            &prepared.workflow_id,
            &prepared.request_id,
            self.transport.clone(),
            None,
            deadline,
            token_sink,
            cancel,
            extension_registry,
        )
        .await?;

        let body_bytes = http_body_util::BodyExt::collect(response.into_body())
            .await
            .map_err(|e| GatewayError::Internal(format!("failed to read workflow output: {e}")))?
            .to_bytes();
        let output: serde_json::Value = serde_json::from_slice(&body_bytes).map_err(|e| {
            GatewayError::Internal(format!("workflow returned non-JSON output: {e}"))
        })?;
        Ok(prepared.envelope(output))
    }
}

/// Token sink that forwards canonical deltas into the run's event channel.
struct ChannelTokenSink {
    tx: tokio::sync::mpsc::Sender<RunStreamEvent>,
}

#[async_trait::async_trait]
impl TokenSink for ChannelTokenSink {
    async fn emit_token(&self, delta: &str) {
        let _ = self.tx.send(RunStreamEvent::Token(delta.to_owned())).await;
    }
}
