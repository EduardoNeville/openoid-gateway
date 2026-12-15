use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::extract::{ConnectInfo, Path, Query, Request, State};
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::Response;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::AppState;
use crate::errors::{GatewayError, json_response};
use crate::limits::client_key;
use crate::registry::{DiscoverQuery, Endpoint, Registry};
use crate::validation;

#[derive(Debug, Deserialize)]
pub struct DiscoverRequest {
    #[serde(default)]
    pub query: Option<String>,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default)]
    pub tag: Option<String>,
    #[serde(default)]
    pub limit: Option<i64>,
    #[serde(default)]
    pub offset: Option<i64>,
}

#[derive(Debug, Deserialize)]
pub struct InspectRequest {
    pub endpoint: String,
}

#[derive(Debug, Deserialize)]
pub struct RunRequest {
    pub endpoint: String,
    #[serde(default)]
    pub input: Option<Value>,
}

#[derive(Debug, Deserialize, Default)]
pub struct PublicEndpointsQuery {
    #[serde(default)]
    pub q: Option<String>,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default)]
    pub tag: Option<String>,
    #[serde(default)]
    pub limit: Option<String>,
    #[serde(default)]
    pub offset: Option<String>,
}

fn parse_body<T: serde::de::DeserializeOwned>(
    body: Result<Json<T>, JsonRejection>,
) -> Result<T, GatewayError> {
    match body {
        Ok(Json(value)) => Ok(value),
        Err(rejection) => {
            if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
                Err(GatewayError::payload_too_large())
            } else {
                Err(GatewayError::invalid_input(
                    format!("invalid request body: {}", rejection.body_text()),
                    None,
                ))
            }
        }
    }
}

pub async fn not_found() -> GatewayError {
    GatewayError::not_found()
}

pub async fn method_not_allowed() -> GatewayError {
    GatewayError::method_not_allowed()
}

pub async fn rate_limit_middleware(
    State(state): State<Arc<AppState>>,
    req: Request,
    next: Next,
) -> Response {
    if req.uri().path() == "/health" {
        return next.run(req).await;
    }
    let peer = req
        .extensions()
        .get::<ConnectInfo<std::net::SocketAddr>>()
        .map(|info| info.0.ip());
    let key = client_key(req.headers(), peer, state.config.limits.trust_forwarded_for);
    if !state.limiter.check(&key) {
        return axum::response::IntoResponse::into_response(GatewayError::rate_limited());
    }
    next.run(req).await
}

pub async fn health(State(state): State<Arc<AppState>>) -> Response {
    let (up, down) = state.upstream.counts();
    let body = json!({
        "ok": true,
        "uptime_s": state.started_at.elapsed().as_secs(),
        "endpoints": state.registry.endpoints.len(),
        "backends": { "up": up, "down": down },
    });
    json_response(&body, StatusCode::OK)
}

fn price_usd(micros: i64) -> Value {
    if micros == 0 {
        json!(0)
    } else {
        json!(micros as f64 / 1_000_000.0)
    }
}

fn card(ep: &Endpoint) -> Value {
    json!({
        "id": ep.id,
        "provider": ep.provider,
        "name": ep.name,
        "description": ep.description,
        "category": ep.category,
        "tags": ep.tags,
        "price_micros": ep.price_micros,
        "price_usd": price_usd(ep.price_micros),
        "free": ep.is_free(),
        "required": ep.required(),
    })
}

pub(crate) fn inspect_body(reg: &Registry, ep: &Endpoint) -> Value {
    let mut obj = card(ep);
    let map = obj.as_object_mut().expect("card is an object");
    map.insert("input_schema".into(), ep.input_schema.clone());
    map.insert("request".into(), Value::Null);
    let provider_info = reg
        .provider(&ep.provider)
        .map(|p| {
            json!({
                "id": p.id,
                "name": p.name,
                "description": p.description,
            })
        })
        .unwrap_or_else(|| {
            json!({
                "id": ep.provider,
                "name": ep.provider,
                "description": "",
            })
        });
    map.insert("provider_info".into(), provider_info);
    obj
}

pub(crate) fn discover_page(reg: &Registry, query: &DiscoverQuery) -> Value {
    let page = reg.discover(query);
    pub_items(page.total, page.offset, page.limit, &page.items, |item| {
        let ep = &reg.endpoints[item.index];
        let mut obj = card(ep);
        let map = obj.as_object_mut().expect("card is an object");
        map.insert("score".into(), json!(item.score));
        map.insert("matched".into(), json!(item.matched));
        obj
    })
}

fn pub_items(
    total: usize,
    offset: usize,
    limit: usize,
    items: &[crate::registry::Discovered],
    f: impl Fn(&crate::registry::Discovered) -> Value,
) -> Value {
    let items: Vec<Value> = items.iter().map(f).collect();
    json!({
        "total": total,
        "count": items.len(),
        "offset": offset,
        "limit": limit,
        "items": items,
    })
}

pub async fn discover(
    State(state): State<Arc<AppState>>,
    body: Result<Json<DiscoverRequest>, JsonRejection>,
) -> Result<Response, GatewayError> {
    let req = parse_body(body)?;
    let page = discover_page(
        &state.registry,
        &DiscoverQuery {
            query: req.query,
            provider: req.provider,
            category: req.category,
            tag: req.tag,
            limit: req.limit,
            offset: req.offset,
        },
    );
    Ok(json_response(&page, StatusCode::OK))
}

pub async fn inspect(
    State(state): State<Arc<AppState>>,
    body: Result<Json<InspectRequest>, JsonRejection>,
) -> Result<Response, GatewayError> {
    let req = parse_body(body)?;
    let endpoint = state
        .registry
        .resolve(&req.endpoint)
        .ok_or_else(|| GatewayError::endpoint_not_found(&req.endpoint))?;
    Ok(json_response(
        &inspect_body(&state.registry, endpoint),
        StatusCode::OK,
    ))
}

static RUN_COUNTER: AtomicU64 = AtomicU64::new(0);

pub(crate) fn new_run_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let counter = RUN_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut z = nanos ^ counter.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^= z >> 31;
    format!("run_{z:016x}")
}

/// Validates the input against the endpoint schema and dispatches it upstream.
/// Shared by `POST /v1/run` and the MCP `run` tool.
pub(crate) async fn execute_run(
    state: &AppState,
    endpoint: &Endpoint,
    input: Value,
) -> Result<Value, GatewayError> {
    let validated =
        validation::validate_input(&endpoint.input_schema, &input).map_err(|issues| {
            GatewayError::invalid_input(
                "input does not match the endpoint schema",
                Some(json!({ "issues": issues })),
            )
        })?;

    let started = Instant::now();
    let output = state.upstream.run(endpoint, validated).await?;
    let elapsed_ms = started.elapsed().as_millis() as u64;
    Ok(json!({
        "run_id": new_run_id(),
        "status": "ok",
        "endpoint": endpoint.id,
        "cost_micros": 0,
        "cost_usd": 0,
        "elapsed_ms": elapsed_ms,
        "output": output,
    }))
}

pub async fn run_endpoint(
    State(state): State<Arc<AppState>>,
    body: Result<Json<RunRequest>, JsonRejection>,
) -> Result<Response, GatewayError> {
    let req = parse_body(body)?;
    let endpoint = state
        .registry
        .resolve(&req.endpoint)
        .ok_or_else(|| GatewayError::endpoint_not_found(&req.endpoint))?;
    let input = req.input.unwrap_or_else(|| json!({}));
    let body = execute_run(&state, endpoint, input).await?;
    Ok(json_response(&body, StatusCode::OK))
}

pub async fn public_stats(State(state): State<Arc<AppState>>) -> Response {
    let reg = &state.registry;
    let body = json!({
        "endpoint_count": reg.endpoints.len(),
        "provider_count": reg.providers.len(),
        "category_count": reg.categories().len(),
        "free_endpoints": reg.endpoints.iter().filter(|e| e.is_free()).count(),
    });
    json_response(&body, StatusCode::OK)
}

pub async fn public_endpoints(
    State(state): State<Arc<AppState>>,
    Query(query): Query<PublicEndpointsQuery>,
) -> Response {
    let q = query.q.unwrap_or_default();
    let limit = query.limit.as_deref().and_then(|s| s.parse::<i64>().ok());
    let offset = query.offset.as_deref().and_then(|s| s.parse::<i64>().ok());
    let page = state.registry.discover(&DiscoverQuery {
        query: Some(q.clone()),
        provider: query.provider,
        category: query.category,
        tag: query.tag,
        limit,
        offset,
    });
    let items: Vec<Value> = page
        .items
        .iter()
        .map(|item| card(&state.registry.endpoints[item.index]))
        .collect();
    let body = json!({
        "query": q,
        "total": page.total,
        "count": items.len(),
        "offset": page.offset,
        "limit": page.limit,
        "items": items,
    });
    json_response(&body, StatusCode::OK)
}

pub async fn public_endpoint(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Response, GatewayError> {
    let endpoint = state
        .registry
        .resolve(&id)
        .ok_or_else(|| GatewayError::endpoint_not_found(&id))?;
    Ok(json_response(
        &inspect_body(&state.registry, endpoint),
        StatusCode::OK,
    ))
}

pub async fn public_providers(State(state): State<Arc<AppState>>) -> Response {
    let reg = &state.registry;
    let items: Vec<Value> = reg
        .providers
        .iter()
        .map(|p| {
            let endpoint_count = reg.endpoints.iter().filter(|e| e.provider == p.id).count();
            json!({
                "id": p.id,
                "name": p.name,
                "description": p.description,
                "docs_url": p.docs_url,
                "endpoint_count": endpoint_count,
                "from_micros": 0,
                "credential_required": false,
                "connector": false,
                "configured": false,
                "byok_available": false,
            })
        })
        .collect::<Vec<_>>();
    json_response(
        &json!({ "count": items.len(), "items": items }),
        StatusCode::OK,
    )
}

pub async fn public_categories(State(state): State<Arc<AppState>>) -> Response {
    let rows = state.registry.categories();
    let items: Vec<Value> = rows
        .iter()
        .map(|(id, count)| {
            json!({
                "id": id,
                "name": id,
                "description": format!("Endpoints in the {id} category"),
                "endpoint_count": count,
                "from_micros": 0,
            })
        })
        .collect::<Vec<_>>();
    json_response(
        &json!({ "count": items.len(), "items": items }),
        StatusCode::OK,
    )
}
