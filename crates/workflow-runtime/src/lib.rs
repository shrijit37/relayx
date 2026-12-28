//! Node-based workflow runtime for relay-x.
//!
//! Provides the execution engine for compiled workflow IR. Nodes execute
//! in topological order, passing data through typed ports. The runtime
//! supports branching, concurrency, cancellation, and typed error propagation.
//!
//! ```text
//! Workflow Definition → Validation → Compilation → Execution IR → Runtime
//! ```

pub mod capability;
pub mod compiler;
pub mod context;
pub mod error;
pub mod execution;
pub mod extension;
pub mod fast_path;
pub mod milestone;
pub mod nodes;
pub mod publish;
pub mod runner;
pub mod snapshot;
pub mod transport;

pub use capability::Capabilities;
pub use compiler::{CompileContext, CompileError, compile_workflow};
pub use context::{ExecutionContext, ExecutionMetadata, TokenSink};
pub use error::{ExtensionError, NodeError, WorkflowError};
pub use execution::{
    EdgeCondition, ExecEdge, ExecNode, ExecutionPlan, NodeRuntime, PlanClassification,
};
pub use extension::{
    ExtensionExecutor, ExtensionRegistry, ExtensionSpec, ExtensionSpecSnapshot, ExtensionValidator,
};
pub use milestone::{MilestoneReporter, NoopReporter};
pub use nodes::{NodeInput, NodeKind, NodeOutput, RuntimeValue};
pub use publish::{InMemoryPublisher, SnapshotPublisher, SnapshotReader};
pub use runner::{build_snapshot, compile_workflow_with_lanes};
pub use snapshot::{RuntimeSnapshot, RuntimeSnapshotBuilder};
pub use transport::{
    AsLaneTransport, TransportError, UpstreamBody, UpstreamRequest, UpstreamResponse,
    UpstreamTransport,
};
