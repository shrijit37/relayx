//! Workflow publication use case.
//!
//! Owns the immutable runtime bundle (compiled snapshot + matching per-lane
//! pools) and the compile/validate/publish transitions. The admin adapter
//! invokes this use case and the proxy reads the active bundle through it.

use std::sync::Arc;

use workflow_runtime::{InMemoryPublisher, RuntimeSnapshot, SnapshotReader};

use crate::credentials::SharedCredentialProvider;
use crate::lanes::{LanePools, PoolBuilder};

/// A consistent (snapshot, pools) pair captured atomically per request.
///
/// One `ArcSwap` holds both, so a reader that sees snapshot v2 always resolves
/// v2's lane pools — never the pools of a snapshot it is not using. This is
/// the "immutable snapshot + atomic replacement" rule applied to the pool set
/// too.
pub struct PublishedBundle {
    /// The active snapshot, if one has been published.
    pub snapshot: Option<Arc<RuntimeSnapshot>>,
    /// Per-lane connection pools matching `snapshot`.
    pub pools: Arc<LanePools>,
}

/// Runtime snapshot publication state shared with the admin adapter and the
/// proxy state.
///
/// The gateway is usually a pure proxy; this state exists only when a
/// deployment carries a workflow snapshot. The admin router's `/publish`
/// endpoint mutates it; data-plane workers read it through the shared state.
///
/// Snapshot and pools are swapped in ONE atomic store, so a request worker
/// can never observe (v1 snapshot, v2 pools) or the reverse.
pub struct PublicationState {
    /// Active snapshot + its per-lane pools, swapped atomically together.
    bundle: Arc<arc_swap::ArcSwap<PublishedBundle>>,
    pool_builder: Box<dyn PoolBuilder>,
    /// Gateway-side credential provider injected into per-lane transport pools.
    credentials: SharedCredentialProvider,
    /// Extension registry for compile-time kind resolution and runtime
    /// execution. Set at startup via [`Self::with_extensions`]; the
    /// compile path reads the current value so a hot-reload is possible
    /// without rebuilding `PublicationState`.
    extensions: Arc<arc_swap::ArcSwap<Option<Arc<workflow_runtime::ExtensionRegistry>>>>,
}

impl PublicationState {
    /// Attach a publisher + pool holder for a run that has a snapshot.
    ///
    /// `credentials` authenticates per-lane pools on the HTTP boundary; lane
    /// entries carry only the opaque reference from the wire snapshot.
    pub fn new(
        publisher: Arc<InMemoryPublisher>,
        lane_pools: LanePools,
        pool_builder: Box<dyn PoolBuilder>,
        credentials: SharedCredentialProvider,
    ) -> Self {
        let snapshot = publisher.snapshot();
        Self {
            bundle: Arc::new(arc_swap::ArcSwap::from(Arc::new(PublishedBundle {
                snapshot,
                pools: Arc::new(lane_pools),
            }))),
            pool_builder,
            credentials,
            extensions: Arc::new(arc_swap::ArcSwap::from(Arc::new(None))),
        }
    }

    /// Credential provider shared by this publication state's lane pools.
    pub fn credential_provider(&self) -> SharedCredentialProvider {
        self.credentials.clone()
    }

    /// Attach an extension registry for compile-time kind resolution and
    /// runtime execution. Can be called at any time; the compile path
    /// observes the latest value.
    pub fn with_extensions(&self, extensions: Arc<workflow_runtime::ExtensionRegistry>) {
        self.extensions.store(Arc::new(Some(extensions)));
    }

    /// Current extension registry, if one has been registered.
    pub fn current_extensions(&self) -> Option<Arc<workflow_runtime::ExtensionRegistry>> {
        (*self.extensions.load_full()).clone()
    }

    /// Atomically publish a new snapshot and rebuild the per-lane pools.
    ///
    /// The swap replaces snapshot + pools in ONE atomic store, so request
    /// workers can never observe (v1 snapshot, v2 pools) or the reverse.
    pub fn publish(&self, snapshot: Arc<RuntimeSnapshot>) {
        let pools = Arc::new(LanePools::build(
            &snapshot,
            &*self.pool_builder,
            &self.credentials,
        ));
        self.bundle.store(Arc::new(PublishedBundle {
            snapshot: Some(snapshot),
            pools,
        }));
    }

    /// Capture the current (snapshot, pools) pair in one atomic load.
    pub fn load(&self) -> Arc<PublishedBundle> {
        self.bundle.load_full()
    }

    /// Current published snapshot, if any.
    pub fn snapshot(&self) -> Option<Arc<RuntimeSnapshot>> {
        self.bundle.load_full().snapshot.clone()
    }

    /// Current lane pools (lock-free `Arc` clone).
    pub fn pools(&self) -> Arc<LanePools> {
        self.bundle.load_full().pools.clone()
    }
}

/// Snapshot publication payload from the control plane.
///
/// Lanes are keyed by name and carry only an opaque `credential_ref` (for
/// example `env:OPENAI_API_KEY`). The gateway's injected credential provider
/// resolves it inside the HTTP transport adapter, so raw secrets never enter
/// workflow JSON, the wire snapshot, or runtime lane metadata.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct WireSnapshot {
    /// Monotonic snapshot version.
    pub snapshot_version: u64,
    /// Workflows (plans to compile and publish).
    pub workflows: Vec<WireWorkflow>,
    /// Extension specs (kind + version) for observability. The actual
    /// validator/executor trait objects are not serialized — they live
    /// in the runtime `ExtensionRegistry`, not on the wire.
    #[serde(default)]
    pub extensions: Vec<WireExtension>,
}

/// An extension spec on the wire (kind + version only).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct WireExtension {
    /// The extension kind identifier.
    pub kind: String,
    /// Version of this extension.
    pub version: u64,
}

/// A lane's runtime configuration within a `WireSnapshot`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct WireLane {
    /// Upstream base URL.
    pub base_url: String,
    /// Opaque credential reference (for example `env:OPENAI_API_KEY`),
    /// resolved by the gateway's outer credential provider.
    #[serde(default)]
    pub credential_ref: Option<String>,
}

/// Modified `WireWorkflow`: `lanes` is now a map of lane name → `WireLane`
/// so credential references can travel out of band from the workflow JSON.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct WireWorkflow {
    /// Workflow id (route `workflow_id`).
    pub id: String,
    /// The workflow graph as schema `Workflow` JSON.
    pub workflow: workflow_schema::Workflow,
    /// Lane name → runtime lane config (base URL + optional auth header).
    pub lanes: std::collections::HashMap<String, WireLane>,
    /// The ACTIVE version this workflow was compiled from (run identity).
    #[serde(default)]
    pub version: u64,
}

impl PublicationState {
    /// Compile a set of workflows into a snapshot WITHOUT publishing it.
    ///
    /// Shared by `validate_workflows` and `publish_workflows`. On any
    /// per-workflow compile failure the whole set is rejected (the caller
    /// publishes nothing), so a bad plan never reaches the data plane.
    fn compile_snapshot(&self, wire: &WireSnapshot) -> Result<Arc<RuntimeSnapshot>, String> {
        let mut builder = workflow_runtime::RuntimeSnapshotBuilder::new(wire.snapshot_version);

        // Record extension specs (kind + version) as snapshot metadata.
        for ext in &wire.extensions {
            builder = builder.with_extension(ext.kind.clone(), ext.version);
        }

        // Union of lane name → runtime lane config across every workflow.
        let mut lane_registry = workflow_runtime::context::LaneRegistry::new();
        for wf in &wire.workflows {
            for (name, lane_cfg) in &wf.lanes {
                if lane_registry.get(name).is_none() {
                    let base_url = url::Url::parse(&lane_cfg.base_url).map_err(|e| {
                        format!(
                            "workflow '{}': lane '{name}' has invalid base_url: {e}",
                            wf.id
                        )
                    })?;
                    lane_registry.register(workflow_runtime::context::LaneEntry {
                        id: name.clone(),
                        base_url,
                        credential_ref: lane_cfg.credential_ref.clone(),
                    });
                }
            }
        }
        let lane_registry = Arc::new(lane_registry);

        let extensions = self.current_extensions();

        for wf in &wire.workflows {
            let plan = workflow_runtime::compile_workflow_with_lanes(
                &wf.workflow,
                &wf.lanes
                    .iter()
                    .map(|(k, v)| (k.clone(), v.base_url.clone()))
                    .collect::<Vec<_>>(),
                extensions.clone(),
            )
            .map_err(|e| format!("workflow '{}' failed to compile: {e}", wf.id))?;
            builder = builder
                .with_lanes(lane_registry.clone())
                .with_plan(wf.id.clone(), plan)
                .with_plan_version(wf.id.clone(), wf.version);
        }

        Ok(Arc::new(builder.build()))
    }

    /// Validate + compile a set of workflows without publishing anything.
    ///
    /// The control plane calls this during the publish pipeline so a workflow
    /// version records its deterministic plan hash *before* commit. The
    /// gateway stays the only compiler; this endpoint never changes the
    /// active runtime.
    pub fn validate_workflows(&self, wire: &WireSnapshot) -> Result<Arc<RuntimeSnapshot>, String> {
        self.compile_snapshot(wire)
    }

    /// Compile + publish a set of workflows atomically.
    ///
    /// Returns per-workflow compile failures WITHOUT publishing anything
    /// (atomicity: a bad plan never sees traffic). Lanes referenced by any
    /// workflow are registered in the snapshot's lane registry (union across
    /// workflows), so LLM/Fallback/Retry nodes resolve them at run time.
    pub fn publish_workflows(&self, wire: WireSnapshot) -> Result<Arc<RuntimeSnapshot>, String> {
        let snapshot = self.compile_snapshot(&wire)?;
        self.publish(snapshot.clone());
        Ok(snapshot)
    }
}
