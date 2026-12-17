use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, Request, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};
use tower::ServiceExt;

use openoid_gateway::config::Config;
use openoid_gateway::registry::Registry;
use openoid_gateway::{AppState, app};

mod common;

const REGISTRY_JSON: &str = include_str!("fixtures/registry.json");

#[derive(Default)]
struct FakeBackend {
    hits: Mutex<Vec<(String, Value)>>,
}

impl FakeBackend {
    fn record(&self, endpoint: &str, input: Value) {
        self.hits
            .lock()
            .unwrap()
            .push((endpoint.to_string(), input));
    }

    fn hit_count(&self, endpoint: &str) -> usize {
        self.hits
            .lock()
            .unwrap()
            .iter()
            .filter(|(e, _)| e == endpoint)
            .count()
    }

    fn total_hits(&self) -> usize {
        self.hits.lock().unwrap().len()
    }
}

async fn fake_run(State(state): State<Arc<FakeBackend>>, Json(body): Json<Value>) -> Response {
    let endpoint = body["endpoint"].as_str().unwrap_or("").to_string();
    let input = body["input"].clone();
    state.record(&endpoint, input.clone());
    match endpoint.as_str() {
        "nasdaq--get_stock_quote" => Json(json!({
            "ok": true,
            "endpoint": endpoint,
            "data": {"symbol": input["symbol"], "lastSalePrice": "123.45"}
        }))
        .into_response(),
        "nasdaq--get_etf_quote" => (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": {"code": "invalid_input", "message": "symbol is required"}})),
        )
            .into_response(),
        "nasdaq--get_market_indices" => (
            StatusCode::NOT_FOUND,
            Json(json!({"ok": false, "error": {"code": "not_found", "message": "no data"}})),
        )
            .into_response(),
        "nasdaq--search_symbols" => (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({"ok": false, "error": {"code": "rate_limited", "message": "upstream limited"}})),
        )
            .into_response(),
        "finviz--~get_insider_trading" => {
            (StatusCode::INTERNAL_SERVER_ERROR, "boom").into_response()
        }
        "edmunds--get_makes" => {
            tokio::time::sleep(Duration::from_secs(2)).await;
            Json(json!({"ok": true, "endpoint": endpoint, "data": {}})).into_response()
        }
        "iqair--get_city_air_quality" => (StatusCode::OK, "not json at all").into_response(),
        _ => Json(json!({
            "ok": true,
            "endpoint": endpoint,
            "data": {"echo_endpoint": endpoint, "echo_input": input}
        }))
        .into_response(),
    }
}

async fn start_fake_backend() -> (String, Arc<FakeBackend>) {
    let state = Arc::new(FakeBackend::default());
    let app = Router::new()
        .route("/health", get(|| async { Json(json!({"ok": true})) }))
        .route("/v1/run", post(fake_run))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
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

fn state_for(fake_url: &str, config: Config) -> Arc<AppState> {
    let registry = Registry::from_json(REGISTRY_JSON, &servers_for_all_backends(fake_url)).unwrap();
    AppState::new(config, registry).unwrap()
}

async fn setup(tweak: impl FnOnce(&mut Config)) -> (Arc<FakeBackend>, Arc<AppState>, Router) {
    let (url, fake) = start_fake_backend().await;
    let (control_url, _control) = common::start_fake_control().await;
    let mut config = Config::default();
    common::configure_control(&mut config, &control_url);
    tweak(&mut config);
    let state = state_for(&url, config);
    let router = app(state.clone());
    (fake, state, router)
}

async fn send(app: &Router, req: Request<Body>) -> (StatusCode, HeaderMap, Value) {
    let response = app.clone().oneshot(req).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), 16 * 1024 * 1024)
        .await
        .unwrap();
    let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, headers, body)
}

async fn get_req(app: &Router, uri: &str, xff: Option<&str>) -> (StatusCode, HeaderMap, Value) {
    let mut builder =
        Request::builder()
            .method("GET")
            .uri(uri)
            .extension(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                [172, 19, 0, 6],
                40000,
            ))));
    if let Some(xff) = xff {
        builder = builder.header("x-forwarded-for", xff);
    }
    send(app, builder.body(Body::empty()).unwrap()).await
}

async fn get_json(app: &Router, uri: &str) -> (StatusCode, HeaderMap, Value) {
    get_req(app, uri, None).await
}

async fn post_json(app: &Router, uri: &str, body: Value) -> (StatusCode, HeaderMap, Value) {
    let req = Request::builder()
        .method("POST")
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    send(app, req).await
}

async fn post_raw(app: &Router, uri: &str, body: &str) -> (StatusCode, HeaderMap, Value) {
    let req = Request::builder()
        .method("POST")
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    send(app, req).await
}

fn header_str(headers: &HeaderMap, name: header::HeaderName) -> &str {
    headers.get(name).unwrap().to_str().unwrap()
}

#[tokio::test]
async fn health_and_probe_backends() {
    let (_fake, state, router) = setup(|_| {}).await;

    let (status, headers, body) = get_json(&router, "/health").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        header_str(&headers, header::CONTENT_TYPE),
        "application/json; charset=utf-8"
    );
    assert_eq!(header_str(&headers, header::CACHE_CONTROL), "no-store");
    assert!(headers.contains_key("x-request-id"));
    assert_eq!(body["ok"], true);
    assert!(body["uptime_s"].is_u64());
    assert_eq!(body["endpoints"], 122);

    state.probe_backends().await;
    let (_, _, body) = get_json(&router, "/health").await;
    assert_eq!(body["backends"]["up"], 14);
    assert_eq!(body["backends"]["down"], 0);
}

#[tokio::test]
async fn backend_marked_down_returns_503() {
    let (url, _fake) = start_fake_backend().await;
    let value: Value = serde_json::from_str(REGISTRY_JSON).unwrap();
    let mut servers = serde_json::Map::new();
    for ep in value["endpoints"].as_array().unwrap() {
        let backend = ep["backend"].as_str().unwrap().to_string();
        let target = if backend == "iqair" {
            "http://127.0.0.1:1".to_string()
        } else {
            url.clone()
        };
        servers.insert(backend, json!(target));
    }
    let registry = Registry::from_json(REGISTRY_JSON, &Value::Object(servers).to_string()).unwrap();
    let (control_url, _control) = common::start_fake_control().await;
    let mut config = Config::default();
    common::configure_control(&mut config, &control_url);
    let state = AppState::new(config, registry).unwrap();
    state.probe_backends().await;
    let router = app(state);

    let (_, _, body) = get_json(&router, "/health").await;
    assert_eq!(body["backends"]["up"], 13);
    assert_eq!(body["backends"]["down"], 1);

    let (status, _, body) = post_json(
        &router,
        "/v1/run",
        json!({
            "endpoint": "iqair--get_city_air_quality",
            "input": {"city": "beijing", "country": "china", "state": "beijing"}
        }),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["error"]["code"], "upstream_unavailable");
}

#[tokio::test]
async fn public_catalog_routes() {
    let (_fake, _state, router) = setup(|_| {}).await;

    let (status, _, stats) = get_json(&router, "/public/v1/stats").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        stats,
        json!({
            "endpoint_count": 122,
            "provider_count": 14,
            "category_count": 8,
            "free_endpoints": 122
        })
    );

    let (status, _, providers) = get_json(&router, "/public/v1/providers").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(providers["count"], 14);
    let items = providers["items"].as_array().unwrap();
    assert_eq!(items.len(), 14);
    let nasdaq = items.iter().find(|p| p["id"] == "nasdaq").unwrap();
    assert_eq!(nasdaq["endpoint_count"], 20);
    assert_eq!(nasdaq["from_micros"], 0);
    assert_eq!(nasdaq["credential_required"], false);
    assert_eq!(nasdaq["connector"], false);
    assert_eq!(nasdaq["configured"], false);
    assert_eq!(nasdaq["byok_available"], false);
    assert!(nasdaq["docs_url"].is_string());

    let (status, _, categories) = get_json(&router, "/public/v1/categories").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(categories["count"], 8);
    let equities = categories["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == "equities")
        .unwrap();
    assert_eq!(equities["name"], "equities");
    assert_eq!(equities["endpoint_count"], 26);
    assert_eq!(equities["from_micros"], 0);
    assert!(equities["description"].is_string());
}

#[tokio::test]
async fn public_endpoints_list_and_detail() {
    let (_fake, _state, router) = setup(|_| {}).await;

    let (status, _, body) = get_json(
        &router,
        "/public/v1/endpoints?provider=nasdaq&limit=2&offset=1",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["query"], "");
    assert_eq!(body["total"], 20);
    assert_eq!(body["count"], 2);
    assert_eq!(body["limit"], 2);
    assert_eq!(body["offset"], 1);
    let items = body["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert!(items.iter().all(|i| i["provider"] == "nasdaq"));
    let card = &items[0];
    assert!(card["id"].is_string());
    assert!(card["name"].is_string());
    assert!(card["description"].is_string());
    assert!(card["category"].is_string());
    assert!(card["tags"].is_array());
    assert_eq!(card["price_micros"], 0);
    assert_eq!(card["price_usd"], 0);
    assert_eq!(card["free"], true);
    assert!(card["required"].is_array());
    assert!(card.get("input_schema").is_none());
    assert!(card.get("score").is_none());
    assert!(card.get("matched").is_none());

    let (status, _, body) = get_json(&router, "/public/v1/endpoints?q=stock%20quote").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["query"], "stock quote");
    assert_eq!(body["items"][0]["id"], "nasdaq--get_stock_quote");
    assert!(body["items"][0].get("input_schema").is_none());

    let (status, _, body) = get_json(&router, "/public/v1/endpoints?tag=free&limit=200").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["total"], 106);

    let (status, _, detail) =
        get_json(&router, "/public/v1/endpoints/nasdaq--get_stock_quote").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(detail["id"], "nasdaq--get_stock_quote");
    assert_eq!(detail["provider"], "nasdaq");
    assert_eq!(detail["price_micros"], 0);
    assert_eq!(detail["price_usd"], 0);
    assert_eq!(detail["free"], true);
    assert_eq!(detail["required"], json!(["symbol"]));
    assert_eq!(detail["request"], Value::Null);
    assert!(detail["input_schema"]["properties"]["symbol"].is_object());
    assert_eq!(detail["provider_info"]["id"], "nasdaq");
    assert!(detail["provider_info"]["name"].is_string());
    assert!(detail["provider_info"]["description"].is_string());

    // Aliases resolve to the canonical endpoint and echo the canonical id.
    let (status, _, alias) = get_json(
        &router,
        "/public/v1/endpoints/aaa_gas_prices--get_national_average",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(alias["id"], "aaa_gas_prices--get_national_average");
    let (status, _, raw) = get_json(
        &router,
        "/public/v1/endpoints/aaa-gas-prices--~get_national_average",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(raw["id"], "aaa_gas_prices--get_national_average");

    let (status, _, body) = get_json(&router, "/public/v1/endpoints/nope--nope").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["code"], "endpoint_not_found");
}

#[tokio::test]
async fn crawler_ua_and_ip_headers_do_not_break_rest_flow() {
    let (_fake, _state, router) = setup(|_| {}).await;
    let crawler_ua =
        "Mozilla/5.0 (compatible; PerplexityBot/1.0; +https://perplexity.ai/perplexitybot)";

    let req = Request::builder()
        .method("GET")
        .uri("/SKILL.md")
        .header("user-agent", crawler_ua)
        .header("x-forwarded-for", "203.0.113.7")
        .body(Body::empty())
        .unwrap();
    let (status, _, _) = send(&router, req).await;
    assert_eq!(status, StatusCode::OK);

    let req = Request::builder()
        .method("POST")
        .uri("/v1/discover")
        .header("content-type", "application/json")
        .header("user-agent", crawler_ua)
        .header("x-forwarded-for", "203.0.113.7")
        .body(Body::from(r#"{"query":"stock quote","limit":2}"#))
        .unwrap();
    let (status, _, body) = send(&router, req).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["count"], 2);

    let req = Request::builder()
        .method("POST")
        .uri("/v1/inspect")
        .header("content-type", "application/json")
        .header("user-agent", crawler_ua)
        .body(Body::from(r#"{"endpoint":"nasdaq--get_stock_quote"}"#))
        .unwrap();
    let (status, _, body) = send(&router, req).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["id"], "nasdaq--get_stock_quote");

    let req = Request::builder()
        .method("POST")
        .uri("/v1/run")
        .header("content-type", "application/json")
        .header("user-agent", crawler_ua)
        .body(Body::from(
            r#"{"endpoint":"nasdaq--get_stock_quote","input":{"symbol":"AAPL"}}"#,
        ))
        .unwrap();
    let (status, _, body) = send(&router, req).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "ok");
}

#[tokio::test]
async fn discover_route() {
    let (_fake, _state, router) = setup(|_| {}).await;

    let (status, _, body) =
        post_json(&router, "/v1/discover", json!({"query": "stock quote"})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["offset"], 0);
    assert_eq!(body["limit"], 20);
    assert_eq!(body["count"], body["items"].as_array().unwrap().len());
    assert!(body["total"].as_u64().unwrap() >= 1);
    let first = &body["items"][0];
    assert_eq!(first["id"], "nasdaq--get_stock_quote");
    assert_eq!(first["provider"], "nasdaq");
    assert_eq!(first["score"], 19);
    assert_eq!(first["matched"], json!(["stock", "quote"]));
    assert_eq!(first["free"], true);
    assert_eq!(first["required"], json!(["symbol"]));
    assert!(first.get("input_schema").is_none());

    let (_, _, body) = post_json(
        &router,
        "/v1/discover",
        json!({"query": "quote", "provider": "nasdaq", "limit": 2}),
    )
    .await;
    assert_eq!(body["count"], 2);
    assert_eq!(body["limit"], 2);
    assert!(
        body["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|i| i["provider"] == "nasdaq")
    );

    let (_, _, body) = post_json(&router, "/v1/discover", json!({})).await;
    assert_eq!(body["total"], 122);
    assert_eq!(body["limit"], 20);
    assert_eq!(body["items"][0]["score"], 0);
    assert_eq!(body["items"][0]["matched"], json!([]));

    let (_, _, body) = post_json(&router, "/v1/discover", json!({"limit": 500})).await;
    assert_eq!(body["limit"], 200);
    assert_eq!(body["count"], 122);

    let (_, _, body) = post_json(&router, "/v1/discover", json!({"limit": 0})).await;
    assert_eq!(body["limit"], 20);

    let (status, _, body) = post_raw(&router, "/v1/discover", "{not json").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["code"], "invalid_input");
}

#[tokio::test]
async fn inspect_route() {
    let (_fake, _state, router) = setup(|_| {}).await;

    let (status, _, body) = post_json(
        &router,
        "/v1/inspect",
        json!({"endpoint": "nasdaq--get_stock_quote"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["id"], "nasdaq--get_stock_quote");
    assert_eq!(body["required"], json!(["symbol"]));
    assert_eq!(body["request"], Value::Null);
    assert!(body["input_schema"].is_object());
    assert_eq!(body["provider_info"]["id"], "nasdaq");

    // Raw repo id alias is accepted and canonical id echoed.
    let (status, _, body) = post_json(
        &router,
        "/v1/inspect",
        json!({"endpoint": "yahoo-finance-free--get-quote"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["id"], "yahoo_finance--get_quote");
    assert_eq!(body["provider"], "yahoo-finance");
    assert_eq!(body["provider_info"]["id"], "yahoo-finance");

    let (status, _, body) =
        post_json(&router, "/v1/inspect", json!({"endpoint": "nope--nope"})).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["code"], "endpoint_not_found");

    let (status, _, body) = post_json(&router, "/v1/inspect", json!({})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["code"], "invalid_input");
}

#[tokio::test]
async fn run_happy_path_sends_raw_repo_id() {
    let (fake, _state, router) = setup(|_| {}).await;

    let (status, headers, body) = post_json(
        &router,
        "/v1/run",
        json!({"endpoint": "nasdaq--get_stock_quote", "input": {"symbol": "AAPL"}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        header_str(&headers, header::CONTENT_TYPE),
        "application/json; charset=utf-8"
    );
    assert_eq!(header_str(&headers, header::CACHE_CONTROL), "no-store");
    assert_eq!(body["status"], "ok");
    assert_eq!(body["endpoint"], "nasdaq--get_stock_quote");
    assert_eq!(body["cost_micros"], 0);
    assert_eq!(body["cost_usd"], 0);
    assert!(body["elapsed_ms"].is_u64());
    assert_eq!(
        body["output"],
        json!({"symbol": "AAPL", "lastSalePrice": "123.45"})
    );
    let run_id = body["run_id"].as_str().unwrap();
    assert!(run_id.starts_with("run_"));
    assert_eq!(run_id.len(), 20);
    assert!(
        run_id[4..]
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    );

    let hits = fake.hits.lock().unwrap().clone();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].0, "nasdaq--get_stock_quote");
    assert_eq!(hits[0].1, json!({"symbol": "AAPL"}));

    // Canonical spelling of a provider with a raw `~` repo id reaches the backend raw.
    let (status, _, body) = post_json(
        &router,
        "/v1/run",
        json!({"endpoint": "aaa_gas_prices--get_national_average"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["endpoint"], "aaa_gas_prices--get_national_average");
    assert_eq!(
        body["output"]["echo_endpoint"],
        "aaa-gas-prices--~get_national_average"
    );
    assert_eq!(fake.hit_count("aaa-gas-prices--~get_national_average"), 1);

    // Raw spelling is accepted too and echoes the canonical id.
    let (status, _, body) = post_json(
        &router,
        "/v1/run",
        json!({"endpoint": "aaa-gas-prices--~get_national_average"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["endpoint"], "aaa_gas_prices--get_national_average");
    assert_eq!(fake.hit_count("aaa-gas-prices--~get_national_average"), 2);

    // Defaults from the schema are applied before the backend sees the input.
    let (status, _, _) = post_json(
        &router,
        "/v1/run",
        json!({"endpoint": "yahoo_finance--get_historical_data", "input": {"symbol": "AAPL"}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let hits = fake.hits.lock().unwrap().clone();
    let yahoo = hits
        .iter()
        .find(|(e, _)| e == "yahoo-finance-free--get-historical-data")
        .unwrap();
    assert_eq!(
        yahoo.1,
        json!({"symbol": "AAPL", "range": "1mo", "interval": "1d"})
    );
}

#[tokio::test]
async fn run_validation_errors_happen_before_backend() {
    let (fake, _state, router) = setup(|_| {}).await;

    let (status, _, body) = post_json(
        &router,
        "/v1/run",
        json!({"endpoint": "nasdaq--get_stock_quote", "input": {}}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["code"], "invalid_input");
    assert_eq!(
        body["error"]["message"],
        "input does not match the endpoint schema"
    );
    assert_eq!(
        body["error"]["details"]["issues"],
        json!([{"path": "symbol", "message": "is required"}])
    );

    let (status, _, body) = post_json(
        &router,
        "/v1/run",
        json!({"endpoint": "nasdaq--get_stock_quote", "input": {"symbol": "AAPL", "bogus": 1}}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body["error"]["details"]["issues"],
        json!([{"path": "bogus", "message": "is not a declared field"}])
    );

    let (status, _, body) = post_json(
        &router,
        "/v1/run",
        json!({"endpoint": "nasdaq--get_stock_quote", "input": "AAPL"}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body["error"]["details"]["issues"],
        json!([{"path": "", "message": "input must be an object"}])
    );

    let (status, _, body) = post_json(
        &router,
        "/v1/run",
        json!({"endpoint": "nasdaq--get_stock_quote", "input": {"symbol": "AAPL", "asset_class": "crypto"}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let _ = body;

    // Enum failure on a fresh call.
    let (status, _, body) = post_json(
        &router,
        "/v1/run",
        json!({"endpoint": "nasdaq--get_stock_quote", "input": {"symbol": "AAPL", "asset_class": "bogus"}}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body["error"]["details"]["issues"][0]["message"],
        "must be one of stocks, etf, mutualfunds, crypto"
    );

    // Only the valid call reached the backend (and it was validated).
    assert_eq!(fake.total_hits(), 1);
}

#[tokio::test]
async fn run_unknown_endpoint_is_404() {
    let (fake, _state, router) = setup(|_| {}).await;
    let (status, _, body) = post_json(&router, "/v1/run", json!({"endpoint": "nope--nope"})).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["code"], "endpoint_not_found");
    assert_eq!(fake.total_hits(), 0);
}

#[tokio::test]
async fn run_maps_backend_errors() {
    let (_fake, _state, router) = setup(|c| {
        c.upstream.request_timeout = Duration::from_millis(120);
    })
    .await;

    // 400 invalid_input envelope -> 400 invalid_input
    let (status, _, body) = post_json(
        &router,
        "/v1/run",
        json!({"endpoint": "nasdaq--get_etf_quote", "input": {"symbol": "QQQ"}}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["code"], "invalid_input");
    assert_eq!(body["error"]["message"], "symbol is required");

    // Any other handler failure envelope -> 422 with the backend code.
    let (status, _, body) = post_json(
        &router,
        "/v1/run",
        json!({"endpoint": "nasdaq--get_market_indices", "input": {}}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "not_found");
    assert_eq!(body["error"]["message"], "no data");

    // 429 rate_limited envelope -> 429 upstream_rate_limited
    let (status, headers, body) = post_json(
        &router,
        "/v1/run",
        json!({"endpoint": "nasdaq--search_symbols", "input": {"query": "AAPL"}}),
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(body["error"]["code"], "upstream_rate_limited");
    assert_eq!(header_str(&headers, header::RETRY_AFTER), "1");

    // 200 non-JSON body -> 502 upstream_error with details.status
    let (status, _, body) = post_json(
        &router,
        "/v1/run",
        json!({
            "endpoint": "iqair--get_city_air_quality",
            "input": {"city": "beijing", "country": "china", "state": "beijing"}
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert_eq!(body["error"]["code"], "upstream_error");
    assert_eq!(body["error"]["details"]["status"], 200);

    // Gateway request timeout -> 504 upstream_timeout
    let (status, _, body) = post_json(
        &router,
        "/v1/run",
        json!({"endpoint": "edmunds--get_makes", "input": {}}),
    )
    .await;
    assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
    assert_eq!(body["error"]["code"], "upstream_timeout");
}

#[tokio::test]
async fn breaker_opens_after_five_boom_and_stops_hits() {
    let (fake, _state, router) = setup(|_| {}).await;

    for _ in 0..5 {
        let (status, _, body) = post_json(
            &router,
            "/v1/run",
            json!({"endpoint": "finviz--get_insider_trading", "input": {}}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_eq!(body["error"]["code"], "upstream_error");
        assert_eq!(body["error"]["details"]["status"], 500);
    }
    assert_eq!(fake.hit_count("finviz--~get_insider_trading"), 5);

    let (status, _, body) = post_json(
        &router,
        "/v1/run",
        json!({"endpoint": "finviz--get_insider_trading", "input": {}}),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["error"]["code"], "upstream_unavailable");
    assert_eq!(fake.hit_count("finviz--~get_insider_trading"), 5);
}

#[tokio::test]
async fn per_backend_semaphore_full_returns_503() {
    let (_fake, _state, router) = setup(|c| {
        c.upstream.request_timeout = Duration::from_millis(400);
        c.upstream.max_inflight_per_backend = 1;
    })
    .await;

    let first_router = router.clone();
    let first = tokio::spawn(async move {
        post_json(
            &first_router,
            "/v1/run",
            json!({"endpoint": "edmunds--get_makes", "input": {}}),
        )
        .await
    });
    tokio::time::sleep(Duration::from_millis(80)).await;

    let (status, _, body) = post_json(
        &router,
        "/v1/run",
        json!({"endpoint": "edmunds--get_makes", "input": {}}),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["error"]["code"], "upstream_unavailable");

    let (status, _, body) = first.await.unwrap();
    assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
    assert_eq!(body["error"]["code"], "upstream_timeout");
}

#[tokio::test]
async fn backend_4xx_does_not_open_breaker() {
    let (_fake, _state, router) = setup(|_| {}).await;
    for _ in 0..6 {
        let (status, _, body) = post_json(
            &router,
            "/v1/run",
            json!({"endpoint": "nasdaq--get_market_indices", "input": {}}),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["error"]["code"], "not_found");
    }
    let (status, _, _) = post_json(
        &router,
        "/v1/run",
        json!({"endpoint": "nasdaq--get_stock_quote", "input": {"symbol": "AAPL"}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn body_over_cap_is_413_payload_too_large() {
    let (_fake, _state, router) = setup(|c| c.limits.max_body_bytes = 512).await;
    let body = format!(
        r#"{{"endpoint":"nasdaq--get_stock_quote","input":{{"symbol":"{}"}}}}"#,
        "A".repeat(600)
    );
    let (status, headers, payload) = post_raw(&router, "/v1/run", &body).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(payload["error"]["code"], "payload_too_large");
    assert_eq!(
        header_str(&headers, header::CONTENT_TYPE),
        "application/json; charset=utf-8"
    );
    assert_eq!(header_str(&headers, header::CACHE_CONTROL), "no-store");
}

#[tokio::test]
async fn rate_limit_returns_429_after_burst() {
    let (_fake, _state, router) = setup(|c| {
        c.limits.rate_limit_burst = 3;
        c.limits.rate_limit_per_min = 120;
    })
    .await;

    for _ in 0..3 {
        let (status, _, _) = get_req(&router, "/public/v1/stats", Some("203.0.113.9")).await;
        assert_eq!(status, StatusCode::OK);
    }
    let (status, headers, body) = get_req(&router, "/public/v1/stats", Some("203.0.113.9")).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(body["error"]["code"], "rate_limited");
    assert_eq!(header_str(&headers, header::RETRY_AFTER), "1");

    // Another client still has its own bucket.
    let (status, _, _) = get_req(&router, "/public/v1/stats", Some("203.0.113.10")).await;
    assert_eq!(status, StatusCode::OK);

    // /health is exempt from the limiter.
    for _ in 0..5 {
        let (status, _, _) = get_req(&router, "/health", Some("203.0.113.9")).await;
        assert_eq!(status, StatusCode::OK);
    }
}

#[tokio::test]
async fn unknown_path_is_404_and_wrong_method_is_405() {
    let (_fake, _state, router) = setup(|_| {}).await;

    let (status, _, body) = get_json(&router, "/nope").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["code"], "not_found");

    let req = Request::builder()
        .method("POST")
        .uri("/health")
        .body(Body::empty())
        .unwrap();
    let (status, _, body) = send(&router, req).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(body["error"]["code"], "method_not_allowed");

    let (status, _, body) = get_json(&router, "/v1/run").await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(body["error"]["code"], "method_not_allowed");

    let (status, _, body) = post_json(&router, "/v1/run", json!("missing endpoint")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["code"], "invalid_input");
}
