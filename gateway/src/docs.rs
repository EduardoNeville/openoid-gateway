use std::fmt::Write as _;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::Response;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::AppState;
use crate::config::Config;
use crate::registry::{Exec, Registry};

const DEFAULT_PREVIEW_CHARS: usize = 82;
/// The Node website origin: key minting and provider-key storage live there.
const KEY_ORIGIN: &str = "https://openoid.dev";
const SKILL_DESCRIPTION: &str = "Free hosted data tools for agents - stock and crypto quotes, financials, weather, air quality, jobs, company data, vehicle listings, Web3, YC directory, LLM benchmarks. Discover and run them over REST or MCP. Use when you need live outside data instead of writing a scraper or signing up for a vendor.";

fn text_response(body: String, content_type: &'static str) -> Response {
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = StatusCode::OK;
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn json_doc_response(body: &Value, content_type: &'static str) -> Response {
    let bytes = serde_json::to_vec(body).unwrap_or_default();
    let mut response = Response::new(Body::from(bytes));
    *response.status_mut() = StatusCode::OK;
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Collapses whitespace and cuts at a word boundary so provider rows stay one line.
fn one_line(text: &str, max_chars: usize) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= max_chars {
        return collapsed;
    }
    let mut cut = String::new();
    for word in collapsed.split(' ') {
        let extra = if cut.is_empty() { 0 } else { 1 };
        if cut.chars().count() + extra + word.chars().count() + 1 > max_chars {
            break;
        }
        if !cut.is_empty() {
            cut.push(' ');
        }
        cut.push_str(word);
    }
    cut.push('…');
    cut
}

fn account_limit_text(config: &Config) -> String {
    if config.limits.per_account_rate_limit_per_min == 0
        && config.limits.per_account_rate_limit_burst == 0
    {
        "authenticated accounts have no separate per-account limit".into()
    } else {
        format!(
            "authenticated accounts also get {} req/min with a burst of {} per account",
            config.limits.per_account_rate_limit_per_min,
            config.limits.per_account_rate_limit_burst
        )
    }
}

fn provider_count(reg: &Registry, id: &str) -> usize {
    reg.endpoints.iter().filter(|e| e.provider == id).count()
}

/// Hosted endpoints and the distinct providers that serve them.
fn hosted_stats(reg: &Registry) -> (usize, usize) {
    let mut providers = std::collections::HashSet::new();
    let mut count = 0;
    for ep in &reg.endpoints {
        if matches!(ep.exec, Exec::Hosted { .. }) {
            count += 1;
            providers.insert(ep.provider.as_str());
        }
    }
    (count, providers.len())
}

pub fn render_skill_md(reg: &Registry, config: &Config) -> String {
    let origin = &config.server.public_origin;
    let endpoints = reg.endpoints.len();
    let providers = reg.providers.len();
    let free = reg.endpoints.iter().filter(|e| e.is_free()).count();
    let (hosted, hosted_providers) = hosted_stats(reg);
    let mut out = String::new();
    let _ = writeln!(out, "---");
    let _ = writeln!(out, "name: openoid");
    let _ = writeln!(out, "description: {SKILL_DESCRIPTION}");
    let _ = writeln!(out, "license: MIT");
    let _ = writeln!(
        out,
        "compatibility: Needs HTTPS access to {origin}. REST works from any shell with curl; MCP is Streamable HTTP at {origin}/mcp."
    );
    let _ = writeln!(out, "---");
    let _ = writeln!(out);
    let _ = writeln!(out, "# Openoid");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "Call these instead of writing a scraper or signing up for a vendor. {endpoints} tools from {providers} providers behind one origin: {hosted} hosted free tools from {hosted_providers} providers plus a connector catalog that includes BYOK paid APIs. Every id is `<provider>--<operation>`."
    );
    let _ = writeln!(out);
    let _ = writeln!(out, "## Flow (always in this order)");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "1. **discover** by what you need - never guess an endpoint id."
    );
    let _ = writeln!(
        out,
        "2. **inspect** the chosen endpoint - the returned `input_schema` is authoritative."
    );
    let _ = writeln!(
        out,
        "3. **run_read** it for read-only endpoints, or **run_write** it for mutating endpoints. A failed call costs nothing; read the error before retrying."
    );
    let _ = writeln!(out);
    let _ = writeln!(out, "## If the MCP server is attached");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "Tools: `discover`, `inspect`, `run_read`, `run_write`, over Streamable HTTP at `POST {origin}/mcp`."
    );
    let _ = writeln!(out);
    let _ = writeln!(out, "```");
    let _ = writeln!(out, "discover {{ \"query\": \"stock quote for AAPL\" }}");
    let _ = writeln!(
        out,
        "inspect  {{ \"endpoint\": \"nasdaq--get_stock_quote\" }}"
    );
    let _ = writeln!(
        out,
        "run_read {{ \"endpoint\": \"nasdaq--get_stock_quote\", \"input\": {{ \"symbol\": \"AAPL\" }} }}"
    );
    let _ = writeln!(out, "```");
    let _ = writeln!(out);
    let _ = writeln!(out, "## If you only have a shell");
    let _ = writeln!(out);
    let _ = writeln!(out, "```bash");
    let _ = writeln!(
        out,
        "curl -s -X POST {origin}/v1/discover -H 'content-type: application/json' -d '{{\"query\":\"stock quote\"}}'"
    );
    let _ = writeln!(
        out,
        "curl -s -X POST {origin}/v1/inspect -H 'content-type: application/json' -d '{{\"endpoint\":\"nasdaq--get_stock_quote\"}}'"
    );
    let _ = writeln!(
        out,
        "curl -s -X POST {origin}/v1/run -H 'content-type: application/json' -d '{{\"endpoint\":\"nasdaq--get_stock_quote\",\"input\":{{\"symbol\":\"AAPL\"}}}}'"
    );
    let _ = writeln!(out, "```");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "`POST /v1/run` answers `{{run_id, status, endpoint, output, …}}` or `{{error:{{code,message,details?}}}}`; MCP `run_read`/`run_write` return the same envelope. `run_read` accepts hosted/native endpoints and GET/HEAD/OPTIONS connector rows; `run_write` accepts mutating connector rows (POST/PUT/PATCH/DELETE). Each rejects the other class with `invalid_input` before any claim."
    );
    let _ = writeln!(
        out,
        "`invalid_input` comes with `details.issues`. Filter discovery with `provider` when you already know the source."
    );
    let _ = writeln!(out);
    let _ = writeln!(out, "## Keys");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "- Free endpoints ({free} of {endpoints}) are keyless; anonymous calls work."
    );
    let _ = writeln!(
        out,
        "- Endpoints whose provider needs its own account need a free Openoid key from"
    );
    let _ = writeln!(
        out,
        "  `POST {KEY_ORIGIN}/v1/keys`, sent as `Authorization: Bearer <api key>`."
    );
    let _ = writeln!(
        out,
        "- Store your provider account key once at `POST {KEY_ORIGIN}/v1/provider-keys`."
    );
    let _ = writeln!(
        out,
        "- Errors: 401 `unauthorized` (missing or invalid key), 422 `upstream_error` or"
    );
    let _ = writeln!(
        out,
        "  `provider_not_configured`, 429 `rate_limited`, 503 `upstream_unavailable`,"
    );
    let _ = writeln!(out, "  504 `upstream_timeout`.");
    let _ = writeln!(
        out,
        "- Rate limits: {} req/min per IP (burst {}) for every caller; {}. Anonymous calls are bounded only by the per-IP burst; there is no long-window anonymous quota.",
        config.limits.rate_limit_per_min,
        config.limits.rate_limit_burst,
        account_limit_text(config)
    );
    let _ = writeln!(out);
    let _ = writeln!(out, "## Providers");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "Do not guess ids: discover by `provider` filter (e.g. `nasdaq`, `carfax`) or list them at"
    );
    let _ = writeln!(out, "`GET {origin}/public/v1/providers`.");
    out
}

pub fn render_agent_skills_index(reg: &Registry, config: &Config) -> Value {
    let origin = &config.server.public_origin;
    let skill = render_skill_md(reg, config);
    json!({
        "skills": [{
            "name": "openoid",
            "description": SKILL_DESCRIPTION,
            "url": format!("{origin}/SKILL.md"),
            "sha256": sha256_hex(skill.as_bytes()),
            "type": "skill",
        }]
    })
}

pub fn render_api_catalog(config: &Config) -> Value {
    let origin = &config.server.public_origin;
    json!({
        "linkset": [{
            "anchor": format!("{origin}/"),
            "service-desc": [{ "href": format!("{origin}/openapi.json"), "type": "application/vnd.oai.openapi+json" }],
            "service-doc": [{ "href": format!("{origin}/SKILL.md"), "type": "text/markdown" }],
            "describedby": [{ "href": format!("{origin}/llms.txt"), "type": "text/plain" }],
            "mcp": [{ "href": format!("{origin}/mcp"), "type": "application/json" }],
            "service-meta": [{ "href": format!("{origin}/.well-known/agent-skills/index.json"), "type": "application/json" }],
        }]
    })
}

pub fn render_llms_txt(reg: &Registry, config: &Config) -> String {
    let origin = &config.server.public_origin;
    let endpoints = reg.endpoints.len();
    let providers = reg.providers.len();
    let categories = reg.categories().len();
    let free = reg.endpoints.iter().filter(|e| e.is_free()).count();
    let (hosted, hosted_providers) = hosted_stats(reg);
    let mut out = String::new();
    let _ = writeln!(out, "# Openoid");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "> {endpoints} data endpoints from {providers} providers behind one origin for agents: discover, inspect and run over REST or MCP. {free} are free and keyless; paid or BYOK endpoints need a free Openoid key."
    );
    let _ = writeln!(out);
    let _ = writeln!(out, "## What this is");
    let _ = writeln!(
        out,
        "Openoid is a hosted gateway in front of {providers} data providers: {hosted} hosted free tools from {hosted_providers} providers plus a connector catalog that includes BYOK paid APIs. Free endpoints are keyless: no account, no key, no markup. The same catalog answers over REST (`POST /v1/discover`, `/v1/inspect`, `/v1/run`) and over MCP Streamable HTTP at `{origin}/mcp` with four tools: `discover`, `inspect`, `run_read`, `run_write`. Code is MIT licensed."
    );
    let _ = writeln!(out);
    let _ = writeln!(out, "## When to use it");
    let _ = writeln!(
        out,
        "Reach for Openoid instead of writing your own scraper or signing up for each provider separately: stock and crypto quotes, financials, insider filings, weather, air quality, jobs, company data, vehicle listings, Web3 jobs, the YC directory, LLM benchmarks and the connector catalog. The catalog is browsable without a key (`GET {origin}/public/v1/endpoints`) and a failed call costs nothing."
    );
    let _ = writeln!(out);
    let _ = writeln!(out, "## Use it now");
    let _ = writeln!(out);
    let _ = writeln!(out, "Discover by need:");
    let _ = writeln!(out);
    let _ = writeln!(out, "```bash");
    let _ = writeln!(
        out,
        "curl -s -X POST {origin}/v1/discover -H 'content-type: application/json' \\"
    );
    let _ = writeln!(
        out,
        "  -d '{{\"query\":\"stock quote\",\"provider\":\"nasdaq\",\"limit\":5}}'"
    );
    let _ = writeln!(out, "```");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "Inspect the chosen endpoint (the returned `input_schema` is authoritative):"
    );
    let _ = writeln!(out);
    let _ = writeln!(out, "```bash");
    let _ = writeln!(
        out,
        "curl -s -X POST {origin}/v1/inspect -H 'content-type: application/json' \\"
    );
    let _ = writeln!(out, "  -d '{{\"endpoint\":\"nasdaq--get_stock_quote\"}}'");
    let _ = writeln!(out, "```");
    let _ = writeln!(out);
    let _ = writeln!(out, "Run it:");
    let _ = writeln!(out);
    let _ = writeln!(out, "```bash");
    let _ = writeln!(
        out,
        "curl -s -X POST {origin}/v1/run -H 'content-type: application/json' \\"
    );
    let _ = writeln!(
        out,
        "  -d '{{\"endpoint\":\"nasdaq--get_stock_quote\",\"input\":{{\"symbol\":\"AAPL\"}}}}'"
    );
    let _ = writeln!(out, "```");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "MCP is Streamable HTTP (stateless) at `{origin}/mcp`, with tools `discover`, `inspect`, `run_read`, `run_write`:"
    );
    let _ = writeln!(out);
    let _ = writeln!(out, "```json");
    let _ = writeln!(
        out,
        "{{ \"mcpServers\": {{ \"openoid\": {{ \"type\": \"http\", \"url\": \"{origin}/mcp\" }} }} }}"
    );
    let _ = writeln!(out, "```");
    let _ = writeln!(out);
    let _ = writeln!(out, "Install the agent skill:");
    let _ = writeln!(out);
    let _ = writeln!(out, "```bash");
    let _ = writeln!(
        out,
        "mkdir -p ~/.claude/skills/openoid && curl -fsS {origin}/SKILL.md -o ~/.claude/skills/openoid/SKILL.md"
    );
    let _ = writeln!(out, "```");
    let _ = writeln!(out);
    let _ = writeln!(out, "## Keys");
    let _ = writeln!(
        out,
        "- Free endpoints ({free} of {endpoints}) are keyless; anonymous calls work."
    );
    let _ = writeln!(
        out,
        "- Paid or BYOK endpoints need a free Openoid key from `POST {KEY_ORIGIN}/v1/keys`, sent as `Authorization: Bearer <api key>`."
    );
    let _ = writeln!(
        out,
        "- The provider's own account key goes in `POST {KEY_ORIGIN}/v1/provider-keys`."
    );
    let _ = writeln!(out);
    let _ = writeln!(out, "## Catalog");
    let _ = writeln!(
        out,
        "- {endpoints} endpoints, {providers} providers, {categories} categories, {free} free to run."
    );
    let _ = writeln!(
        out,
        "- Browse: {origin}/public/v1/endpoints   Search: `?q=<term>`   One entry: `/public/v1/endpoints/<id>`"
    );
    let _ = writeln!(out, "- Counts: {origin}/public/v1/stats");
    let _ = writeln!(out, "- Providers:");
    for provider in &reg.providers {
        let _ = writeln!(
            out,
            "  - `{}` ({} tools): {}",
            provider.id,
            provider_count(reg, &provider.id),
            one_line(&provider.description, DEFAULT_PREVIEW_CHARS)
        );
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "## Links");
    let _ = writeln!(out, "- OpenAPI: {origin}/openapi.json");
    let _ = writeln!(out, "- Skill for agents: {origin}/SKILL.md");
    let _ = writeln!(out, "- llms.txt: {origin}/llms.txt");
    let _ = writeln!(out, "- Everything in one file: {origin}/llms-full.txt");
    let _ = writeln!(out);
    let _ = writeln!(out, "## Limits");
    let _ = writeln!(
        out,
        "- Runs are synchronous and bounded by the gateway timeout ({} s default): no streaming, no async jobs.",
        config.upstream.request_timeout.as_secs()
    );
    let _ = writeln!(
        out,
        "- Rate limits: {} req/min per IP with a burst of {} for every caller (anonymous and keyed); {}.",
        config.limits.rate_limit_per_min,
        config.limits.rate_limit_burst,
        account_limit_text(config)
    );
    let _ = writeln!(
        out,
        "- Anonymous policy: free endpoints are keyless and anonymous; the per-IP burst is the only anonymous limit and there is no long-window anonymous quota."
    );
    let _ = writeln!(
        out,
        "- The gateway keeps no run history and no session state."
    );
    let _ = writeln!(
        out,
        "- Every endpoint id is `<provider>--<operation>`; hosted raw repo ids are accepted as aliases."
    );
    out
}

fn faq(reg: &Registry, config: &Config) -> String {
    let origin = &config.server.public_origin;
    let free = reg.endpoints.iter().filter(|e| e.is_free()).count();
    let mut out = String::new();
    let _ = writeln!(out, "## FAQ");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "**Do I need an API key?** Only for paid or BYOK endpoints. The {free} free endpoints are keyless: send no key (`Authorization` or `X-API-Key`), and a bad key is rejected rather than ignored. Paid endpoints need a free Openoid key from `POST {KEY_ORIGIN}/v1/keys` sent as `Authorization: Bearer <api key>`; a provider that needs its own account also needs your provider key stored at `POST {KEY_ORIGIN}/v1/provider-keys`."
    );
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "**Which endpoint id do I use?** Canonical ids are `<provider>--<operation>`. `discover` returns them and `inspect`, `run_read`, `run_write` (and REST `/v1/run`) also accept a hosted endpoint's original repo id as an alias."
    );
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "**Why is there no runs tool?** The gateway is stateless: `run_read`/`run_write` return a `run_id` but keep no per-caller run history. Every run envelope carries `elapsed_ms` and the backend payload under `output`."
    );
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "**What does a failure look like?** `invalid_input` (400) means the input does not match the schema from `inspect`; missing or invalid keys are 401 `unauthorized`, connector or backend errors come back as 422 with the code, 429 when rate limited, 503 when the backend or control plane is unavailable, 504 on timeout and 502 for a bad backend response. A failed call costs nothing."
    );
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "**How do I attach the MCP server?** `claude mcp add --transport http openoid {origin}/mcp`. The transport is stateless Streamable HTTP: `POST /mcp` only, no session header needed."
    );
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "**How do I install the skill?** `mkdir -p ~/.claude/skills/openoid && curl -fsS {origin}/SKILL.md -o ~/.claude/skills/openoid/SKILL.md`."
    );
    out
}

pub fn render_llms_full_txt(reg: &Registry, config: &Config) -> String {
    format!(
        "{}\n\n---\n\n{}\n\n---\n\n{}",
        render_llms_txt(reg, config),
        render_skill_md(reg, config),
        faq(reg, config),
    )
}

fn endpoint_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "id": { "type": "string" },
            "provider": { "type": "string" },
            "name": { "type": "string" },
            "description": { "type": "string" },
            "category": { "type": "string" },
            "tags": { "type": "array", "items": { "type": "string" } },
            "price_micros": { "type": "integer" },
            "price_usd": { "type": "number" },
            "free": { "type": "boolean" },
            "read_only": { "type": "boolean" },
            "required": { "type": "array", "items": { "type": "string" } },
            "input_schema": { "type": "object" }
        }
    })
}

pub fn render_openapi(reg: &Registry, config: &Config) -> Value {
    let origin = &config.server.public_origin;
    let endpoints = reg.endpoints.len();
    json!({
        "openapi": "3.1.0",
        "info": {
            "title": "Openoid Gateway API",
            "version": env!("CARGO_PKG_VERSION"),
            "description": format!("One REST and MCP front door for the Openoid catalog ({endpoints} endpoints): discover, inspect and run hosted, native and connector endpoints. Free endpoints are keyless; paid/BYOK endpoints use an Openoid key. POST /v1/discover lists the tools. MIT licensed."),
            "license": { "name": "MIT" },
        },
        "servers": [{ "url": origin }],
        "components": {
            "schemas": {
                "Error": {
                    "type": "object",
                    "required": ["error"],
                    "properties": {
                        "error": {
                            "type": "object",
                            "required": ["code", "message"],
                            "properties": {
                                "code": { "type": "string" },
                                "message": { "type": "string" },
                                "details": {},
                            },
                        }
                    },
                },
                "Endpoint": endpoint_schema(),
            }
        },
        "paths": {
            "/health": { "get": {
                "summary": "Liveness and live registry counts",
                "responses": { "200": { "description": "{ok, uptime_s, endpoints, backends:{up,down}}" } }
            } },
            "/v1/discover": { "post": {
                "summary": "Search the catalog by need",
                "requestBody": { "content": { "application/json": { "schema": {
                    "type": "object",
                    "properties": {
                        "query": { "type": "string" },
                        "provider": { "type": "string" },
                        "category": { "type": "string" },
                        "tag": { "type": "string" },
                        "limit": { "type": "integer", "minimum": 1, "maximum": 200, "default": 20 },
                        "offset": { "type": "integer", "minimum": 0, "default": 0 }
                    }
                } } } },
                "responses": {
                    "200": { "description": "{total, count, offset, limit, items} ranked endpoint cards without input_schema" },
                    "400": { "description": "invalid_input", "content": { "application/json": { "schema": { "$ref": "#/components/schemas/Error" } } } }
                }
            } },
            "/v1/inspect": { "post": {
                "summary": "Endpoint detail with authoritative input_schema",
                "requestBody": { "content": { "application/json": { "schema": {
                    "type": "object",
                    "required": ["endpoint"],
                    "properties": { "endpoint": { "type": "string" } }
                } } } },
                "responses": {
                    "200": { "description": "endpoint detail", "content": { "application/json": { "schema": { "$ref": "#/components/schemas/Endpoint" } } } },
                    "404": { "description": "endpoint_not_found", "content": { "application/json": { "schema": { "$ref": "#/components/schemas/Error" } } } }
                }
            } },
            "/v1/run": { "post": {
                "summary": "Validate input and run an endpoint on its backend (free)",
                "requestBody": { "content": { "application/json": { "schema": {
                    "type": "object",
                    "required": ["endpoint"],
                    "properties": {
                        "endpoint": { "type": "string" },
                        "input": { "type": "object" }
                    }
                } } } },
                "responses": {
                    "200": { "description": "{run_id, status, endpoint, cost_micros, cost_usd, elapsed_ms, output}" },
                    "400": { "description": "invalid_input with details.issues", "content": { "application/json": { "schema": { "$ref": "#/components/schemas/Error" } } } },
                    "422": { "description": "backend handler error", "content": { "application/json": { "schema": { "$ref": "#/components/schemas/Error" } } } },
                    "429": { "description": "rate_limited (per-IP or per-account) or upstream_rate_limited", "content": { "application/json": { "schema": { "$ref": "#/components/schemas/Error" } } } },
                    "502": { "description": "upstream_error", "content": { "application/json": { "schema": { "$ref": "#/components/schemas/Error" } } } },
                    "503": { "description": "upstream_unavailable", "content": { "application/json": { "schema": { "$ref": "#/components/schemas/Error" } } } },
                    "504": { "description": "upstream_timeout", "content": { "application/json": { "schema": { "$ref": "#/components/schemas/Error" } } } }
                }
            } },
            "/public/v1/stats": { "get": {
                "summary": "Aggregate registry counts",
                "responses": { "200": { "description": "{endpoint_count, provider_count, category_count, free_endpoints}" } }
            } },
            "/public/v1/endpoints": { "get": {
                "summary": "Browse the catalog",
                "parameters": [
                    { "name": "q", "in": "query", "schema": { "type": "string" } },
                    { "name": "provider", "in": "query", "schema": { "type": "string" } },
                    { "name": "category", "in": "query", "schema": { "type": "string" } },
                    { "name": "tag", "in": "query", "schema": { "type": "string" } },
                    { "name": "limit", "in": "query", "schema": { "type": "integer" } },
                    { "name": "offset", "in": "query", "schema": { "type": "integer" } }
                ],
                "responses": { "200": { "description": "{query, total, count, offset, limit, items}" } }
            } },
            "/public/v1/endpoints/{id}": { "get": {
                "summary": "One endpoint by canonical id or raw alias",
                "parameters": [{ "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }],
                "responses": {
                    "200": { "description": "endpoint detail", "content": { "application/json": { "schema": { "$ref": "#/components/schemas/Endpoint" } } } },
                    "404": { "description": "endpoint_not_found", "content": { "application/json": { "schema": { "$ref": "#/components/schemas/Error" } } } }
                }
            } },
            "/public/v1/providers": { "get": {
                "summary": "Providers with endpoint counts",
                "responses": { "200": { "description": "{count, items}" } }
            } },
            "/public/v1/categories": { "get": {
                "summary": "Categories with endpoint counts",
                "responses": { "200": { "description": "{count, items}" } }
            } },
            "/mcp": { "post": {
                "summary": "MCP Streamable HTTP (stateless JSON-RPC 2.0), four tools: discover, inspect, run_read, run_write",
                "requestBody": { "content": { "application/json": { "schema": {
                    "type": "object",
                    "required": ["jsonrpc", "method"],
                    "properties": {
                        "jsonrpc": { "const": "2.0" },
                        "id": {},
                        "method": { "type": "string" },
                        "params": { "type": "object" }
                    }
                } } } },
                "responses": {
                    "200": { "description": "JSON-RPC response" },
                    "202": { "description": "notification accepted" },
                    "400": { "description": "invalid JSON or unsupported MCP-Protocol-Version" },
                    "403": { "description": "Host header not in the allowlist" }
                }
            } },
            "/SKILL.md": { "get": {
                "summary": "Agent Skills file generated from the live registry",
                "responses": { "200": { "description": "Markdown skill", "content": { "text/markdown": {} } } }
            } },
            "/llms.txt": { "get": {
                "summary": "Short agent-facing overview generated from the live registry",
                "responses": { "200": { "description": "Markdown", "content": { "text/plain": {} } } }
            } },
            "/llms-full.txt": { "get": {
                "summary": "llms.txt plus SKILL.md plus FAQ",
                "responses": { "200": { "description": "Markdown", "content": { "text/plain": {} } } }
            } },
            "/openapi.json": { "get": {
                "summary": "This OpenAPI document",
                "responses": { "200": { "description": "OpenAPI 3.1.0" } }
            } },
            "/.well-known/agent-skills/index.json": { "get": {
                "summary": "Agent Skills index with the SKILL.md sha256",
                "responses": { "200": { "description": "{skills:[{name,description,url,sha256,type}]}" } }
            } },
            "/.well-known/api-catalog": { "get": {
                "summary": "RFC 9727 linkset for the service",
                "responses": { "200": { "description": "application/linkset+json" } }
            } }
        },
        "x-endpoint-count": endpoints,
    })
}

pub async fn skill_md(State(state): State<Arc<AppState>>) -> Response {
    let reg = state.registry.load_full();
    text_response(
        render_skill_md(&reg, &state.config),
        "text/markdown; charset=utf-8",
    )
}

pub async fn llms_txt(State(state): State<Arc<AppState>>) -> Response {
    let reg = state.registry.load_full();
    text_response(
        render_llms_txt(&reg, &state.config),
        "text/plain; charset=utf-8",
    )
}

pub async fn llms_full_txt(State(state): State<Arc<AppState>>) -> Response {
    let reg = state.registry.load_full();
    text_response(
        render_llms_full_txt(&reg, &state.config),
        "text/plain; charset=utf-8",
    )
}

pub async fn openapi(State(state): State<Arc<AppState>>) -> Response {
    let reg = state.registry.load_full();
    json_doc_response(
        &render_openapi(&reg, &state.config),
        "application/json; charset=utf-8",
    )
}

pub async fn agent_skills_index(State(state): State<Arc<AppState>>) -> Response {
    let reg = state.registry.load_full();
    json_doc_response(
        &render_agent_skills_index(&reg, &state.config),
        "application/json; charset=utf-8",
    )
}

pub async fn api_catalog(State(state): State<Arc<AppState>>) -> Response {
    json_doc_response(
        &render_api_catalog(&state.config),
        "application/linkset+json; charset=utf-8",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_line_cuts_at_word_boundary() {
        assert_eq!(one_line("  a   b  ", 20), "a b");
        let cut = one_line("alpha beta gamma delta", 12);
        assert_eq!(cut, "alpha beta…");
        assert!(cut.chars().count() <= 13);
    }

    #[test]
    fn sha256_hex_matches_known_vector() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
