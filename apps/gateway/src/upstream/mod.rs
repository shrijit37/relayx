//! Upstream connection management and the workflow-runtime transport adapter.
//!
//! Phase 1 uses a single hyper-util legacy client as the connection pool.
//! Pool keying is by upstream address (which hyper's own pool does).
//! Per-lane isolation arrives with Phase 3 lanes.
//!
//! The hot-path guarantee: the client is built once at startup and never
//! rebuilds connectors per-request.
//!
//! The workflow runtime talks to providers through its transport port
//! (`workflow_runtime::UpstreamTransport`); [`HyperTransport`] is the
//! gateway-side adapter that owns hyper request building, connection pooling,
//! gzip decoding, and streaming body delivery.

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use http_body_util::BodyExt;
use workflow_runtime::transport::{
    TransportError, UpstreamBody, UpstreamRequest, UpstreamResponse, UpstreamTransport,
};

use crate::credentials::CredentialProvider;

/// Shared hyper client type used for upstream requests.
pub type GatewayClient =
    hyper_util::client::legacy::Client<hyper_util::client::legacy::connect::HttpConnector, Body>;

/// Build the shared hyper client used for all upstream requests.
///
/// This client maintains a connection pool keyed by destination authority.
/// Connections are kept alive and reused. Idle connections below
/// `idle_timeout` are returned to the pool; stale ones are closed.
pub fn build_http_client(idle_timeout: Duration, max_idle_per_host: usize) -> GatewayClient {
    hyper_util::client::legacy::Client::builder(hyper_util::rt::TokioExecutor::new())
        .pool_idle_timeout(idle_timeout)
        .pool_max_idle_per_host(max_idle_per_host)
        .retry_canceled_requests(false)
        .build(hyper_util::client::legacy::connect::HttpConnector::new())
}

/// Hyper-backed implementation of the workflow runtime's transport port.
///
/// Resolves the request's opaque credential reference through the injected
/// [`CredentialProvider`] and attaches the resulting `Authorization` header
/// here, at the HTTP boundary — the runtime never handles resolved secrets.
pub struct HyperTransport {
    client: Arc<GatewayClient>,
    credentials: Arc<dyn CredentialProvider>,
}

impl HyperTransport {
    /// Wrap an existing client (usually a per-lane pool or the shared client)
    /// and the gateway credential provider that authenticates upstream calls.
    pub fn new(client: Arc<GatewayClient>, credentials: Arc<dyn CredentialProvider>) -> Self {
        Self {
            client,
            credentials,
        }
    }
}

#[async_trait::async_trait]
impl UpstreamTransport for HyperTransport {
    async fn send(&self, request: UpstreamRequest) -> Result<UpstreamResponse, TransportError> {
        let mut builder = hyper::Request::builder()
            .method(request.method.as_str())
            .uri(request.url.as_str());
        for (name, value) in &request.headers {
            builder = builder.header(name.as_str(), value.as_str());
        }
        let has_explicit_auth = request
            .headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("authorization"));
        if !has_explicit_auth
            && let Some(reference) = request.credential_ref.as_deref()
            && let Some(authorization) = self.credentials.resolve(reference)
        {
            builder = builder.header(http::header::AUTHORIZATION, authorization);
        }
        let req = builder
            .body(Body::from(request.body))
            .map_err(|e| TransportError::Request(format!("failed to build request: {e}")))?;

        let response = self
            .client
            .request(req)
            .await
            .map_err(|e| TransportError::Request(e.to_string()))?;

        Ok(UpstreamResponse {
            status: response.status().as_u16(),
            body: Box::new(HyperBody::new(Body::new(response.into_body()))),
        })
    }
}

/// Response body handle backed by a hyper/axum body.
struct HyperBody {
    body: Option<Body>,
}

impl HyperBody {
    fn new(body: Body) -> Self {
        Self { body: Some(body) }
    }
}

#[async_trait::async_trait]
impl UpstreamBody for HyperBody {
    async fn collect(&mut self) -> Result<Vec<u8>, TransportError> {
        let body = self
            .body
            .take()
            .ok_or_else(|| TransportError::Read("response body already consumed".into()))?;
        let bytes = BodyExt::collect(body)
            .await
            .map_err(|e| TransportError::Read(e.to_string()))?
            .to_bytes();
        // Some providers deliver gzipped response bodies even without an
        // explicit Content-Encoding (e.g. OpenAI Responses).
        if bytes.starts_with(b"\x1f\x8b") {
            inflate(&bytes).map_err(TransportError::Decode)
        } else {
            Ok(bytes.to_vec())
        }
    }

    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, TransportError> {
        let Some(body) = self.body.as_mut() else {
            return Ok(None);
        };
        loop {
            match BodyExt::frame(body).await {
                Some(Ok(frame)) => match frame.into_data() {
                    Ok(data) if !data.is_empty() => return Ok(Some(data.to_vec())),
                    _ => continue,
                },
                Some(Err(e)) => return Err(TransportError::Read(e.to_string())),
                None => return Ok(None),
            }
        }
    }
}

/// Decompress a gzip payload.
fn inflate(compressed: &[u8]) -> Result<Vec<u8>, String> {
    let mut decoder = flate2::read::GzDecoder::new(compressed);
    let mut out = Vec::new();
    std::io::Read::read_to_end(&mut decoder, &mut out)
        .map_err(|e| format!("failed to decompress gzip response: {e}"))?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_build_client_smoke() {
        let _client = build_http_client(Duration::from_secs(90), 64);
    }

    #[test]
    fn inflate_roundtrip_decodes_gzip_payload() {
        use std::io::Write;

        let payload = br#"{"id":"chatcmpl-1","model":"gpt-test"}"#;
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        if let Err(e) = encoder.write_all(payload) {
            panic!("write payload: {e}");
        }
        let compressed = match encoder.finish() {
            Ok(c) => c,
            Err(e) => panic!("finish gzip: {e}"),
        };

        let decoded = match inflate(&compressed) {
            Ok(d) => d,
            Err(e) => panic!("inflate gzip: {e}"),
        };
        assert_eq!(decoded, payload);
    }

    #[test]
    fn inflate_invalid_gzip_is_decode_error() {
        match inflate(b"\x1f\x8bnot-gzip") {
            Ok(_) => panic!("invalid gzip must fail"),
            Err(err) => assert!(err.contains("failed to decompress gzip response")),
        }
    }
}
