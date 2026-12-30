//! Transport ports for provider calls.
//!
//! The workflow runtime decides what to send (protocol wire bytes, headers,
//! timeout/cancellation) but does not own an HTTP stack. The gateway supplies
//! an [`UpstreamTransport`] implementation that owns the HTTP client,
//! connection pools, gzip decoding, and streaming body delivery.

use std::sync::Arc;

use async_trait::async_trait;
use url::Url;

/// Failure reported by a transport adapter.
#[derive(Debug, thiserror::Error)]
pub enum TransportError {
    /// The request could not be built, sent, or answered with headers.
    #[error("{0}")]
    Request(String),
    /// Reading a response body chunk failed.
    #[error("{0}")]
    Read(String),
    /// A buffered response body could not be transport-decoded (e.g. gzip).
    #[error("{0}")]
    Decode(String),
}

/// A request to send to an upstream provider.
#[derive(Debug, Clone)]
pub struct UpstreamRequest {
    /// HTTP method (e.g. `POST`).
    pub method: String,
    /// Absolute upstream URL.
    pub url: Url,
    /// Request headers as wire name/value strings.
    pub headers: Vec<(String, String)>,
    /// Encoded request body.
    pub body: Vec<u8>,
    /// Opaque credential reference for the lane, resolved by the transport
    /// adapter at the HTTP boundary. Secrets never enter the runtime.
    pub credential_ref: Option<String>,
}

/// A response returned by a transport adapter.
pub struct UpstreamResponse {
    /// HTTP status code.
    pub status: u16,
    /// Response body handle.
    pub body: Box<dyn UpstreamBody>,
}

impl UpstreamResponse {
    /// Whether the status code is in the 2xx success range.
    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

/// A response body handle owned by the transport adapter.
///
/// Runtime code either `collect`s the whole body (buffered requests and error
/// responses) or pulls it chunk-by-chunk (`next_chunk`) for incremental SSE
/// decoding. Transport-specific decoding (e.g. gzip) stays in the adapter.
#[async_trait]
pub trait UpstreamBody: Send {
    /// Read the complete body, applying transport decoding (decompression).
    async fn collect(&mut self) -> Result<Vec<u8>, TransportError>;
    /// Read the next body chunk, or `None` at end of stream.
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, TransportError>;
}

/// Sends an HTTP request to a provider and returns the framed response.
#[async_trait]
pub trait UpstreamTransport: Send + Sync {
    /// Send one upstream request.
    async fn send(&self, request: UpstreamRequest) -> Result<UpstreamResponse, TransportError>;
}

/// Resolves an [`UpstreamTransport`] bound to a lane (connection pool).
pub trait AsLaneTransport: Send + Sync {
    /// Transport for the named lane, if that lane has a pool.
    fn transport_for_lane(&self, lane_id: &str) -> Option<Arc<dyn UpstreamTransport>>;
}
