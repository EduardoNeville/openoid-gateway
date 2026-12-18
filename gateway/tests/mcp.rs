use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Json;
use axum::Router;
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post};
use serde_json::{Value, json};

use openoid_gateway::config::{Config, McpConfig};
use openoid_gateway::registry::{CatalogSnapshot, Registry};
use openoid_gateway::{AppState, app};

mod common;

const REGISTRY_JSON: &str = include_str!("fixtures/registry.json");
const SNAPSHOT_JSON: &str = include_str!("fixtures/catalog_snapshot.json");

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

    fn hits(&self) -> Vec<(String, Value)> {
        self.hits.lock().unwrap().clone()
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
        _ => Json(json!({"ok": true, "endpoint": endpoint, "data": {"echo_endpoint": endpoint}}))
            .into_response(),
    }
}

async fn fake_connector(
    State(state): State<Arc<FakeBackend>>,
    req: axum::extract::Request,
) -> Response {
    let method = req.method().as_str().to_string();
    let path = req.uri().path().to_string();
    state.record(&path, json!({ "method": method }));
    Json(json!({"ok": true, "path": path, "method": method})).into_response()
}

async fn start_fake_connector_upstream() -> (String, Arc<FakeBackend>) {
    let state = Arc::new(FakeBackend::default());
    let router = Router::new()
        .fallback(any(fake_connector))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    (format!("http://{addr}"), state)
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

async fn start_gateway(tweak: impl FnOnce(&mut Config)) -> (String, Arc<FakeBackend>) {
    let (url, fake, _control) = start_gateway_with_control(tweak).await;
    (url, fake)
}

async fn start_gateway_with_control(
    tweak: impl FnOnce(&mut Config),
) -> (String, Arc<FakeBackend>, Arc<common::FakeControl>) {
    let (fake_url, fake) = start_fake_backend().await;
    let registry =
        Registry::from_json(REGISTRY_JSON, &servers_for_all_backends(&fake_url)).unwrap();
    let (control_url, control) = common::start_fake_control().await;
    let mut config = Config::default();
    common::configure_control(&mut config, &control_url);
    tweak(&mut config);
    let state = AppState::new(config, registry).unwrap();
    let router = app(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    (format!("http://{addr}/mcp"), fake, control)
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap()
}

async fn raw_post(
    url: &str,
    host: Option<&str>,
    protocol_version: Option<&str>,
    body: &Value,
) -> reqwest::Response {
    let mut req = client()
        .post(url)
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .json(body);
    if let Some(host) = host {
        req = req.header("host", host);
    }
    if let Some(version) = protocol_version {
        req = req.header("mcp-protocol-version", version);
    }
    req.send().await.unwrap()
}

async fn rpc(
    url: &str,
    host: Option<&str>,
    id: u64,
    method: &str,
    params: Value,
) -> (StatusCode, Value) {
    let body = if params.is_null() {
        json!({"jsonrpc": "2.0", "id": id, "method": method})
    } else {
        json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
    };
    let response = raw_post(url, host, Some("2025-06-18"), &body).await;
    let status = response.status();
    let value = response.json().await.unwrap();
    (status, value)
}

async fn initialize(url: &str) -> (StatusCode, Option<String>, Value) {
    let body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "test", "version": "1.0"}
        }
    });
    let response = raw_post(url, None, None, &body).await;
    let status = response.status();
    let session = response
        .headers()
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let value: Value = response.json().await.unwrap();
    (status, session, value)
}

#[tokio::test]
async fn initialize_is_stateless_and_returns_expected_server_info() {
    let (url, _fake) = start_gateway(|_| {}).await;
    let (status, session, body) = initialize(&url).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        session.is_none(),
        "stateless server must not issue a session id"
    );
    assert_eq!(body["jsonrpc"], "2.0");
    assert_eq!(body["id"], 1);
    assert_eq!(body["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(body["result"]["serverInfo"]["name"], "openoid-gateway");
    assert!(body["result"]["capabilities"]["tools"].is_object());
    assert!(body["result"]["capabilities"]["resources"].is_null());
    assert!(body["result"]["capabilities"]["prompts"].is_null());
    let instructions = body["result"]["instructions"].as_str().unwrap();
    assert!(instructions.len() <= 4096, "{} chars", instructions.len());
    assert!(instructions.contains("discover"));
    assert!(instructions.contains("run_read"));
    assert!(instructions.contains("run_write"));
    assert!(instructions.contains("Never invent an endpoint id"));
    assert!(!instructions.contains("Providers:"));
    assert!(!instructions.contains("weather-underground (forecasts"));
}

#[tokio::test]
async fn tools_list_returns_annotated_discover_inspect_run_read_and_run_write() {
    let (url, _fake) = start_gateway(|_| {}).await;
    let (status, body) = rpc(&url, None, 2, "tools/list", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    let tools = body["result"]["tools"].as_array().unwrap();
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, vec!["discover", "inspect", "run_read", "run_write"]);
    for tool in tools {
        assert!(
            !tool["title"].as_str().unwrap_or_default().is_empty(),
            "{} needs a title",
            tool["name"]
        );
        let description = tool["description"].as_str().unwrap();
        assert!(description.contains("Use when"), "{description}");
        assert!(description.contains("Not for"), "{description}");
    }
    let discover = &tools[0];
    assert_eq!(discover["inputSchema"]["required"], json!(["query"]));
    assert_eq!(
        discover["inputSchema"]["properties"]["limit"]["default"],
        10
    );
    assert_eq!(
        discover["inputSchema"]["properties"]["limit"]["maximum"],
        50
    );
    assert_eq!(discover["annotations"]["readOnlyHint"], true);
    assert_eq!(discover["annotations"]["destructiveHint"], false);
    let discover_description = discover["description"].as_str().unwrap();
    assert!(discover_description.contains("14 providers"));
    assert!(discover_description.contains("aaa-gas-prices"));
    assert!(discover_description.contains("nasdaq"));

    let inspect = &tools[1];
    assert_eq!(inspect["inputSchema"]["required"], json!(["endpoint"]));
    assert_eq!(inspect["annotations"]["readOnlyHint"], true);
    assert_eq!(inspect["annotations"]["destructiveHint"], false);

    let run_read = &tools[2];
    assert_eq!(run_read["inputSchema"]["required"], json!(["endpoint"]));
    assert_eq!(
        run_read["inputSchema"]["properties"]["input"]["type"],
        "object"
    );
    assert_eq!(run_read["annotations"]["readOnlyHint"], true);
    assert_eq!(run_read["annotations"]["destructiveHint"], false);

    let run_write = &tools[3];
    assert_eq!(run_write["inputSchema"]["required"], json!(["endpoint"]));
    assert_eq!(
        run_write["inputSchema"]["properties"]["input"]["type"],
        "object"
    );
    assert_eq!(run_write["annotations"]["readOnlyHint"], false);
    assert_eq!(run_write["annotations"]["destructiveHint"], true);
}

#[tokio::test]
async fn initialize_with_client_info_and_crawler_ua_keeps_mcp_flow_intact() {
    let (url, _fake) = start_gateway(|_| {}).await;
    let body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "Claude Desktop", "version": "9.9.9"}
        }
    });
    let response = client()
        .post(&url)
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .header(
            "user-agent",
            "Mozilla/5.0 AppleWebKit/537.36 (KHTML, like Gecko); compatible; GPTBot/1.4; +https://openai.com/gptbot",
        )
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let value: Value = response.json().await.unwrap();
    assert_eq!(value["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(value["result"]["serverInfo"]["name"], "openoid-gateway");
    assert!(value["result"]["capabilities"]["tools"].is_object());

    let (status, body) = rpc(&url, None, 2, "tools/list", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    let names: Vec<&str> = body["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["discover", "inspect", "run_read", "run_write"]);
}

async fn call_tool(url: &str, name: &str, arguments: Value) -> Value {
    let (status, body) = rpc(
        url,
        None,
        3,
        "tools/call",
        json!({"name": name, "arguments": arguments}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    body
}

async fn start_gateway_merged(
    tweak: impl FnOnce(&mut Config),
) -> (String, Arc<FakeBackend>, Arc<common::FakeControl>) {
    let (fake_url, fake) = start_fake_backend().await;
    let value: Value = serde_json::from_str(REGISTRY_JSON).unwrap();
    let mut servers = serde_json::Map::new();
    for ep in value["endpoints"].as_array().unwrap() {
        let backend = ep["backend"].as_str().unwrap().to_string();
        servers.insert(backend, json!(fake_url));
    }
    servers.insert("openoid-native".into(), json!(fake_url));
    let hosted = Registry::from_json(REGISTRY_JSON, &Value::Object(servers).to_string()).unwrap();
    let snapshot: CatalogSnapshot = serde_json::from_str(SNAPSHOT_JSON).unwrap();
    let merged = hosted.with_snapshot(&snapshot);
    let (control_url, control) = common::start_fake_control().await;
    let mut config = Config::default();
    common::configure_control(&mut config, &control_url);
    tweak(&mut config);
    let state = AppState::new(config, merged).unwrap();
    let router = app(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    (format!("http://{addr}/mcp"), fake, control)
}

async fn start_gateway_connector() -> (String, Arc<FakeBackend>, Arc<common::FakeControl>) {
    let (fake_url, _fake) = start_fake_backend().await;
    let (upstream_url, upstream) = start_fake_connector_upstream().await;
    let value: Value = serde_json::from_str(REGISTRY_JSON).unwrap();
    let mut servers = serde_json::Map::new();
    for ep in value["endpoints"].as_array().unwrap() {
        let backend = ep["backend"].as_str().unwrap().to_string();
        servers.insert(backend, json!(fake_url));
    }
    servers.insert("openoid-native".into(), json!(fake_url));
    let hosted = Registry::from_json(REGISTRY_JSON, &Value::Object(servers).to_string()).unwrap();
    let mut snapshot: CatalogSnapshot = serde_json::from_str(SNAPSHOT_JSON).unwrap();
    for provider in &mut snapshot.providers {
        if provider.id == "acme" {
            provider.base_url = Some(upstream_url.clone());
        }
    }
    let merged = hosted.with_snapshot(&snapshot);
    let (control_url, control) = common::start_fake_control().await;
    let mut config = Config::default();
    common::configure_control(&mut config, &control_url);
    let connector = openoid_gateway::connector::Connector::with_allow_private_for_tests(
        config.upstream.request_timeout,
        config.connector.clone(),
    )
    .unwrap();
    let state = AppState::new_with_connector(config, merged, connector).unwrap();
    let router = app(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    (format!("http://{addr}/mcp"), upstream, control)
}

async fn call_tool_headers(
    url: &str,
    name: &str,
    arguments: Value,
    headers: &[(&str, &str)],
) -> Value {
    let body = json!({
        "jsonrpc": "2.0",
        "id": 9,
        "method": "tools/call",
        "params": {"name": name, "arguments": arguments}
    });
    let mut request = client()
        .post(url)
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .header("mcp-protocol-version", "2025-06-18")
        .json(&body);
    for (key, value) in headers {
        request = request.header(*key, *value);
    }
    let response = request.send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    response.json().await.unwrap()
}

#[tokio::test]
async fn tools_call_run_threads_auth_and_idempotency_headers() {
    let (url, fake, control) = start_gateway_merged(|_| {}).await;
    control.add_account("ok_key", "acct_1");

    let args = json!({"endpoint": "nativeco--compute", "input": {"value": "v"}});

    // Paid native endpoint with no key -> tool error unauthorized, no claim.
    let body = call_tool_headers(&url, "run_read", args.clone(), &[]).await;
    let result = &body["result"];
    assert_eq!(result["isError"], true);
    let parsed: Value =
        serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(parsed["error"]["code"], "unauthorized");
    assert!(control.claims().is_empty());
    assert_eq!(fake.hits().len(), 0);

    // Invalid key -> unauthorized invalid api key.
    let body = call_tool_headers(&url, "run_read", args.clone(), &[("x-api-key", "bad")]).await;
    let result = &body["result"];
    assert_eq!(result["isError"], true);
    let parsed: Value =
        serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(parsed["error"]["code"], "unauthorized");
    assert_eq!(parsed["error"]["message"], "invalid api key");
    assert!(control.claims().is_empty());

    // Valid bearer key reaches claim, native backend and finish.
    let body = call_tool_headers(
        &url,
        "run_read",
        args,
        &[
            ("authorization", "Bearer ok_key"),
            ("idempotency-key", "mcp-idem"),
        ],
    )
    .await;
    let result = &body["result"];
    assert_eq!(result["isError"], false, "unexpected result: {result}");
    let envelope = &result["structuredContent"];
    assert_eq!(envelope["status"], "ok");
    assert_eq!(envelope["endpoint"], "nativeco--compute");
    assert_eq!(envelope["output"]["echo_endpoint"], "nativeco--compute");
    let claims = control.claims();
    assert_eq!(claims.len(), 1);
    assert_eq!(claims[0]["account_id"], "acct_1");
    assert_eq!(claims[0]["idem_key"], "mcp-idem");
    assert_eq!(control.finishes()[0]["status"], "ok");
    assert_eq!(fake.hits().len(), 1);
    assert_eq!(fake.hits()[0].0, "nativeco--compute");
}

#[tokio::test]
async fn tools_call_discover_returns_ranked_cards() {
    let (url, _fake) = start_gateway(|_| {}).await;
    let body = call_tool(
        &url,
        "discover",
        json!({"query": "stock quote", "limit": 3}),
    )
    .await;
    assert!(body.get("error").is_none(), "unexpected error: {body}");
    let result = &body["result"];
    assert_eq!(result["isError"], false);
    let structured = &result["structuredContent"];
    assert_eq!(structured["items"][0]["id"], "nasdaq--get_stock_quote");
    assert_eq!(structured["items"][0]["read_only"], true);
    assert_eq!(structured["items"][0]["provider"], "nasdaq");
    assert_eq!(structured["limit"], 3);
    assert_eq!(structured["count"], 3);
    assert!(structured["total"].as_u64().unwrap() >= 3);
    assert!(structured["items"][0].get("input_schema").is_none());
    let text = result["content"][0]["text"].as_str().unwrap();
    let parsed: Value = serde_json::from_str(text).unwrap();
    assert_eq!(&parsed, structured);
}

#[tokio::test]
async fn tools_call_inspect_returns_authoritative_schema() {
    let (url, _fake) = start_gateway(|_| {}).await;
    let body = call_tool(
        &url,
        "inspect",
        json!({"endpoint": "nasdaq--get_stock_quote"}),
    )
    .await;
    let result = &body["result"];
    assert_eq!(result["isError"], false);
    let structured = &result["structuredContent"];
    assert_eq!(structured["id"], "nasdaq--get_stock_quote");
    assert_eq!(structured["read_only"], true);
    assert_eq!(structured["provider_info"]["id"], "nasdaq");
    assert_eq!(structured["input_schema"]["required"], json!(["symbol"]));
    let text = result["content"][0]["text"].as_str().unwrap();
    let parsed: Value = serde_json::from_str(text).unwrap();
    assert_eq!(&parsed, structured);
}

#[tokio::test]
async fn tools_call_run_happy_path_returns_envelope() {
    let (url, fake) = start_gateway(|_| {}).await;
    let body = call_tool(
        &url,
        "run_read",
        json!({"endpoint": "nasdaq--get_stock_quote", "input": {"symbol": "AAPL"}}),
    )
    .await;
    assert!(body.get("error").is_none(), "unexpected error: {body}");
    let result = &body["result"];
    assert_eq!(result["isError"], false);
    let envelope = &result["structuredContent"];
    let run_id = envelope["run_id"].as_str().unwrap();
    assert!(run_id.starts_with("run_"));
    assert_eq!(run_id.len(), 20);
    assert_eq!(envelope["status"], "ok");
    assert_eq!(envelope["endpoint"], "nasdaq--get_stock_quote");
    assert_eq!(envelope["cost_micros"], 0);
    assert_eq!(envelope["cost_usd"], 0);
    assert!(envelope["elapsed_ms"].is_u64());
    assert_eq!(envelope["output"]["symbol"], "AAPL");
    assert_eq!(envelope["output"]["lastSalePrice"], "123.45");
    let text = result["content"][0]["text"].as_str().unwrap();
    let parsed: Value = serde_json::from_str(text).unwrap();
    assert_eq!(&parsed, envelope);
    assert_eq!(fake.hits().len(), 1);
}

#[tokio::test]
async fn tools_call_run_resolves_alias_to_backend_repo_id() {
    let (url, fake) = start_gateway(|_| {}).await;
    let body = call_tool(
        &url,
        "run_read",
        json!({"endpoint": "aaa_gas_prices--get_national_average", "input": {}}),
    )
    .await;
    let envelope = &body["result"]["structuredContent"];
    assert_eq!(envelope["endpoint"], "aaa_gas_prices--get_national_average");
    let hits = fake.hits();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].0, "aaa-gas-prices--~get_national_average");
}

#[tokio::test]
async fn tools_call_run_invalid_input_is_a_tool_error() {
    let (url, fake) = start_gateway(|_| {}).await;
    let body = call_tool(
        &url,
        "run_read",
        json!({"endpoint": "nasdaq--get_stock_quote", "input": {}}),
    )
    .await;
    assert!(
        body.get("error").is_none(),
        "must be a tool result, not JSON-RPC error"
    );
    let result = &body["result"];
    assert_eq!(result["isError"], true);
    assert!(result.get("structuredContent").is_none());
    let text = result["content"][0]["text"].as_str().unwrap();
    let parsed: Value = serde_json::from_str(text).unwrap();
    assert_eq!(parsed["error"]["code"], "invalid_input");
    assert_eq!(parsed["error"]["details"]["issues"][0]["path"], "symbol");
    assert_eq!(
        fake.hits().len(),
        0,
        "validation happens before the backend call"
    );
}

#[tokio::test]
async fn tools_call_run_upstream_failure_is_a_tool_error() {
    let (url, _fake) = start_gateway(|_| {}).await;
    let body = call_tool(&url, "run_read", json!({"endpoint": "nope--nope"})).await;
    let result = &body["result"];
    assert_eq!(result["isError"], true);
    let parsed: Value =
        serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(parsed["error"]["code"], "endpoint_not_found");
}

#[tokio::test]
async fn tools_call_run_read_and_run_write_enforce_read_only_classification() {
    let (url, upstream, control) = start_gateway_connector().await;
    control.add_account("acme_key", "acct_1");
    control.add_provider_key("acct_1", "acme", "provider-secret");

    // GET connector row succeeds through run_read.
    let body = call_tool_headers(
        &url,
        "run_read",
        json!({"endpoint": "acme--get_thing", "input": {"id": "42"}}),
        &[("x-api-key", "acme_key")],
    )
    .await;
    let result = &body["result"];
    assert_eq!(result["isError"], false, "unexpected result: {result}");
    let envelope = &result["structuredContent"];
    assert_eq!(envelope["status"], "ok");
    assert_eq!(envelope["endpoint"], "acme--get_thing");
    assert_eq!(envelope["output"]["status"], 200);
    assert_eq!(envelope["output"]["body"]["method"], "GET");

    // POST connector row succeeds through run_write.
    let body = call_tool_headers(
        &url,
        "run_write",
        json!({"endpoint": "acme--pay_unitized", "input": {}}),
        &[("x-api-key", "acme_key")],
    )
    .await;
    let result = &body["result"];
    assert_eq!(result["isError"], false, "unexpected result: {result}");
    let envelope = &result["structuredContent"];
    assert_eq!(envelope["status"], "ok");
    assert_eq!(envelope["endpoint"], "acme--pay_unitized");
    assert_eq!(envelope["output"]["status"], 200);
    assert_eq!(envelope["output"]["body"]["method"], "POST");

    let hits = upstream.hits();
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0].0, "/things/42");
    assert_eq!(hits[1].0, "/pay");
    assert_eq!(control.claims().len(), 2);

    // inspect exposes the classification.
    let body = call_tool(&url, "inspect", json!({"endpoint": "acme--get_thing"})).await;
    assert_eq!(body["result"]["structuredContent"]["read_only"], true);
    let body = call_tool(&url, "inspect", json!({"endpoint": "acme--pay_unitized"})).await;
    assert_eq!(body["result"]["structuredContent"]["read_only"], false);

    // run_write rejects the GET endpoint before auth, claim or execution.
    let body = call_tool(
        &url,
        "run_write",
        json!({"endpoint": "acme--get_thing", "input": {"id": "42"}}),
    )
    .await;
    let result = &body["result"];
    assert_eq!(result["isError"], true);
    assert!(result.get("structuredContent").is_none());
    let parsed: Value =
        serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(parsed["error"]["code"], "invalid_input");
    assert!(
        parsed["error"]["message"]
            .as_str()
            .unwrap()
            .contains("read-only")
    );
    assert_eq!(parsed["error"]["details"]["tool"], "run_read");

    // run_read rejects the POST endpoint before auth, claim or execution.
    let body = call_tool(
        &url,
        "run_read",
        json!({"endpoint": "acme--pay_unitized", "input": {}}),
    )
    .await;
    let result = &body["result"];
    assert_eq!(result["isError"], true);
    assert!(result.get("structuredContent").is_none());
    let parsed: Value =
        serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(parsed["error"]["code"], "invalid_input");
    assert!(
        parsed["error"]["message"]
            .as_str()
            .unwrap()
            .contains("modifies state")
    );
    assert_eq!(parsed["error"]["details"]["tool"], "run_write");

    assert_eq!(control.claims().len(), 2);
    assert_eq!(control.finishes().len(), 2);
    assert_eq!(upstream.hits().len(), 2);
}

#[tokio::test]
async fn unknown_tool_is_jsonrpc_invalid_params() {
    let (url, _fake) = start_gateway(|_| {}).await;
    let (status, body) = rpc(
        &url,
        None,
        4,
        "tools/call",
        json!({"name": "runs", "arguments": {}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.get("result").is_none(), "unexpected result: {body}");
    assert_eq!(body["error"]["code"], -32602);
    assert!(body["error"]["message"].as_str().unwrap().contains("runs"));
}

#[tokio::test]
async fn host_allowlist_blocks_unknown_hosts_and_allows_public_host() {
    let (url, _fake) = start_gateway(|_| {}).await;
    let body = json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "t", "version": "1"}}
    });
    let response = raw_post(&url, Some("evil.example.com"), None, &body).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let text = response.text().await.unwrap();
    assert!(text.contains("Host"), "unexpected 403 body: {text}");

    let (public_url, _fake) = start_gateway(|config| {
        config.mcp = McpConfig {
            public_hosts: vec!["gateway.example.com".into()],
        };
    })
    .await;
    let body = json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "t", "version": "1"}}
    });
    let response = raw_post(
        &public_url,
        Some("gateway.example.com"),
        Some("2025-06-18"),
        &body,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let value: Value = response.json().await.unwrap();
    assert_eq!(value["result"]["protocolVersion"], "2025-06-18");
}

#[tokio::test]
async fn protocol_errors_notifications_ping_and_methods() {
    let (url, _fake) = start_gateway(|_| {}).await;

    // Notification -> 202 Accepted, empty body.
    let notification = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
    let response = raw_post(&url, None, Some("2025-06-18"), &notification).await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    assert!(response.bytes().await.unwrap().is_empty());

    // ping -> {}.
    let (status, body) = rpc(&url, None, 5, "ping", Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["result"], json!({}));

    // Unknown method with id -> -32601.
    let (status, body) = rpc(&url, None, 6, "nope/nope", Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["error"]["code"], -32601);

    // Unsupported MCP-Protocol-Version header -> 400, including versions known
    // to the transport library but not negotiated by this server.
    let list = json!({"jsonrpc": "2.0", "id": 7, "method": "tools/list"});
    for version in ["1999-01-01", "2024-11-05", "2025-11-25", "2026-07-28"] {
        let response = raw_post(&url, None, Some(version), &list).await;
        assert_eq!(
            response.status(),
            StatusCode::BAD_REQUEST,
            "version {version}"
        );
    }
    for version in ["2025-03-26", "2025-06-18"] {
        let response = raw_post(&url, None, Some(version), &list).await;
        assert_eq!(response.status(), StatusCode::OK, "version {version}");
    }

    // GET and DELETE are not offered: stateless POST only.
    let response = client()
        .get(&url)
        .header("accept", "text/event-stream")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(response.headers().get(header::ALLOW).unwrap(), "POST");
    let response = client().delete(&url).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
}
