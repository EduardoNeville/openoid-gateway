use std::borrow::Cow;
use std::sync::Arc;

use rmcp::ErrorData;
use rmcp::ServerHandler;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
    JsonObject, ListToolsResult, PaginatedRequestParams, ProtocolVersion, ServerCapabilities,
    ServerConfig, Tool, ToolAnnotations,
};
use rmcp::service::RequestContext;
use rmcp::transport::streamable_http_server::session::never::NeverSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use serde_json::{Value, json};

use crate::AppState;
use crate::errors::GatewayError;
use crate::instrumentation;
use crate::registry::{DiscoverQuery, Registry};
use crate::rest;

#[derive(Clone)]
pub struct GatewayMcp {
    pub state: Arc<AppState>,
}

pub fn service(state: Arc<AppState>) -> StreamableHttpService<GatewayMcp, NeverSessionManager> {
    let mut allowed_hosts = vec![
        "localhost".to_string(),
        "127.0.0.1".to_string(),
        "::1".to_string(),
    ];
    allowed_hosts.extend(state.config.mcp.public_hosts.iter().cloned());
    let config = StreamableHttpServerConfig::default()
        .with_allowed_hosts(allowed_hosts)
        .with_legacy_session_mode(false)
        .with_json_response(true)
        .with_max_request_body_bytes(state.config.limits.max_body_bytes);
    StreamableHttpService::new(
        move || {
            Ok(GatewayMcp {
                state: state.clone(),
            })
        },
        Arc::new(NeverSessionManager::default()),
        config,
    )
}

fn schema(value: Value) -> Arc<JsonObject> {
    Arc::new(
        value
            .as_object()
            .expect("tool schema is a JSON object")
            .clone(),
    )
}

fn instructions(state: &AppState) -> String {
    let reg = state.registry.load_full();
    format!(
        "Openoid is a keyless gateway to {endpoints} free data endpoints from {providers} providers. \
Always call discover first, then inspect the chosen endpoint, then execute it with run_read \
(read-only endpoints) or run_write (mutating endpoints) using input matching the returned \
input_schema. Never invent an endpoint id: discover is the only source of ids. The same flow is \
available over REST at POST /v1/discover, /v1/inspect and /v1/run; GET /SKILL.md documents it. \
Free endpoints need no key; paid or BYOK endpoints need an Openoid API key (Authorization: Bearer \
<key> or X-API-Key) minted at https://openoid.dev/v1/keys. A failed call costs nothing; read the \
error code before retrying. Provider guidance lives in the discover tool description and results.",
        endpoints = reg.endpoints.len(),
        providers = reg.providers.len(),
    )
}

fn provider_hint(reg: &Registry) -> String {
    let mut ids: Vec<&str> = reg.providers.iter().map(|p| p.id.as_str()).collect();
    ids.sort_unstable();
    let total = ids.len();
    ids.truncate(8);
    if ids.is_empty() {
        "The catalog currently exposes no providers.".to_string()
    } else {
        format!(
            "Search across {total} providers (e.g. {}); filter with `provider` when you know the source.",
            ids.join(", ")
        )
    }
}

fn annotations(read_only: bool) -> ToolAnnotations {
    ToolAnnotations::new()
        .read_only(read_only)
        .destructive(!read_only)
}

fn run_schema() -> Arc<JsonObject> {
    schema(json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["endpoint"],
        "properties": {
            "endpoint": {
                "type": "string",
                "description": "Endpoint id from discover or inspect."
            },
            "input": {
                "type": "object",
                "description": "Arguments matching the endpoint's input_schema. Defaults to {}."
            },
            "idempotency_key": {
                "type": "string",
                "description": "Optional idempotency key; repeats with the same key replay the first result."
            }
        }
    }))
}

fn tools(reg: &Registry) -> Vec<Tool> {
    let discover_description = format!(
        "Use when you need to find an Openoid data endpoint by what it does (for example a stock \
quote, weather forecast or VIN decode) before inspecting and running it. Not for fetching data \
directly (inspect then run_read/run_write) or for endpoints outside the Openoid catalog. {}",
        provider_hint(reg)
    );
    vec![
        Tool::new(
            "discover",
            discover_description,
            schema(json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["query"],
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "What you need, e.g. 'stock quote for AAPL' or 'weather forecast'."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 50,
                        "default": 10
                    },
                    "provider": {
                        "type": "string",
                        "description": "Optional provider id filter, e.g. 'nasdaq'."
                    }
                }
            })),
        )
        .with_title("Search Openoid Catalog")
        .with_annotations(annotations(true)),
        Tool::new(
            "inspect",
            "Use when you need the authoritative input_schema, description, tags, read_only \
classification and provider info for one endpoint before running it. Not for searching the \
catalog (use discover) or executing an endpoint (use run_read/run_write).",
            schema(json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["endpoint"],
                "properties": {
                    "endpoint": {
                        "type": "string",
                        "description": "Canonical endpoint id from discover, e.g. 'nasdaq--get_stock_quote'."
                    }
                }
            })),
        )
        .with_title("Inspect Openoid Endpoint")
        .with_annotations(annotations(true)),
        Tool::new(
            "run_read",
            "Use when you need to read data from a read-only Openoid endpoint (hosted/native \
endpoints or GET/HEAD/OPTIONS connector rows) with input matching the input_schema returned by \
inspect. Free endpoints are keyless; returns {run_id, status, endpoint, elapsed_ms, output} or an \
error object. Not for endpoints that modify state (use run_write) or for searching the catalog \
(use discover).",
            run_schema(),
        )
        .with_title("Run Read-Only Endpoint")
        .with_annotations(annotations(true)),
        Tool::new(
            "run_write",
            "Use when you need to call a mutating Openoid endpoint (connector POST/PUT/PATCH/DELETE) \
with input matching the input_schema returned by inspect. Paid or BYOK endpoints need an Openoid \
API key; returns {run_id, status, endpoint, elapsed_ms, output} or an error object. Not for \
read-only endpoints (use run_read) or for searching the catalog (use discover).",
            run_schema(),
        )
        .with_title("Run Mutating Endpoint")
        .with_annotations(annotations(false)),
    ]
}

fn pretty(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
}

fn success_result(value: Value) -> CallToolResult {
    let text = pretty(&value);
    let mut result = CallToolResult::structured(value);
    result.content = vec![ContentBlock::text(text)];
    result
}

fn error_result(err: GatewayError) -> CallToolResult {
    let body = err.body();
    CallToolResult::error(vec![ContentBlock::text(pretty(&body))])
}

fn required_str<'a>(args: &'a JsonObject, key: &str) -> Result<&'a str, ErrorData> {
    args.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| ErrorData::invalid_params(format!("{key} must be a string"), None))
}

fn read_only_mismatch(endpoint: &str, read_only: bool) -> CallToolResult {
    let err = if read_only {
        GatewayError::invalid_input(
            format!("endpoint {endpoint} modifies state; use run_write"),
            Some(json!({ "endpoint": endpoint, "read_only": false, "tool": "run_write" })),
        )
    } else {
        GatewayError::invalid_input(
            format!("endpoint {endpoint} is read-only; use run_read"),
            Some(json!({ "endpoint": endpoint, "read_only": true, "tool": "run_read" })),
        )
    };
    error_result(err)
}

impl ServerHandler for GatewayMcp {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_protocol_version(ProtocolVersion::V_2025_06_18)
            .with_server_info(Implementation::new(
                "openoid-gateway",
                env!("CARGO_PKG_VERSION"),
            ))
            .with_instructions(instructions(&self.state))
    }

    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        Cow::Owned(vec![
            ProtocolVersion::V_2025_03_26,
            ProtocolVersion::V_2025_06_18,
        ])
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<rmcp::RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let reg = self.state.registry.load_full();
        Ok(ListToolsResult::with_all_items(tools(&reg)))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<rmcp::RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let headers = context
            .extensions
            .get::<axum::http::request::Parts>()
            .map(|parts| &parts.headers);
        let args = request.arguments.unwrap_or_default();
        match request.name.as_ref() {
            "discover" => {
                let query = required_str(&args, "query")?.to_string();
                let provider = args
                    .get("provider")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let limit = match args.get("limit") {
                    None | Some(Value::Null) => 10,
                    Some(v) => v.as_i64().ok_or_else(|| {
                        ErrorData::invalid_params("limit must be an integer", None)
                    })?,
                };
                let reg = self.state.registry.load_full();
                let page = rest::discover_page(
                    &reg,
                    &DiscoverQuery {
                        query: Some(query),
                        provider,
                        limit: Some(limit.clamp(1, 50)),
                        ..Default::default()
                    },
                    "mcp",
                );
                Ok(success_result(page).into())
            }
            "inspect" => {
                let endpoint = required_str(&args, "endpoint")?;
                let reg = self.state.registry.load_full();
                let result = match reg.resolve(endpoint) {
                    Some(ep) => {
                        instrumentation::log_inspect("mcp", endpoint, true);
                        success_result(rest::inspect_body(&reg, ep))
                    }
                    None => {
                        instrumentation::log_inspect("mcp", endpoint, false);
                        error_result(GatewayError::endpoint_not_found(endpoint))
                    }
                };
                Ok(result.into())
            }
            "run_read" | "run_write" => {
                let want_read_only = request.name.as_ref() == "run_read";
                let endpoint = required_str(&args, "endpoint")?;
                let reg = self.state.registry.load_full();
                let Some(ep) = reg.resolve(endpoint) else {
                    instrumentation::log_run(
                        "mcp",
                        endpoint,
                        "",
                        true,
                        "error",
                        "endpoint_not_found",
                    );
                    self.state.metrics.record_tool_call(
                        "__unknown__",
                        crate::metrics::OTHER_LABEL,
                        "endpoint_not_found",
                    );
                    return Ok(error_result(GatewayError::endpoint_not_found(endpoint)).into());
                };
                if ep.is_read_only() != want_read_only {
                    return Ok(read_only_mismatch(&ep.id, want_read_only).into());
                }
                let input = args.get("input").cloned().unwrap_or_else(|| json!({}));
                let idem_key = args
                    .get("idempotency_key")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let result = match rest::execute_run(
                    &self.state,
                    ep,
                    input,
                    headers,
                    idem_key.as_deref(),
                    "mcp",
                )
                .await
                {
                    Ok(envelope) => success_result(envelope),
                    Err(err) => error_result(err),
                };
                Ok(result.into())
            }
            other => Err(ErrorData::invalid_params(
                format!("Unknown tool: {other}"),
                None,
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::registry::Registry;

    const REGISTRY_JSON: &str = include_str!("../tests/fixtures/registry.json");

    fn state() -> Arc<AppState> {
        let value: Value = serde_json::from_str(REGISTRY_JSON).unwrap();
        let mut servers = serde_json::Map::new();
        for ep in value["endpoints"].as_array().unwrap() {
            let backend = ep["backend"].as_str().unwrap();
            servers.insert(backend.to_string(), json!(format!("http://{backend}:8080")));
        }
        let registry =
            Registry::from_json(REGISTRY_JSON, &Value::Object(servers).to_string()).unwrap();
        AppState::new(Config::default(), registry).unwrap()
    }

    #[test]
    fn exposes_four_annotated_tools_without_run_history() {
        let state = state();
        let reg = state.registry.load_full();
        let listed = tools(&reg);
        let names: Vec<String> = listed.iter().map(|tool| tool.name.to_string()).collect();
        assert_eq!(names, vec!["discover", "inspect", "run_read", "run_write"]);
        for tool in &listed {
            assert!(
                tool.title.as_deref().is_some_and(|title| !title.is_empty()),
                "{} needs a title",
                tool.name
            );
            let description = tool.description.as_deref().unwrap();
            assert!(description.contains("Use when"), "{}", tool.name);
            assert!(description.contains("Not for"), "{}", tool.name);
            let annotations = tool.annotations.as_ref().expect("annotations are set");
            assert_eq!(
                annotations.read_only_hint,
                Some(tool.name.as_ref() != "run_write"),
                "readOnlyHint for {}",
                tool.name
            );
            assert_eq!(
                annotations.destructive_hint,
                Some(tool.name.as_ref() == "run_write"),
                "destructiveHint for {}",
                tool.name
            );
        }
        let discover = listed[0].description.as_deref().unwrap();
        assert!(discover.contains(&format!("{} providers", reg.providers.len())));
        let mut ids: Vec<&str> = reg.providers.iter().map(|p| p.id.as_str()).collect();
        ids.sort_unstable();
        assert!(discover.contains(ids[0]));
    }

    #[test]
    fn server_info_and_instructions_fit_the_cap() {
        let state = state();
        let server = GatewayMcp { state };
        let info = server.get_info();
        assert_eq!(info.server_info.name, "openoid-gateway");
        assert_eq!(info.protocol_version, ProtocolVersion::V_2025_06_18);
        assert!(info.capabilities.tools.is_some());
        assert!(info.capabilities.resources.is_none());
        assert!(info.capabilities.prompts.is_none());
        let instructions = info.instructions.expect("instructions are set");
        assert!(instructions.len() <= 4096, "{} chars", instructions.len());
        assert!(instructions.contains("Never invent an endpoint id"));
        assert!(instructions.contains("run_read"));
        assert!(instructions.contains("run_write"));
        assert!(!instructions.contains("Providers:"));
        assert!(!instructions.contains("nasdaq"));
        assert!(!instructions.contains("weather-underground"));
    }
}
