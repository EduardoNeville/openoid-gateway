#![allow(dead_code)]

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, body::Body};
use serde_json::{Value, json};

use openoid_gateway::config::Config;

pub const TEST_TOKEN: &str = "test-token";

static ENV: LazyLock<()> = LazyLock::new(|| {
    // SAFETY: each test binary forces this once before any AppState is built;
    // no other thread reads the environment concurrently.
    unsafe { std::env::set_var("OPENOID_INTERNAL_TOKEN", TEST_TOKEN) };
});

pub fn init_env() {
    LazyLock::force(&ENV);
}

pub fn configure_control(config: &mut Config, control_url: &str) {
    init_env();
    config.control.url = control_url.to_string();
}

#[derive(Default)]
pub struct FakeControl {
    pub auth: Mutex<HashMap<String, String>>,
    pub claims: Mutex<Vec<Value>>,
    pub finishes: Mutex<Vec<Value>>,
    pub claim_error: Mutex<Option<(StatusCode, Value)>>,
    pub replays: Mutex<HashMap<String, Value>>,
    pub catalog: Mutex<Option<(String, Value)>>,
    pub catalog_requests: Mutex<Vec<Option<String>>>,
    pub catalog_error: Mutex<Option<StatusCode>>,
    pub provider_keys: Mutex<HashMap<(String, String), String>>,
    pub provider_key_requests: Mutex<Vec<Value>>,
    pub provider_key_error: Mutex<Option<StatusCode>>,
    pub fail_finish: Mutex<bool>,
    run_counter: AtomicU64,
}

impl FakeControl {
    pub fn add_account(&self, key: &str, account_id: &str) {
        self.auth
            .lock()
            .unwrap()
            .insert(key.to_string(), account_id.to_string());
    }

    pub fn add_provider_key(&self, account_id: &str, provider: &str, key: &str) {
        self.provider_keys.lock().unwrap().insert(
            (account_id.to_string(), provider.to_string()),
            key.to_string(),
        );
    }

    pub fn set_catalog(&self, etag: &str, snapshot: Value) {
        *self.catalog.lock().unwrap() = Some((etag.to_string(), snapshot));
    }

    pub fn set_catalog_error(&self, status: StatusCode) {
        *self.catalog_error.lock().unwrap() = Some(status);
    }

    pub fn set_claim_error(&self, status: StatusCode) {
        *self.claim_error.lock().unwrap() = Some((
            status,
            json!({"error": {"code": "internal_error", "message": "claim failed"}}),
        ));
    }

    pub fn set_replay(&self, idem_key: &str, replay: Value) {
        self.replays
            .lock()
            .unwrap()
            .insert(idem_key.to_string(), replay);
    }

    pub fn set_fail_finish(&self, fail: bool) {
        *self.fail_finish.lock().unwrap() = fail;
    }

    pub fn claims(&self) -> Vec<Value> {
        self.claims.lock().unwrap().clone()
    }

    pub fn finishes(&self) -> Vec<Value> {
        self.finishes.lock().unwrap().clone()
    }

    pub fn catalog_requests(&self) -> Vec<Option<String>> {
        self.catalog_requests.lock().unwrap().clone()
    }
}

fn authorized(headers: &HeaderMap) -> bool {
    headers
        .get("x-openoid-internal")
        .and_then(|value| value.to_str().ok())
        == Some(TEST_TOKEN)
}

fn forbidden() -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(json!({"error": {"code": "forbidden", "message": "bad internal token"}})),
    )
        .into_response()
}

fn internal_error() -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({"error": {"code": "internal_error", "message": "fake failure"}})),
    )
        .into_response()
}

async fn catalog(State(state): State<Arc<FakeControl>>, headers: HeaderMap) -> Response {
    if !authorized(&headers) {
        return forbidden();
    }
    let if_none_match = headers
        .get("if-none-match")
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    state
        .catalog_requests
        .lock()
        .unwrap()
        .push(if_none_match.clone());
    if let Some(status) = *state.catalog_error.lock().unwrap() {
        return (
            status,
            Json(json!({"error": {"code": "internal_error", "message": "catalog error"}})),
        )
            .into_response();
    }
    let guard = state.catalog.lock().unwrap();
    let Some((etag, snapshot)) = guard.as_ref() else {
        return internal_error();
    };
    if if_none_match.as_deref() == Some(etag.as_str()) {
        return Response::builder()
            .status(StatusCode::NOT_MODIFIED)
            .header("etag", etag)
            .body(Body::empty())
            .unwrap();
    }
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/json")
        .header("etag", etag)
        .body(Body::from(snapshot.to_string()))
        .unwrap()
}

async fn auth(
    State(state): State<Arc<FakeControl>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !authorized(&headers) {
        return forbidden();
    }
    let key = body["key"].as_str().unwrap_or_default();
    match state.auth.lock().unwrap().get(key) {
        Some(account_id) => Json(json!({"account_id": account_id})).into_response(),
        None => (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": {"code": "unauthorized", "message": "bad api key"}})),
        )
            .into_response(),
    }
}

async fn provider_key(
    State(state): State<Arc<FakeControl>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !authorized(&headers) {
        return forbidden();
    }
    if let Some(status) = *state.provider_key_error.lock().unwrap() {
        return (
            status,
            Json(json!({"error": {"code": "byok_unavailable", "message": "byok unavailable"}})),
        )
            .into_response();
    }
    state
        .provider_key_requests
        .lock()
        .unwrap()
        .push(body.clone());
    let account = body["account_id"].as_str().unwrap_or_default().to_string();
    let provider = body["provider"].as_str().unwrap_or_default().to_string();
    match state
        .provider_keys
        .lock()
        .unwrap()
        .get(&(account, provider))
    {
        Some(key) => Json(json!({"key": key})).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({"error": {"code": "no_provider_key", "message": "no key"}})),
        )
            .into_response(),
    }
}

async fn claim(
    State(state): State<Arc<FakeControl>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !authorized(&headers) {
        return forbidden();
    }
    state.claims.lock().unwrap().push(body.clone());
    if let Some((status, body)) = state.claim_error.lock().unwrap().clone() {
        return (status, Json(body)).into_response();
    }
    if let Some(idem_key) = body["idem_key"].as_str()
        && let Some(replay) = state.replays.lock().unwrap().get(idem_key)
    {
        return Json(json!({"replay": replay})).into_response();
    }
    let next = state.run_counter.fetch_add(1, Ordering::Relaxed) + 1;
    Json(json!({"run_id": format!("run_{next:016x}")})).into_response()
}

async fn finish(
    State(state): State<Arc<FakeControl>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !authorized(&headers) {
        return forbidden();
    }
    state.finishes.lock().unwrap().push(body);
    if *state.fail_finish.lock().unwrap() {
        return internal_error();
    }
    Json(json!({"ok": true})).into_response()
}

pub async fn start_fake_control() -> (String, Arc<FakeControl>) {
    init_env();
    let state = Arc::new(FakeControl::default());
    let router = Router::new()
        .route("/internal/catalog", get(catalog))
        .route("/internal/auth", post(auth))
        .route("/internal/provider-key", post(provider_key))
        .route("/internal/runs/claim", post(claim))
        .route("/internal/runs/finish", post(finish))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    (format!("http://{addr}"), state)
}
