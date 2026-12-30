//! LLM node — calls an LLM provider via the protocol engine.
//!
//! Resolution path:
//!
//! ```text
//! LLM Node
//!    ↓
//! resolve configuration
//!    ↓
//! resolve lane
//!    ↓
//! ProtocolEngine
//!    ↓
//! HTTP POST to provider
//! ```
//!
//! The node builds a canonical request from its configuration and input
//! messages, encodes it to the target protocol, sends it over the lane's
//! connection pool, decodes the response through the protocol engine, and
//! returns the canonical response as JSON.

use std::sync::Arc;

use crate::context::{ExecutionContext, TokenSink};
use crate::error::NodeError;
use crate::nodes::{NodeInput, NodeOutput, RuntimeValue};
use crate::transport::{
    TransportError, UpstreamBody, UpstreamRequest, UpstreamResponse, UpstreamTransport,
};
use protocol_core::canonical::{CanonicalRequest, Protocol};
use workflow_schema::LlmConfig;

/// Execute an LLM node — sends a real request to the provider via HTTP.
pub async fn execute(
    config: &LlmConfig,
    ctx: &ExecutionContext,
    input: NodeInput,
) -> Result<NodeOutput, NodeError> {
    let protocol =
        resolve_protocol(config).ok_or_else(|| NodeError::Internal("unknown protocol".into()))?;
    let model = config.model.clone().unwrap_or_else(|| "default".into());

    // A lane-less LLM node is valid only when the registry has exactly one
    // lane (that lane is the unambiguous default). `None` with 0 or many
    // lanes is a configuration error, not a surprise "default" lookup.
    let lane_id = resolve_lane_id(config, ctx)?;

    // Resolve the lane.
    let lane = ctx
        .lane_registry
        .get(&lane_id)
        .ok_or_else(|| NodeError::Internal(format!("lane not found: {lane_id}")))?;

    // Resolve the transport adapter (per-lane pool or shared fallback).
    let transport = resolve_transport(ctx, &lane_id)?;

    tracing::debug!(
        node_id = %ctx.node_id,
        protocol = ?protocol,
        model = %model,
        lane = %lane_id,
        "LLM node executing"
    );

    // Build a canonical request from the input.
    let mut canonical = build_canonical_request(config, protocol, model, &input.value)?;
    canonical.stream = config.stream;

    // Encode to the target protocol wire format using the protocol engine.
    let target_protocol = protocol_target(&protocol);
    let wire = protocol_core::engine::encode_request(target_protocol, &canonical)?;

    // Build the transport request.
    let req = build_upstream_request(wire, lane, target_protocol)?;

    // Send the request with timeout and cancellation support.
    let response = send_request_with_timeout(
        transport.as_ref(),
        req,
        ctx.deadline,
        ctx.default_timeout,
        &ctx.cancel_token,
    )
    .await?;

    if response.is_success() {
        let canonical_response = decode_response_body(
            response,
            &ctx.cancel_token,
            ctx.deadline,
            target_protocol,
            config.stream,
            ctx.token_sink.clone(),
        )
        .await?;

        tracing::debug!(
            node_id = %ctx.node_id,
            response_id = %canonical_response.id,
            model = %canonical_response.model,
            content_blocks = canonical_response.content.len(),
            "LLM node received response"
        );

        // Serialize the canonical response as JSON.
        let json = serde_json::to_value(&canonical_response)
            .map_err(|e| NodeError::Internal(format!("failed to serialize response: {e}")))?;

        Ok(NodeOutput::message(RuntimeValue::Json(json)))
    } else {
        // The admin /run handler reliably sends a terminal `error` SSE event
        // for any Err, so the node layer must NOT emit its own duplicate.
        Err(handle_error_response(response).await)
    }
}

/// Resolve the protocol from configuration.
fn resolve_protocol(config: &LlmConfig) -> Option<Protocol> {
    config
        .protocol
        .as_deref()
        .and_then(|p| match p {
            "openai_chat" | "openai_chat_completions" => Some(Protocol::OpenAiChatCompletions),
            "anthropic" | "anthropic_messages" => Some(Protocol::AnthropicMessages),
            "openai_responses" => Some(Protocol::OpenAiResponses),
            _ => None,
        })
        .or(Some(Protocol::OpenAiChatCompletions))
}

/// The protocol the provider (target) speaks.
fn protocol_target(source: &Protocol) -> Protocol {
    *source
}

/// Resolve the lane ID from configuration or registry.
fn resolve_lane_id(config: &LlmConfig, ctx: &ExecutionContext) -> Result<String, NodeError> {
    match config.lane_id.clone() {
        Some(id) => Ok(id),
        None => {
            let ids: Vec<&String> = ctx.lane_registry.iter().map(|(id, _)| id).collect();
            match ids.as_slice() {
                [single] => Ok((*single).clone()),
                [] => Err(NodeError::Internal(
                    "LLM node has no lane_id and no lane is registered".into(),
                )),
                _ => Err(NodeError::Internal(format!(
                    "LLM node has no lane_id but {} lanes exist; a lane_id is required",
                    ids.len()
                ))),
            }
        }
    }
}

/// Resolve the transport adapter for a given lane.
fn resolve_transport(
    ctx: &ExecutionContext,
    lane_id: &str,
) -> Result<Arc<dyn UpstreamTransport>, NodeError> {
    // Prefer the lane-bound connection pool (per-lane isolation); fall back to
    // the shared transport (Phase-1 single-pool deployments).
    match ctx
        .lane_transports
        .as_ref()
        .and_then(|lt| lt.transport_for_lane(lane_id))
    {
        Some(t) => Ok(t),
        None => ctx
            .upstream_transport
            .clone()
            .ok_or_else(|| NodeError::Internal("no upstream transport configured".into())),
    }
}

/// Build a transport request for the given wire bytes, lane, and protocol.
fn build_upstream_request(
    wire: Vec<u8>,
    lane: &crate::context::LaneEntry,
    target_protocol: Protocol,
) -> Result<UpstreamRequest, NodeError> {
    let url = lane
        .base_url
        .join(target_protocol.upstream_path())
        .map_err(|e| NodeError::Internal(format!("invalid lane URL: {e}")))?;

    let mut headers = vec![("content-type".to_string(), "application/json".to_string())];
    // Anthropic requires an explicit API version header.
    if target_protocol == Protocol::AnthropicMessages {
        headers.push(("anthropic-version".into(), "2023-06-01".into()));
    }
    // Attach the lane's resolved authorization header when the lane carries
    // one (control-plane credential resolution, never in workflow JSON).
    if let Some(auth) = &lane.authorization {
        headers.push(("authorization".into(), auth.clone()));
    }

    Ok(UpstreamRequest {
        method: "POST".into(),
        url,
        headers,
        body: wire,
    })
}

/// Send an upstream request with deadline (explicit or default) and cancellation.
///
/// Uses `tokio::time::timeout` so the request is actually bounded: an
/// explicit `deadline` wins when present, otherwise `default_timeout`
/// applies. Cancellation (the browser aborts the run, or a node times out)
/// preempts both.
async fn send_request_with_timeout(
    transport: &dyn UpstreamTransport,
    req: UpstreamRequest,
    deadline: Option<tokio::time::Instant>,
    default_timeout: std::time::Duration,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<UpstreamResponse, NodeError> {
    let deadline = deadline.unwrap_or_else(|| tokio::time::Instant::now() + default_timeout);
    tokio::select! {
        result = tokio::time::timeout_at(deadline, transport.send(req)) => {
            match result {
                Ok(r) => r.map_err(|e| {
                    NodeError::Provider(protocol_core::error::ProtocolEngineError::ProviderError {
                        message: format!("upstream request failed: {e}"),
                    })
                }),
                Err(_) => Err(NodeError::Provider(protocol_core::error::ProtocolEngineError::ProviderError {
                    message: "upstream request timed out".into(),
                })),
            }
        }
        _ = cancel.cancelled() => {
            Err(NodeError::Internal("cancelled".into()))
        }
    }
}

/// Map a transport error from a buffered body read to a node error.
fn buffered_body_error(err: TransportError, read_context: &str) -> NodeError {
    match err {
        TransportError::Read(message) => NodeError::Internal(format!("{read_context}: {message}")),
        TransportError::Decode(message) | TransportError::Request(message) => {
            NodeError::Internal(message)
        }
    }
}

/// Buffer the error body of a failed response and surface it as a ProviderError.
async fn handle_error_response(mut response: UpstreamResponse) -> NodeError {
    let status = response.status;
    let body = match response.body.collect().await {
        Ok(b) => b,
        Err(e) => {
            return buffered_body_error(e, "failed to read error body");
        }
    };
    let body_text = String::from_utf8_lossy(&body).into_owned();
    NodeError::Provider(protocol_core::error::ProtocolEngineError::ProviderError {
        message: format!("provider returned {status}: {body_text}"),
    })
}

/// Decode a successful response body into a canonical response.
async fn decode_response_body(
    mut response: UpstreamResponse,
    cancel: &tokio_util::sync::CancellationToken,
    deadline: Option<tokio::time::Instant>,
    target_protocol: Protocol,
    stream: bool,
    token_sink: Option<Arc<dyn TokenSink>>,
) -> Result<protocol_core::canonical::CanonicalResponse, NodeError> {
    if stream {
        return decode_streamed_response_incremental(
            response.body,
            cancel,
            deadline,
            target_protocol,
            token_sink,
        )
        .await;
    }
    // Non-streaming: buffer the full body (transport handles gzip decoding)
    // and decode the JSON.
    let raw_bytes = response
        .body
        .collect()
        .await
        .map_err(|e| buffered_body_error(e, "failed to read response body"))?;

    // Fail closed on non-JSON output (mirrors the buffered /run path): a
    // silent null would mask corrupted upstream data.
    let json: serde_json::Value = serde_json::from_slice(&raw_bytes).map_err(|e| {
        NodeError::Provider(protocol_core::error::ProtocolEngineError::InvalidPayload {
            message: format!("invalid provider JSON response: {e}"),
        })
    })?;

    if !json.is_object() && !json.is_array() {
        return Err(NodeError::Provider(
            protocol_core::error::ProtocolEngineError::InvalidPayload {
                message: "provider returned non-object JSON response".into(),
            },
        ));
    }

    match &json {
        // A 2xx with an `error` object is a streamable protocol-level error
        // (OpenAI-style); surface it instead of treating it as success.
        serde_json::Value::Object(o) if o.contains_key("error") && o.get("error").is_some() => {
            return Err(NodeError::Provider(
                protocol_core::error::ProtocolEngineError::ProviderError {
                    message: format!("provider returned error at 2xx: {json}"),
                },
            ));
        }
        _ => {}
    }

    Ok(protocol_core::engine::decode_response_json(
        target_protocol,
        json,
    )?)
}

/// Build a canonical request from configuration and input.
fn build_canonical_request(
    config: &LlmConfig,
    protocol: Protocol,
    model: String,
    input: &RuntimeValue,
) -> Result<CanonicalRequest, NodeError> {
    // `model` is the bare provider-native id ("gpt-4o"), stored by the web
    // picker by stripping the "provider/" catalog prefix. Adapters pass it
    // through verbatim to the provider wire; a prefixed catalog key here
    // would be sent upstream and 400/404.
    // Extract messages from the input.
    let messages = extract_messages(input);

    let canonical = CanonicalRequest {
        model,
        messages,
        system: None,
        temperature: config.temperature,
        top_p: None,
        max_tokens: config.max_tokens,
        stop: vec![],
        tools: vec![],
        tool_choice: None,
        stream: false, // MVP: non-streaming; streaming is a refinement.
        response_format: None,
        metadata: None,
        extensions: protocol_core::canonical::ProviderExtensions::default(),
    };

    tracing::debug!(
        protocol = ?protocol,
        messages = canonical.messages.len(),
        model = %canonical.model,
        "LLM node built canonical request"
    );

    Ok(canonical)
}

/// Extract canonical messages from a runtime value.
fn extract_messages(input: &RuntimeValue) -> Vec<protocol_core::canonical::Message> {
    use protocol_core::canonical::{ContentBlock, Message, MessageContent, Role};

    // If the input contains a "messages" array, use it.
    if let RuntimeValue::Json(json) = input
        && let Some(messages) = json.get("messages").and_then(|m| m.as_array())
    {
        let mut parsed = Vec::new();
        for m in messages {
            let role = match m.get("role").and_then(|r| r.as_str()) {
                Some("system") => Role::System,
                Some("assistant") => Role::Assistant,
                Some("tool") => Role::Tool,
                _ => Role::User,
            };
            let content = m
                .get("content")
                .map(|c| match c {
                    serde_json::Value::String(s) => MessageContent::Text(s.clone()),
                    // Multimodal input: an array of content blocks. Preserve each
                    // typed block so downstream adapters keep the source semantics.
                    serde_json::Value::Array(blocks) => {
                        let blocks: Vec<ContentBlock> =
                            blocks.iter().filter_map(parse_content_block).collect();
                        MessageContent::Blocks(blocks)
                    }
                    other => MessageContent::Text(serde_json::to_string(other).unwrap_or_default()),
                })
                .unwrap_or_else(|| MessageContent::Text(String::new()));
            parsed.push(Message { role, content });
        }
        return parsed;
    }

    // Otherwise, treat the entire input as a user message.
    let text = input.as_text().map(|s| s.to_owned()).unwrap_or_default();
    vec![Message {
        role: Role::User,
        content: MessageContent::Text(text),
    }]
}

/// Map a JSON content block into its matching canonical variant. Unrecognized
/// block types are skipped so a partial multimodal payload degrades to the
/// blocks that can be represented, rather than failing the whole node.
fn parse_content_block(
    block: &serde_json::Value,
) -> Option<protocol_core::canonical::ContentBlock> {
    use protocol_core::canonical::{
        AudioContent, AudioSource, ContentBlock, ImageContent, ImageSource, TextContent,
    };

    let block_type = block.get("type").and_then(|t| t.as_str())?;
    match block_type {
        "text" => Some(ContentBlock::Text(TextContent {
            text: block
                .get("text")
                .and_then(|t| t.as_str())
                .unwrap_or_default()
                .to_owned(),
        })),
        "image_url" => Some(ContentBlock::Image(ImageContent {
            source: ImageSource::Url {
                url: block
                    .get("image_url")
                    .and_then(|u| u.get("url"))
                    .and_then(|u| u.as_str())
                    .unwrap_or_default()
                    .to_owned(),
                detail: block
                    .get("image_url")
                    .and_then(|u| u.get("detail"))
                    .and_then(|d| d.as_str())
                    .map(|s| s.to_owned()),
            },
        })),
        "input_image" | "image" => {
            let source = block.get("image_url").or_else(|| block.get("source"));
            let url = source.and_then(|s| s.get("url")).and_then(|u| u.as_str());
            let media_type = source
                .and_then(|s| s.get("media_type"))
                .and_then(|m| m.as_str());
            let data = source.and_then(|s| s.get("data")).and_then(|d| d.as_str());
            match (url, data) {
                (Some(url), _) => Some(ContentBlock::Image(ImageContent {
                    source: ImageSource::Url {
                        url: url.to_owned(),
                        detail: None,
                    },
                })),
                (_, Some(_)) => Some(ContentBlock::Image(ImageContent {
                    source: ImageSource::Base64 {
                        media_type: media_type.unwrap_or_default().to_owned(),
                        data: data.unwrap_or_default().to_owned(),
                    },
                })),
                _ => None,
            }
        }
        "input_audio" | "audio" => {
            let source = block.get("input_audio").or_else(|| block.get("source"));
            let data = source.and_then(|s| s.get("data")).and_then(|d| d.as_str());
            let media_type = source
                .and_then(|s| s.get("format"))
                .and_then(|f| f.as_str());
            let format = source
                .and_then(|s| s.get("format"))
                .and_then(|f| f.as_str());
            data.map(|data| {
                ContentBlock::Audio(AudioContent {
                    source: AudioSource::Base64 {
                        media_type: media_type.unwrap_or("audio/wav").to_owned(),
                        data: data.to_owned(),
                        format: format.map(|s| s.to_owned()),
                    },
                })
            })
        }
        _ => None,
    }
}

/// Incrementally decode a streamed (SSE) LLM response body into a canonical
/// response.
///
/// Reads the body frame-by-frame (bounded memory — never a full-body buffer),
/// feeding each frame through the SSE parser and folding canonical stream
/// events into a single response via protocol-core's `StreamAccumulator`.
/// Text deltas are forwarded through the optional token channel as they arrive.
/// Cancellation is checked per frame, and a frame-timeout guard bounds an
/// endless/keep-alive stream.
async fn decode_streamed_response_incremental(
    mut body: Box<dyn UpstreamBody>,
    cancel: &tokio_util::sync::CancellationToken,
    deadline: Option<tokio::time::Instant>,
    protocol: Protocol,
    token_sink: Option<Arc<dyn TokenSink>>,
) -> Result<protocol_core::canonical::CanonicalResponse, NodeError> {
    use protocol_core::sse::StreamingSseParser;
    use protocol_core::streaming::StreamAccumulator;

    let mut parser = StreamingSseParser::new();
    let mut accumulator = StreamAccumulator::new();

    loop {
        // Bound each frame wait so a dead-but-open stream can't hang forever.
        // Also enforce the run's ABSOLUTE deadline each frame: an upstream
        // that keeps a stream alive one frame at a time (each under the 30s
        // frame window) must not run past the workflow's overall deadline.
        let frame = tokio::select! {
            _ = cancel.cancelled() => return Err(NodeError::Internal("cancelled".into())),
            _ = timeout_deadline(deadline) => {
                return Err(NodeError::Internal("workflow deadline exceeded".into()))
            }
            frame = tokio::time::timeout(
                std::time::Duration::from_secs(30),
                body.next_chunk(),
            ) => frame,
        };

        match frame {
            Ok(Ok(Some(chunk))) => {
                for event in parser.feed(&chunk) {
                    if event.is_done() {
                        continue;
                    }
                    for delta in accumulator.apply_data(protocol, &event.data) {
                        emit_token(token_sink.as_deref(), &delta).await;
                    }
                }
            }
            Ok(Ok(None)) => break, // stream ended cleanly
            Ok(Err(e)) => {
                return Err(NodeError::Internal(format!(
                    "failed to read streamed response: {e}"
                )));
            }
            Err(_elapsed) => {
                return Err(NodeError::Internal(
                    "frame timeout while reading streamed response".into(),
                ));
            }
        }
    }
    for event in parser.finish() {
        if event.is_done() {
            continue;
        }
        for delta in accumulator.apply_data(protocol, &event.data) {
            emit_token(token_sink.as_deref(), &delta).await;
        }
    }

    Ok(accumulator.into_response())
}

/// Forward a canonical token delta to the configured sink, blocking on
/// backpressure instead of silently dropping tokens.
async fn emit_token(token_sink: Option<&dyn TokenSink>, delta: &str) {
    if let Some(sink) = token_sink {
        sink.emit_token(delta).await;
    }
}

/// A future that wakes when the run deadline is reached (or never, if none).
async fn timeout_deadline(deadline: Option<tokio::time::Instant>) {
    if let Some(d) = deadline {
        tokio::time::sleep_until(d).await;
    } else {
        std::future::pending::<()>().await;
    }
}
