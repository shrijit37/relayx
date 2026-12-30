//! Gateway streaming adapter for the protocol-core translation engine.
//!
//! All request/response translation and stream-event logic lives in
//! `protocol_core`. This module only owns the gateway's I/O boundary: reading
//! upstream SSE frames with a per-frame timeout and forwarding translated
//! bytes to the client response body.

use std::time::Duration;

use axum::body::Body;
use bytes::Bytes;
use tokio_stream::wrappers::ReceiverStream;

use protocol_core::error::ProtocolEngineError;
use protocol_core::sse::StreamingSseParser;
use protocol_core::streaming::StreamTranslator;

pub use protocol_core::engine::ProtocolEngine;

/// Translate an upstream SSE body into client-protocol SSE bytes.
///
/// Returns a streaming `Body` that reads upstream frames incrementally,
/// translates each event through protocol-core's canonical stream layer, and
/// emits translated bytes immediately. A per-frame timeout bounds stalls.
pub fn stream_response(
    engine: &ProtocolEngine,
    upstream_body: Body,
    frame_timeout: Duration,
) -> Result<Body, ProtocolEngineError> {
    let created = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let mut translator = StreamTranslator::from_engine(engine, created);
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(64);

    tokio::spawn(async move {
        let stream = upstream_body.into_data_stream();
        let mut parser = StreamingSseParser::new();
        let mut stream = std::pin::pin!(stream);

        loop {
            let chunk =
                tokio::time::timeout(frame_timeout, tokio_stream::StreamExt::next(&mut stream))
                    .await;

            match chunk {
                Ok(Some(Ok(bytes))) => {
                    for sse_event in parser.feed(&bytes) {
                        for wire in translator.translate_event(&sse_event) {
                            if tx.send(Ok(Bytes::from(wire))).await.is_err() {
                                return;
                            }
                        }
                    }
                }
                Ok(Some(Err(_))) => break,
                Ok(None) => {
                    for sse_event in parser.finish() {
                        for wire in translator.translate_event(&sse_event) {
                            let _ = tx.send(Ok(Bytes::from(wire))).await;
                        }
                    }
                    for wire in translator.finish() {
                        let _ = tx.send(Ok(Bytes::from(wire))).await;
                    }
                    break;
                }
                Err(_) => {
                    let _ = tx
                        .send(Err(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            "upstream body frame timeout during translation",
                        )))
                        .await;
                    break;
                }
            }
        }
    });

    Ok(Body::from_stream(ReceiverStream::new(rx)))
}
