//! Protocol-core error types.
//!
//! Typed errors for the protocol engine. The gateway owns HTTP status and
//! response-body mapping so protocol-core stays transport-agnostic.

use thiserror::Error;

use crate::canonical::LossPolicy;

/// Protocol engine errors, distinct from gateway-level GatewayError.
#[derive(Debug, Error)]
pub enum ProtocolEngineError {
    /// The detected protocol is not supported.
    #[error("unsupported protocol: {protocol}")]
    UnsupportedProtocol { protocol: String },

    /// The request payload could not be decoded.
    #[error("invalid payload: {message}")]
    InvalidPayload { message: String },

    /// A required feature is not supported by the target adapter.
    #[error("unsupported feature '{feature}': {reason}")]
    UnsupportedFeature { feature: String, reason: String },

    /// A stream event could not be parsed or translated.
    #[error("invalid stream event: {message}")]
    InvalidStreamEvent { message: String },

    /// Translation between protocols failed.
    #[error("translation failure: {message}")]
    TranslationFailure { message: String },

    /// A feature was lost during translation.
    #[error("lossy translation for '{feature}': {reason}")]
    LossyTranslation {
        feature: String,
        reason: String,
        policy: LossPolicy,
    },

    /// The upstream provider returned an error.
    #[error("provider error: {message}")]
    ProviderError { message: String },

    /// An internal error that should never happen.
    #[error("internal protocol error: {0}")]
    Internal(String),
}

impl ProtocolEngineError {
    /// Classification for metrics labels.
    pub fn category(&self) -> &'static str {
        match self {
            ProtocolEngineError::UnsupportedProtocol { .. } => "unsupported_protocol",
            ProtocolEngineError::InvalidPayload { .. } => "invalid_payload",
            ProtocolEngineError::UnsupportedFeature { .. } => "unsupported_feature",
            ProtocolEngineError::InvalidStreamEvent { .. } => "invalid_stream_event",
            ProtocolEngineError::TranslationFailure { .. } => "translation_failure",
            ProtocolEngineError::LossyTranslation { .. } => "lossy_translation",
            ProtocolEngineError::ProviderError { .. } => "provider_error",
            ProtocolEngineError::Internal(_) => "internal",
        }
    }
}
