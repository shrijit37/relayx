//! Admin HTTP adapter.
//!
//! Exposes `/healthz`, `/ready`, `/metrics`, and — when workflow execution is
//! configured — `/validate`, `/publish`, and `/run`. Request parsing, auth,
//! and HTTP/SSE framing live here; orchestration delegates to
//! `crate::application` use cases.

mod run;

use std::sync::Arc;

use axum::extract::State;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use metrics_exporter_prometheus::PrometheusHandle;
use workflow_runtime::RuntimeSnapshot;

use crate::application::publication::{PublicationState, WireSnapshot};
use crate::application::run::WorkflowRunner;

/// Shared state for admin handlers.
#[derive(Clone)]
struct AdminState {
    metrics_handle: PrometheusHandle,
    workflows: Option<Arc<AdminWorkflows>>,
    api_key: Option<String>,
}

/// Workflow execution dependencies injected by the composition root.
struct AdminWorkflows {
    publication: Arc<PublicationState>,
    runner: WorkflowRunner,
}

/// Validate `Authorization: Bearer <key>` against the configured key.
/// Returns `Err(StatusCode)` on failure; `Ok(())` if valid or unconfigured.
fn check_auth(
    headers: &http::HeaderMap,
    expected: &Option<String>,
) -> Result<(), http::StatusCode> {
    if let Some(expected) = expected {
        let provided = headers
            .get(http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.strip_prefix("Bearer "));
        if provided != Some(expected.as_str()) {
            return Err(http::StatusCode::UNAUTHORIZED);
        }
    }
    Ok(())
}

fn auth_error_response(status: http::StatusCode) -> axum::response::Response {
    (
        status,
        axum::Json(serde_json::json!({
            "status": "error",
            "error": "invalid or missing API key"
        })),
    )
        .into_response()
}

fn workflows_not_configured_response() -> axum::response::Response {
    axum::Json(serde_json::json!({
        "status": "error",
        "error": "workflow execution not configured"
    }))
    .into_response()
}

/// Shared envelope builder for both /publish and /validate: renders the
/// real versioned plan identity (workflow_id / plan_hash / snapshot
/// version) so no handler re-implements the response shape (review).
fn plan_response(status: &str, snapshot: &Arc<RuntimeSnapshot>) -> axum::Json<serde_json::Value> {
    let plans: serde_json::Value = snapshot
        .workflow_ids()
        .map(|id| {
            serde_json::json!({
                "workflow_id": id,
                "plan_hash": snapshot.plan_hash_for(id).unwrap_or_default(),
                "version": snapshot.version(),
            })
        })
        .collect();
    axum::Json(serde_json::json!({
        "status": status,
        "snapshot_version": snapshot.version(),
        "workflows": plans,
    }))
}

async fn publish(
    State(state): State<AdminState>,
    headers: http::HeaderMap,
    axum::Json(wire): axum::Json<WireSnapshot>,
) -> impl axum::response::IntoResponse {
    if let Err(status) = check_auth(&headers, &state.api_key) {
        return auth_error_response(status);
    }

    let Some(workflows) = state.workflows.as_ref() else {
        return workflows_not_configured_response();
    };

    match workflows.publication.publish_workflows(wire) {
        Ok(snapshot) => plan_response("published", &snapshot).into_response(),
        Err(e) => axum::Json(serde_json::json!({
            "status": "error",
            "error": e
        }))
        .into_response(),
    }
}

async fn validate(
    State(state): State<AdminState>,
    headers: http::HeaderMap,
    axum::Json(wire): axum::Json<WireSnapshot>,
) -> impl axum::response::IntoResponse {
    if let Err(status) = check_auth(&headers, &state.api_key) {
        return auth_error_response(status);
    }

    let Some(workflows) = state.workflows.as_ref() else {
        return workflows_not_configured_response();
    };

    // Compile-only: the active runtime is never mutated.
    match workflows.publication.validate_workflows(&wire) {
        Ok(snapshot) => plan_response("validated", &snapshot).into_response(),
        Err(e) => axum::Json(serde_json::json!({
            "status": "error",
            "error": e
        }))
        .into_response(),
    }
}

async fn metrics(State(state): State<AdminState>) -> impl axum::response::IntoResponse {
    (
        [(http::header::CONTENT_TYPE, "text/plain; version=0.0.4")],
        state.metrics_handle.render(),
    )
}

fn build_router(state: AdminState, with_workflows: bool) -> axum::Router {
    let mut router = axum::Router::new()
        .route(
            "/healthz",
            get(|| async {
                axum::Json(serde_json::json!({
                    "status": "ok",
                    "service": "relay-gateway"
                }))
            }),
        )
        .route(
            "/ready",
            get(|| async { axum::Json(serde_json::json!({ "status": "ready" })) }),
        )
        .route("/metrics", get(metrics));
    if with_workflows {
        router = router
            .route("/validate", post(validate))
            .route("/publish", post(publish))
            .route("/run", post(run::run));
    }
    router.with_state(state)
}

/// Admin router for pure-proxy deployments (health, ready, metrics only).
///
/// Accepts `api_key` for signature consistency with [`router_with_workflows`];
/// this router exposes no mutating endpoints, so the key is not enforced here.
pub fn router(handle: PrometheusHandle, _api_key: Option<String>) -> axum::Router {
    build_router(
        AdminState {
            metrics_handle: handle,
            workflows: None,
            api_key: None,
        },
        false,
    )
}

/// Admin router that also exposes snapshot validation/publication and
/// workflow `/run`.
///
/// `api_key`: when `Some`, mutating endpoints (`/publish`, `/validate`,
/// `/run`) require `Authorization: Bearer <key>`. Read-only endpoints
/// (`/healthz`, `/ready`, `/metrics`) are always unauthenticated.
pub fn router_with_workflows(
    handle: PrometheusHandle,
    publication: Arc<PublicationState>,
    runner: WorkflowRunner,
    api_key: Option<String>,
) -> axum::Router {
    let state = AdminState {
        metrics_handle: handle,
        workflows: Some(Arc::new(AdminWorkflows {
            publication,
            runner,
        })),
        api_key,
    };
    build_router(state, true)
}
