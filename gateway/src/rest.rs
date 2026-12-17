use std::sync::Arc;
use std::time::Instant;

use axum::Json;
use axum::body::Body;
use axum::extract::rejection::JsonRejection;
use axum::extract::{ConnectInfo, Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::Next;
use axum::response::Response;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::AppState;
use crate::connector::ConnectorCall;
use crate::control::{ClaimOutcome, ClaimRequest, FinishRequest};
use crate::errors::{GatewayError, json_response};
use crate::instrumentation;
use crate::limits::client_key;
use crate::registry::{DiscoverQuery, Endpoint, Exec, Registry};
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
    #[serde(default)]
    pub idempotency_key: Option<String>,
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
    let key = client_key(req.headers(), peer, &state.config.limits);
    if !state.limiter.check(&key) {
        return axum::response::IntoResponse::into_response(GatewayError::rate_limited());
    }
    next.run(req).await
}

pub async fn health(State(state): State<Arc<AppState>>) -> Response {
    let (up, down) = state.upstream.counts();
    let reg = state.registry.load_full();
    let body = json!({
        "ok": true,
        "uptime_s": state.started_at.elapsed().as_secs(),
        "endpoints": reg.endpoints.len(),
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

pub(crate) fn discover_page(reg: &Registry, query: &DiscoverQuery, source: &str) -> Value {
    let page = reg.discover(query);
    let body = pub_items(page.total, page.offset, page.limit, &page.items, |item| {
        let ep = &reg.endpoints[item.index];
        let mut obj = card(ep);
        let map = obj.as_object_mut().expect("card is an object");
        map.insert("score".into(), json!(item.score));
        map.insert("matched".into(), json!(item.matched));
        obj
    });
    instrumentation::log_discover(source, query, &body);
    body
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
    let reg = state.registry.load_full();
    let page = discover_page(
        &reg,
        &DiscoverQuery {
            query: req.query,
            provider: req.provider,
            category: req.category,
            tag: req.tag,
            limit: req.limit,
            offset: req.offset,
        },
        "rest",
    );
    Ok(json_response(&page, StatusCode::OK))
}

pub async fn inspect(
    State(state): State<Arc<AppState>>,
    body: Result<Json<InspectRequest>, JsonRejection>,
) -> Result<Response, GatewayError> {
    let req = parse_body(body)?;
    let reg = state.registry.load_full();
    let endpoint = reg.resolve(&req.endpoint);
    instrumentation::log_inspect("rest", &req.endpoint, endpoint.is_some());
    let endpoint = endpoint.ok_or_else(|| GatewayError::endpoint_not_found(&req.endpoint))?;
    Ok(json_response(&inspect_body(&reg, endpoint), StatusCode::OK))
}

/// Extracts the caller key from `Authorization: Bearer <key>` or `X-API-Key`.
pub(crate) fn extract_api_key(headers: &HeaderMap) -> Option<String> {
    if let Some(value) = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        && let Some((scheme, token)) = value.trim().split_once(char::is_whitespace)
        && scheme.eq_ignore_ascii_case("Bearer")
    {
        let token = token.trim();
        if !token.is_empty() {
            return Some(token.to_string());
        }
    }
    headers
        .get("x-api-key")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|key| !key.is_empty())
        .map(str::to_string)
}

fn non_empty_trimmed(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

/// Authenticates, validates, claims and executes one endpoint, then reports
/// the outcome to the control plane. Shared by REST `/v1/run` and MCP `run`.
pub(crate) async fn execute_run(
    state: &AppState,
    endpoint: &Endpoint,
    input: Value,
    headers: Option<&HeaderMap>,
    body_idem_key: Option<&str>,
    source: &str,
) -> Result<Value, GatewayError> {
    let log_run = |account: bool, outcome: &str, error_code: &str| {
        instrumentation::log_run(
            source,
            &endpoint.id,
            &endpoint.provider,
            !account,
            outcome,
            error_code,
        );
    };
    let api_key = headers.and_then(extract_api_key);
    let account_id = match api_key {
        Some(key) => match state.control.auth(&key).await {
            Ok(Some(account_id)) => Some(account_id),
            Ok(None) => {
                let err = GatewayError::invalid_api_key();
                log_run(false, "error", &err.code);
                return Err(err);
            }
            Err(err) => {
                log_run(false, "error", &err.code);
                return Err(err);
            }
        },
        None => {
            if !endpoint.is_free() {
                let err = GatewayError::api_key_required();
                log_run(false, "error", &err.code);
                return Err(err);
            }
            None
        }
    };
    let account = account_id.is_some();

    let header_idem = headers
        .and_then(|headers| headers.get("idempotency-key"))
        .and_then(|value| value.to_str().ok());
    let idem_key = non_empty_trimmed(header_idem)
        .or_else(|| non_empty_trimmed(body_idem_key))
        .map(str::to_string);
    let idem_key = if account { idem_key } else { None };

    let validated = match validation::validate_input(&endpoint.input_schema, &input) {
        Ok(validated) => validated,
        Err(issues) => {
            let err = GatewayError::invalid_input(
                "input does not match the endpoint schema",
                Some(json!({ "issues": issues })),
            );
            log_run(account, "error", &err.code);
            return Err(err);
        }
    };

    let started = Instant::now();
    let claim = match state
        .control
        .claim(&ClaimRequest {
            account_id: account_id.clone(),
            endpoint: endpoint.id.clone(),
            input: validated.clone(),
            idem_key,
        })
        .await
    {
        Ok(claim) => claim,
        Err(err) => {
            log_run(account, "error", &err.code);
            return Err(err);
        }
    };
    let run_id = match claim {
        ClaimOutcome::Replay(replay) => {
            log_run(account, "replay", "");
            return Ok(replay);
        }
        ClaimOutcome::New { run_id } => run_id,
    };

    let result = match &endpoint.exec {
        Exec::Hosted { .. } | Exec::Native { .. } => state.upstream.run(endpoint, validated).await,
        Exec::Connector {
            base_url,
            auth,
            spec,
        } => {
            match connector_credential(state, endpoint, auth.as_ref(), account_id.as_deref()).await
            {
                Ok(credential) => {
                    let call = ConnectorCall {
                        provider_id: &endpoint.provider,
                        spec,
                        provider_auth: auth.as_ref(),
                        base_url: base_url.as_deref(),
                        input: &validated,
                        credential: credential.as_deref(),
                    };
                    state
                        .connector
                        .execute(&call)
                        .await
                        .map_err(GatewayError::from)
                }
                Err(err) => Err(err),
            }
        }
    };

    let elapsed_ms = started.elapsed().as_millis() as u64;
    match result {
        Ok(output) => {
            let finish = FinishRequest::ok(run_id.clone(), elapsed_ms, output.clone());
            let envelope = json!({
                "run_id": run_id,
                "status": "ok",
                "endpoint": endpoint.id,
                "cost_micros": 0,
                "cost_usd": 0,
                "elapsed_ms": elapsed_ms,
                "output": output,
            });
            if let Err(err) = state.control.finish(&finish).await {
                tracing::warn!(error = %err.message, "control finish failed");
            }
            log_run(account, "ok", "");
            Ok(envelope)
        }
        Err(err) => {
            if let Err(finish_err) = state
                .control
                .finish(&FinishRequest::error(
                    run_id,
                    elapsed_ms,
                    format!("{}: {}", err.code, err.message),
                ))
                .await
            {
                tracing::warn!(error = %finish_err.message, "control finish failed");
            }
            log_run(account, "error", &err.code);
            Err(err)
        }
    }
}

/// Resolves a connector credential: configured env var first, then the
/// account's stored provider key via the control plane. No credential leaves
/// the executor to report `provider_not_configured` as Node did.
async fn connector_credential(
    state: &AppState,
    endpoint: &Endpoint,
    auth: Option<&Value>,
    account_id: Option<&str>,
) -> Result<Option<String>, GatewayError> {
    let Some(auth) = auth else {
        return Ok(None);
    };
    if auth.get("in").and_then(Value::as_str) == Some("none") {
        return Ok(None);
    }
    let Some(env) = auth
        .get("env")
        .and_then(Value::as_str)
        .filter(|env| !env.is_empty())
    else {
        return Ok(None);
    };
    if let Ok(value) = std::env::var(env)
        && !value.is_empty()
    {
        return Ok(Some(value));
    }
    if let Some(account_id) = account_id
        && let Some(key) = state
            .control
            .provider_key(account_id, &endpoint.provider)
            .await?
    {
        return Ok(Some(key));
    }
    Ok(None)
}

pub async fn run_endpoint(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Result<Json<RunRequest>, JsonRejection>,
) -> Result<Response, GatewayError> {
    let req = parse_body(body)?;
    let reg = state.registry.load_full();
    let Some(endpoint) = reg.resolve(&req.endpoint) else {
        instrumentation::log_run(
            "rest",
            &req.endpoint,
            "",
            true,
            "error",
            "endpoint_not_found",
        );
        return Err(GatewayError::endpoint_not_found(&req.endpoint));
    };
    let input = req.input.unwrap_or_else(|| json!({}));
    let body = execute_run(
        &state,
        endpoint,
        input,
        Some(&headers),
        req.idempotency_key.as_deref(),
        "rest",
    )
    .await?;
    Ok(json_response(&body, StatusCode::OK))
}

pub async fn registry_json(State(state): State<Arc<AppState>>) -> Result<Response, GatewayError> {
    let bytes = tokio::fs::read(&state.config.registry.path)
        .await
        .map_err(|err| {
            tracing::error!(
                path = %state.config.registry.path,
                error = %err,
                "reading hosted registry failed"
            );
            GatewayError::internal_error("hosted registry unavailable")
        })?;
    let mut response = Response::new(Body::from(bytes));
    *response.status_mut() = StatusCode::OK;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

pub async fn public_stats(State(state): State<Arc<AppState>>) -> Response {
    let reg = state.registry.load_full();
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
    let reg = state.registry.load_full();
    let q = query.q.unwrap_or_default();
    let limit = query.limit.as_deref().and_then(|s| s.parse::<i64>().ok());
    let offset = query.offset.as_deref().and_then(|s| s.parse::<i64>().ok());
    let page = reg.discover(&DiscoverQuery {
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
        .map(|item| card(&reg.endpoints[item.index]))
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
    let reg = state.registry.load_full();
    let endpoint = reg
        .resolve(&id)
        .ok_or_else(|| GatewayError::endpoint_not_found(&id))?;
    Ok(json_response(&inspect_body(&reg, endpoint), StatusCode::OK))
}

pub async fn public_providers(State(state): State<Arc<AppState>>) -> Response {
    let reg = state.registry.load_full();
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
    let reg = state.registry.load_full();
    let rows = reg.categories();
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
