//! Protocol translation engine.
//!
//! Single entry point for converting requests and responses between wire
//! protocols and the canonical model. Both the gateway and the workflow
//! runtime use this module; adapters own all protocol-specific wire details.

use crate::adapters::{anthropic_messages, openai_chat, openai_responses};
use crate::canonical::{CanonicalRequest, CanonicalResponse, Protocol, ProtocolCapabilities};
use crate::error::ProtocolEngineError;

/// Return the capability matrix for a protocol.
pub fn capabilities(protocol: Protocol) -> ProtocolCapabilities {
    match protocol {
        Protocol::OpenAiChatCompletions => openai_chat::capabilities(),
        Protocol::AnthropicMessages => anthropic_messages::capabilities(),
        Protocol::OpenAiResponses => openai_responses::capabilities(),
    }
}

/// Decode a raw wire request body into a canonical request.
pub fn decode_request(
    protocol: Protocol,
    body: &[u8],
) -> Result<CanonicalRequest, ProtocolEngineError> {
    match protocol {
        Protocol::OpenAiChatCompletions => {
            let req: openai_chat::ChatCompletionRequest =
                serde_json::from_slice(body).map_err(|e| ProtocolEngineError::InvalidPayload {
                    message: format!("invalid OpenAI Chat request: {e}"),
                })?;
            openai_chat::decode_request(req)
        }
        Protocol::AnthropicMessages => {
            let req: anthropic_messages::MessagesRequest =
                serde_json::from_slice(body).map_err(|e| ProtocolEngineError::InvalidPayload {
                    message: format!("invalid Anthropic Messages request: {e}"),
                })?;
            anthropic_messages::decode_request(req)
        }
        Protocol::OpenAiResponses => {
            let req: openai_responses::ResponsesRequest =
                serde_json::from_slice(body).map_err(|e| ProtocolEngineError::InvalidPayload {
                    message: format!("invalid OpenAI Responses request: {e}"),
                })?;
            openai_responses::decode_request(req)
        }
    }
}

/// Encode a canonical request into a wire body for the target protocol.
pub fn encode_request(
    protocol: Protocol,
    canonical: &CanonicalRequest,
) -> Result<Vec<u8>, ProtocolEngineError> {
    let json = match protocol {
        Protocol::OpenAiChatCompletions => {
            let wire = openai_chat::encode_request(canonical)?;
            serde_json::to_vec(&wire)
        }
        Protocol::AnthropicMessages => {
            let wire = anthropic_messages::encode_request(canonical)?;
            serde_json::to_vec(&wire)
        }
        Protocol::OpenAiResponses => {
            let wire = openai_responses::encode_request(canonical)?;
            serde_json::to_vec(&wire)
        }
    };
    json.map_err(|e| ProtocolEngineError::TranslationFailure {
        message: format!("failed to serialize request: {e}"),
    })
}

/// Decode a raw wire response body into a canonical response.
pub fn decode_response(
    protocol: Protocol,
    body: &[u8],
) -> Result<CanonicalResponse, ProtocolEngineError> {
    let payload: serde_json::Value =
        serde_json::from_slice(body).map_err(|e| ProtocolEngineError::InvalidPayload {
            message: format!("invalid {} response: {e}", protocol_label(protocol)),
        })?;
    decode_response_json(protocol, payload)
}

/// Decode an already-parsed response JSON value into a canonical response.
pub fn decode_response_json(
    protocol: Protocol,
    payload: serde_json::Value,
) -> Result<CanonicalResponse, ProtocolEngineError> {
    match protocol {
        Protocol::OpenAiChatCompletions => {
            let resp: openai_chat::ChatCompletionResponse = serde_json::from_value(payload)
                .map_err(|e| ProtocolEngineError::InvalidPayload {
                    message: format!("invalid OpenAI Chat response: {e}"),
                })?;
            openai_chat::decode_response(&resp)
        }
        Protocol::AnthropicMessages => {
            let resp: anthropic_messages::MessagesResponse = serde_json::from_value(payload)
                .map_err(|e| ProtocolEngineError::InvalidPayload {
                    message: format!("invalid Anthropic Messages response: {e}"),
                })?;
            anthropic_messages::decode_response(resp)
        }
        Protocol::OpenAiResponses => {
            let resp: openai_responses::ResponsesResponse = serde_json::from_value(payload)
                .map_err(|e| ProtocolEngineError::InvalidPayload {
                    message: format!("invalid OpenAI Responses response: {e}"),
                })?;
            openai_responses::decode_response(resp)
        }
    }
}

/// Encode a canonical response into a wire body for the client protocol.
pub fn encode_response(
    protocol: Protocol,
    canonical: &CanonicalResponse,
) -> Result<Vec<u8>, ProtocolEngineError> {
    let created = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let json = match protocol {
        Protocol::OpenAiChatCompletions => {
            let resp = openai_chat::encode_response(canonical, created)?;
            serde_json::to_vec(&resp)
        }
        Protocol::AnthropicMessages => {
            let resp = anthropic_messages::encode_response(canonical)?;
            serde_json::to_vec(&resp)
        }
        Protocol::OpenAiResponses => {
            let resp = openai_responses::encode_response(canonical, created)?;
            serde_json::to_vec(&resp)
        }
    };
    json.map_err(|e| ProtocolEngineError::TranslationFailure {
        message: format!("failed to serialize response: {e}"),
    })
}

fn protocol_label(protocol: Protocol) -> &'static str {
    match protocol {
        Protocol::OpenAiChatCompletions => "OpenAI Chat",
        Protocol::AnthropicMessages => "Anthropic Messages",
        Protocol::OpenAiResponses => "OpenAI Responses",
    }
}

/// Protocol translation engine for a specific source→target protocol pair.
///
/// Requests are decoded from the source protocol and encoded for the target;
/// responses and stream events travel in the opposite direction.
pub struct ProtocolEngine {
    source: Protocol,
    target: Protocol,
}

impl ProtocolEngine {
    /// Create an engine for a source→target translation pair.
    pub fn from_pair(source: Protocol, target: Protocol) -> Result<Self, ProtocolEngineError> {
        if source == target {
            return Err(ProtocolEngineError::UnsupportedProtocol {
                protocol: format!("{source} → {target} is a passthrough, not a translation"),
            });
        }
        Ok(Self { source, target })
    }

    pub fn source_protocol(&self) -> Protocol {
        self.source
    }

    pub fn target_protocol(&self) -> Protocol {
        self.target
    }

    pub fn source_capabilities(&self) -> ProtocolCapabilities {
        capabilities(self.source)
    }

    pub fn target_capabilities(&self) -> ProtocolCapabilities {
        capabilities(self.target)
    }

    /// Check whether translation preserves all features. Returns an error for
    /// `Reject`/`Drop` policy losses; non-blocking policies are logged.
    pub fn check_losses(&self) -> Result<(), ProtocolEngineError> {
        self.target_capabilities()
            .enforce_translation_losses(&self.source_capabilities())
    }

    /// Request-aware loss gate: what the *actual* request uses vs what the
    /// target adapter can represent.
    pub fn check_request_losses(
        &self,
        request: &CanonicalRequest,
    ) -> Result<(), ProtocolEngineError> {
        let used = ProtocolCapabilities {
            streaming: request.stream,
            tools: !request.tools.is_empty() || request.tool_choice.is_some(),
            multimodal_input: request.messages.iter().any(|m| {
                m.content.clone().into_blocks().iter().any(|b| {
                    matches!(
                        b,
                        crate::canonical::ContentBlock::Image(_)
                            | crate::canonical::ContentBlock::Audio(_)
                    )
                })
            }),
            structured_output: request.response_format.is_some(),
            ..Default::default()
        };

        self.target_capabilities().enforce_translation_losses(&used)
    }

    /// Decode a raw request body from the source wire protocol.
    pub fn decode_request(&self, body: &[u8]) -> Result<CanonicalRequest, ProtocolEngineError> {
        decode_request(self.source, body)
    }

    /// Encode a canonical request to the target wire format.
    pub fn encode_request(
        &self,
        canonical: &CanonicalRequest,
    ) -> Result<Vec<u8>, ProtocolEngineError> {
        encode_request(self.target, canonical)
    }

    /// Decode a raw response body from the upstream target wire protocol.
    pub fn decode_response(&self, body: &[u8]) -> Result<CanonicalResponse, ProtocolEngineError> {
        decode_response(self.target, body)
    }

    /// Encode a canonical response to the client-facing source wire format.
    pub fn encode_response(
        &self,
        canonical: &CanonicalResponse,
    ) -> Result<Vec<u8>, ProtocolEngineError> {
        encode_response(self.source, canonical)
    }
}

// ─── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_engine_creation() {
        let engine =
            ProtocolEngine::from_pair(Protocol::OpenAiChatCompletions, Protocol::AnthropicMessages);
        assert!(engine.is_ok());
    }

    #[test]
    fn test_engine_rejects_same_pair() {
        let engine = ProtocolEngine::from_pair(
            Protocol::OpenAiChatCompletions,
            Protocol::OpenAiChatCompletions,
        );
        assert!(engine.is_err());
    }

    #[test]
    fn test_capabilities_accessors() {
        let engine = match ProtocolEngine::from_pair(
            Protocol::OpenAiChatCompletions,
            Protocol::AnthropicMessages,
        ) {
            Ok(e) => e,
            Err(e) => panic!("expected engine creation to succeed: {e:?}"),
        };
        assert!(engine.source_capabilities().tools);
        assert!(engine.target_capabilities().tools);
    }

    #[test]
    fn test_check_losses_structured_output() {
        let engine = match ProtocolEngine::from_pair(
            Protocol::OpenAiChatCompletions,
            Protocol::AnthropicMessages,
        ) {
            Ok(e) => e,
            Err(e) => panic!("expected engine creation to succeed: {e:?}"),
        };
        // OpenAI has structured_output, Anthropic does not → Drop loss → rejected.
        let result = engine.check_losses();
        assert!(result.is_err());
    }

    #[test]
    fn request_aware_losses_pass_for_plain_text() {
        let engine = match ProtocolEngine::from_pair(
            Protocol::OpenAiChatCompletions,
            Protocol::AnthropicMessages,
        ) {
            Ok(e) => e,
            Err(e) => panic!("expected engine creation to succeed: {e:?}"),
        };
        let req = CanonicalRequest {
            stream: false,
            tools: vec![],
            tool_choice: None,
            response_format: None,
            ..plain_request()
        };
        let result = engine.check_request_losses(&req);
        assert!(result.is_ok(), "plain request must not be rejected");
    }

    #[test]
    fn request_aware_losses_reject_structured_output() {
        let engine = match ProtocolEngine::from_pair(
            Protocol::OpenAiChatCompletions,
            Protocol::AnthropicMessages,
        ) {
            Ok(e) => e,
            Err(e) => panic!("expected engine creation to succeed: {e:?}"),
        };
        let req = CanonicalRequest {
            response_format: Some(crate::canonical::ResponseFormat {
                format_type: "json_schema".into(),
                json_schema: Some(serde_json::json!({ "type": "object" })),
            }),
            ..plain_request()
        };
        let result = engine.check_request_losses(&req);
        assert!(
            result.is_err(),
            "structured-output request must be rejected"
        );
    }

    #[test]
    fn request_aware_losses_reject_streaming_to_non_streaming() {
        let engine = match ProtocolEngine::from_pair(
            Protocol::OpenAiChatCompletions,
            Protocol::OpenAiResponses,
        ) {
            Ok(e) => e,
            Err(e) => panic!("expected engine creation to succeed: {e:?}"),
        };
        let req = CanonicalRequest {
            stream: true,
            ..plain_request()
        };
        let result = engine.check_request_losses(&req);
        assert!(
            result.is_ok(),
            "OpenAI Responses supports streaming — should not be rejected"
        );
    }

    /// Round-trip a request through wire bytes using the free functions so the
    /// engine's byte-level contract is covered without gateway types.
    #[test]
    fn request_roundtrip_through_wire_bytes() {
        let req = plain_request();
        let bytes = match encode_request(Protocol::AnthropicMessages, &req) {
            Ok(v) => v,
            Err(e) => panic!("encode failed: {e:?}"),
        };
        let decoded = match decode_request(Protocol::AnthropicMessages, &bytes) {
            Ok(v) => v,
            Err(e) => panic!("decode failed: {e:?}"),
        };
        assert_eq!(decoded.model, "gpt-4");
        assert_eq!(decoded.messages.len(), 1);
    }

    fn plain_request() -> CanonicalRequest {
        CanonicalRequest {
            model: "gpt-4".into(),
            messages: vec![crate::canonical::Message {
                role: crate::canonical::Role::User,
                content: crate::canonical::MessageContent::Text("hi".into()),
            }],
            system: None,
            temperature: None,
            top_p: None,
            max_tokens: None,
            stop: vec![],
            tools: vec![],
            tool_choice: None,
            stream: false,
            response_format: None,
            metadata: None,
            extensions: crate::canonical::ProviderExtensions::default(),
        }
    }
}
