//! Protocol-agnostic stream translation and response accumulation.
//!
//! Gateway SSE translation (`StreamTranslator`) and workflow-runtime streamed
//! response folding (`StreamAccumulator`) both run through the same canonical
//! stream-event decoders/encoders defined here, so protocol rules live in one
//! place instead of being re-implemented per consumer.

use std::collections::BTreeMap;

use crate::adapters::{anthropic_messages, openai_chat, openai_responses};
use crate::canonical::{
    CanonicalResponse, CanonicalStreamEvent, ContentBlock, FinishReason, Protocol,
    ProviderExtensions, TextContent, ToolUseBlock, Usage,
};
use crate::engine::ProtocolEngine;
use crate::sse::{SseEvent, format_done_event};

/// Context required to serialize canonical stream events for a client.
#[derive(Debug, Clone, Copy)]
pub struct StreamEncodeContext<'a> {
    pub response_id: &'a str,
    pub model: &'a str,
    pub created: u64,
    pub item_id: &'a str,
}

/// Decode one raw SSE data payload from `protocol` into canonical events.
///
/// Malformed frames produce an empty vector so a single bad event does not
/// abort the stream.
pub fn decode_stream_event(protocol: Protocol, data: &str) -> Vec<CanonicalStreamEvent> {
    if data.trim() == "[DONE]" {
        return vec![CanonicalStreamEvent::MessageStop];
    }
    match protocol {
        Protocol::OpenAiChatCompletions => openai_chat::decode_stream_event(data),
        Protocol::AnthropicMessages => anthropic_messages::decode_stream_event(data),
        Protocol::OpenAiResponses => openai_responses::decode_stream_event(data),
    }
}

/// Encode one canonical stream event as an SSE frame for `protocol`.
pub fn encode_stream_event(
    protocol: Protocol,
    event: &CanonicalStreamEvent,
    ctx: &StreamEncodeContext<'_>,
) -> Option<Vec<u8>> {
    match protocol {
        Protocol::OpenAiChatCompletions => {
            openai_chat::encode_stream_sse(event, ctx.response_id, ctx.model, ctx.created)
        }
        Protocol::AnthropicMessages => {
            anthropic_messages::encode_stream_sse(event, ctx.response_id, ctx.model)
        }
        Protocol::OpenAiResponses => {
            openai_responses::encode_stream_sse(event, ctx.response_id, ctx.item_id)
        }
    }
}

/// Produce the client-native stream termination signal for `protocol`.
pub fn native_termination(protocol: Protocol, ctx: &StreamEncodeContext<'_>) -> Option<Vec<u8>> {
    match protocol {
        Protocol::OpenAiChatCompletions => Some(format_done_event()),
        Protocol::AnthropicMessages => anthropic_messages::encode_stream_sse(
            &CanonicalStreamEvent::MessageStop,
            ctx.response_id,
            ctx.model,
        ),
        Protocol::OpenAiResponses => openai_responses::encode_stream_sse(
            &CanonicalStreamEvent::MessageStop,
            ctx.response_id,
            ctx.item_id,
        ),
    }
}

/// Translates an upstream SSE stream into client-protocol SSE frames.
///
/// Tracks the response id/model learned from `MessageStart` so later frames
/// and native termination signals can reference it. Stateful but synchronous:
/// the caller owns the transport loop.
pub struct StreamTranslator {
    source: Protocol,
    target: Protocol,
    response_id: String,
    model: String,
    item_id: String,
    created: u64,
    seen_done: bool,
}

impl StreamTranslator {
    /// Create a translator from client protocol (`source`) consuming an
    /// upstream stream in `target`.
    pub fn new(source: Protocol, target: Protocol, created: u64) -> Self {
        Self {
            source,
            target,
            response_id: String::new(),
            model: String::new(),
            item_id: String::new(),
            created,
            seen_done: false,
        }
    }

    /// Create a translator matching an engine's source→target pair.
    pub fn from_engine(engine: &ProtocolEngine, created: u64) -> Self {
        Self::new(engine.source_protocol(), engine.target_protocol(), created)
    }

    fn context(&self) -> StreamEncodeContext<'_> {
        StreamEncodeContext {
            response_id: &self.response_id,
            model: &self.model,
            created: self.created,
            item_id: &self.item_id,
        }
    }

    /// Translate one parsed upstream SSE event into client SSE frames.
    pub fn translate_event(&mut self, event: &SseEvent) -> Vec<Vec<u8>> {
        let mut frames = Vec::new();
        if event.is_done() {
            self.seen_done = true;
            if let Some(wire) = native_termination(self.source, &self.context()) {
                frames.push(wire);
            }
            return frames;
        }

        for canonical_event in decode_stream_event(self.target, &event.data) {
            match &canonical_event {
                CanonicalStreamEvent::MessageStart { message } => {
                    self.response_id = message.id.clone();
                    self.model = message.model.clone();
                }
                CanonicalStreamEvent::MessageStop => self.seen_done = true,
                _ => {}
            }
            if let Some(wire) = encode_stream_event(self.source, &canonical_event, &self.context())
            {
                frames.push(wire);
            } else if matches!(canonical_event, CanonicalStreamEvent::MessageStop)
                && let Some(wire) = native_termination(self.source, &self.context())
            {
                frames.push(wire);
            }
        }
        frames
    }

    /// Emit the client-native termination signal if upstream never sent one.
    pub fn finish(&mut self) -> Vec<Vec<u8>> {
        if self.seen_done {
            return Vec::new();
        }
        self.seen_done = true;
        native_termination(self.source, &self.context())
            .into_iter()
            .collect()
    }
}

#[derive(Debug)]
struct ToolAccumulator {
    id: String,
    name: String,
    args: String,
}

/// Folds canonical stream events into a complete `CanonicalResponse`.
///
/// Text deltas are returned to the caller as they arrive (for token-level
/// streaming), while text and tool-call arguments accumulate into the final
/// response.
#[derive(Debug, Default)]
pub struct StreamAccumulator {
    response_id: String,
    model: String,
    text: String,
    stop_reason: Option<FinishReason>,
    usage: Option<Usage>,
    tool_slots: BTreeMap<usize, ToolAccumulator>,
}

impl StreamAccumulator {
    pub fn new() -> Self {
        Self::default()
    }

    /// Apply one canonical stream event, returning a text delta if any.
    pub fn apply(&mut self, event: &CanonicalStreamEvent) -> Option<String> {
        match event {
            CanonicalStreamEvent::MessageStart { message } => {
                if !message.id.is_empty() {
                    self.response_id = message.id.clone();
                }
                if !message.model.is_empty() {
                    self.model = message.model.clone();
                }
                None
            }
            CanonicalStreamEvent::TextDelta { text, .. } => {
                self.text.push_str(text);
                if text.is_empty() {
                    None
                } else {
                    Some(text.clone())
                }
            }
            CanonicalStreamEvent::ToolCallDelta {
                index,
                tool_use_id,
                name,
                input_json_delta,
            } => {
                let slot = self
                    .tool_slots
                    .entry(*index)
                    .or_insert_with(|| ToolAccumulator {
                        id: tool_use_id.clone().unwrap_or_else(|| "tool-use".into()),
                        name: String::new(),
                        args: String::new(),
                    });
                if let Some(id) = tool_use_id
                    && !id.is_empty()
                {
                    slot.id = id.clone();
                }
                if let Some(name) = name
                    && !name.is_empty()
                {
                    slot.name = name.clone();
                }
                if let Some(delta) = input_json_delta {
                    slot.args.push_str(delta);
                }
                None
            }
            CanonicalStreamEvent::ContentBlockStart {
                index,
                content_block: ContentBlock::ToolUse(tool),
            } => {
                let slot = self
                    .tool_slots
                    .entry(*index)
                    .or_insert_with(|| ToolAccumulator {
                        id: tool.id.clone(),
                        name: tool.name.clone(),
                        args: String::new(),
                    });
                if !tool.id.is_empty() {
                    slot.id = tool.id.clone();
                }
                if !tool.name.is_empty() {
                    slot.name = tool.name.clone();
                }
                None
            }
            CanonicalStreamEvent::MessageDelta { stop_reason, usage } => {
                if let Some(reason) = stop_reason {
                    self.stop_reason = Some(reason.clone());
                }
                if let Some(usage) = usage {
                    self.usage = Some(usage.clone());
                }
                None
            }
            CanonicalStreamEvent::Usage { usage } => {
                self.usage = Some(usage.clone());
                None
            }
            _ => None,
        }
    }

    /// Decode one raw SSE data payload and fold its events.
    pub fn apply_data(&mut self, protocol: Protocol, data: &str) -> Vec<String> {
        let mut deltas = Vec::new();
        for event in decode_stream_event(protocol, data) {
            if let Some(delta) = self.apply(&event) {
                deltas.push(delta);
            }
        }
        deltas
    }

    /// Build the canonical response from accumulated state.
    pub fn into_response(self) -> CanonicalResponse {
        let mut content = Vec::new();
        if !self.text.is_empty() {
            content.push(ContentBlock::Text(TextContent { text: self.text }));
        }
        for (_, acc) in self.tool_slots {
            let input = serde_json::from_str::<serde_json::Value>(&acc.args)
                .unwrap_or(serde_json::Value::String(acc.args));
            content.push(ContentBlock::ToolUse(ToolUseBlock {
                id: acc.id,
                name: acc.name,
                input,
            }));
        }
        CanonicalResponse {
            id: self.response_id,
            model: self.model,
            content,
            finish_reason: self.stop_reason,
            usage: self.usage,
            extensions: ProviderExtensions::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sse(data: &str) -> SseEvent {
        SseEvent {
            event_type: None,
            data: data.to_owned(),
            id: None,
            retry: None,
        }
    }

    #[test]
    fn done_marker_decodes_to_message_stop() {
        let events = decode_stream_event(Protocol::OpenAiChatCompletions, "[DONE]");
        assert!(matches!(
            events.as_slice(),
            [CanonicalStreamEvent::MessageStop]
        ));
    }

    #[test]
    fn translator_anthropic_to_openai_text_stream() {
        let mut translator = StreamTranslator::new(
            Protocol::OpenAiChatCompletions,
            Protocol::AnthropicMessages,
            123,
        );
        let upstream = [
            r#"{"type":"message_start","message":{"id":"msg_1","model":"claude-3","role":"assistant","content":[],"stop_reason":null,"usage":{"input_tokens":1,"output_tokens":0}}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hello"}}"#,
            r#"{"type":"message_stop"}"#,
        ];
        let mut frames = Vec::new();
        for data in upstream {
            frames.extend(translator.translate_event(&sse(data)));
        }
        frames.extend(translator.finish());
        let rendered: Vec<String> = frames
            .iter()
            .map(|f| String::from_utf8_lossy(f).into_owned())
            .collect();
        assert!(rendered.iter().any(|f| f.contains("Hello")));
        assert!(rendered.iter().any(|f| f.contains("[DONE]")));
    }

    #[test]
    fn translator_openai_to_anthropic_emits_native_termination() {
        let mut translator = StreamTranslator::new(
            Protocol::AnthropicMessages,
            Protocol::OpenAiChatCompletions,
            123,
        );
        let upstream = [
            r#"{"id":"chatcmpl_1","object":"chat.completion.chunk","created":123,"model":"gpt-4","choices":[{"index":0,"delta":{"role":"assistant","content":"Hi"},"finish_reason":null}]}"#,
        ];
        let mut frames = Vec::new();
        for data in upstream {
            frames.extend(translator.translate_event(&sse(data)));
        }
        frames.extend(translator.finish());
        let rendered: Vec<String> = frames
            .iter()
            .map(|f| String::from_utf8_lossy(f).into_owned())
            .collect();
        assert!(rendered.iter().any(|f| f.contains("message_start")));
        assert!(rendered.iter().any(|f| f.contains("content_block_delta")));
        assert!(rendered.iter().any(|f| f.contains("message_stop")));
    }

    #[test]
    fn accumulator_folds_chat_stream() {
        let mut acc = StreamAccumulator::new();
        let chunks = [
            r#"{"id":"chunk-1","object":"chat.completion.chunk","created":0,"model":"m","choices":[{"index":0,"delta":{"role":"assistant","content":"Hel"},"finish_reason":null}]}"#,
            r#"{"id":"chunk-1","object":"chat.completion.chunk","created":0,"model":"m","choices":[{"index":0,"delta":{"content":"lo"},"finish_reason":null}]}"#,
            r#"{"id":"chunk-1","object":"chat.completion.chunk","created":0,"model":"m","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#,
        ];
        let mut deltas = Vec::new();
        for chunk in chunks {
            deltas.extend(acc.apply_data(Protocol::OpenAiChatCompletions, chunk));
        }
        assert_eq!(deltas, vec!["Hel", "lo"]);
        let response = acc.into_response();
        assert_eq!(response.id, "chunk-1");
        assert_eq!(response.model, "m");
        assert_eq!(response.finish_reason, Some(FinishReason::Stop));
        let blocks = response.content;
        assert!(matches!(&blocks[0], ContentBlock::Text(t) if t.text == "Hello"));
    }

    #[test]
    fn accumulator_folds_anthropic_tool_call() {
        let mut acc = StreamAccumulator::new();
        let events = [
            r#"{"type":"message_start","message":{"id":"msg_1","model":"claude-3","role":"assistant","content":[],"stop_reason":null,"usage":{"input_tokens":1,"output_tokens":0}}}"#,
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_1","name":"get_weather","input":{}}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"city\":\"NYC\"}"}}"#,
        ];
        for data in events {
            acc.apply_data(Protocol::AnthropicMessages, data);
        }
        let response = acc.into_response();
        assert_eq!(response.id, "msg_1");
        assert!(matches!(
            &response.content[0],
            ContentBlock::ToolUse(tu) if tu.id == "toolu_1" && tu.name == "get_weather" && tu.input["city"] == "NYC"
        ));
    }
}
