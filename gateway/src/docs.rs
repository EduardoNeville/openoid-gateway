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
use crate::registry::{Endpoint, Registry};

const DEFAULT_PREVIEW_CHARS: usize = 82;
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

fn provider_count(reg: &Registry, id: &str) -> usize {
    reg.endpoints.iter().filter(|e| e.provider == id).count()
}

fn provider_table(reg: &Registry) -> String {
    let mut rows = String::from("| provider | tools | answers |\n|---|---|---|\n");
    for provider in &reg.providers {
        rows.push_str(&format!(
            "| `{}` | {} | {} |\n",
            provider.id,
            provider_count(reg, &provider.id),
            one_line(&provider.description, DEFAULT_PREVIEW_CHARS)
        ));
    }
    rows
}

pub fn render_skill_md(reg: &Registry, config: &Config) -> String {
    let origin = &config.server.public_origin;
    let endpoints = reg.endpoints.len();
    let providers = reg.providers.len();
    format!(
        "---\n\
name: openoid\n\
description: {description}\n\
license: MIT\n\
compatibility: Needs HTTPS access to {origin}. REST works from any shell with curl; MCP is Streamable \
HTTP at {origin}/mcp. No credentials needed for the {providers} providers.\n\
---\n\n\
# Openoid\n\n\
Call these instead of writing a scraper or signing up for a vendor. {providers} free,\n\
keyless providers, {endpoints} tools, one origin. Every id is `<provider>--<operation>`.\n\n\
## Flow (always in this order)\n\n\
1. **discover** by what you need - never guess an endpoint id.\n\
2. **inspect** the chosen endpoint - the returned `input_schema` is authoritative.\n\
3. **run** it. A failed call costs nothing; read the error before retrying.\n\n\
## If the MCP server is attached\n\n\
Tools: `discover`, `inspect`, `run`.\n\n\
```\n\
discover {{ \"query\": \"stock quote for AAPL\" }}\n\
inspect  {{ \"endpoint\": \"nasdaq--get_stock_quote\" }}\n\
run      {{ \"endpoint\": \"nasdaq--get_stock_quote\", \"input\": {{ \"symbol\": \"AAPL\" }} }}\n\
```\n\n\
## If you only have a shell\n\n\
```bash\n\
curl -s -X POST {origin}/v1/discover -H 'content-type: application/json' -d '{{\"query\":\"stock quote\"}}'\n\
curl -s -X POST {origin}/v1/inspect -H 'content-type: application/json' -d '{{\"endpoint\":\"nasdaq--get_stock_quote\"}}'\n\
curl -s -X POST {origin}/v1/run -H 'content-type: application/json' -d '{{\"endpoint\":\"nasdaq--get_stock_quote\",\"input\":{{\"symbol\":\"AAPL\"}}}}'\n\
```\n\n\
`run` answers `{{run_id, status, endpoint, output, …}}` or `{{error:{{code,message}}}}`.\n\
`invalid_input` comes with `details.issues`. Filter discovery with `provider` when you\n\
already know the source.\n\n\
## Providers\n\n\
{table}",
        table = provider_table(reg),
        description = SKILL_DESCRIPTION,
    )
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
    let mut provider_lines = String::new();
    for provider in &reg.providers {
        provider_lines.push_str(&format!(
            "  - `{}` ({} tools): {}\n",
            provider.id,
            provider_count(reg, &provider.id),
            one_line(&provider.description, DEFAULT_PREVIEW_CHARS)
        ));
    }
    format!(
        "# Openoid\n\n\
> {endpoints} free, keyless data endpoints from {providers} providers, hosted behind one origin \
for agents: discover, inspect and run over REST or MCP.\n\n\
## What this is\n\
Openoid is a hosted gateway in front of {providers} free data providers. Every endpoint is keyless \
and free to call: no account, no key, no markup. The same catalog answers over REST \
(`POST /v1/discover`, `/v1/inspect`, `/v1/run`) and over MCP Streamable HTTP at `{origin}/mcp` \
with three tools: `discover`, `inspect`, `run`. Code is MIT licensed.\n\n\
## When to use it\n\
Reach for Openoid instead of writing your own scraper or signing up for each provider separately: \
stock and crypto quotes, financials, insider filings, weather, air quality, jobs, company data, \
vehicle listings, Web3 jobs, the YC directory and LLM benchmarks. The catalog is browsable without \
a key (`GET {origin}/public/v1/endpoints`) and a failed call costs nothing.\n\n\
## Use it now\n\n\
Discover by need:\n\n\
```bash\n\
curl -s -X POST {origin}/v1/discover -H 'content-type: application/json' \\\n\
  -d '{{\"query\":\"stock quote\",\"provider\":\"nasdaq\",\"limit\":5}}'\n\
```\n\n\
Inspect the chosen endpoint (the returned `input_schema` is authoritative):\n\n\
```bash\n\
curl -s -X POST {origin}/v1/inspect -H 'content-type: application/json' \\\n\
  -d '{{\"endpoint\":\"nasdaq--get_stock_quote\"}}'\n\
```\n\n\
Run it:\n\n\
```bash\n\
curl -s -X POST {origin}/v1/run -H 'content-type: application/json' \\\n\
  -d '{{\"endpoint\":\"nasdaq--get_stock_quote\",\"input\":{{\"symbol\":\"AAPL\"}}}}'\n\
```\n\n\
MCP is Streamable HTTP (stateless) at `{origin}/mcp`, with tools `discover`, `inspect`, `run`:\n\n\
```json\n\
{{ \"mcpServers\": {{ \"openoid\": {{ \"type\": \"http\", \"url\": \"{origin}/mcp\" }} }} }}\n\
```\n\n\
Install the agent skill:\n\n\
```bash\n\
mkdir -p ~/.claude/skills/openoid && curl -fsS {origin}/SKILL.md -o ~/.claude/skills/openoid/SKILL.md\n\
```\n\n\
## Catalog\n\
- {endpoints} endpoints, {providers} providers, {categories} categories, {free} free to run.\n\
- Browse: {origin}/public/v1/endpoints   Search: `?q=<term>`   One entry: `/public/v1/endpoints/<id>`\n\
- Counts: {origin}/public/v1/stats\n\
- Providers:\n{provider_lines}\n\
## Links\n\
- OpenAPI: {origin}/openapi.json\n\
- Skill for agents: {origin}/SKILL.md\n\
- llms.txt: {origin}/llms.txt\n\
- Everything in one file: {origin}/llms-full.txt\n\n\
## Limits\n\
- Runs are synchronous and bounded by the gateway timeout ({timeout_s} s default): no streaming, no async jobs.\n\
- Rate limits: {rate} req/min per IP with a burst of {burst}.\n\
- Requests and inputs are stateless: the gateway keeps no run log and no session state.\n\
- Every endpoint id is `<provider>--<operation>`; raw repo ids are accepted as aliases.\n",
        timeout_s = config.upstream.request_timeout.as_secs(),
        rate = config.limits.rate_limit_per_min,
        burst = config.limits.rate_limit_burst,
    )
}

fn faq(reg: &Registry, config: &Config) -> String {
    let origin = &config.server.public_origin;
    let endpoints = reg.endpoints.len();
    format!(
        "## FAQ\n\n\
**Do I need an API key?** No. All {endpoints} endpoints are keyless and free. Any `Authorization` or \
`X-API-Key` header is ignored.\n\n\
**Which endpoint id do I use?** Canonical ids are `<provider>--<operation>`. `discover` returns them \
and `inspect`/`run` also accept the original repo id as an alias.\n\n\
**Why is there no runs tool?** The gateway is stateless: `run` returns a `run_id` but keeps no \
per-caller run history. Every run envelope carries `elapsed_ms` and the backend payload under \
`output`.\n\n\
**What does a failure look like?** `invalid_input` (400) means the input does not match the schema \
from `inspect`; backend handler errors come back as 422 with the backend code, 429 when rate limited, \
503 when the backend is unavailable, 504 on timeout and 502 for a bad backend response. A failed call \
costs nothing.\n\n\
**How do I attach the MCP server?** `claude mcp add --transport http openoid {origin}/mcp`. The \
transport is stateless Streamable HTTP: `POST /mcp` only, no session header needed.\n\n\
**How do I install the skill?** `mkdir -p ~/.claude/skills/openoid && curl -fsS {origin}/SKILL.md \
-o ~/.claude/skills/openoid/SKILL.md`.\n"
    )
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
            "required": { "type": "array", "items": { "type": "string" } },
            "input_schema": { "type": "object" }
        }
    })
}

fn x_endpoint(ep: &Endpoint) -> Value {
    json!({
        "id": ep.id,
        "provider": ep.provider,
        "name": ep.name,
        "description": ep.description,
        "category": ep.category,
        "tags": ep.tags,
        "price_micros": ep.price_micros,
        "input_schema": ep.input_schema,
    })
}

pub fn render_openapi(reg: &Registry, config: &Config) -> Value {
    let origin = &config.server.public_origin;
    let endpoints: Vec<Value> = reg.endpoints.iter().map(x_endpoint).collect();
    json!({
        "openapi": "3.1.0",
        "info": {
            "title": "Openoid Gateway API",
            "version": env!("CARGO_PKG_VERSION"),
            "description": "One keyless REST and MCP front door for the 14 free Openoid providers: discover, inspect and run hosted data endpoints. No credentials required; MIT licensed.",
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
                    "429": { "description": "rate_limited or upstream_rate_limited", "content": { "application/json": { "schema": { "$ref": "#/components/schemas/Error" } } } },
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
                "summary": "MCP Streamable HTTP (stateless JSON-RPC 2.0), three tools: discover, inspect, run",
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
        "x-endpoints": endpoints,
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
