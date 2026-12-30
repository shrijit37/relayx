//! Shared gateway state.
//!
//! `AppState` is the common dependency bundle passed to the proxy adapter and
//! runtime bridge. Keeping it in its own module breaks the `server ↔ proxy`
//! module cycle (server wires state + handlers; proxy consumes state).

use std::sync::Arc;
use std::time::Duration;

use workflow_runtime::{AsLaneTransport, RuntimeSnapshot, UpstreamTransport};

use crate::application::publication::PublicationState;
use crate::config::ConfigSnapshot;
use crate::upstream::GatewayClient;

/// Shared gateway state, immutable after startup.
pub struct AppState {
    /// Compiled route/lane configuration.
    pub config: Arc<ConfigSnapshot>,
    /// Shared hyper client used by the proxy data path.
    pub client: Arc<GatewayClient>,
    /// Shared transport adapter for workflow LLM nodes.
    pub transport: Arc<dyn UpstreamTransport>,
    /// Per-request overall timeout deadline.
    pub timeout: Duration,
    /// Runtime publication state: the active compiled snapshot and the
    /// per-lane connection pools, hot-swappable via `PublicationState`.
    /// None for pure proxy deployments that don't execute workflows.
    pub publication: Option<Arc<PublicationState>>,
}

impl AppState {
    /// Current published runtime snapshot, if a publication state is active.
    pub fn current_snapshot(&self) -> Option<Arc<RuntimeSnapshot>> {
        self.publication.as_ref().and_then(|p| p.snapshot())
    }
}

/// Per-lane transport resolution for workflow LLM nodes.
///
/// The gateway knows which pool belongs to which lane; the runtime calls this
/// through `ExecutionContext::lane_transports` (via `AsLaneTransport`).
impl AsLaneTransport for AppState {
    fn transport_for_lane(&self, lane_id: &str) -> Option<Arc<dyn UpstreamTransport>> {
        let pools = self.publication.as_ref()?.pools();
        pools
            .get(lane_id)
            .map(|snapshot| snapshot.transport.clone())
    }
}
