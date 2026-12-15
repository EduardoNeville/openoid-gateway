use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use axum::{Json, Router};
use serde_json::{Value, json};
use tower::ServiceExt;

use openoid_gateway::config::Config;
use openoid_gateway::connector::Connector;
use openoid_gateway::registry::{CatalogSnapshot, Registry};
use openoid_gateway::{AppState, app};

mod common;

const REGISTRY_JSON: &str = include_str!("fixtures/registry.json");

#[derive(Debug, Clone)]
struct Recorded {
    method: String,
    uri: String,
    headers: HashMap<String, String>,
    body: String,
}

#[derive(Default)]
struct FakeUpstream {
    records: Mutex<Vec<Recorded>>,
}

impl FakeUpstream {
    fn records(&self) -> Vec<Recorded> {
        self.records.lock().unwrap().clone()
    }

    fn count_for(&self, path: &str) -> usize {
        self.records
            .lock()
            .unwrap()
            .iter()
            .filter(|record| record.uri.split('?').next() == Some(path))
            .count()
    }
}

fn text_response(status: StatusCode, content_type: &str, body: impl Into<String>) -> Response {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, content_type)
        .body(Body::from(body.into()))
        .unwrap()
}

async fn handle(State(state): State<Arc<FakeUpstream>>, req: Request) -> Response {
    let method = req.method().as_str().to_string();
    let uri = req.uri().to_string();
    let headers: HashMap<String, String> = req
        .headers()
        .iter()
        .filter_map(|(name, value)| {
            value
                .to_str()
                .ok()
                .map(|value| (name.as_str().to_string(), value.to_string()))
        })
        .collect();
    let body_bytes = axum::body::to_bytes(req.into_body(), 4_000_000)
        .await
        .unwrap_or_default();
    let body = String::from_utf8_lossy(&body_bytes).into_owned();
    state.records.lock().unwrap().push(Recorded {
        method: method.clone(),
        uri: uri.clone(),
        headers: headers.clone(),
        body: body.clone(),
    });

    let path = uri.split('?').next().unwrap_or("");
    let echo = || {
        Json(json!({
            "method": method,
            "uri": uri,
            "headers": headers,
            "body": body,
        }))
        .into_response()
    };
    match path {
        "/json" => Json(json!({"ok": true, "uri": uri})).into_response(),
        "/loose-json" => text_response(StatusCode::OK, "text/plain", r#"{"still":"json"}"#),
        "/text" => text_response(StatusCode::OK, "text/plain", "not json at all"),
        "/big" => text_response(StatusCode::OK, "text/plain", "x".repeat(70_000)),
        "/huge" => text_response(StatusCode::OK, "text/plain", "x".repeat(1_200_000)),
        "/fail" => text_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "text/plain",
            "boom: upstream exploded",
        ),
        "/redirect" => Response::builder()
            .status(StatusCode::FOUND)
            .header(header::LOCATION, "/json")
            .body(Body::empty())
            .unwrap(),
        "/redirect-cross" => {
            let host = headers
                .get("host")
                .map(String::as_str)
                .unwrap_or("127.0.0.1");
            let port = host.rsplit(':').next().unwrap_or("80");
            Response::builder()
                .status(StatusCode::FOUND)
                .header(header::LOCATION, format!("http://localhost:{port}/echo"))
                .body(Body::empty())
                .unwrap()
        }
        "/redirect303" => Response::builder()
            .status(StatusCode::SEE_OTHER)
            .header(header::LOCATION, "/echo")
            .body(Body::empty())
            .unwrap(),
        "/slow" => {
            tokio::time::sleep(Duration::from_millis(500)).await;
            Json(json!({"ok": true})).into_response()
        }
        "/echo" => echo(),
        _ => Json(json!({"ok": true})).into_response(),
    }
}

async fn start_fake_upstream() -> (String, Arc<FakeUpstream>) {
    let state = Arc::new(FakeUpstream::default());
    let router = Router::new()
        .fallback(any(handle))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    (format!("http://{addr}"), state)
}

fn input_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "q": {"type": "string"},
            "tags": {"type": "array"},
            "id": {"type": "string"},
            "city": {"type": "string"},
            "limit": {"type": "integer"},
            "query": {"type": "string"},
        },
        "required": [],
        "additionalProperties": false
    })
}

fn endpoint(id: &str, free: bool, spec: Value) -> Value {
    json!({
        "id": id,
        "provider": "up",
        "name": id,
        "description": "connector test endpoint",
        "category": "tools",
        "tags": [],
        "price_micros": if free { 0 } else { 1000 },
        "price_type": if free { "free" } else { "per_call" },
        "free": free,
        "kind": "http",
        "handler": null,
        "spec": spec,
        "input_schema": input_schema(),
        "source": "catalog"
    })
}

fn snapshot(base_url: &str, provider_auth: Value, endpoints: Vec<Value>) -> CatalogSnapshot {
    serde_json::from_value(json!({
        "version": "test",
        "generated_at": "2026-12-15T00:00:00.000Z",
        "providers": [{
            "id": "up",
            "name": "Up",
            "description": "test upstream provider",
            "url": "https://up.test",
            "docs_url": null,
            "base_url": base_url,
            "auth": provider_auth,
        }],
        "endpoints": endpoints,
    }))
    .unwrap()
}

fn hosted_registry() -> Registry {
    let value: Value = serde_json::from_str(REGISTRY_JSON).unwrap();
    let mut servers = serde_json::Map::new();
    for ep in value["endpoints"].as_array().unwrap() {
        servers.insert(
            ep["backend"].as_str().unwrap().to_string(),
            json!("http://127.0.0.1:1"),
        );
    }
    Registry::from_json(REGISTRY_JSON, &Value::Object(servers).to_string()).unwrap()
}

struct Harness {
    base_url: String,
    upstream: Arc<FakeUpstream>,
    control: Arc<common::FakeControl>,
    router: Router,
}

async fn harness_with(
    provider_auth: Value,
    endpoints: Vec<Value>,
    timeout: Duration,
    allow_private: bool,
) -> Harness {
    let (base_url, upstream) = start_fake_upstream().await;
    let (control_url, control) = common::start_fake_control().await;
    let merged = hosted_registry().with_snapshot(&snapshot(&base_url, provider_auth, endpoints));
    let mut config = Config::default();
    common::configure_control(&mut config, &control_url);
    config.upstream.request_timeout = timeout;
    let connector = if allow_private {
        Connector::with_allow_private_for_tests(timeout).unwrap()
    } else {
        Connector::new(timeout).unwrap()
    };
    let state = AppState::new_with_connector(config, merged, connector).unwrap();
    let router = app(state);
    Harness {
        base_url,
        upstream,
        control,
        router,
    }
}

async fn harness(provider_auth: Value, endpoints: Vec<Value>) -> Harness {
    harness_with(provider_auth, endpoints, Duration::from_secs(5), true).await
}

async fn run(
    app: &Router,
    endpoint: &str,
    input: Value,
    headers: &[(&str, &str)],
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method("POST")
        .uri("/v1/run")
        .header("content-type", "application/json");
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let req = builder
        .body(Body::from(
            json!({"endpoint": endpoint, "input": input}).to_string(),
        ))
        .unwrap();
    let response = app.clone().oneshot(req).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 16 * 1024 * 1024)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

#[tokio::test]
async fn free_connector_executes_with_path_query_and_body() {
    let h = harness(
        json!({"in": "none"}),
        vec![endpoint(
            "up--items",
            true,
            json!({
                "method": "POST",
                "path": "/v1/items/{id}/:city",
                "query": ["q", "tags"],
                "body": ["limit", "tags"],
                "pathParams": ["id", "city"],
            }),
        )],
    )
    .await;

    let (status, body) = run(
        &h.router,
        "up--items",
        json!({"id": "abc/def", "city": "Paris", "q": "duck", "tags": ["a", "b"], "limit": 5}),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "ok");
    assert_eq!(body["endpoint"], "up--items");
    assert_eq!(body["output"]["status"], 200);
    assert_eq!(
        body["output"]["url"],
        format!(
            "{}/v1/items/abc%2Fdef/Paris?q=duck&tags=a&tags=b",
            h.base_url
        )
    );
    assert_eq!(body["output"]["body"], json!({"ok": true}));

    let records = h.upstream.records();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].method, "POST");
    assert_eq!(
        records[0].uri,
        "/v1/items/abc%2Fdef/Paris?q=duck&tags=a&tags=b"
    );
    let sent: Value = serde_json::from_str(&records[0].body).unwrap();
    assert_eq!(sent, json!({"limit": 5, "tags": ["a", "b"]}));
    assert_eq!(records[0].headers["content-type"], "application/json");
    assert_eq!(
        records[0].headers["user-agent"],
        "OpenoidBot/0.1 (+https://openoid.eduardoneville.com)"
    );
    assert_eq!(records[0].headers["accept"], "application/json, */*");
    assert!(!records[0].headers.contains_key("authorization"));
    assert!(!records[0].headers.contains_key("x-api-key"));

    let claims = h.control.claims();
    assert_eq!(claims.len(), 1);
    assert_eq!(claims[0]["account_id"], Value::Null);
    assert_eq!(claims[0]["endpoint"], "up--items");
    let finishes = h.control.finishes();
    assert_eq!(finishes.len(), 1);
    assert_eq!(finishes[0]["status"], "ok");
    assert_eq!(finishes[0]["output"], body["output"]);
}

#[tokio::test]
async fn response_bodies_handle_json_sniffing_text_and_truncation() {
    let h = harness(
        json!({"in": "none"}),
        vec![
            endpoint(
                "up--loose",
                true,
                json!({"method": "GET", "path": "/loose-json"}),
            ),
            endpoint("up--text", true, json!({"method": "GET", "path": "/text"})),
            endpoint("up--big", true, json!({"method": "GET", "path": "/big"})),
            endpoint("up--huge", true, json!({"method": "GET", "path": "/huge"})),
        ],
    )
    .await;

    let (status, body) = run(&h.router, "up--loose", json!({}), &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["output"]["body"], json!({"still": "json"}));

    let (status, body) = run(&h.router, "up--text", json!({}), &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["output"]["body"], "not json at all");
    assert_eq!(body["output"]["url"], format!("{}/text", h.base_url));

    let (status, body) = run(&h.router, "up--big", json!({}), &[]).await;
    assert_eq!(status, StatusCode::OK);
    let stored = body["output"]["body"].as_str().unwrap();
    assert_eq!(stored.chars().count(), 64_000);
    assert_eq!(body["output"]["truncated"], true);
    assert_eq!(body["output"]["bytes"], 70_000);

    // The executor itself caps the upstream read at 1,000,000 bytes before the
    // run-level 64k truncation reports how much was kept.
    let (status, body) = run(&h.router, "up--huge", json!({}), &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["output"]["body"].as_str().unwrap().chars().count(),
        64_000
    );
    assert_eq!(body["output"]["truncated"], true);
    assert_eq!(body["output"]["bytes"], 1_000_000);
}

#[tokio::test]
async fn non_2xx_maps_to_422_upstream_error_and_reports_finish() {
    let h = harness(
        json!({"in": "none"}),
        vec![endpoint(
            "up--fail",
            true,
            json!({"method": "GET", "path": "/fail"}),
        )],
    )
    .await;

    let (status, body) = run(&h.router, "up--fail", json!({}), &[]).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "upstream_error");
    assert_eq!(body["error"]["message"], "upstream responded 500");
    assert_eq!(
        body["error"]["details"],
        json!({"status": 500, "body": "boom: upstream exploded"})
    );

    let finishes = h.control.finishes();
    assert_eq!(finishes.len(), 1);
    assert_eq!(finishes[0]["status"], "error");
    assert_eq!(
        finishes[0]["error"],
        "upstream_error: upstream responded 500"
    );
    assert!(finishes[0].get("output").is_none());
}

#[tokio::test]
async fn redirects_follow_same_origin_refuse_cross_origin_and_downgrade_methods() {
    let h = harness(
        json!({"in": "none"}),
        vec![
            endpoint(
                "up--redirect",
                true,
                json!({"method": "GET", "path": "/redirect"}),
            ),
            endpoint(
                "up--cross",
                true,
                json!({"method": "GET", "path": "/redirect-cross"}),
            ),
            endpoint(
                "up--post-redirect",
                true,
                json!({"method": "POST", "path": "/redirect303", "body": ["q"]}),
            ),
        ],
    )
    .await;

    let (status, body) = run(&h.router, "up--redirect", json!({}), &[]).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["output"]["url"], format!("{}/json", h.base_url));
    assert_eq!(body["output"]["body"], json!({"ok": true, "uri": "/json"}));
    assert_eq!(h.upstream.count_for("/redirect"), 1);
    assert_eq!(h.upstream.count_for("/json"), 1);

    let (status, body) = run(&h.router, "up--cross", json!({}), &[]).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "upstream_error");
    assert_eq!(body["error"]["message"], "refusing a cross-origin redirect");
    assert_eq!(body["error"]["details"]["status"], 302);
    assert!(
        body["error"]["details"]["body"]
            .as_str()
            .unwrap()
            .starts_with("location: http://localhost:")
    );
    assert_eq!(h.upstream.count_for("/redirect-cross"), 1);
    assert_eq!(
        h.upstream.count_for("/echo"),
        0,
        "cross-origin hop never fetched"
    );

    let (status, body) = run(&h.router, "up--post-redirect", json!({"q": "x"}), &[]).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["output"]["body"]["method"], "GET");
    assert_eq!(body["output"]["body"]["body"], "");
    assert!(
        !body["output"]["body"]["headers"]
            .as_object()
            .unwrap()
            .contains_key("content-type"),
        "303 downgrade drops the JSON body and content-type"
    );
    let records = h.upstream.records();
    let after = &records[records.len() - 2..];
    assert_eq!(after[0].method, "POST");
    assert_eq!(after[0].body, r#"{"q":"x"}"#);
    assert_eq!(after[1].method, "GET");
    assert_eq!(after[1].uri, "/echo");
    assert_eq!(after[1].body, "");
}

#[tokio::test]
async fn missing_credential_returns_422_provider_not_configured() {
    let h = harness(
        json!({"in": "header", "name": "X-API-Key", "env": "OPENOID_TEST_CONNECTOR_UNSET"}),
        vec![endpoint(
            "up--needs",
            true,
            json!({"method": "GET", "path": "/json"}),
        )],
    )
    .await;

    let (status, body) = run(&h.router, "up--needs", json!({}), &[]).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "provider_not_configured");
    assert_eq!(
        body["error"]["message"],
        "missing credential OPENOID_TEST_CONNECTOR_UNSET"
    );
    assert_eq!(
        body["error"]["details"],
        json!({"reason": "missing_credential", "env": "OPENOID_TEST_CONNECTOR_UNSET"})
    );
    assert!(h.upstream.records().is_empty());
    let finishes = h.control.finishes();
    assert_eq!(finishes.len(), 1);
    assert_eq!(
        finishes[0]["error"],
        "provider_not_configured: missing credential OPENOID_TEST_CONNECTOR_UNSET"
    );
}

#[tokio::test]
async fn paid_connector_uses_provider_key_from_control_plane() {
    let h = harness(
        json!({
            "in": "header",
            "name": "X-API-Key",
            "prefix": "Token ",
            "env": "OPENOID_TEST_CONNECTOR_UNSET",
        }),
        vec![endpoint(
            "up--paid",
            false,
            json!({"method": "GET", "path": "/json"}),
        )],
    )
    .await;
    h.control.add_account("ok_key", "acct_1");
    h.control
        .add_provider_key("acct_1", "up", "provider-secret");

    let (status, body) = run(
        &h.router,
        "up--paid",
        json!({}),
        &[("authorization", "Bearer ok_key")],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let records = h.upstream.records();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].headers["x-api-key"], "Token provider-secret");
    assert!(!records[0].headers.contains_key("authorization"));

    let requests = h.control.provider_key_requests.lock().unwrap().clone();
    assert_eq!(
        requests,
        vec![json!({"account_id": "acct_1", "provider": "up"})]
    );
    let claims = h.control.claims();
    assert_eq!(claims[0]["account_id"], "acct_1");
    assert_eq!(claims[0]["endpoint"], "up--paid");
}

#[tokio::test]
async fn env_credential_takes_precedence_and_supports_bearer_auth() {
    const ENV_NAME: &str = "OPENOID_GW_CONNECTOR_TEST_BEARER";
    // SAFETY: unique env var read only by this test; no other test uses it.
    unsafe { std::env::set_var(ENV_NAME, "env-secret") };

    let h = harness(
        json!({"in": "bearer", "env": ENV_NAME}),
        vec![endpoint(
            "up--paid",
            false,
            json!({"method": "GET", "path": "/json"}),
        )],
    )
    .await;
    h.control.add_account("ok_key", "acct_1");
    h.control
        .add_provider_key("acct_1", "up", "provider-secret");

    let (status, body) = run(&h.router, "up--paid", json!({}), &[("x-api-key", "ok_key")]).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let records = h.upstream.records();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].headers["authorization"], "Bearer env-secret");
    assert!(
        h.control.provider_key_requests.lock().unwrap().is_empty(),
        "env credential wins without a control-plane lookup"
    );
}

#[tokio::test]
async fn query_auth_over_plain_http_is_refused_by_the_run_path() {
    let h = harness(
        json!({"in": "query", "name": "api_key", "env": "OPENOID_TEST_CONNECTOR_UNSET"}),
        vec![endpoint(
            "up--paid",
            false,
            json!({"method": "GET", "path": "/json"}),
        )],
    )
    .await;
    h.control.add_account("ok_key", "acct_1");
    h.control.add_provider_key("acct_1", "up", "qry-secret");

    let (status, body) = run(&h.router, "up--paid", json!({}), &[("x-api-key", "ok_key")]).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "provider_not_configured");
    assert_eq!(
        body["error"]["message"],
        "refusing to send a query credential over plain http"
    );
    assert_eq!(
        body["error"]["details"],
        json!({"reason": "insecure_query_auth", "base_url": h.base_url})
    );
    assert!(h.upstream.records().is_empty());
}

#[tokio::test]
async fn production_connector_blocks_loopback_upstreams() {
    let h = harness_with(
        json!({"in": "none"}),
        vec![endpoint(
            "up--json",
            true,
            json!({"method": "GET", "path": "/json"}),
        )],
        Duration::from_secs(5),
        false,
    )
    .await;

    let (status, body) = run(&h.router, "up--json", json!({}), &[]).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "blocked_target");
    assert_eq!(
        body["error"]["message"],
        "refusing to fetch private address 127.0.0.1"
    );
    assert!(body["error"].get("details").is_none());
    assert!(h.upstream.records().is_empty());
    let finishes = h.control.finishes();
    assert_eq!(finishes.len(), 1);
    assert_eq!(
        finishes[0]["error"],
        "blocked_target: refusing to fetch private address 127.0.0.1"
    );
}

#[tokio::test]
async fn timeout_maps_to_422_timeout() {
    let h = harness_with(
        json!({"in": "none"}),
        vec![endpoint(
            "up--slow",
            true,
            json!({"method": "GET", "path": "/slow"}),
        )],
        Duration::from_millis(150),
        true,
    )
    .await;

    let (status, body) = run(&h.router, "up--slow", json!({}), &[]).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "timeout");
    assert_eq!(
        body["error"]["message"],
        "upstream did not answer within 150ms"
    );
    assert_eq!(
        body["error"]["details"]["url"],
        format!("{}/slow", h.base_url)
    );
    let finishes = h.control.finishes();
    assert_eq!(finishes.len(), 1);
    assert_eq!(
        finishes[0]["error"],
        "timeout: upstream did not answer within 150ms"
    );
}
