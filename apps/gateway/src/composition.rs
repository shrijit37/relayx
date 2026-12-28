//! Gateway composition root.
//!
//! Builds the shared upstream client/transport, per-lane pools, publication
//! state, and the proxy/admin routers. `server` owns listener lifecycle only;
//! adapters and use cases receive their dependencies from here.

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::routing::any;
use metrics_exporter_prometheus::PrometheusHandle;
use workflow_runtime::{InMemoryPublisher, RuntimeSnapshot, UpstreamTransport};

use crate::admin;
use crate::application::publication::PublicationState;
use crate::application::run::WorkflowRunner;
use crate::config::{ConfigSnapshot, ServerConfig};
use crate::credentials::SharedCredentialProvider;
use crate::lanes::{HyperPoolBuilder, LanePools};
use crate::proxy::proxy_handler;
use crate::state::AppState;
use crate::upstream::{self, GatewayClient, HyperTransport};

/// Shared upstream connection-pool settings.
const UPSTREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(90);
const UPSTREAM_MAX_IDLE_PER_HOST: usize = 64;

/// Composed proxy and admin routers ready to be bound by `server`.
pub struct GatewayWiring {
    /// Data-plane proxy router (passthrough, translation, workflow routes).
    pub proxy_router: Router,
    /// Admin listener router (health/metrics + workflow publish/run).
    pub admin_router: Router,
}

/// Default publication state used by the gateway binary.
///
/// The gateway always owns a publication state so the admin `/publish`
/// endpoint is live (the control plane drives it). Pure-proxy configs simply
/// never receive a publish; workflow configs become control-plane consumers
/// with an atomic hot-swap bundle.
pub fn new_publication_state(credentials: SharedCredentialProvider) -> Arc<PublicationState> {
    let pool_builder = HyperPoolBuilder::new(UPSTREAM_IDLE_TIMEOUT, UPSTREAM_MAX_IDLE_PER_HOST);
    Arc::new(PublicationState::new(
        Arc::new(InMemoryPublisher::new()),
        Default::default(),
        Box::new(pool_builder),
        credentials,
    ))
}

/// Compose the gateway's shared state and routers.
pub fn compose(
    config: Arc<ConfigSnapshot>,
    server_config: &ServerConfig,
    metrics_handle: PrometheusHandle,
    workflow_snapshot: Option<Arc<RuntimeSnapshot>>,
    publication: Option<Arc<PublicationState>>,
    credentials: SharedCredentialProvider,
) -> GatewayWiring {
    // Resolve the publication first so its injected credential provider is
    // authoritative for every gateway-owned transport when an external state
    // is supplied.
    let publication = resolve_publication(publication, workflow_snapshot, credentials.clone());
    let credentials = publication
        .as_ref()
        .map(|state| state.credential_provider())
        .unwrap_or(credentials);

    // One shared connection pool for the proxy/workflow bridge; per-lane
    // pools are built separately from each published snapshot's lanes.
    let client: Arc<GatewayClient> = Arc::new(upstream::build_http_client(
        UPSTREAM_IDLE_TIMEOUT,
        UPSTREAM_MAX_IDLE_PER_HOST,
    ));
    let transport: Arc<dyn UpstreamTransport> =
        Arc::new(HyperTransport::new(client.clone(), credentials));

    let state = Arc::new(AppState {
        config,
        client,
        transport: transport.clone(),
        timeout: Duration::from_millis(server_config.total_timeout_ms),
        publication: publication.clone(),
    });

    let proxy_router = Router::new().fallback(any(proxy_handler)).with_state(state);

    let admin_router = match publication {
        Some(publication) => {
            let runner = WorkflowRunner::new(Some(publication.clone()), transport);
            admin::router_with_workflows(
                metrics_handle,
                publication,
                runner,
                server_config.admin_api_key.clone(),
            )
        }
        None => admin::router(metrics_handle, server_config.admin_api_key.clone()),
    };

    GatewayWiring {
        proxy_router,
        admin_router,
    }
}

fn resolve_publication(
    publication: Option<Arc<PublicationState>>,
    workflow_snapshot: Option<Arc<RuntimeSnapshot>>,
    credentials: SharedCredentialProvider,
) -> Option<Arc<PublicationState>> {
    match (publication, workflow_snapshot) {
        (Some(external), _) => Some(external),
        (None, Some(snapshot)) => {
            let pool_builder =
                HyperPoolBuilder::new(UPSTREAM_IDLE_TIMEOUT, UPSTREAM_MAX_IDLE_PER_HOST);
            let state = Arc::new(PublicationState::new(
                Arc::new(InMemoryPublisher::new()),
                LanePools::build(&snapshot, &pool_builder, &credentials),
                Box::new(pool_builder),
                credentials,
            ));
            state.publish(snapshot);
            Some(state)
        }
        (None, None) => None,
    }
}
