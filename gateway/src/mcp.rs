use std::borrow::Cow;
use std::sync::Arc;

use rmcp::ErrorData;
use rmcp::ServerHandler;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
    JsonObject, ListToolsResult, PaginatedRequestParams, ProtocolVersion, ServerCapabilities,
    ServerConfig, Tool,
};
use rmcp::service::RequestContext;
use rmcp::transport::streamable_http_server::session::never::NeverSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use serde_json::{Value, json};

use crate::AppState;
use crate::errors::GatewayError;
use crate::instrumentation;
use crate::registry::DiscoverQuery;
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
Always call discover first, then inspect the chosen endpoint, then run it with input matching the \
returned input_schema. Never invent an endpoint id: discover is the only source of ids. The same flow \
is available over REST at POST /v1/discover, /v1/inspect and /v1/run; GET /SKILL.md documents it. \
Providers: nasdaq (stock/ETF/fund/crypto quotes, financials, earnings, options, screeners), \
yahoo-finance (quotes, OHLCV history, company profile), finviz (insider trading, screener, news, movers), \
secform4 (insider filings, 13D/13G, institutional holders), artificial-analysis (LLM/hardware \
benchmarks, model prices, leaderboards), weather-underground (forecasts, current conditions, history), \
iqair (city and world air quality), aaa-gas-prices (US gas and EV charging prices), the-companies-api \
(company search, domain enrichment, email patterns), ycombinator (YC companies, founders, jobs), \
web3.career (Web3 jobs and companies), idealist (nonprofit jobs, internships, volunteering), carfax \
(vehicle listings, value, history), edmunds (makes, vehicle details, inventory). Every tool is free \
and keyless; a failed call costs nothing, read the error code before retrying.",
        endpoints = reg.endpoints.len(),
        providers = reg.providers.len(),
    )
}

fn tools() -> Vec<Tool> {
    vec![
        Tool::new(
            "discover",
            "Search the Openoid catalog for endpoints by need. Returns ranked endpoint cards \
(without input schemas); call inspect on the chosen id before running it.",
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
        ),
        Tool::new(
            "inspect",
            "Fetch one endpoint's authoritative input_schema, description, tags and provider info. \
Always inspect before run.",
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
        ),
        Tool::new(
            "run",
            "Run one endpoint with input matching the input_schema returned by inspect. Free and \
keyless; returns {run_id, status, endpoint, elapsed_ms, output} or an error object.",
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
            })),
        ),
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
        Ok(ListToolsResult::with_all_items(tools()))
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
            "run" => {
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
                    return Ok(error_result(GatewayError::endpoint_not_found(endpoint)).into());
                };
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
    fn exposes_three_tools_without_run_history() {
        let names: Vec<String> = tools()
            .into_iter()
            .map(|tool| tool.name.into_owned())
            .collect();
        assert_eq!(names, vec!["discover", "inspect", "run"]);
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
    }
}
