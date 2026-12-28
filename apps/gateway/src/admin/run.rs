//! Admin `/run` handler and SSE event framing.
//!
//! This is the HTTP adapter around the workflow run use case: it parses the
//! request/query, enforces admin auth, delegates to `WorkflowRunner`, and
//! formats the returned application events as SSE wire bytes.

use axum::extract::State;
use axum::response::IntoResponse;
use http::{HeaderMap, StatusCode};
use tokio_stream::StreamExt as _;

use super::{AdminState, check_auth};
use crate::application::run::RunStreamEvent;
use crate::errors::GatewayError;

/// Run payload from the control plane: the workflow id + the raw JSON
/// request body fed to the workflow's Input node.
#[derive(serde::Deserialize)]
pub(crate) struct RunRequest {
    workflow_id: String,
    body: serde_json::Value,
}

/// Execute a workflow from the CURRENT published snapshot (compile-time
/// validation, never a live draft).
///
/// With `?stream=true` the response is `text/event-stream`: `token`
/// events carry text deltas as they arrive from the upstream provider,
/// followed by a final `done` event with the complete envelope (or an
/// `error` event on failure).
pub(crate) async fn run(
    State(state): State<AdminState>,
    headers: HeaderMap,
    req_uri: axum::http::Uri,
    axum::Json(req): axum::Json<RunRequest>,
) -> Result<axum::response::Response, GatewayError> {
    // Parse ?stream=true from the query string (URL-decode safe).
    let stream = req_uri
        .query()
        .map(|q| {
            url::form_urlencoded::parse(q.as_bytes())
                .any(|(k, v)| k == "stream" && (v == "true" || v == "1"))
        })
        .unwrap_or(false);

    if check_auth(&headers, &state.api_key).is_err() {
        return Err(GatewayError::InvalidRequest {
            status: StatusCode::UNAUTHORIZED,
            message: "invalid or missing API key".into(),
        });
    }

    let Some(workflows) = state.workflows.as_ref() else {
        return Err(GatewayError::Internal(
            "workflow execution not configured".into(),
        ));
    };
    let prepared = workflows.runner.prepare(&req.workflow_id, &req.body)?;

    if stream {
        let events = workflows.runner.start_streaming(prepared);
        let stream = tokio_stream::wrappers::ReceiverStream::new(events)
            .map(|event| Ok::<_, std::io::Error>(format_run_event(event)));
        let body = axum::body::Body::from_stream(stream);
        axum::response::Response::builder()
            .status(200)
            .header(http::header::CONTENT_TYPE, "text/event-stream")
            .header(http::header::CACHE_CONTROL, "no-cache")
            .body(body)
            .map_err(|e| GatewayError::Internal(format!("failed to build SSE response: {e}")))
    } else {
        let envelope = workflows.runner.run_buffered(prepared).await?;
        Ok(axum::Json(envelope).into_response())
    }
}

/// Format one application run event as an SSE frame.
fn format_run_event(event: RunStreamEvent) -> bytes::Bytes {
    let wire = match event {
        RunStreamEvent::Token(delta) => format_token_event(&delta),
        RunStreamEvent::Done(envelope) => {
            protocol_core::sse::format_sse_event(&envelope.to_string(), Some("done"))
        }
        RunStreamEvent::Error(message) => {
            let err = serde_json::json!({ "error": message });
            protocol_core::sse::format_sse_event(&err.to_string(), Some("error"))
        }
    };
    bytes::Bytes::from(wire)
}

/// Format one token delta as an SSE `token` event.
///
/// Inlines the SSE wire format directly: pre-formatting avoids a
/// `serde_json::json!` + `to_string()` + `Bytes` allocation per token.
fn format_token_event(delta: &str) -> Vec<u8> {
    // Worst case: every byte is escaped (\u00XX) → 6 bytes, plus
    // the fixed SSE framing overhead of ~30 bytes.
    let mut wire = Vec::with_capacity(delta.len() * 6 + 32);
    wire.extend_from_slice(b"event: token\ndata: {\"delta\":\"");
    for byte in delta.bytes() {
        match byte {
            b'"' => wire.extend_from_slice(b"\\\""),
            b'\\' => wire.extend_from_slice(b"\\\\"),
            b'\n' => wire.extend_from_slice(b"\\n"),
            b'\r' => wire.extend_from_slice(b"\\r"),
            b'\t' => wire.extend_from_slice(b"\\t"),
            b if b < 0x20 => {
                // Control characters: \u00XX (4 hex digits, no ambiguity).
                wire.extend_from_slice(format!("\\u{:04x}", b).as_bytes());
            }
            b => wire.push(b),
        }
    }
    wire.extend_from_slice(b"\"}\n\n");
    wire
}

#[cfg(test)]
mod tests {
    use super::{RunStreamEvent, format_run_event, format_token_event};

    #[test]
    fn token_event_escapes_json_and_control_chars() {
        let wire = format_token_event("a\"b\\c\nd\te\x01");
        let rendered = match String::from_utf8(wire) {
            Ok(s) => s,
            Err(e) => panic!("formatted token event is not utf8: {e}"),
        };
        assert_eq!(
            rendered,
            "event: token\ndata: {\"delta\":\"a\\\"b\\\\c\\nd\\te\\u0001\"}\n\n"
        );
    }

    #[test]
    fn done_event_carries_envelope_as_sse_data() {
        let wire = format_run_event(RunStreamEvent::Done(serde_json::json!({
            "workflow_id": "wf",
            "output": {"ok": true}
        })));
        let rendered = match String::from_utf8(wire.to_vec()) {
            Ok(s) => s,
            Err(e) => panic!("formatted done event is not utf8: {e}"),
        };
        assert!(rendered.starts_with("event: done\ndata: "));
        assert!(rendered.ends_with("\n\n"));
        assert!(rendered.contains("\"workflow_id\":\"wf\""));
    }
}
