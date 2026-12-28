//! Gateway-side credential resolution.
//!
//! Publication snapshots and runtime lane entries carry only an opaque
//! credential reference (for example `env:OPENAI_API_KEY`). The resolved
//! bearer token never enters the runtime model: [`HyperTransport`] asks an
//! injected [`CredentialProvider`] for the `Authorization` header value at
//! the HTTP boundary, keeping secrets in the outer adapter layer.
//!
//! [`HyperTransport`]: crate::upstream::HyperTransport

use std::collections::HashMap;
use std::sync::Arc;

/// Resolves an opaque credential reference to an `Authorization` header value
/// (for example `Bearer sk-...`).
///
/// Implementations are injected by the composition root. Returning `None`
/// means the request is sent unauthenticated (the provider logs the reason).
pub trait CredentialProvider: Send + Sync {
    /// Resolve one opaque reference at the HTTP transport boundary.
    fn resolve(&self, reference: &str) -> Option<String>;
}

/// Environment-backed credential provider.
///
/// References are `env:VARIABLE_NAME` (or `vault:...`, which is a documented
/// future seam and resolves to `None`). The variable map is captured at
/// startup by [`Self::from_env`], keeping process-environment access in the
/// composition root rather than inside request handling.
pub struct EnvCredentialProvider {
    vars: HashMap<String, String>,
}

impl EnvCredentialProvider {
    /// Snapshot the process environment as the provider's backing store.
    pub fn from_env() -> Self {
        Self {
            vars: std::env::vars().collect(),
        }
    }

    /// Build a provider over an explicit variable map (tests/embedding).
    pub fn from_vars(vars: HashMap<String, String>) -> Self {
        Self { vars }
    }
}

impl CredentialProvider for EnvCredentialProvider {
    fn resolve(&self, reference: &str) -> Option<String> {
        let (provider, name) = match reference.split_once(':') {
            Some(parts) => parts,
            None => {
                tracing::warn!(
                    credential_ref = reference,
                    "credential reference is not in '<provider>:<name>' form; sending unauthenticated"
                );
                return None;
            }
        };

        match provider {
            "env" => match self.vars.get(name) {
                Some(value) if !value.is_empty() => Some(format!("Bearer {value}")),
                _ => {
                    tracing::warn!(
                        credential_ref = reference,
                        "env credential not found; sending unauthenticated"
                    );
                    None
                }
            },
            "vault" => {
                tracing::warn!(
                    credential_ref = reference,
                    "vault credential backend is not wired; sending unauthenticated"
                );
                None
            }
            other => {
                tracing::warn!(
                    credential_ref = reference,
                    provider = other,
                    "unknown credential provider; sending unauthenticated"
                );
                None
            }
        }
    }
}

/// Shared credential provider handle injected into gateway adapters.
pub type SharedCredentialProvider = Arc<dyn CredentialProvider>;

#[cfg(test)]
mod tests {
    use super::{CredentialProvider, EnvCredentialProvider};
    use std::collections::HashMap;

    #[test]
    fn env_provider_resolves_prefixed_variable_to_bearer_header() {
        let provider = EnvCredentialProvider::from_vars(HashMap::from([(
            "OPENAI_API_KEY".to_string(),
            "sk-test-123".to_string(),
        )]));
        assert_eq!(
            provider.resolve("env:OPENAI_API_KEY").as_deref(),
            Some("Bearer sk-test-123")
        );
    }

    #[test]
    fn env_provider_returns_none_for_missing_or_unknown_references() {
        let provider = EnvCredentialProvider::from_vars(HashMap::new());
        assert!(provider.resolve("env:MISSING_KEY").is_none());
        assert!(provider.resolve("vault:secret/path").is_none());
        assert!(provider.resolve("unknown:KEY").is_none());
        assert!(provider.resolve("no-provider-prefix").is_none());
    }
}
