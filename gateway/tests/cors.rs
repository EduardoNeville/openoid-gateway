use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use serde_json::{Value, json};
use tower::ServiceExt;

use openoid_gateway::config::Config;
use openoid_gateway::registry::Registry;
use openoid_gateway::{AppState, app};

const REGISTRY_JSON: &str = include_str!("fixtures/registry.json");
const SITE_ORIGIN: &str = "https://openoid.dev";

fn router(cors_origins: &[&str]) -> Router {
    let value: Value = serde_json::from_str(REGISTRY_JSON).unwrap();
    let mut servers = serde_json::Map::new();
    for ep in value["endpoints"].as_array().unwrap() {
        let backend = ep["backend"].as_str().unwrap().to_string();
        servers.insert(backend, json!("http://127.0.0.1:1"));
    }
    let registry = Registry::from_json(REGISTRY_JSON, &Value::Object(servers).to_string()).unwrap();
    let mut config = Config::default();
    config.server.cors_origins = cors_origins.iter().map(|o| o.to_string()).collect();
    app(AppState::new(config, registry).unwrap())
}

async fn send(app: &Router, req: Request<Body>) -> (StatusCode, HeaderMap) {
    let response = app.clone().oneshot(req).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    axum::body::to_bytes(response.into_body(), 4 * 1024 * 1024)
        .await
        .unwrap();
    (status, headers)
}

fn header(headers: &HeaderMap, name: header::HeaderName) -> Option<&str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

fn discover_request(origin: Option<&str>) -> Request<Body> {
    let mut builder = Request::builder()
        .method("POST")
        .uri("/v1/discover")
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(origin) = origin {
        builder = builder.header(header::ORIGIN, origin);
    }
    builder
        .body(Body::from(r#"{"query":"stock quote"}"#))
        .unwrap()
}

#[tokio::test]
async fn preflight_from_allowed_origin_returns_cors_headers() {
    let app = router(&[SITE_ORIGIN]);
    let req = Request::builder()
        .method("OPTIONS")
        .uri("/v1/run")
        .header(header::ORIGIN, SITE_ORIGIN)
        .header("access-control-request-method", "POST")
        .header(
            "access-control-request-headers",
            "content-type, authorization",
        )
        .body(Body::empty())
        .unwrap();
    let (status, headers) = send(&app, req).await;
    assert!(matches!(status, StatusCode::OK | StatusCode::NO_CONTENT));
    assert_eq!(
        header(&headers, header::ACCESS_CONTROL_ALLOW_ORIGIN),
        Some(SITE_ORIGIN)
    );
    let methods = header(&headers, header::ACCESS_CONTROL_ALLOW_METHODS).unwrap();
    for method in ["GET", "POST", "OPTIONS"] {
        assert!(
            methods
                .split(',')
                .any(|m| m.trim().eq_ignore_ascii_case(method)),
            "allowed methods {methods:?} missing {method}"
        );
    }
    let allowed = header(&headers, header::ACCESS_CONTROL_ALLOW_HEADERS).unwrap();
    for name in [
        "content-type",
        "authorization",
        "x-api-key",
        "idempotency-key",
        "mcp-protocol-version",
        "accept",
    ] {
        assert!(
            allowed
                .split(',')
                .any(|h| h.trim().eq_ignore_ascii_case(name)),
            "allowed headers {allowed:?} missing {name}"
        );
    }
    assert_eq!(
        header(&headers, header::ACCESS_CONTROL_MAX_AGE),
        Some("600")
    );
}

#[tokio::test]
async fn mcp_preflight_allows_protocol_version_header() {
    let app = router(&[SITE_ORIGIN]);
    let req = Request::builder()
        .method("OPTIONS")
        .uri("/mcp")
        .header(header::ORIGIN, SITE_ORIGIN)
        .header("access-control-request-method", "POST")
        .header(
            "access-control-request-headers",
            "content-type, mcp-protocol-version, accept",
        )
        .body(Body::empty())
        .unwrap();
    let (status, headers) = send(&app, req).await;
    assert!(status.is_success(), "preflight returned {status}");
    assert_eq!(
        header(&headers, header::ACCESS_CONTROL_ALLOW_ORIGIN),
        Some(SITE_ORIGIN)
    );
    let allowed = header(&headers, header::ACCESS_CONTROL_ALLOW_HEADERS).unwrap();
    for name in ["content-type", "mcp-protocol-version", "accept"] {
        assert!(
            allowed
                .split(',')
                .any(|h| h.trim().eq_ignore_ascii_case(name)),
            "allowed headers {allowed:?} missing {name}"
        );
    }
}

#[tokio::test]
async fn post_from_allowed_origin_carries_allow_origin() {
    let app = router(&[SITE_ORIGIN]);
    let (status, headers) = send(&app, discover_request(Some(SITE_ORIGIN))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        header(&headers, header::ACCESS_CONTROL_ALLOW_ORIGIN),
        Some(SITE_ORIGIN)
    );
}

#[tokio::test]
async fn foreign_origin_gets_no_allow_origin() {
    let app = router(&[SITE_ORIGIN]);
    let (status, headers) = send(&app, discover_request(Some("https://evil.example"))).await;
    assert_eq!(status, StatusCode::OK);
    assert!(headers.get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none());

    let req = Request::builder()
        .method("OPTIONS")
        .uri("/v1/run")
        .header(header::ORIGIN, "https://evil.example")
        .header("access-control-request-method", "POST")
        .body(Body::empty())
        .unwrap();
    let (status, headers) = send(&app, req).await;
    assert!(status.is_success());
    assert!(headers.get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none());
}

#[tokio::test]
async fn request_without_origin_behaves_as_today() {
    let app = router(&[SITE_ORIGIN]);
    let (status, headers) = send(&app, discover_request(None)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(headers.get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none());

    let req = Request::builder()
        .method("GET")
        .uri("/health")
        .body(Body::empty())
        .unwrap();
    let (status, headers) = send(&app, req).await;
    assert_eq!(status, StatusCode::OK);
    assert!(headers.get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none());

    // Empty config (the default) allows no browser origin.
    let app = router(&[]);
    let (status, headers) = send(&app, discover_request(Some(SITE_ORIGIN))).await;
    assert_eq!(status, StatusCode::OK);
    assert!(headers.get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none());
}
