pub mod breaker;
pub mod config;
pub mod connector;
pub mod control;
pub mod docs;
pub mod errors;
pub mod instrumentation;
pub mod limits;
pub mod mcp;
pub mod metrics;
pub mod registry;
pub mod rest;
pub mod upstream;
pub mod validation;

use std::sync::Arc;
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use axum::Router;
use axum::extract::{DefaultBodyLimit, Request};
use axum::http::{HeaderName, HeaderValue, Method, StatusCode, header};
use axum::middleware;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use tower::limit::ConcurrencyLimitLayer;
use tower_http::cors::{AllowOrigin, CorsLayer};
use tower_http::request_id::{MakeRequestUuid, PropagateRequestIdLayer, SetRequestIdLayer};
use tower_http::timeout::TimeoutLayer;
use tower_http::trace::TraceLayer;

use crate::config::Config;
use crate::connector::Connector;
use crate::control::{CatalogFetch, Control};
use crate::instrumentation::CrawlerIpStore;
use crate::limits::RateLimiter;
use crate::registry::Registry;
use crate::upstream::Upstream;

const GLOBAL_CONCURRENCY_LIMIT: usize = 128;

pub struct AppState {
    pub config: Config,
    pub registry: ArcSwap<Registry>,
    pub hosted: Registry,
    pub control: Control,
    pub connector: Connector,
    pub upstream: Upstream,
    pub limiter: RateLimiter,
    /// Per-account bucket keyed by the `account_id` resolved from auth.
    pub account_limiter: RateLimiter,
    pub crawler_ips: CrawlerIpStore,
    pub metrics: metrics::Metrics,
    pub started_at: Instant,
}

impl AppState {
    pub fn new(config: Config, registry: Registry) -> anyhow::Result<Arc<Self>> {
        let connector = Connector::new(config.upstream.request_timeout, config.connector.clone())?;
        Self::new_with_connector(config, registry, connector)
    }

    /// Builds state with an explicit connector executor (tests pass the
    /// private-network-allowing constructor here; production never does).
    pub fn new_with_connector(
        config: Config,
        registry: Registry,
        connector: Connector,
    ) -> anyhow::Result<Arc<Self>> {
        let client = reqwest::Client::builder()
            .connect_timeout(config.upstream.connect_timeout)
            .pool_max_idle_per_host(16)
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(format!("openoid-gateway/{}", env!("CARGO_PKG_VERSION")))
            .build()?;
        let upstream = Upstream::new(
            client,
            &registry.servers,
            config.breaker.failures_to_open,
            config.breaker.open_for,
            config.upstream.max_inflight_per_backend,
            config.upstream.request_timeout,
        );
        let limiter = RateLimiter::new(
            config.limits.rate_limit_per_min,
            config.limits.rate_limit_burst,
        );
        let account_limiter = RateLimiter::new(
            config.limits.per_account_rate_limit_per_min,
            config.limits.per_account_rate_limit_burst,
        );
        let control = Control::new(&config.control)?;
        let crawler_ips = CrawlerIpStore::new()?;
        let metrics = metrics::Metrics::new();
        metrics.set_registry_counts(registry.endpoints.len(), registry.providers.len());
        let hosted = registry.clone();
        Ok(Arc::new(Self {
            config,
            registry: ArcSwap::from_pointee(registry),
            hosted,
            control,
            connector,
            upstream,
            limiter,
            account_limiter,
            crawler_ips,
            metrics,
            started_at: Instant::now(),
        }))
    }

    /// Fetches the control-plane catalog and swaps in the merged registry.
    /// A 304 keeps the current registry; errors leave it untouched.
    pub async fn refresh_catalog(
        &self,
        etag: &mut Option<String>,
    ) -> Result<(), crate::errors::GatewayError> {
        let fetch = match self.control.catalog(etag.as_deref()).await {
            Ok(fetch) => fetch,
            Err(err) => {
                self.metrics.record_catalog_refresh_failure();
                return Err(err);
            }
        };
        match fetch {
            CatalogFetch::NotModified => {
                self.metrics.record_catalog_refresh_success();
                Ok(())
            }
            CatalogFetch::Updated {
                etag: new_etag,
                snapshot,
            } => {
                let merged = self.hosted.with_snapshot(&snapshot);
                tracing::info!(
                    endpoints = merged.endpoints.len(),
                    providers = merged.providers.len(),
                    version = snapshot.version.as_deref().unwrap_or(""),
                    "catalog snapshot merged"
                );
                self.metrics
                    .set_registry_counts(merged.endpoints.len(), merged.providers.len());
                self.registry.store(Arc::new(merged));
                *etag = new_etag;
                self.metrics.record_catalog_refresh_success();
                Ok(())
            }
        }
    }

    /// Refreshes the published crawler IP lists; failures leave the previous
    /// prefixes (or UA-only classification) in place.
    pub async fn refresh_crawler_ips(&self) -> anyhow::Result<()> {
        self.crawler_ips
            .refresh(&self.config.instrumentation.crawler_ip_lists)
            .await
    }

    /// Probes every backend's `GET /health` concurrently and flips up/down state.
    pub async fn probe_backends(self: &Arc<Self>) {
        let mut set = tokio::task::JoinSet::new();
        for (idx, backend) in self.upstream.backends.iter().enumerate() {
            let state = Arc::clone(self);
            let url = format!("{}/health", backend.base_url);
            let name = backend.name.clone();
            set.spawn(async move {
                let ok = match state
                    .upstream
                    .client
                    .get(&url)
                    .timeout(Duration::from_secs(2))
                    .send()
                    .await
                {
                    Ok(response) => response.status().is_success(),
                    Err(_) => false,
                };
                let previous = state.upstream.backends[idx]
                    .up
                    .swap(ok, std::sync::atomic::Ordering::Relaxed);
                if previous != ok {
                    tracing::info!(backend = %name, up = ok, "backend health changed");
                }
            });
        }
        while set.join_next().await.is_some() {}
    }
}

fn cors_layer(cors_origins: &[String]) -> CorsLayer {
    CorsLayer::new()
        .allow_origin(AllowOrigin::list(
            cors_origins
                .iter()
                .filter_map(|origin| HeaderValue::from_str(origin).ok()),
        ))
        .allow_methods([Method::GET, Method::POST, Method::OPTIONS])
        .allow_headers([
            header::CONTENT_TYPE,
            header::AUTHORIZATION,
            HeaderName::from_static("x-api-key"),
            HeaderName::from_static("idempotency-key"),
            HeaderName::from_static("mcp-protocol-version"),
            header::ACCEPT,
        ])
        .max_age(Duration::from_secs(600))
}

const MCP_PROTOCOL_VERSIONS: &[&str] = &["2025-03-26", "2025-06-18"];

async fn validate_mcp_protocol_version(request: Request, next: middleware::Next) -> Response {
    if let Some(value) = request.headers().get("mcp-protocol-version") {
        match value.to_str() {
            Ok(version) if MCP_PROTOCOL_VERSIONS.contains(&version) => {}
            Ok(version) => {
                return (
                    StatusCode::BAD_REQUEST,
                    format!("Bad Request: Unsupported MCP-Protocol-Version: {version}"),
                )
                    .into_response();
            }
            Err(_) => {
                return (
                    StatusCode::BAD_REQUEST,
                    "Bad Request: Invalid MCP-Protocol-Version header encoding",
                )
                    .into_response();
            }
        }
    }
    next.run(request).await
}

pub fn app(state: Arc<AppState>) -> Router {
    let max_body_bytes = state.config.limits.max_body_bytes;
    let request_timeout = state.config.upstream.request_timeout + Duration::from_secs(5);
    let cors = cors_layer(&state.config.server.cors_origins);
    let mcp_routes = Router::new()
        .route_service("/mcp", mcp::service(state.clone()))
        .layer(middleware::from_fn(validate_mcp_protocol_version));
    Router::new()
        .route("/health", get(rest::health))
        .route("/v1/discover", post(rest::discover))
        .route("/v1/inspect", post(rest::inspect))
        .route("/v1/run", post(rest::run_endpoint))
        .route("/registry.json", get(rest::registry_json))
        .route("/SKILL.md", get(docs::skill_md))
        .route("/llms.txt", get(docs::llms_txt))
        .route("/llms-full.txt", get(docs::llms_full_txt))
        .route("/openapi.json", get(docs::openapi))
        .route(
            "/.well-known/agent-skills/index.json",
            get(docs::agent_skills_index),
        )
        .route("/.well-known/api-catalog", get(docs::api_catalog))
        .merge(mcp_routes)
        .fallback(rest::not_found)
        .method_not_allowed_fallback(rest::method_not_allowed)
        .layer(middleware::from_fn_with_state(
            state.clone(),
            rest::rate_limit_middleware,
        ))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            instrumentation::middleware,
        ))
        .layer(DefaultBodyLimit::max(max_body_bytes))
        .layer(TimeoutLayer::with_status_code(
            StatusCode::REQUEST_TIMEOUT,
            request_timeout,
        ))
        .layer(ConcurrencyLimitLayer::new(GLOBAL_CONCURRENCY_LIMIT))
        .layer(cors)
        .layer(PropagateRequestIdLayer::x_request_id())
        .layer(SetRequestIdLayer::x_request_id(MakeRequestUuid))
        .layer(TraceLayer::new_for_http())
        .layer(middleware::from_fn_with_state(
            state.clone(),
            metrics::http_metrics_middleware,
        ))
        .with_state(state)
}
