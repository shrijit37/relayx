//! Gateway metrics and tracing setup.
//!
//! Application use cases live in `crate::application`; the admin HTTP adapter
//! lives in `crate::admin`. This module only owns observability primitives.

use metrics_exporter_prometheus::{PrometheusBuilder, PrometheusHandle};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

/// Initialize the tracing subscriber.
///
/// Uses `RUST_LOG` env-filter with a sensible default for relay-x.
pub fn init_tracing() {
    // `relay_x` is this workspace's tracing target. There is no `tower_http`
    // directive: the gateway never installs a tower-http layer (request IDs are
    // generated explicitly in src/proxy/mod.rs), so that directive only ever
    // silenced nothing and referenced a crate that is no longer a dependency.
    let default_filter = "relay_x=info";

    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| default_filter.into()),
        )
        .with(tracing_subscriber::fmt::layer().json())
        .init();
}

/// Install the global metrics recorder exactly once and return its handle.
///
/// `install_recorder` errors if a global recorder is already set, so in
/// tests/benchmarks that spawn several gateway instances the recorder is
/// installed only on the first call; later calls reuse the same handle.
/// The handle is what `/metrics` parses into Prometheus text format.
pub fn install_metrics() -> anyhow::Result<PrometheusHandle> {
    static HANDLE: std::sync::OnceLock<std::result::Result<PrometheusHandle, String>> =
        std::sync::OnceLock::new();

    let result = HANDLE.get_or_init(|| {
        PrometheusBuilder::new()
            .install_recorder()
            .map_err(|e| format!("failed to install metrics recorder: {e}"))
    });

    result.clone().map_err(|msg| anyhow::anyhow!("{msg}"))
}

/// RAII guard that increments a gauge on creation and decrements on drop.
pub struct GaugeGuard {
    name: &'static str,
    labels: Vec<(&'static str, String)>,
}

impl GaugeGuard {
    pub fn new(name: &'static str, labels: Vec<(&'static str, String)>) -> Self {
        for (key, value) in &labels {
            metrics::gauge!(name, *key => value.clone()).increment(1.0);
        }
        Self { name, labels }
    }
}

impl Drop for GaugeGuard {
    fn drop(&mut self) {
        for (key, value) in &self.labels {
            metrics::gauge!(self.name, *key => value.clone()).decrement(1.0);
        }
    }
}

/// Track active requests.
pub fn track_active_request(lane: &str) -> GaugeGuard {
    GaugeGuard::new("relayx_active_requests", vec![("lane", lane.to_owned())])
}

/// Record a request duration in milliseconds.
pub fn record_request_duration(status: &str, lane: &str, duration: std::time::Duration) {
    metrics::histogram!(
        "relayx_request_duration_ms",
        "status" => status.to_owned(),
        "lane" => lane.to_owned()
    )
    .record(duration.as_secs_f64() * 1000.0);
}

/// Record upstream connection duration.
pub fn record_upstream_connect_duration(lane: &str, duration: std::time::Duration) {
    metrics::histogram!(
        "relayx_upstream_connect_ms",
        "lane" => lane.to_owned()
    )
    .record(duration.as_secs_f64() * 1000.0);
}

/// Record upstream TTFB (time to first byte).
pub fn record_upstream_ttfb(lane: &str, duration: std::time::Duration) {
    metrics::histogram!("relayx_upstream_ttfb_ms", "lane" => lane.to_owned())
        .record(duration.as_secs_f64() * 1000.0);
}

/// Increment the total request counter.
pub fn increment_request_count(status: &str, lane: &str) {
    metrics::counter!(
        "relayx_request_total",
        "status" => status.to_owned(),
        "lane" => lane.to_owned()
    )
    .increment(1);
}

/// Increment the total timeout counter.
pub fn increment_timeout_count(lane: &str) {
    metrics::counter!("relayx_timeout_total", "lane" => lane.to_owned()).increment(1);
}

/// Increment route selected counter.
pub fn increment_route_selected(route_id: &str) {
    metrics::counter!("relayx_route_selected_total", "route" => route_id.to_owned()).increment(1);
}

/// Increment lane selected counter.
pub fn increment_lane_selected(lane_id: &str) {
    metrics::counter!("relayx_lane_selected_total", "lane" => lane_id.to_owned()).increment(1);
}
