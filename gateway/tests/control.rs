use std::sync::{Arc, Mutex};

use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, Request, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde_json::{Value, json};
use tower::ServiceExt;

use openoid_gateway::config::Config;
use openoid_gateway::control::Control;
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
    fn hits(&self) -> Vec<(String, Value)> {
        self.hits.lock().unwrap().clone()
    }

    fn total_hits(&self) -> usize {
        self.hits.lock().unwrap().len()
    }
}

async fn fake_run(State(state): State<Arc<FakeBackend>>, Json(body): Json<Value>) -> Response {
    let endpoint = body["endpoint"].as_str().unwrap_or("").to_string();
    let input = body["input"].clone();
    state
        .hits
        .lock()
        .unwrap()
        .push((endpoint.clone(), input.clone()));
    if endpoint == "nasdaq--get_etf_quote" {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "ok": false,
                "error": {"code": "invalid_input", "message": "symbol is required"}
            })),
        )
            .into_response();
    }
    Json(json!({
        "ok": true,
        "endpoint": endpoint,
        "data": {"echo_endpoint": endpoint, "echo_input": input}
    }))
    .into_response()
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

fn servers_json(fake_url: &str, include_native: bool) -> String {
    let value: Value = serde_json::from_str(REGISTRY_JSON).unwrap();
    let mut servers = serde_json::Map::new();
    for ep in value["endpoints"].as_array().unwrap() {
        let backend = ep["backend"].as_str().unwrap().to_string();
        servers.insert(backend, json!(fake_url));
    }
    if include_native {
        servers.insert("openoid-native".into(), json!(fake_url));
    }
    Value::Object(servers).to_string()
}

fn fixture_path() -> String {
    format!(
        "{}/tests/fixtures/registry.json",
        env!("CARGO_MANIFEST_DIR")
    )
}

fn snapshot() -> CatalogSnapshot {
    serde_json::from_str(SNAPSHOT_JSON).unwrap()
}

struct Harness {
    fake: Arc<FakeBackend>,
    control: Arc<common::FakeControl>,
    router: Router,
}

async fn harness_with(include_native: bool, tweak: impl FnOnce(&mut Config)) -> Harness {
    let (fake_url, fake) = start_fake_backend().await;
    let (control_url, control) = common::start_fake_control().await;
    let hosted =
        Registry::from_json(REGISTRY_JSON, &servers_json(&fake_url, include_native)).unwrap();
    let merged = hosted.with_snapshot(&snapshot());
    let mut config = Config::default();
    common::configure_control(&mut config, &control_url);
    config.registry.path = fixture_path();
    tweak(&mut config);
    let state = AppState::new(config, merged).unwrap();
    let router = app(state);
    Harness {
        fake,
        control,
        router,
    }
}

async fn harness() -> Harness {
    harness_with(true, |_| {}).await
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

async fn get_json(app: &Router, uri: &str) -> (StatusCode, HeaderMap, Value) {
    let req = Request::builder()
        .method("GET")
        .uri(uri)
        .body(Body::empty())
        .unwrap();
    send(app, req).await
}

async fn post_json(
    app: &Router,
    uri: &str,
    body: Value,
    headers: &[(&str, &str)],
) -> (StatusCode, HeaderMap, Value) {
    let mut builder = Request::builder()
        .method("POST")
        .uri(uri)
        .header("content-type", "application/json");
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let req = builder.body(Body::from(body.to_string())).unwrap();
    send(app, req).await
}

async fn run(
    app: &Router,
    endpoint: &str,
    input: Value,
    headers: &[(&str, &str)],
) -> (StatusCode, HeaderMap, Value) {
    post_json(
        app,
        "/v1/run",
        json!({"endpoint": endpoint, "input": input}),
        headers,
    )
    .await
}

#[tokio::test]
async fn merged_registry_routes_serve_full_catalog() {
    let h = harness().await;

    let (status, _, health) = get_json(&h.router, "/health").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(health["endpoints"], 126);

    // /v1/discover sees the full merged catalog and snapshot-only rows.
    let (status, _, all) = post_json(&h.router, "/v1/discover", json!({"limit": 200}), &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(all["total"], 126);

    let (status, _, acme) =
        post_json(&h.router, "/v1/discover", json!({"provider": "acme"}), &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(acme["total"], 2);

    let (status, _, nasdaq) = post_json(
        &h.router,
        "/v1/discover",
        json!({"provider": "nasdaq"}),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(nasdaq["total"], 20);

    let (status, _, tools) =
        post_json(&h.router, "/v1/discover", json!({"category": "tools"}), &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(tools["total"], 2);

    let (status, _, native_tag) =
        post_json(&h.router, "/v1/discover", json!({"tag": "native"}), &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(native_tag["total"], 2);

    let (status, _, detail) = post_json(
        &h.router,
        "/v1/inspect",
        json!({"endpoint": "acme--get_thing"}),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(detail["id"], "acme--get_thing");
    assert_eq!(detail["free"], false);
    assert_eq!(detail["price_micros"], 1000);
    assert_eq!(detail["price_usd"], 0.001);
    assert_eq!(detail["provider_info"]["id"], "acme");
    assert_eq!(detail["provider_info"]["name"], "Acme Data");
    assert_eq!(detail["required"], json!(["id"]));

    // Hosted alias still resolves via /v1/inspect.
    let (status, _, alias) = post_json(
        &h.router,
        "/v1/inspect",
        json!({"endpoint": "aaa-gas-prices--~get_national_average"}),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(alias["id"], "aaa_gas_prices--get_national_average");

    let (status, _, discovered) = post_json(
        &h.router,
        "/v1/discover",
        json!({"query": "native computation", "provider": "nativeco"}),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let items = discovered["items"].as_array().unwrap();
    assert_eq!(items[0]["id"], "nativeco--compute");
    assert_eq!(items[0]["free"], false);
}

#[tokio::test]
async fn discover_ranks_connector_and_native_by_snapshot_keywords_and_aliases() {
    let h = harness().await;

    let cases = [
        ("sprocket", "acme--get_thing", 2),
        ("gizmo", "acme--get_thing", 2),
        ("widget", "acme--get_thing", 4),
        ("spreadsheet", "nativeco--compute", 2),
        ("calculator", "nativeco--compute", 2),
    ];
    for (query, expected_id, expected_score) in cases {
        let (status, _, body) =
            post_json(&h.router, "/v1/discover", json!({"query": query}), &[]).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["total"], 1, "query {query:?}");
        let first = &body["items"][0];
        assert_eq!(first["id"], expected_id, "query {query:?}");
        assert_eq!(first["score"], expected_score, "query {query:?}");
        assert_eq!(first["matched"], json!([query]));
    }

    // Hosted scoring stays unchanged after the merge.
    let (status, _, body) = post_json(
        &h.router,
        "/v1/discover",
        json!({"query": "stock quote"}),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["items"][0]["id"], "nasdaq--get_stock_quote");
    assert_eq!(body["items"][0]["score"], 19);
    assert_eq!(body["items"][0]["matched"], json!(["stock", "quote"]));
}

#[tokio::test]
async fn free_hosted_anonymous_claims_null_account_and_finishes() {
    let h = harness().await;
    let (status, _, body) = post_json(
        &h.router,
        "/v1/run",
        json!({
            "endpoint": "nasdaq--get_stock_quote",
            "input": {"symbol": "AAPL"},
            "idempotency_key": "body-ignored"
        }),
        &[("Idempotency-Key", "hdr-ignored")],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "ok");
    assert_eq!(body["endpoint"], "nasdaq--get_stock_quote");
    assert_eq!(body["cost_micros"], 0);
    assert_eq!(body["cost_usd"], 0);
    assert!(body["elapsed_ms"].is_u64());
    assert_eq!(body["run_id"], "run_0000000000000001");
    assert_eq!(
        body["output"],
        json!({
            "echo_endpoint": "nasdaq--get_stock_quote",
            "echo_input": {"symbol": "AAPL"}
        })
    );

    let claims = h.control.claims();
    assert_eq!(claims.len(), 1);
    assert_eq!(claims[0]["account_id"], Value::Null);
    assert_eq!(claims[0]["endpoint"], "nasdaq--get_stock_quote");
    assert_eq!(claims[0]["input"], json!({"symbol": "AAPL"}));
    assert_eq!(
        claims[0]["idem_key"],
        Value::Null,
        "anonymous runs ignore idempotency keys"
    );
    assert!(claims[0].as_object().unwrap().contains_key("account_id"));

    let finishes = h.control.finishes();
    assert_eq!(finishes.len(), 1);
    assert_eq!(finishes[0]["run_id"], "run_0000000000000001");
    assert_eq!(finishes[0]["status"], "ok");
    assert_eq!(finishes[0]["elapsed_ms"], body["elapsed_ms"]);
    assert_eq!(finishes[0]["output"], body["output"]);
    assert!(finishes[0].get("error").is_none());

    let hits = h.fake.hits();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].0, "nasdaq--get_stock_quote");
}

#[tokio::test]
async fn per_account_limit_blocks_one_account_and_not_another_before_claim() {
    let h = harness_with(true, |c| {
        c.limits.per_account_rate_limit_per_min = 60;
        c.limits.per_account_rate_limit_burst = 2;
    })
    .await;
    h.control.add_account("key_a", "acct_a");
    h.control.add_account("key_b", "acct_b");
    let auth_a = [("authorization", "Bearer key_a")];
    let auth_b = [("authorization", "Bearer key_b")];

    for _ in 0..2 {
        let (status, _, body) = run(
            &h.router,
            "nasdaq--get_stock_quote",
            json!({"symbol": "AAPL"}),
            &auth_a,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["status"], "ok");
    }
    assert_eq!(h.control.claims().len(), 2);
    assert_eq!(h.control.finishes().len(), 2);
    assert_eq!(h.fake.total_hits(), 2);

    // Third run for account A is 429 before validation/claim/execution/finish.
    let (status, headers, body) = run(
        &h.router,
        "nasdaq--get_stock_quote",
        json!({"symbol": "AAPL"}),
        &auth_a,
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(body["error"]["code"], "rate_limited");
    assert_eq!(headers.get(header::RETRY_AFTER).unwrap(), "1");
    assert_eq!(h.control.claims().len(), 2);
    assert_eq!(h.control.finishes().len(), 2);
    assert_eq!(h.fake.total_hits(), 2);

    // Account B has its own bucket and still runs.
    let (status, _, body) = run(
        &h.router,
        "nasdaq--get_stock_quote",
        json!({"symbol": "AAPL"}),
        &auth_b,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "ok");
    assert_eq!(h.control.claims().len(), 3);
    assert_eq!(h.control.claims()[2]["account_id"], "acct_b");
    assert_eq!(h.control.finishes().len(), 3);
    assert_eq!(h.fake.total_hits(), 3);
}

#[tokio::test]
async fn keyless_anonymous_runs_are_bounded_only_by_the_per_ip_limit() {
    let h = harness_with(true, |c| {
        c.limits.rate_limit_per_min = 120;
        c.limits.rate_limit_burst = 2;
        c.limits.per_account_rate_limit_per_min = 60;
        c.limits.per_account_rate_limit_burst = 1;
    })
    .await;

    // Anonymous calls have no account bucket: the per-account burst of 1 does
    // not apply, so two keyless runs pass under the per-IP burst of 2.
    for _ in 0..2 {
        let (status, _, body) = run(
            &h.router,
            "nasdaq--get_stock_quote",
            json!({"symbol": "AAPL"}),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["status"], "ok");
    }
    assert_eq!(h.control.claims().len(), 2);
    assert_eq!(h.control.finishes().len(), 2);
    assert_eq!(h.fake.total_hits(), 2);

    // The third keyless run is 429 from the per-IP middleware, before claim.
    let (status, headers, body) = run(
        &h.router,
        "nasdaq--get_stock_quote",
        json!({"symbol": "AAPL"}),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(body["error"]["code"], "rate_limited");
    assert_eq!(headers.get(header::RETRY_AFTER).unwrap(), "1");
    assert_eq!(h.control.claims().len(), 2);
    assert_eq!(h.control.finishes().len(), 2);
    assert_eq!(h.fake.total_hits(), 2);
}

#[tokio::test]
async fn paid_connector_requires_key_and_auths_before_execution() {
    let h = harness().await;
    h.control.add_account("ok_key", "acct_1");

    // No key on a paid endpoint -> 401 with the mint-key guidance.
    let (status, _, body) = run(&h.router, "acme--get_thing", json!({"id": "abc"}), &[]).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"]["code"], "unauthorized");
    assert_eq!(
        body["error"]["message"],
        "send Authorization: Bearer <api key>; free tools need no key, mint one at https://openoid.dev"
    );
    assert!(h.control.claims().is_empty());
    assert_eq!(h.fake.total_hits(), 0);

    // Invalid keys -> 401 invalid api key, never claiming or executing.
    for (name, value) in [
        (header::AUTHORIZATION.as_str(), "Bearer bad_key"),
        ("x-api-key", "bad_key"),
    ] {
        let (status, _, body) = run(
            &h.router,
            "acme--get_thing",
            json!({"id": "abc"}),
            &[(name, value)],
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["error"]["code"], "unauthorized");
        assert_eq!(body["error"]["message"], "invalid api key");
    }
    // Even a free endpoint rejects an invalid supplied key.
    let (status, _, body) = run(
        &h.router,
        "nasdaq--get_stock_quote",
        json!({"symbol": "AAPL"}),
        &[("x-api-key", "bad_key")],
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"]["message"], "invalid api key");
    assert!(h.control.claims().is_empty());
    assert_eq!(h.fake.total_hits(), 0);

    // Valid key reaches claim, then the real connector executor rejects the
    // missing credential with 422 provider_not_configured and reports it.
    let (status, _, body) = run(
        &h.router,
        "acme--get_thing",
        json!({"id": "abc"}),
        &[("x-api-key", "ok_key")],
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "provider_not_configured");
    assert_eq!(body["error"]["message"], "missing credential ACME_API_KEY");
    assert_eq!(
        body["error"]["details"],
        json!({"reason": "missing_credential", "env": "ACME_API_KEY"})
    );
    let claims = h.control.claims();
    assert_eq!(claims.len(), 1);
    assert_eq!(claims[0]["account_id"], "acct_1");
    assert_eq!(claims[0]["endpoint"], "acme--get_thing");
    let finishes = h.control.finishes();
    assert_eq!(finishes.len(), 1);
    assert_eq!(finishes[0]["status"], "error");
    assert_eq!(
        finishes[0]["error"],
        "provider_not_configured: missing credential ACME_API_KEY"
    );
    assert!(finishes[0].get("output").is_none());
    assert_eq!(h.fake.total_hits(), 0);
}

#[tokio::test]
async fn paid_native_with_bearer_key_executes_and_free_native_is_keyless() {
    let h = harness().await;
    h.control.add_account("ok_key", "acct_1");

    let (status, _, body) = run(
        &h.router,
        "nativeco--compute",
        json!({"value": "v"}),
        &[("authorization", "Bearer ok_key")],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "ok");
    assert_eq!(body["endpoint"], "nativeco--compute");
    assert_eq!(body["run_id"], "run_0000000000000001");
    assert_eq!(
        body["output"],
        json!({
            "echo_endpoint": "nativeco--compute",
            "echo_input": {"value": "v"}
        })
    );
    assert_eq!(h.control.claims()[0]["account_id"], "acct_1");
    assert_eq!(h.control.finishes()[0]["status"], "ok");
    assert_eq!(h.control.finishes()[0]["output"], body["output"]);
    assert_eq!(h.fake.hits()[0].0, "nativeco--compute");

    // Free native endpoint needs no key and uses the canonical id.
    let (status, _, body) = run(&h.router, "nativeco--ping", json!({}), &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["endpoint"], "nativeco--ping");
    assert_eq!(h.control.claims()[1]["account_id"], Value::Null);
    assert_eq!(h.fake.hits()[1].0, "nativeco--ping");
}

#[tokio::test]
async fn idempotency_keys_are_sent_and_replays_skip_execution() {
    let h = harness().await;
    h.control.add_account("ok_key", "acct_1");

    let auth = [("authorization", "Bearer ok_key")];
    let (status, _, _) = post_json(
        &h.router,
        "/v1/run",
        json!({
            "endpoint": "nativeco--compute",
            "input": {"value": "a"},
            "idempotency_key": "body-1"
        }),
        &auth,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(h.control.claims()[0]["idem_key"], "body-1");

    let (status, _, _) = post_json(
        &h.router,
        "/v1/run",
        json!({
            "endpoint": "nativeco--compute",
            "input": {"value": "b"},
            "idempotency_key": "body-2"
        }),
        &[
            ("authorization", "Bearer ok_key"),
            ("Idempotency-Key", "hdr-1"),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        h.control.claims()[1]["idem_key"],
        "hdr-1",
        "the header wins over the body key"
    );

    let replay = json!({
        "run_id": "run_replayed",
        "status": "ok",
        "endpoint": "nativeco--compute",
        "cost_micros": 0,
        "cost_usd": 0,
        "elapsed_ms": 12,
        "idempotent_replay": true,
        "output": {"cached": true}
    });
    h.control.set_replay("replay-me", replay.clone());
    let hits_before = h.fake.total_hits();
    let finishes_before = h.control.finishes().len();
    let (status, _, body) = run(
        &h.router,
        "nativeco--compute",
        json!({"value": "c"}),
        &[
            ("authorization", "Bearer ok_key"),
            ("Idempotency-Key", "replay-me"),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, replay);
    assert_eq!(h.fake.total_hits(), hits_before, "replay must not execute");
    assert_eq!(h.control.finishes().len(), finishes_before);
    assert_eq!(h.control.claims()[2]["idem_key"], "replay-me");
}

#[tokio::test]
async fn claim_failure_and_unreachable_control_return_503() {
    let h = harness().await;
    h.control.set_claim_error(StatusCode::INTERNAL_SERVER_ERROR);
    let (status, _, body) = run(
        &h.router,
        "nasdaq--get_stock_quote",
        json!({"symbol": "AAPL"}),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["error"]["code"], "upstream_unavailable");
    assert_eq!(body["error"]["message"], "control plane unavailable");
    assert_eq!(h.fake.total_hits(), 0);
    assert!(h.control.finishes().is_empty());

    // An unreachable control plane fails closed the same way.
    let (fake_url, fake) = start_fake_backend().await;
    let hosted = Registry::from_json(REGISTRY_JSON, &servers_json(&fake_url, true)).unwrap();
    let mut config = Config::default();
    common::configure_control(&mut config, "http://127.0.0.1:1");
    let state = AppState::new(config, hosted).unwrap();
    let router = app(state);
    let (status, _, body) = run(
        &router,
        "nasdaq--get_stock_quote",
        json!({"symbol": "AAPL"}),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["error"]["code"], "upstream_unavailable");
    assert_eq!(body["error"]["message"], "control plane unavailable");
    assert_eq!(fake.total_hits(), 0);
}

#[tokio::test]
async fn finish_is_best_effort_and_failures_send_code_and_message() {
    let h = harness().await;
    h.control.set_fail_finish(true);

    // Success still returns 200 when finish fails.
    let (status, _, body) = run(
        &h.router,
        "nasdaq--get_stock_quote",
        json!({"symbol": "AAPL"}),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "ok");
    assert_eq!(h.control.finishes().len(), 1);
    assert_eq!(h.control.finishes()[0]["status"], "ok");

    // Backend failure reports "code: message" and keeps the gateway error even
    // when finish fails.
    let (status, _, body) = run(
        &h.router,
        "nasdaq--get_etf_quote",
        json!({"symbol": "QQQ"}),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["code"], "invalid_input");
    let finishes = h.control.finishes();
    assert_eq!(finishes.len(), 2);
    assert_eq!(finishes[1]["status"], "error");
    assert_eq!(finishes[1]["error"], "invalid_input: symbol is required");
    assert!(finishes[1].get("output").is_none());
}

#[tokio::test]
async fn native_backend_missing_returns_503_and_finishes_error() {
    let h = harness_with(false, |_| {}).await;
    h.control.add_account("ok_key", "acct_1");
    let (status, _, body) = run(
        &h.router,
        "nativeco--compute",
        json!({"value": "v"}),
        &[("authorization", "Bearer ok_key")],
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["error"]["code"], "upstream_unavailable");
    let finishes = h.control.finishes();
    assert_eq!(finishes.len(), 1);
    assert_eq!(finishes[0]["status"], "error");
    assert!(
        finishes[0]["error"]
            .as_str()
            .unwrap()
            .starts_with("upstream_unavailable: ")
    );
}

#[tokio::test]
async fn catalog_refresh_swaps_merged_registry_and_handles_etag_and_errors() {
    let (fake_url, _fake) = start_fake_backend().await;
    let (control_url, control) = common::start_fake_control().await;
    let hosted = Registry::from_json(REGISTRY_JSON, &servers_json(&fake_url, true)).unwrap();
    let mut config = Config::default();
    common::configure_control(&mut config, &control_url);
    config.registry.path = fixture_path();
    let state = AppState::new(config, hosted).unwrap();

    let snapshot_value: Value = serde_json::from_str(SNAPSHOT_JSON).unwrap();
    control.set_catalog("\"v1\"", snapshot_value);
    assert_eq!(state.registry.load().endpoints.len(), 122);

    let mut etag = None;
    state.refresh_catalog(&mut etag).await.unwrap();
    assert_eq!(etag.as_deref(), Some("\"v1\""));
    assert_eq!(state.registry.load().endpoints.len(), 126);
    assert_eq!(state.registry.load().providers.len(), 16);
    assert_eq!(control.catalog_requests(), vec![None]);

    // Matching ETag -> 304 keeps the merged registry and the stored ETag.
    state.refresh_catalog(&mut etag).await.unwrap();
    assert_eq!(etag.as_deref(), Some("\"v1\""));
    assert_eq!(state.registry.load().endpoints.len(), 126);
    assert_eq!(
        control.catalog_requests(),
        vec![None, Some("\"v1\"".to_string())]
    );

    // A failing refresh keeps the current registry and ETag.
    control.set_catalog_error(StatusCode::INTERNAL_SERVER_ERROR);
    let err = state.refresh_catalog(&mut etag).await.unwrap_err();
    assert_eq!(err.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(err.code, "upstream_unavailable");
    assert_eq!(etag.as_deref(), Some("\"v1\""));
    assert_eq!(state.registry.load().endpoints.len(), 126);

    // A new server ETag produces a fresh merged swap.
    *control.catalog_error.lock().unwrap() = None;
    control.set_catalog("\"v2\"", serde_json::from_str(SNAPSHOT_JSON).unwrap());
    state.refresh_catalog(&mut etag).await.unwrap();
    assert_eq!(etag.as_deref(), Some("\"v2\""));
    assert_eq!(state.registry.load().endpoints.len(), 126);
    assert_eq!(
        control.catalog_requests().last(),
        Some(&Some("\"v1\"".to_string()))
    );
}

#[tokio::test]
async fn registry_json_serves_the_raw_hosted_registry_publicly() {
    let h = harness().await;
    let (status, headers, body) = get_json(&h.router, "/registry.json").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        headers
            .get(header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("application/json")
    );
    assert_eq!(
        headers
            .get(header::CACHE_CONTROL)
            .unwrap()
            .to_str()
            .unwrap(),
        "no-store"
    );
    let expected: Value = serde_json::from_str(REGISTRY_JSON).unwrap();
    assert_eq!(body, expected);
    assert_eq!(body["endpoints"].as_array().unwrap().len(), 122);
    assert!(!body.to_string().contains("acme--get_thing"));
}

#[tokio::test]
async fn control_client_maps_auth_provider_keys_and_errors() {
    let (control_url, fake) = common::start_fake_control().await;
    fake.add_account("ok_key", "acct_1");
    fake.add_provider_key("acct_1", "acme", "provider-secret");

    let mut config = Config::default();
    common::configure_control(&mut config, &control_url);
    let control = Control::new(&config.control).unwrap();

    assert_eq!(
        control.auth("ok_key").await.unwrap().as_deref(),
        Some("acct_1")
    );
    assert_eq!(control.auth("bad_key").await.unwrap(), None);

    assert_eq!(
        control
            .provider_key("acct_1", "acme")
            .await
            .unwrap()
            .as_deref(),
        Some("provider-secret")
    );
    assert_eq!(control.provider_key("acct_1", "other").await.unwrap(), None);
    *fake.provider_key_error.lock().unwrap() = Some(StatusCode::NOT_IMPLEMENTED);
    assert_eq!(control.provider_key("acct_1", "acme").await.unwrap(), None);

    // Claim errors map to 503 upstream_unavailable.
    fake.set_claim_error(StatusCode::INTERNAL_SERVER_ERROR);
    let err = control
        .claim(&openoid_gateway::control::ClaimRequest {
            account_id: None,
            endpoint: "nasdaq--get_stock_quote".into(),
            input: json!({"symbol": "AAPL"}),
            idem_key: None,
        })
        .await
        .unwrap_err();
    assert_eq!(err.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(err.code, "upstream_unavailable");
    assert_eq!(err.message, "control plane unavailable");
}
