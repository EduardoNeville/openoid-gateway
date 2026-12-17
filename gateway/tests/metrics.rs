use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post};
use serde_json::{Value, json};
use tower::ServiceExt;

use openoid_gateway::breaker::BreakerStatus;
use openoid_gateway::config::Config;
use openoid_gateway::connector::Connector;
use openoid_gateway::metrics::{self, metrics_app};
use openoid_gateway::registry::{CatalogSnapshot, Registry};
use openoid_gateway::{AppState, app};

mod common;

const REGISTRY_JSON: &str = include_str!("fixtures/registry.json");
const SNAPSHOT_JSON: &str = include_str!("fixtures/catalog_snapshot.json");

#[derive(Default)]
struct FakeBackend {
    hits: Mutex<usize>,
}

impl FakeBackend {
    fn hits(&self) -> usize {
        *self.hits.lock().unwrap()
    }
}

async fn fake_run(State(state): State<Arc<FakeBackend>>, Json(body): Json<Value>) -> Response {
    *state.hits.lock().unwrap() += 1;
    let endpoint = body["endpoint"].as_str().unwrap_or("").to_string();
    match endpoint.as_str() {
        "nasdaq--get_stock_quote" => Json(json!({
            "ok": true,
            "endpoint": endpoint,
            "data": {"symbol": body["input"]["symbol"], "lastSalePrice": "123.45"}
        }))
        .into_response(),
        "nasdaq--get_etf_quote" => (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": {"code": "invalid_input", "message": "symbol is required"}})),
        )
            .into_response(),
        "finviz--~get_insider_trading" => {
            (StatusCode::INTERNAL_SERVER_ERROR, "boom").into_response()
        }
        _ => Json(json!({"ok": true, "endpoint": endpoint, "data": {}})).into_response(),
    }
}

async fn start_fake_backend() -> (String, Arc<FakeBackend>) {
    let state = Arc::new(FakeBackend::default());
    let router = Router::new()
        .route("/health", get(|| async { Json(json!({"ok": true})) }))
        .route("/v1/run", post(fake_run))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    (format!("http://{addr}"), state)
}

fn servers_for_all_backends(fake_url: &str) -> String {
    let value: Value = serde_json::from_str(REGISTRY_JSON).unwrap();
    let mut servers = serde_json::Map::new();
    for ep in value["endpoints"].as_array().unwrap() {
        let backend = ep["backend"].as_str().unwrap().to_string();
        servers.insert(backend, json!(fake_url));
    }
    Value::Object(servers).to_string()
}

struct Harness {
    state: Arc<AppState>,
    fake: Arc<FakeBackend>,
    control: Arc<common::FakeControl>,
    router: Router,
}

async fn setup(tweak: impl FnOnce(&mut Config)) -> Harness {
    let (fake_url, fake) = start_fake_backend().await;
    let (control_url, control) = common::start_fake_control().await;
    let hosted = Registry::from_json(REGISTRY_JSON, &servers_for_all_backends(&fake_url)).unwrap();
    let mut config = Config::default();
    common::configure_control(&mut config, &control_url);
    tweak(&mut config);
    let state = AppState::new(config, hosted).unwrap();
    let router = app(state.clone());
    Harness {
        state,
        fake,
        control,
        router,
    }
}

async fn send(app: &Router, req: Request<Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
    let response = app.clone().oneshot(req).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), 16 * 1024 * 1024)
        .await
        .unwrap();
    (status, headers, bytes.to_vec())
}

async fn post_json(app: &Router, uri: &str, body: Value) -> (StatusCode, Value) {
    let req = Request::builder()
        .method("POST")
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let (status, _, bytes) = send(app, req).await;
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn get_metrics(app: &Router) -> (StatusCode, HeaderMap, String) {
    let req = Request::builder()
        .method("GET")
        .uri("/metrics")
        .body(Body::empty())
        .unwrap();
    let (status, headers, bytes) = send(app, req).await;
    (status, headers, String::from_utf8(bytes).unwrap())
}

async fn mcp_run(app: &Router, endpoint: &str, input: Value) -> (StatusCode, Value) {
    let body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {"name": "run_read", "arguments": {"endpoint": endpoint, "input": input}}
    });
    let req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .header("mcp-protocol-version", "2025-06-18")
        .header("host", "localhost")
        .body(Body::from(body.to_string()))
        .unwrap();
    let (status, _, bytes) = send(app, req).await;
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

#[tokio::test]
async fn metrics_are_private_and_not_on_the_public_router() {
    let h = setup(|_| {}).await;

    let req = Request::builder()
        .method("GET")
        .uri("/metrics")
        .body(Body::empty())
        .unwrap();
    let (status, _, bytes) = send(&h.router, req).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["error"]["code"], "not_found");

    let private = metrics_app(h.state.clone());
    let (status, headers, text) = get_metrics(&private).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers.get(header::CONTENT_TYPE).unwrap().to_str().unwrap(),
        "text/plain; version=0.0.4; charset=utf-8"
    );
    assert_eq!(
        headers
            .get(header::CACHE_CONTROL)
            .unwrap()
            .to_str()
            .unwrap(),
        "no-store"
    );
    assert!(text.contains("# TYPE openoid_gateway_http_requests_total counter"));
    assert!(text.contains("# TYPE openoid_gateway_upstream_request_duration_seconds histogram"));
    assert!(text.contains("# TYPE openoid_gateway_breaker_state gauge"));
    assert!(text.contains("openoid_gateway_registry_endpoints 122\n"));
    assert!(text.contains("openoid_gateway_registry_providers 14\n"));
    assert!(text.contains("openoid_gateway_catalog_refresh_failures_total 0\n"));
    assert_eq!(metrics::render(&h.state), text);
}

#[tokio::test]
async fn metrics_track_requests_failures_breaker_and_mcp_run() {
    let h = setup(|config| {
        config.breaker.failures_to_open = 2;
        config.breaker.open_for = Duration::from_secs(15);
    })
    .await;

    let (status, _) = post_json(&h.router, "/v1/discover", json!({"query": "stock quote"})).await;
    assert_eq!(status, StatusCode::OK);

    let (status, _) = post_json(
        &h.router,
        "/v1/run",
        json!({"endpoint": "nasdaq--get_stock_quote", "input": {"symbol": "AAPL"}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, body) = post_json(
        &h.router,
        "/v1/run",
        json!({"endpoint": "nasdaq--get_etf_quote", "input": {"symbol": "QQQ"}}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["code"], "invalid_input");

    for _ in 0..2 {
        let (status, body) = post_json(
            &h.router,
            "/v1/run",
            json!({"endpoint": "finviz--get_insider_trading", "input": {}}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_eq!(body["error"]["code"], "upstream_error");
    }
    let (status, body) = post_json(
        &h.router,
        "/v1/run",
        json!({"endpoint": "finviz--get_insider_trading", "input": {}}),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["error"]["code"], "upstream_unavailable");
    assert_eq!(h.fake.hits(), 4);

    let (status, mcp) = mcp_run(
        &h.router,
        "nasdaq--get_stock_quote",
        json!({"symbol": "MSFT"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(mcp["result"]["isError"], false, "unexpected result: {mcp}");

    let text = metrics::render(&h.state);
    for needle in [
        "openoid_gateway_http_requests_total{route=\"/v1/discover\",status=\"200\"} 1\n",
        "openoid_gateway_http_requests_total{route=\"/v1/run\",status=\"200\"} 1\n",
        "openoid_gateway_http_requests_total{route=\"/v1/run\",status=\"400\"} 1\n",
        "openoid_gateway_http_requests_total{route=\"/v1/run\",status=\"502\"} 2\n",
        "openoid_gateway_http_requests_total{route=\"/v1/run\",status=\"503\"} 1\n",
        "openoid_gateway_http_requests_total{route=\"/mcp\",status=\"200\"} 1\n",
        "openoid_gateway_tool_calls_total{provider=\"nasdaq\",endpoint=\"nasdaq--get_stock_quote\",outcome=\"ok\"} 2\n",
        "openoid_gateway_tool_calls_total{provider=\"nasdaq\",endpoint=\"nasdaq--get_etf_quote\",outcome=\"invalid_input\"} 1\n",
        "openoid_gateway_tool_calls_total{provider=\"finviz\",endpoint=\"finviz--get_insider_trading\",outcome=\"upstream_error\"} 2\n",
        "openoid_gateway_tool_calls_total{provider=\"finviz\",endpoint=\"finviz--get_insider_trading\",outcome=\"upstream_unavailable\"} 1\n",
        "openoid_gateway_upstream_requests_total{kind=\"backend\",target=\"nasdaq\",outcome=\"ok\"} 2\n",
        "openoid_gateway_upstream_requests_total{kind=\"backend\",target=\"nasdaq\",outcome=\"invalid_input\"} 1\n",
        "openoid_gateway_upstream_requests_total{kind=\"backend\",target=\"finviz\",outcome=\"upstream_error\"} 2\n",
        "openoid_gateway_upstream_requests_total{kind=\"backend\",target=\"finviz\",outcome=\"upstream_unavailable\"} 1\n",
        "openoid_gateway_upstream_request_duration_seconds_count{kind=\"backend\",target=\"nasdaq\"} 3\n",
        "openoid_gateway_upstream_request_duration_seconds_count{kind=\"backend\",target=\"finviz\"} 3\n",
        "openoid_gateway_upstream_request_duration_seconds_bucket{kind=\"backend\",target=\"nasdaq\",le=\"+Inf\"} 3\n",
    ] {
        assert!(
            text.contains(needle),
            "missing metric line: {needle}\n{text}"
        );
    }
    assert!(text.contains("openoid_gateway_breaker_state{kind=\"backend\",name=\"finviz\"} 2\n"));
    assert!(text.contains("openoid_gateway_breaker_state{kind=\"backend\",name=\"nasdaq\"} 0\n"));
    assert!(text.contains(
        "openoid_gateway_upstream_request_duration_seconds_sum{kind=\"backend\",target=\"nasdaq\"}"
    ));
}

#[tokio::test]
async fn catalog_refresh_updates_registry_gauges_failures_and_timestamp() {
    let h = setup(|_| {}).await;
    let before = metrics::render(&h.state);
    assert!(before.contains("openoid_gateway_registry_endpoints 122\n"));
    assert!(before.contains("openoid_gateway_registry_providers 14\n"));
    assert!(before.contains("openoid_gateway_catalog_refresh_failures_total 0\n"));
    assert!(before.contains("openoid_gateway_catalog_last_success_timestamp_seconds 0\n"));

    h.control
        .set_catalog_error(StatusCode::INTERNAL_SERVER_ERROR);
    let mut etag = None;
    let err = h.state.refresh_catalog(&mut etag).await.unwrap_err();
    assert_eq!(err.status, StatusCode::SERVICE_UNAVAILABLE);
    let failed = metrics::render(&h.state);
    assert!(failed.contains("openoid_gateway_catalog_refresh_failures_total 1\n"));
    assert!(failed.contains("openoid_gateway_catalog_last_success_timestamp_seconds 0\n"));
    assert!(failed.contains("openoid_gateway_registry_endpoints 122\n"));

    *h.control.catalog_error.lock().unwrap() = None;
    let snapshot: Value = serde_json::from_str(SNAPSHOT_JSON).unwrap();
    h.control.set_catalog("\"v1\"", snapshot);
    h.state.refresh_catalog(&mut etag).await.unwrap();
    let refreshed = metrics::render(&h.state);
    assert!(refreshed.contains("openoid_gateway_catalog_refresh_failures_total 1\n"));
    assert!(refreshed.contains("openoid_gateway_registry_endpoints 126\n"));
    assert!(refreshed.contains("openoid_gateway_registry_providers 16\n"));
    let timestamp: u64 = refreshed
        .lines()
        .find_map(|line| {
            line.strip_prefix("openoid_gateway_catalog_last_success_timestamp_seconds ")
        })
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(timestamp > 0);

    // 304 keeps the merged counts and counts as a successful refresh.
    h.state.refresh_catalog(&mut etag).await.unwrap();
    let not_modified = metrics::render(&h.state);
    assert!(not_modified.contains("openoid_gateway_catalog_refresh_failures_total 1\n"));
    assert!(not_modified.contains("openoid_gateway_registry_endpoints 126\n"));

    h.state
        .metrics
        .set_breaker_state("connector", "acme", BreakerStatus::Open);
    assert!(
        metrics::render(&h.state)
            .contains("openoid_gateway_breaker_state{kind=\"connector\",name=\"acme\"} 2\n")
    );
}

#[derive(Default)]
struct FakeConnectorUpstream;

async fn connector_upstream(
    State(_state): State<Arc<FakeConnectorUpstream>>,
    req: Request,
) -> Response {
    match req.uri().path() {
        "/fail" => (StatusCode::INTERNAL_SERVER_ERROR, "boom").into_response(),
        _ => Json(json!({"ok": true})).into_response(),
    }
}

fn connector_endpoint(id: &str, path: &str) -> Value {
    json!({
        "id": id,
        "provider": "up",
        "name": id,
        "description": "connector metrics endpoint",
        "category": "tools",
        "tags": [],
        "price_micros": 0,
        "free": true,
        "kind": "http",
        "spec": {"method": "GET", "path": path},
        "input_schema": {
            "type": "object",
            "properties": {},
            "required": [],
            "additionalProperties": false
        },
        "source": "catalog"
    })
}

#[tokio::test]
async fn connector_runs_are_labelled_per_provider() {
    let upstream_state = Arc::new(FakeConnectorUpstream);
    let upstream_router = Router::new()
        .fallback(any(connector_upstream))
        .with_state(upstream_state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, upstream_router).await.unwrap();
    });

    let snapshot: CatalogSnapshot = serde_json::from_value(json!({
        "version": "test",
        "generated_at": "2026-12-15T00:00:00.000Z",
        "providers": [{
            "id": "up",
            "name": "Up",
            "description": "connector provider",
            "url": "https://up.test",
            "docs_url": null,
            "base_url": format!("http://{addr}"),
            "auth": {"in": "none"}
        }],
        "endpoints": [
            connector_endpoint("up--ok", "/ok"),
            connector_endpoint("up--fail", "/fail"),
        ],
    }))
    .unwrap();

    let (control_url, _control) = common::start_fake_control().await;
    let hosted = Registry::from_json(
        REGISTRY_JSON,
        &servers_for_all_backends("http://127.0.0.1:1"),
    )
    .unwrap();
    let merged = hosted.with_snapshot(&snapshot);
    let mut config = Config::default();
    common::configure_control(&mut config, &control_url);
    let connector = Connector::with_allow_private_for_tests(
        Duration::from_secs(5),
        config.connector.clone(),
    )
    .unwrap();
    let state = AppState::new_with_connector(config, merged, connector).unwrap();
    let router = app(state.clone());

    let (status, _) = post_json(
        &router,
        "/v1/run",
        json!({"endpoint": "up--ok", "input": {}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = post_json(
        &router,
        "/v1/run",
        json!({"endpoint": "up--fail", "input": {}}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "upstream_error");

    let text = metrics::render(&state);
    assert!(text.contains(
        "openoid_gateway_tool_calls_total{provider=\"up\",endpoint=\"up--ok\",outcome=\"ok\"} 1\n"
    ));
    assert!(text.contains(
        "openoid_gateway_tool_calls_total{provider=\"up\",endpoint=\"up--fail\",outcome=\"upstream_error\"} 1\n"
    ));
    assert!(text.contains(
        "openoid_gateway_upstream_requests_total{kind=\"connector\",target=\"up\",outcome=\"ok\"} 1\n"
    ));
    assert!(text.contains(
        "openoid_gateway_upstream_requests_total{kind=\"connector\",target=\"up\",outcome=\"upstream_error\"} 1\n"
    ));
    assert!(text.contains(
        "openoid_gateway_upstream_request_duration_seconds_count{kind=\"connector\",target=\"up\"} 2\n"
    ));
}
