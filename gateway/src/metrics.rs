use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::Next;
use axum::response::Response;
use axum::routing::get;

use crate::AppState;
use crate::breaker::BreakerStatus;

/// At most this many distinct endpoint ids become Prometheus label values;
/// anything beyond aggregates to [`OTHER_LABEL`] so the 4k+ endpoint catalog
/// cannot blow up the time-series count.
pub const MAX_ENDPOINT_LABELS: usize = 256;
pub const OTHER_LABEL: &str = "__other__";

const BUCKETS: [(f64, &str); 12] = [
    (0.005, "0.005"),
    (0.01, "0.01"),
    (0.025, "0.025"),
    (0.05, "0.05"),
    (0.1, "0.1"),
    (0.25, "0.25"),
    (0.5, "0.5"),
    (1.0, "1"),
    (2.5, "2.5"),
    (5.0, "5"),
    (10.0, "10"),
    (30.0, "30"),
];

struct Histogram {
    buckets: [u64; BUCKETS.len()],
    count: u64,
    sum: f64,
}

impl Default for Histogram {
    fn default() -> Self {
        Self {
            buckets: [0; BUCKETS.len()],
            count: 0,
            sum: 0.0,
        }
    }
}

impl Histogram {
    fn observe(&mut self, seconds: f64) {
        for (i, (bound, _)) in BUCKETS.iter().enumerate() {
            if seconds <= *bound {
                self.buckets[i] += 1;
            }
        }
        self.count += 1;
        self.sum += seconds;
    }
}

#[derive(Default)]
pub struct Metrics {
    http_requests: Mutex<BTreeMap<(String, u16), u64>>,
    tool_calls: Mutex<BTreeMap<(String, String, String), u64>>,
    endpoint_labels: Mutex<HashSet<String>>,
    upstream_requests: Mutex<BTreeMap<(String, String, String), u64>>,
    upstream_durations: Mutex<BTreeMap<(String, String), Histogram>>,
    breaker_states: Mutex<BTreeMap<(String, String), u8>>,
    registry_endpoints: AtomicU64,
    registry_providers: AtomicU64,
    catalog_refresh_failures: AtomicU64,
    catalog_last_success: AtomicU64,
}

impl Metrics {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_http(&self, route: &str, status: u16) {
        *self
            .http_requests
            .lock()
            .unwrap()
            .entry((route.to_string(), status))
            .or_insert(0) += 1;
    }

    pub fn record_tool_call(&self, provider: &str, endpoint: &str, outcome: &str) {
        let endpoint = self.endpoint_label(endpoint);
        *self
            .tool_calls
            .lock()
            .unwrap()
            .entry((provider.to_string(), endpoint, outcome.to_string()))
            .or_insert(0) += 1;
    }

    fn endpoint_label(&self, endpoint: &str) -> String {
        let mut labels = self.endpoint_labels.lock().unwrap();
        if labels.contains(endpoint) || labels.len() < MAX_ENDPOINT_LABELS {
            labels.insert(endpoint.to_string());
            endpoint.to_string()
        } else {
            OTHER_LABEL.to_string()
        }
    }

    pub fn record_upstream(&self, kind: &str, target: &str, outcome: &str, duration: Duration) {
        *self
            .upstream_requests
            .lock()
            .unwrap()
            .entry((kind.to_string(), target.to_string(), outcome.to_string()))
            .or_insert(0) += 1;
        self.upstream_durations
            .lock()
            .unwrap()
            .entry((kind.to_string(), target.to_string()))
            .or_default()
            .observe(duration.as_secs_f64());
    }

    pub fn set_registry_counts(&self, endpoints: usize, providers: usize) {
        self.registry_endpoints
            .store(endpoints as u64, Ordering::Relaxed);
        self.registry_providers
            .store(providers as u64, Ordering::Relaxed);
    }

    pub fn record_catalog_refresh_success(&self) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        self.catalog_last_success.store(now, Ordering::Relaxed);
    }

    pub fn record_catalog_refresh_failure(&self) {
        self.catalog_refresh_failures
            .fetch_add(1, Ordering::Relaxed);
    }

    /// Generic breaker gauge setter: backends are read live from `Upstream`;
    /// connector provider breakers (ROADMAP item 1) call this with
    /// `kind = "connector"` and the provider id when a transition occurs.
    pub fn set_breaker_state(&self, kind: &str, name: &str, status: BreakerStatus) {
        self.breaker_states
            .lock()
            .unwrap()
            .insert((kind.to_string(), name.to_string()), breaker_value(status));
    }
}

fn breaker_value(status: BreakerStatus) -> u8 {
    match status {
        BreakerStatus::Closed => 0,
        BreakerStatus::HalfOpen => 1,
        BreakerStatus::Open => 2,
    }
}

fn escape_label(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('\n', "\\n")
        .replace('"', "\\\"")
}

pub fn normalize_route(path: &str) -> &'static str {
    match path {
        "/health" => "/health",
        "/v1/discover" => "/v1/discover",
        "/v1/inspect" => "/v1/inspect",
        "/v1/run" => "/v1/run",
        "/mcp" => "/mcp",
        "/public/v1/stats" => "/public/v1/stats",
        "/public/v1/endpoints" => "/public/v1/endpoints",
        "/public/v1/providers" => "/public/v1/providers",
        "/public/v1/categories" => "/public/v1/categories",
        "/registry.json" => "/registry.json",
        "/SKILL.md" => "/SKILL.md",
        "/llms.txt" => "/llms.txt",
        "/llms-full.txt" => "/llms-full.txt",
        "/openapi.json" => "/openapi.json",
        "/.well-known/agent-skills/index.json" => "/.well-known/agent-skills/index.json",
        "/.well-known/api-catalog" => "/.well-known/api-catalog",
        p if p.starts_with("/public/v1/endpoints/") => "/public/v1/endpoints/{id}",
        _ => OTHER_LABEL,
    }
}

pub async fn http_metrics_middleware(
    State(state): State<Arc<AppState>>,
    req: Request,
    next: Next,
) -> Response {
    let route = normalize_route(req.uri().path());
    let response = next.run(req).await;
    state.metrics.record_http(route, response.status().as_u16());
    response
}

pub async fn metrics_handler(State(state): State<Arc<AppState>>) -> Response {
    let mut response = Response::new(Body::from(render(&state)));
    *response.status_mut() = StatusCode::OK;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; version=0.0.4; charset=utf-8"),
    );
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// Private Prometheus listener router. Deliberately separate from `app()` so
/// the public/Traefik router never serves `/metrics`.
pub fn metrics_app(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/metrics", get(metrics_handler))
        .with_state(state)
}

pub fn render(state: &AppState) -> String {
    let metrics = &state.metrics;
    let mut out = String::new();

    out.push_str(
        "# HELP openoid_gateway_http_requests_total Total HTTP requests handled by the public router.\n",
    );
    out.push_str("# TYPE openoid_gateway_http_requests_total counter\n");
    for ((route, status), value) in metrics.http_requests.lock().unwrap().iter() {
        out.push_str(&format!(
            "openoid_gateway_http_requests_total{{route=\"{}\",status=\"{}\"}} {}\n",
            escape_label(route),
            status,
            value
        ));
    }

    out.push_str(
        "# HELP openoid_gateway_tool_calls_total Endpoint runs by provider, bounded endpoint label and outcome.\n",
    );
    out.push_str("# TYPE openoid_gateway_tool_calls_total counter\n");
    for ((provider, endpoint, outcome), value) in metrics.tool_calls.lock().unwrap().iter() {
        out.push_str(&format!(
            "openoid_gateway_tool_calls_total{{provider=\"{}\",endpoint=\"{}\",outcome=\"{}\"}} {}\n",
            escape_label(provider),
            escape_label(endpoint),
            escape_label(outcome),
            value
        ));
    }

    out.push_str(
        "# HELP openoid_gateway_upstream_requests_total Outbound backend/connector attempts by target and outcome.\n",
    );
    out.push_str("# TYPE openoid_gateway_upstream_requests_total counter\n");
    for ((kind, target, outcome), value) in metrics.upstream_requests.lock().unwrap().iter() {
        out.push_str(&format!(
            "openoid_gateway_upstream_requests_total{{kind=\"{}\",target=\"{}\",outcome=\"{}\"}} {}\n",
            escape_label(kind),
            escape_label(target),
            escape_label(outcome),
            value
        ));
    }

    out.push_str(
        "# HELP openoid_gateway_upstream_request_duration_seconds Outbound backend/connector execution duration in seconds.\n",
    );
    out.push_str("# TYPE openoid_gateway_upstream_request_duration_seconds histogram\n");
    for ((kind, target), histogram) in metrics.upstream_durations.lock().unwrap().iter() {
        let kind = escape_label(kind);
        let target = escape_label(target);
        for (i, (_, bound)) in BUCKETS.iter().enumerate() {
            out.push_str(&format!(
                "openoid_gateway_upstream_request_duration_seconds_bucket{{kind=\"{}\",target=\"{}\",le=\"{}\"}} {}\n",
                kind, target, bound, histogram.buckets[i]
            ));
        }
        out.push_str(&format!(
            "openoid_gateway_upstream_request_duration_seconds_bucket{{kind=\"{}\",target=\"{}\",le=\"+Inf\"}} {}\n",
            kind, target, histogram.count
        ));
        out.push_str(&format!(
            "openoid_gateway_upstream_request_duration_seconds_sum{{kind=\"{}\",target=\"{}\"}} {}\n",
            kind, target, histogram.sum
        ));
        out.push_str(&format!(
            "openoid_gateway_upstream_request_duration_seconds_count{{kind=\"{}\",target=\"{}\"}} {}\n",
            kind, target, histogram.count
        ));
    }

    out.push_str(
        "# HELP openoid_gateway_breaker_state Circuit breaker state per target (0 closed, 1 half-open, 2 open).\n",
    );
    out.push_str("# TYPE openoid_gateway_breaker_state gauge\n");
    let mut breakers: BTreeMap<(String, String), u8> = metrics
        .breaker_states
        .lock()
        .unwrap()
        .iter()
        .map(|(key, value)| (key.clone(), *value))
        .collect();
    for backend in &state.upstream.backends {
        breakers.insert(
            ("backend".to_string(), backend.name.clone()),
            breaker_value(backend.breaker.status()),
        );
    }
    for ((kind, name), value) in breakers {
        out.push_str(&format!(
            "openoid_gateway_breaker_state{{kind=\"{}\",name=\"{}\"}} {}\n",
            escape_label(&kind),
            escape_label(&name),
            value
        ));
    }

    out.push_str(
        "# HELP openoid_gateway_registry_endpoints Current merged registry endpoint count.\n",
    );
    out.push_str("# TYPE openoid_gateway_registry_endpoints gauge\n");
    out.push_str(&format!(
        "openoid_gateway_registry_endpoints {}\n",
        metrics.registry_endpoints.load(Ordering::Relaxed)
    ));
    out.push_str(
        "# HELP openoid_gateway_registry_providers Current merged registry provider count.\n",
    );
    out.push_str("# TYPE openoid_gateway_registry_providers gauge\n");
    out.push_str(&format!(
        "openoid_gateway_registry_providers {}\n",
        metrics.registry_providers.load(Ordering::Relaxed)
    ));

    out.push_str(
        "# HELP openoid_gateway_catalog_refresh_failures_total Failed control-plane catalog refreshes.\n",
    );
    out.push_str("# TYPE openoid_gateway_catalog_refresh_failures_total counter\n");
    out.push_str(&format!(
        "openoid_gateway_catalog_refresh_failures_total {}\n",
        metrics.catalog_refresh_failures.load(Ordering::Relaxed)
    ));
    out.push_str(
        "# HELP openoid_gateway_catalog_last_success_timestamp_seconds Unix timestamp of the last successful catalog refresh (0 if never).\n",
    );
    out.push_str("# TYPE openoid_gateway_catalog_last_success_timestamp_seconds gauge\n");
    out.push_str(&format!(
        "openoid_gateway_catalog_last_success_timestamp_seconds {}\n",
        metrics.catalog_last_success.load(Ordering::Relaxed)
    ));

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_route_bounds_unknown_and_dynamic_paths() {
        assert_eq!(normalize_route("/v1/run"), "/v1/run");
        assert_eq!(normalize_route("/mcp"), "/mcp");
        assert_eq!(
            normalize_route("/public/v1/endpoints/acme--get_thing"),
            "/public/v1/endpoints/{id}"
        );
        assert_eq!(normalize_route("/acme--get_thing"), OTHER_LABEL);
    }

    #[test]
    fn endpoint_labels_are_bounded_after_the_budget() {
        let metrics = Metrics::new();
        for i in 0..MAX_ENDPOINT_LABELS {
            let id = format!("p--e{i}");
            assert_eq!(metrics.endpoint_label(&id), id);
        }
        assert_eq!(metrics.endpoint_label("p--overflow"), OTHER_LABEL);
        assert_eq!(metrics.endpoint_label("p--e0"), "p--e0");
    }

    #[test]
    fn histogram_buckets_are_cumulative() {
        let mut histogram = Histogram::default();
        histogram.observe(0.006);
        histogram.observe(0.3);
        assert_eq!(histogram.count, 2);
        assert_eq!(histogram.buckets[0], 0);
        assert_eq!(histogram.buckets[1], 1);
        assert_eq!(histogram.buckets[5], 1);
        assert_eq!(histogram.buckets[6], 2);
    }

    #[test]
    fn label_values_escape_special_characters() {
        assert_eq!(escape_label("a\"b\\c\nd"), "a\\\"b\\\\c\\nd");
    }
}
