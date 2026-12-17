use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tower::ServiceExt;

use openoid_gateway::config::Config;
use openoid_gateway::registry::{CatalogSnapshot, Registry};
use openoid_gateway::{AppState, app};

const REGISTRY_JSON: &str = include_str!("fixtures/registry.json");
const SNAPSHOT_JSON: &str = include_str!("fixtures/catalog_snapshot.json");

fn router() -> Router {
    let value: Value = serde_json::from_str(REGISTRY_JSON).unwrap();
    let mut servers = serde_json::Map::new();
    for ep in value["endpoints"].as_array().unwrap() {
        let backend = ep["backend"].as_str().unwrap().to_string();
        servers.insert(backend, serde_json::json!("http://127.0.0.1:1"));
    }
    let snapshot: CatalogSnapshot = serde_json::from_str(SNAPSHOT_JSON).unwrap();
    let registry = Registry::from_json(REGISTRY_JSON, &Value::Object(servers).to_string())
        .unwrap()
        .with_snapshot(&snapshot);
    // Merged live counts: 122 hosted + 4 snapshot = 126 endpoints, 16 providers,
    // 123 free.
    let state = AppState::new(Config::default(), registry).unwrap();
    app(state)
}

async fn get(app: &Router, uri: &str) -> (StatusCode, HeaderMap, String) {
    let request = Request::builder()
        .method("GET")
        .uri(uri)
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), 4 * 1024 * 1024)
        .await
        .unwrap();
    (status, headers, String::from_utf8(bytes.to_vec()).unwrap())
}

fn header_str(headers: &HeaderMap, name: header::HeaderName) -> &str {
    headers.get(name).unwrap().to_str().unwrap()
}

#[tokio::test]
async fn skill_md_is_generated_from_the_live_registry() {
    let app = router();
    let (status, headers, body) = get(&app, "/SKILL.md").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        header_str(&headers, header::CONTENT_TYPE),
        "text/markdown; charset=utf-8"
    );
    assert_eq!(header_str(&headers, header::CACHE_CONTROL), "no-store");

    assert!(body.starts_with("---\nname: openoid\ndescription: "));
    assert!(body.contains("license: MIT"));
    assert!(body.contains("126 tools"));
    assert!(body.contains("16 providers"));
    assert!(body.contains("122 hosted free tools from 14 providers"));
    assert!(body.contains("BYOK"));
    assert!(body.contains("123 of 126"));
    assert!(body.contains("https://gateway.openoid.dev/v1/discover"));
    assert!(body.contains("https://gateway.openoid.dev/mcp"));
    assert!(body.contains("POST https://gateway.openoid.dev/mcp"));
    assert!(body.contains("`discover`, `inspect`, `run_read`, `run_write`"));
    assert!(!body.contains("`runs`"));
    // Key, BYOK and canonical catalog guidance points at the Node website.
    assert!(body.contains("POST https://openoid.dev/v1/keys"));
    assert!(body.contains("POST https://openoid.dev/v1/provider-keys"));
    assert!(body.contains("GET https://openoid.dev/public/v1/providers"));
    assert!(!body.contains("gateway.openoid.dev/public/v1"));
    assert!(body.contains("Authorization: Bearer"));
    assert!(body.contains("provider_not_configured"));
    assert!(body.contains("120 req/min per IP (burst 40)"));
    assert!(body.contains("300 req/min with a burst of 60 per account"));
    assert!(body.contains("Anonymous calls are bounded only by the per-IP burst"));
    assert!(body.contains("no long-window anonymous quota"));
    // No 151-row provider table and no per-endpoint schema in the skill.
    assert!(!body.lines().any(|l| l.starts_with("| `")));
    assert!(!body.contains("input_schema\":"));
    assert!(!body.contains("\"properties\""));
    assert!(
        body.len() <= 4096,
        "SKILL.md is {} bytes (budget ~4 KB)",
        body.len()
    );
}

#[tokio::test]
async fn llms_txt_and_full_share_the_docs_shape() {
    let app = router();
    let (status, headers, txt) = get(&app, "/llms.txt").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        header_str(&headers, header::CONTENT_TYPE),
        "text/plain; charset=utf-8"
    );
    assert_eq!(header_str(&headers, header::CACHE_CONTROL), "no-store");
    for needle in [
        "# Openoid",
        "123 are free and keyless",
        "## What this is",
        "## When to use it",
        "## Use it now",
        "## Catalog",
        "## Links",
        "## Keys",
        "## Limits",
        "126 endpoints, 16 providers",
        "123 free to run",
        "122 hosted free tools from 14 providers",
        "POST https://openoid.dev/v1/keys",
        "POST https://openoid.dev/v1/provider-keys",
        "Authorization: Bearer",
        "nasdaq--get_stock_quote",
        "POST /v1/discover",
        "/v1/inspect",
        "/v1/run",
        "/mcp",
        "`discover`, `inspect`, `run_read`, `run_write`",
        "https://gateway.openoid.dev/openapi.json",
        "`nasdaq` (20 tools)",
        "120 req/min per IP with a burst of 40",
        "300 req/min with a burst of 60 per account",
        "the per-IP burst is the only anonymous limit",
        "no long-window anonymous quota",
    ] {
        assert!(txt.contains(needle), "llms.txt missing {needle:?}");
    }
    assert!(!txt.contains("`runs`"));
    assert!(txt.contains("https://openoid.dev/public/v1/endpoints"));
    assert!(txt.contains("https://openoid.dev/public/v1/stats"));
    assert!(!txt.contains("gateway.openoid.dev/public/v1"));

    let (status, _, full) = get(&app, "/llms-full.txt").await;
    assert_eq!(status, StatusCode::OK);
    assert!(full.contains(&txt));
    assert!(full.contains("name: openoid"));
    assert!(full.contains("POST https://openoid.dev/v1/keys"));
    assert!(full.contains("## Providers"));
    assert!(full.contains("## FAQ"));
    assert!(full.contains("no runs tool"));
}

#[tokio::test]
async fn openapi_lists_routes_mcp_and_bounded_endpoint_count() {
    let app = router();
    let (status, headers, body) = get(&app, "/openapi.json").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        header_str(&headers, header::CONTENT_TYPE),
        "application/json; charset=utf-8"
    );
    assert_eq!(header_str(&headers, header::CACHE_CONTROL), "no-store");
    let doc: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(doc["openapi"], "3.1.0");
    assert_eq!(doc["info"]["title"], "Openoid Gateway API");
    assert_eq!(doc["servers"][0]["url"], "https://gateway.openoid.dev");
    assert!(doc["components"]["schemas"]["Error"].is_object());
    assert!(doc["components"]["schemas"]["Endpoint"].is_object());
    assert!(doc["paths"]["/mcp"]["post"].is_object());
    let mcp_summary = doc["paths"]["/mcp"]["post"]["summary"].as_str().unwrap();
    assert!(mcp_summary.contains("run_read"));
    assert!(mcp_summary.contains("run_write"));
    assert!(doc["components"]["schemas"]["Endpoint"]["properties"]["read_only"].is_object());
    for path in [
        "/health",
        "/v1/discover",
        "/v1/inspect",
        "/v1/run",
        "/SKILL.md",
        "/llms.txt",
        "/llms-full.txt",
        "/openapi.json",
        "/.well-known/agent-skills/index.json",
        "/.well-known/api-catalog",
    ] {
        assert!(doc["paths"][path].is_object(), "missing path {path}");
    }
    for removed in [
        "/public/v1/stats",
        "/public/v1/endpoints",
        "/public/v1/endpoints/{id}",
        "/public/v1/providers",
        "/public/v1/categories",
    ] {
        assert!(
            doc["paths"].get(removed).is_none(),
            "public catalog route {removed} should be removed"
        );
    }
    // No x-endpoints array: it would be multi-MB for the full catalog.
    assert!(doc.get("x-endpoints").is_none());
    assert_eq!(doc["x-endpoint-count"], 126);
    assert!(
        doc["info"]["description"]
            .as_str()
            .unwrap()
            .contains("126 endpoints")
    );
    assert!(
        doc["info"]["description"]
            .as_str()
            .unwrap()
            .contains("/v1/discover")
    );
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[tokio::test]
async fn well_known_agent_skills_index_matches_skill_md_sha256() {
    let app = router();
    let (skill_status, _, skill) = get(&app, "/SKILL.md").await;
    assert_eq!(skill_status, StatusCode::OK);

    let (status, headers, body) = get(&app, "/.well-known/agent-skills/index.json").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        header_str(&headers, header::CONTENT_TYPE),
        "application/json; charset=utf-8"
    );
    assert_eq!(header_str(&headers, header::CACHE_CONTROL), "no-store");

    let doc: Value = serde_json::from_str(&body).unwrap();
    let skills = doc["skills"].as_array().unwrap();
    assert_eq!(skills.len(), 1);
    let skill_entry = &skills[0];
    assert_eq!(skill_entry["name"], "openoid");
    assert_eq!(skill_entry["type"], "skill");
    assert_eq!(skill_entry["url"], "https://gateway.openoid.dev/SKILL.md");
    assert!(
        skill_entry["description"]
            .as_str()
            .unwrap()
            .starts_with("Free hosted data tools for agents")
    );
    assert_eq!(skill_entry["sha256"], sha256_hex(skill.as_bytes()));
    assert_eq!(skill_entry["sha256"].as_str().unwrap().len(), 64);
}

#[tokio::test]
async fn well_known_api_catalog_links_the_agent_surface() {
    let app = router();
    let (status, headers, body) = get(&app, "/.well-known/api-catalog").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        header_str(&headers, header::CONTENT_TYPE),
        "application/linkset+json; charset=utf-8"
    );
    assert_eq!(header_str(&headers, header::CACHE_CONTROL), "no-store");

    let doc: Value = serde_json::from_str(&body).unwrap();
    let origin = "https://gateway.openoid.dev";
    let entry = &doc["linkset"][0];
    assert_eq!(entry["anchor"], format!("{origin}/"));
    assert_eq!(
        entry["service-desc"][0]["href"],
        format!("{origin}/openapi.json")
    );
    assert_eq!(
        entry["service-doc"][0]["href"],
        format!("{origin}/SKILL.md")
    );
    assert_eq!(
        entry["describedby"][0]["href"],
        format!("{origin}/llms.txt")
    );
    assert_eq!(entry["mcp"][0]["href"], format!("{origin}/mcp"));
    assert_eq!(
        entry["service-meta"][0]["href"],
        format!("{origin}/.well-known/agent-skills/index.json")
    );
}
