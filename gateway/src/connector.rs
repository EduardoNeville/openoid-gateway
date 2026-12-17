//! HTTP-connector executor: ports Openoid's `src/executor.mjs` + `runHttp`.
//!
//! One upstream request built from a frozen catalog spec, the resolved provider
//! auth/base_url and validated input. Errors carry the executor code
//! (`provider_not_configured`, `invalid_spec`, `timeout`, `upstream_error`,
//! `blocked_target`, `dns_failure`) and are surfaced as 422 by the gateway.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use anyhow::Context;
use regex::Regex;
use reqwest::header::{
    ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue, LOCATION, USER_AGENT,
};
use reqwest::{Client, Method, Url};
use serde_json::{Map, Value, json};
use tokio::sync::Semaphore;

use crate::breaker::{Breaker, BreakerStatus};
use crate::config::ConnectorConfig;
use crate::errors::GatewayError;

pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_BYTES: usize = 1_000_000;
const MAX_STORE: usize = 64_000;
const MAX_REDIRECTS: usize = 5;
const USER_AGENT_VALUE: &str = "OpenoidBot/0.1 (+https://openoid.dev)";

static UNRESOLVED_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\{[^}]+\}").expect("valid placeholder regex"));

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectorError {
    pub code: String,
    pub message: String,
    pub details: Option<Value>,
}

impl ConnectorError {
    fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            details: None,
        }
    }

    fn with_details(code: impl Into<String>, message: impl Into<String>, details: Value) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            details: Some(details),
        }
    }

    fn not_configured(reason: &str, message: impl Into<String>, details: Value) -> Self {
        let mut details = details;
        if let Some(obj) = details.as_object_mut() {
            obj.insert("reason".into(), json!(reason));
        }
        Self::with_details("provider_not_configured", message, details)
    }

    fn invalid_spec(message: impl Into<String>, details: Value) -> Self {
        Self::with_details("invalid_spec", message, details)
    }
}

impl From<ConnectorError> for GatewayError {
    fn from(err: ConnectorError) -> Self {
        GatewayError::unprocessable(err.code, err.message, err.details)
    }
}

/// Inputs for one connector execution. `base_url` and `provider_auth` are the
/// provider-level values resolved by the registry; `spec.base_url` overrides
/// `base_url`, matching the Node executor.
#[derive(Debug, Clone, Copy)]
pub struct ConnectorCall<'a> {
    pub provider_id: &'a str,
    pub spec: &'a Value,
    pub provider_auth: Option<&'a Value>,
    pub base_url: Option<&'a str>,
    pub input: &'a Value,
    pub credential: Option<&'a str>,
}

pub struct Connector {
    client: Client,
    timeout: Duration,
    allow_private_for_tests: bool,
    limits: ConnectorConfig,
    providers: Mutex<HashMap<String, Arc<ProviderState>>>,
}

struct ProviderState {
    semaphore: Semaphore,
    breaker: Breaker,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Success,
    Failure,
    Neutral,
}

struct SendFailure {
    error: ConnectorError,
    outcome: Outcome,
}

impl From<ConnectorError> for SendFailure {
    fn from(error: ConnectorError) -> Self {
        Self {
            error,
            outcome: Outcome::Failure,
        }
    }
}

impl Connector {
    /// Production constructor: private and loopback targets are blocked.
    pub fn new(timeout: Duration, limits: ConnectorConfig) -> anyhow::Result<Self> {
        Self::with_options(timeout, limits, false)
    }

    /// Test-only constructor: fake upstreams live on 127.0.0.1. Never set this
    /// from configuration.
    pub fn with_allow_private_for_tests(
        timeout: Duration,
        limits: ConnectorConfig,
    ) -> anyhow::Result<Self> {
        Self::with_options(timeout, limits, true)
    }

    fn with_options(
        timeout: Duration,
        limits: ConnectorConfig,
        allow_private_for_tests: bool,
    ) -> anyhow::Result<Self> {
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .context("building connector HTTP client")?;
        Ok(Self {
            client,
            timeout,
            allow_private_for_tests,
            limits,
            providers: Mutex::new(HashMap::new()),
        })
    }

    /// Lazily creates per-provider state so snapshot providers unknown at
    /// startup get their own semaphore and breaker.
    fn provider_state(&self, provider_id: &str) -> Arc<ProviderState> {
        let mut providers = self.providers.lock().unwrap();
        providers
            .entry(provider_id.to_string())
            .or_insert_with(|| {
                Arc::new(ProviderState {
                    semaphore: Semaphore::new(self.limits.max_inflight_per_provider.max(1)),
                    breaker: Breaker::new(self.limits.failures_to_open, self.limits.open_for),
                })
            })
            .clone()
    }

    /// Current circuit breaker state for every provider that has handled a run.
    pub fn provider_breakers(&self) -> Vec<(String, BreakerStatus)> {
        self.providers
            .lock()
            .unwrap()
            .iter()
            .map(|(id, state)| (id.clone(), state.breaker.status()))
            .collect()
    }

    pub async fn execute(&self, call: &ConnectorCall<'_>) -> Result<Value, GatewayError> {
        // Config and spec validation never touch the upstream: they neither
        // consume a provider slot nor count toward the breaker.
        let plan = build_plan(call).map_err(GatewayError::from)?;
        let state = self.provider_state(call.provider_id);
        // No queue: a saturated provider makes the caller fall over to 503.
        let _permit = state.semaphore.try_acquire().map_err(|_| {
            GatewayError::upstream_unavailable(format!(
                "provider {} has too many in-flight requests",
                call.provider_id
            ))
        })?;
        let was_open = state.breaker.status() == BreakerStatus::Open;
        if !state.breaker.allow() {
            return Err(GatewayError::upstream_unavailable(format!(
                "provider {} circuit is open",
                call.provider_id
            )));
        }
        let result = self.send(plan).await;
        match &result {
            Ok(_) => state.breaker.record_success(),
            Err(failure) => match failure.outcome {
                Outcome::Success => state.breaker.record_success(),
                Outcome::Failure => state.breaker.record_failure(),
                Outcome::Neutral => {
                    // A half-open probe must always resolve; reopen conservatively
                    // if a neutral error consumed it.
                    if was_open {
                        state.breaker.record_failure();
                    }
                }
            },
        }
        result.map_err(|failure| GatewayError::from(failure.error))
    }

    async fn send(&self, mut plan: RequestPlan) -> Result<Value, SendFailure> {
        let mut current = plan.url.clone();
        let mut hop = 0usize;
        let (response, status) = loop {
            self.assert_public_url(&current)
                .await
                .map_err(|error| SendFailure {
                    error,
                    outcome: Outcome::Neutral,
                })?;

            let mut request = self
                .client
                .request(plan.method.clone(), current.clone())
                .headers(plan.headers.clone())
                .timeout(self.timeout);
            if let Some(payload) = &plan.payload {
                request = request.body(payload.clone());
            }
            let response = match request.send().await {
                Ok(response) => response,
                Err(err) => {
                    if err.is_timeout() {
                        return Err(timeout_error(
                            &format!(
                                "upstream did not answer within {}ms",
                                self.timeout.as_millis()
                            ),
                            &redact(current.as_str(), plan.secret.as_deref()),
                        )
                        .into());
                    }
                    return Err(ConnectorError::with_details(
                        "upstream_error",
                        "upstream request failed",
                        json!({
                            "status": 0,
                            "body": redact(&format!("{err}"), plan.secret.as_deref()),
                        }),
                    )
                    .into());
                }
            };
            let status = response.status();
            let location = if (300..400).contains(&status.as_u16()) {
                response
                    .headers()
                    .get(LOCATION)
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_string)
            } else {
                None
            };
            let Some(location) = location else {
                break (response, status);
            };
            drop(response);

            if hop >= MAX_REDIRECTS {
                return Err(ConnectorError::with_details(
                    "upstream_error",
                    "too many upstream redirects",
                    json!({ "status": status.as_u16(), "body": "" }),
                )
                .into());
            }
            let next = current.join(&location).map_err(|_| {
                ConnectorError::with_details(
                    "upstream_error",
                    "invalid upstream redirect",
                    json!({
                        "status": status.as_u16(),
                        "body": head(&format!("location: {location}"), 500),
                    }),
                )
            })?;
            check_redirect(&current, &next, &location, status.as_u16())?;
            if plan.method != Method::GET && matches!(status.as_u16(), 301..=303) {
                plan.method = Method::GET;
                plan.payload = None;
                plan.headers.remove(CONTENT_TYPE);
            }
            current = next;
            hop += 1;
        };

        let (text, truncated) = read_capped(response).await.map_err(|err| {
            let url = redact(current.as_str(), plan.secret.as_deref());
            if err.is_timeout() {
                timeout_error(
                    &format!("upstream body exceeded {}ms", self.timeout.as_millis()),
                    &url,
                )
            } else {
                ConnectorError::with_details(
                    "upstream_error",
                    "reading the upstream body failed",
                    json!({
                        "status": status.as_u16(),
                        "body": redact(&format!("{err}"), plan.secret.as_deref()),
                    }),
                )
            }
        })?;

        if !status.is_success() {
            // A 4xx proves the provider is reachable, mirroring upstream.rs's
            // non-5xx handling; 5xx and other unexpected statuses count.
            let outcome = if status.is_client_error() {
                Outcome::Success
            } else {
                Outcome::Failure
            };
            return Err(SendFailure {
                error: ConnectorError::with_details(
                    "upstream_error",
                    format!("upstream responded {}", status.as_u16()),
                    json!({
                        "status": status.as_u16(),
                        "body": head(&text, 500),
                    }),
                ),
                outcome,
            });
        }

        let mut body = Value::String(text.clone());
        if !truncated {
            let trimmed = text.trim_start();
            if (trimmed.starts_with('{') || trimmed.starts_with('['))
                && let Ok(parsed) = serde_json::from_str::<Value>(&text)
            {
                body = parsed;
            }
        }

        let mut output = json!({
            "status": status.as_u16(),
            "url": redact(current.as_str(), plan.secret.as_deref()),
            "body": body,
        });

        // runHttp bounds what gets stored: trim strings over 64k and say so.
        if let Some(Value::String(text_body)) = output.get("body").cloned() {
            let length = text_body.chars().count();
            if length > MAX_STORE {
                output["body"] = Value::String(text_body.chars().take(MAX_STORE).collect());
                output["truncated"] = Value::Bool(true);
                output["bytes"] = json!(length);
            }
        }
        Ok(output)
    }

    /// Mirrors Node's `assertPublicUrl`: absolute http(s), no URL credentials,
    /// every resolved address must be public.
    async fn assert_public_url(&self, url: &Url) -> Result<(), ConnectorError> {
        if !matches!(url.scheme(), "http" | "https") {
            return Err(ConnectorError::invalid_spec(
                "only http and https are allowed",
                json!({ "url": redact(url.as_str(), None) }),
            ));
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err(ConnectorError::invalid_spec(
                "credentials in the URL are not allowed",
                json!({}),
            ));
        }
        let raw_host = url.host_str().ok_or_else(|| {
            ConnectorError::invalid_spec("url must be an absolute http(s) URL", json!({}))
        })?;
        let host = raw_host.trim_start_matches('[').trim_end_matches(']');

        let addrs: Vec<IpAddr> = match host.parse::<IpAddr>() {
            Ok(ip) => vec![ip],
            Err(_) => {
                let port = url.port_or_known_default().unwrap_or(80);
                let resolved = tokio::net::lookup_host((host, port)).await;
                let resolved = match resolved {
                    Ok(addrs) => addrs.map(|addr| addr.ip()).collect::<Vec<_>>(),
                    Err(_) => Vec::new(),
                };
                if resolved.is_empty() {
                    return Err(ConnectorError::new(
                        "dns_failure",
                        format!("cannot resolve {host}"),
                    ));
                }
                resolved
            }
        };
        if addrs.is_empty() {
            return Err(ConnectorError::new(
                "dns_failure",
                format!("cannot resolve {host}"),
            ));
        }
        for addr in addrs {
            // shortcut: DNS-rebinding TOCTOU remains (resolve here, reqwest resolves
            // again by name). The host comes from trusted provider config, not user
            // input; upgrade to an IP-pinned dispatcher before exposing this off-tailnet.
            if !self.allow_private_for_tests && is_private_ip(addr) {
                return Err(ConnectorError::new(
                    "blocked_target",
                    format!("refusing to fetch private address {addr}"),
                ));
            }
        }
        Ok(())
    }
}

#[derive(Debug)]
struct RequestPlan {
    method: Method,
    url: Url,
    headers: HeaderMap,
    payload: Option<String>,
    secret: Option<String>,
}

fn build_plan(call: &ConnectorCall<'_>) -> Result<RequestPlan, ConnectorError> {
    let provider = if call.provider_id.is_empty() {
        "provider"
    } else {
        call.provider_id
    };
    let spec = call.spec;
    let fields = call.input.as_object();

    // ------------------------------------------------------------ configuration
    let spec_base = spec
        .get("base_url")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let base_url = spec_base.or_else(|| call.base_url.filter(|s| !s.is_empty()));
    let Some(base_url) = base_url else {
        return Err(ConnectorError::not_configured(
            "no_base_url",
            format!("{provider} has no upstream base_url"),
            json!({}),
        ));
    };

    let Some(auth) = call.provider_auth.filter(|auth| !auth.is_null()) else {
        return Err(ConnectorError::not_configured(
            "no_auth",
            format!("{provider} has no auth scheme"),
            json!({}),
        ));
    };
    let style = auth.get("in").and_then(Value::as_str).unwrap_or("");
    if !matches!(style, "header" | "query" | "bearer" | "none") {
        return Err(ConnectorError::not_configured(
            "unsupported_auth_style",
            format!("unsupported auth style {style}"),
            json!({}),
        ));
    }
    let auth_name = if matches!(style, "header" | "query") {
        Some(
            auth.get("name")
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())
                .ok_or_else(|| {
                    ConnectorError::not_configured(
                        "no_auth_param_name",
                        format!("{provider} auth has no {style} name"),
                        json!({}),
                    )
                })?,
        )
    } else {
        None
    };
    let secret = if style == "none" {
        None
    } else {
        let env = auth
            .get("env")
            .and_then(Value::as_str)
            .filter(|env| !env.is_empty())
            .ok_or_else(|| {
                ConnectorError::not_configured(
                    "no_auth_env",
                    format!("{provider} auth has no env var configured"),
                    json!({}),
                )
            })?;
        let candidate = match call.credential {
            Some(credential) => Some(credential.to_string()),
            None => std::env::var(env).ok(),
        };
        let secret = candidate.filter(|value| !value.is_empty()).ok_or_else(|| {
            ConnectorError::not_configured(
                "missing_credential",
                format!("missing credential {env}"),
                json!({ "env": env }),
            )
        })?;
        Some(secret)
    };

    // ------------------------------------------------------------ spec
    let method_name = spec
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_uppercase();
    let method = match method_name.as_str() {
        "GET" => Method::GET,
        "POST" => Method::POST,
        "PUT" => Method::PUT,
        "PATCH" => Method::PATCH,
        "DELETE" => Method::DELETE,
        "HEAD" => Method::HEAD,
        _ => {
            return Err(ConnectorError::invalid_spec(
                "unsupported spec.method",
                json!({ "method": spec.get("method").cloned().unwrap_or(Value::Null) }),
            ));
        }
    };

    let raw_path = spec
        .get("path")
        .and_then(Value::as_str)
        .filter(|path| !path.is_empty())
        .ok_or_else(|| {
            ConnectorError::invalid_spec(
                "spec.path must be a non-empty string",
                json!({ "path": spec.get("path").cloned().unwrap_or(Value::Null) }),
            )
        })?;
    let query_names = field_names(spec, "query")?;
    let body_names = field_names(spec, "body")?;
    let path_names = field_names(spec, "pathParams")?;
    let query_map = match spec.get("queryMap") {
        None | Some(Value::Null) => None,
        Some(Value::Object(map)) => Some(map),
        Some(_) => {
            return Err(ConnectorError::invalid_spec(
                "spec.queryMap must be an object",
                json!({ "field": "queryMap" }),
            ));
        }
    };

    // ------------------------------------------------------------ URL
    let mut suffix = if raw_path.starts_with('/') {
        raw_path.to_string()
    } else {
        format!("/{raw_path}")
    };
    for name in &path_names {
        let value = fields.and_then(|fields| fields.get(name));
        let missing = match value {
            None | Some(Value::Null) => true,
            Some(Value::String(text)) => text.is_empty(),
            _ => false,
        };
        if missing {
            return Err(ConnectorError::invalid_spec(
                format!("missing path parameter {name}"),
                json!({ "param": name }),
            ));
        }
        let encoded = encode_uri_component(&js_string(value.expect("checked above")));
        suffix = suffix
            .replace(&format!("{{{name}}}"), &encoded)
            .replace(&format!(":{name}"), &encoded);
    }
    if UNRESOLVED_RE.is_match(&suffix) {
        return Err(ConnectorError::invalid_spec(
            "spec.path has an unresolved placeholder",
            json!({ "path": raw_path }),
        ));
    }

    let raw_url = format!("{}{}", base_url.trim_end_matches('/'), suffix);
    let mut url = Url::parse(&raw_url).map_err(|_| {
        ConnectorError::invalid_spec(
            "base_url + spec.path is not a valid URL",
            json!({ "base_url": base_url, "path": raw_path }),
        )
    })?;

    for name in &query_names {
        let Some(value) = fields.and_then(|fields| fields.get(name)) else {
            continue;
        };
        if value.is_null() {
            continue;
        }
        let param = query_map
            .and_then(|map| map.get(name))
            .and_then(Value::as_str)
            .filter(|param| !param.is_empty())
            .unwrap_or(name);
        match value {
            Value::Array(items) => {
                for item in items {
                    url.query_pairs_mut().append_pair(param, &js_string(item));
                }
            }
            _ => {
                url.query_pairs_mut().append_pair(param, &js_string(value));
            }
        }
    }

    // ------------------------------------------------------------ request head
    let mut headers = HeaderMap::new();
    headers.insert(USER_AGENT, HeaderValue::from_static(USER_AGENT_VALUE));
    headers.insert(ACCEPT, HeaderValue::from_static("application/json, */*"));
    if let Some(secret) = secret.as_deref() {
        match style {
            "header" => {
                let name = auth_name.expect("validated for header style");
                let header_name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| {
                    ConnectorError::not_configured(
                        "invalid_auth_header_name",
                        format!("{provider} auth has an invalid header name"),
                        json!({ "name": name }),
                    )
                })?;
                let prefix = auth
                    .get("prefix")
                    .filter(|prefix| !prefix.is_null())
                    .map(js_string)
                    .unwrap_or_default();
                let value = HeaderValue::from_str(&format!("{prefix}{secret}")).map_err(|_| {
                    ConnectorError::not_configured(
                        "invalid_auth_header_value",
                        format!("{provider} auth produces an invalid header value"),
                        json!({}),
                    )
                })?;
                headers.insert(header_name, value);
            }
            "bearer" => {
                let value = HeaderValue::from_str(&format!("Bearer {secret}")).map_err(|_| {
                    ConnectorError::not_configured(
                        "invalid_auth_header_value",
                        format!("{provider} auth produces an invalid header value"),
                        json!({}),
                    )
                })?;
                headers.insert(AUTHORIZATION, value);
            }
            "query" => {
                // shortcut: plain-http base_url is rejected rather than allowed, so the
                // key never travels in clear text; upgrade path is a TLS-terminating proxy.
                if url.scheme() != "https" {
                    return Err(ConnectorError::not_configured(
                        "insecure_query_auth",
                        "refusing to send a query credential over plain http",
                        json!({ "base_url": base_url }),
                    ));
                }
                let name = auth_name.expect("validated for query style");
                set_query_param(&mut url, name, secret);
            }
            _ => {}
        }
    }

    let mut payload = None;
    if method != Method::GET && !body_names.is_empty() {
        let mut object = Map::new();
        for name in &body_names {
            if let Some(value) = fields.and_then(|fields| fields.get(name)) {
                object.insert(name.clone(), value.clone());
            }
        }
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        payload = Some(Value::Object(object).to_string());
    }

    Ok(RequestPlan {
        method,
        url,
        headers,
        payload,
        secret,
    })
}

fn field_names(spec: &Value, key: &str) -> Result<Vec<String>, ConnectorError> {
    match spec.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                item.as_str().map(str::to_string).ok_or_else(|| {
                    ConnectorError::invalid_spec(
                        format!("spec.{key} must be an array of strings"),
                        json!({ "field": key }),
                    )
                })
            })
            .collect(),
        Some(_) => Err(ConnectorError::invalid_spec(
            format!("spec.{key} must be an array"),
            json!({ "field": key }),
        )),
    }
}

fn check_redirect(
    current: &Url,
    next: &Url,
    location: &str,
    status: u16,
) -> Result<(), ConnectorError> {
    let details = || {
        json!({
            "status": status,
            "body": head(&format!("location: {location}"), 500),
        })
    };
    if current.scheme() == "https" && next.scheme() != "https" {
        return Err(ConnectorError::with_details(
            "upstream_error",
            "refusing an https to http downgrade",
            details(),
        ));
    }
    // Same-origin only: a cross-origin redirect would hand the credential to a
    // host we did not vet.
    if next.origin() != current.origin() {
        return Err(ConnectorError::with_details(
            "upstream_error",
            "refusing a cross-origin redirect",
            details(),
        ));
    }
    Ok(())
}

async fn read_capped(mut response: reqwest::Response) -> Result<(String, bool), reqwest::Error> {
    let mut buf: Vec<u8> = Vec::new();
    let mut truncated = false;
    loop {
        let Some(chunk) = response.chunk().await? else {
            break;
        };
        let remaining = MAX_BYTES.saturating_sub(buf.len());
        if chunk.len() >= remaining {
            buf.extend_from_slice(&chunk[..remaining]);
            // Node's readCapped marks `size >= MAX_BYTES` truncated, including an
            // exact-boundary body.
            truncated = true;
            break;
        }
        buf.extend_from_slice(&chunk);
    }
    Ok((String::from_utf8_lossy(&buf).into_owned(), truncated))
}

fn set_query_param(url: &mut Url, name: &str, secret: &str) {
    let pairs: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(key, _)| key != name)
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    url.set_query(None);
    let mut query = url.query_pairs_mut();
    for (key, value) in pairs {
        query.append_pair(&key, &value);
    }
    query.append_pair(name, secret);
}

fn timeout_error(message: &str, url: &str) -> ConnectorError {
    ConnectorError::with_details("timeout", message, json!({ "url": url }))
}

fn head(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

/// Mirrors `encodeURIComponent`: unreserved characters stay, everything else is
/// percent-encoded as uppercase UTF-8 bytes.
pub(crate) fn encode_uri_component(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric()
            || matches!(
                byte,
                b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')'
            )
        {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn js_string(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Bool(flag) => flag.to_string(),
        Value::Number(number) => {
            if let Some(int) = number.as_i64() {
                int.to_string()
            } else if let Some(uint) = number.as_u64() {
                uint.to_string()
            } else if let Some(float) = number.as_f64() {
                if float.fract() == 0.0 && float.abs() < 1e15 {
                    format!("{}", float as i64)
                } else {
                    float.to_string()
                }
            } else {
                number.to_string()
            }
        }
        Value::Null => "null".to_string(),
        other => other.to_string(),
    }
}

/// Redacts both the raw secret and its percent-encoded form from a URL.
pub(crate) fn redact(href: &str, secret: Option<&str>) -> String {
    let Some(secret) = secret.filter(|secret| !secret.is_empty()) else {
        return href.to_string();
    };
    let encoded = encode_uri_component(secret);
    href.replace(secret, "[redacted]")
        .replace(&encoded, "[redacted]")
}

/// Port of Node's `isPrivateIp` (loopback, RFC1918, link-local/metadata, CGNAT,
/// 0/8, 192.0.0/16, benchmarking, multicast+, ::1, ::, fc/fd, fe80, IPv4-mapped).
pub(crate) fn is_private_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_private_v4(v4),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_private_v4(v4);
            }
            let segments = v6.segments();
            if segments == [0, 0, 0, 0, 0, 0, 0, 1] || segments == [0; 8] {
                return true;
            }
            if (segments[0] & 0xffc0) == 0xfe80 {
                return true;
            }
            if (segments[0] & 0xfe00) == 0xfc00 {
                return true;
            }
            false
        }
    }
}

fn is_private_v4(v4: Ipv4Addr) -> bool {
    let [a, b, _, _] = v4.octets();
    a == 10
        || a == 127
        || a == 0
        || (a == 169 && b == 254)
        || (a == 172 && (16..=31).contains(&b))
        || (a == 192 && b == 168)
        || (a == 100 && (64..=127).contains(&b))
        || (a == 192 && b == 0)
        || (a == 198 && (b == 18 || b == 19))
        || a >= 224
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const BASE: &str = "https://93.184.216.34";

    fn call<'a>(
        spec: &'a Value,
        auth: Option<&'a Value>,
        base: Option<&'a str>,
        input: &'a Value,
        credential: Option<&'a str>,
    ) -> ConnectorCall<'a> {
        ConnectorCall {
            provider_id: "test",
            spec,
            provider_auth: auth,
            base_url: base,
            input,
            credential,
        }
    }

    fn spec() -> Value {
        json!({"method": "GET", "path": "/search", "query": ["q", "tags"]})
    }

    fn auth_none() -> Value {
        json!({"in": "none"})
    }

    fn input() -> Value {
        json!({"q": "duck", "tags": ["a", "b"], "id": "abc/def", "city": "Paris", "limit": 5})
    }

    #[test]
    fn unconfigured_providers_fail_before_any_request() {
        let err = build_plan(&call(&spec(), None, None, &input(), None)).unwrap_err();
        assert_eq!(err.code, "provider_not_configured");
        assert_eq!(err.details.as_ref().unwrap()["reason"], "no_base_url");

        let err = build_plan(&call(&spec(), None, Some(BASE), &input(), None)).unwrap_err();
        assert_eq!(err.code, "provider_not_configured");
        assert_eq!(err.details.as_ref().unwrap()["reason"], "no_auth");

        let auth = json!({"in": "bearer", "env": "OPENOID_TEST_NOT_SET_ANYWHERE"});
        let err = build_plan(&call(&spec(), Some(&auth), Some(BASE), &input(), None)).unwrap_err();
        assert_eq!(err.code, "provider_not_configured");
        assert_eq!(
            err.message,
            "missing credential OPENOID_TEST_NOT_SET_ANYWHERE"
        );
        let details = err.details.unwrap();
        assert_eq!(details["reason"], "missing_credential");
        assert_eq!(details["env"], "OPENOID_TEST_NOT_SET_ANYWHERE");

        let unsupported = json!({"in": "magic"});
        let err = build_plan(&call(
            &spec(),
            Some(&unsupported),
            Some(BASE),
            &input(),
            None,
        ))
        .unwrap_err();
        assert_eq!(err.details.unwrap()["reason"], "unsupported_auth_style");

        let no_name = json!({"in": "header", "env": "X"});
        let err = build_plan(&call(
            &spec(),
            Some(&no_name),
            Some(BASE),
            &input(),
            Some("k"),
        ))
        .unwrap_err();
        assert_eq!(err.details.unwrap()["reason"], "no_auth_param_name");

        let no_env = json!({"in": "header", "name": "x-api-key"});
        let err = build_plan(&call(
            &spec(),
            Some(&no_env),
            Some(BASE),
            &input(),
            Some("k"),
        ))
        .unwrap_err();
        assert_eq!(err.details.unwrap()["reason"], "no_auth_env");
    }

    #[test]
    fn auth_styles_set_the_expected_header_or_query() {
        let header =
            json!({"in": "header", "name": "x-api-key", "env": "TEST_KEY", "prefix": "Token "});
        let plan = build_plan(&call(
            &spec(),
            Some(&header),
            Some(BASE),
            &input(),
            Some("hdr-secret"),
        ))
        .unwrap();
        assert_eq!(plan.headers.get("x-api-key").unwrap(), "Token hdr-secret");
        assert!(plan.headers.get(AUTHORIZATION).is_none());

        let bearer = json!({"in": "bearer", "env": "TEST_KEY"});
        let plan = build_plan(&call(
            &spec(),
            Some(&bearer),
            Some(BASE),
            &input(),
            Some("bear-secret"),
        ))
        .unwrap();
        assert_eq!(
            plan.headers.get(AUTHORIZATION).unwrap(),
            "Bearer bear-secret"
        );
        assert!(plan.headers.get("x-api-key").is_none());

        let query = json!({"in": "query", "name": "api_key", "env": "TEST_KEY"});
        let plan = build_plan(&call(
            &spec(),
            Some(&query),
            Some(BASE),
            &input(),
            Some("qry-secret"),
        ))
        .unwrap();
        let pairs: Vec<(String, String)> = plan
            .url
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        assert!(pairs.contains(&("api_key".to_string(), "qry-secret".to_string())));
        assert_eq!(plan.headers.get(AUTHORIZATION), None);
        let hidden = redact(plan.url.as_str(), plan.secret.as_deref());
        assert!(!hidden.contains("qry-secret"));
        assert!(hidden.contains("api_key=[redacted]"));
    }

    #[test]
    fn env_var_is_the_credential_fallback() {
        const ENV_NAME: &str = "OPENOID_GW_TEST_CONNECTOR_ENV_FALLBACK";
        // SAFETY: unique env var read only by this test.
        unsafe { std::env::set_var(ENV_NAME, "env-secret") };
        let bearer = json!({"in": "bearer", "env": ENV_NAME});
        let plan = build_plan(&call(&spec(), Some(&bearer), Some(BASE), &input(), None)).unwrap();
        assert_eq!(
            plan.headers.get(AUTHORIZATION).unwrap(),
            "Bearer env-secret"
        );

        let empty = json!({"in": "bearer", "env": ENV_NAME});
        let err =
            build_plan(&call(&spec(), Some(&empty), Some(BASE), &input(), Some(""))).unwrap_err();
        assert_eq!(err.details.unwrap()["reason"], "missing_credential");
    }

    #[test]
    fn query_auth_over_plain_http_is_refused() {
        let query = json!({"in": "query", "name": "api_key", "env": "TEST_KEY"});
        let err = build_plan(&call(
            &spec(),
            Some(&query),
            Some("http://93.184.216.34"),
            &input(),
            Some("qry-secret"),
        ))
        .unwrap_err();
        assert_eq!(err.code, "provider_not_configured");
        let details = err.details.unwrap();
        assert_eq!(details["reason"], "insecure_query_auth");
        assert_eq!(details["base_url"], "http://93.184.216.34");
    }

    #[test]
    fn url_building_separates_path_query_and_body() {
        let spec = json!({
            "method": "POST",
            "path": "/v1/items/{id}/:city",
            "query": ["q"],
            "body": ["limit", "tags"],
            "pathParams": ["id", "city"],
        });
        let bearer = json!({"in": "bearer", "env": "TEST_KEY"});
        let plan = build_plan(&call(
            &spec,
            Some(&bearer),
            Some(BASE),
            &input(),
            Some("bear-secret"),
        ))
        .unwrap();
        assert_eq!(plan.url.path(), "/v1/items/abc%2Fdef/Paris");
        let query: Vec<(String, String)> = plan
            .url
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        assert_eq!(query, vec![("q".to_string(), "duck".to_string())]);
        assert_eq!(plan.method, Method::POST);
        let body: Value = serde_json::from_str(plan.payload.as_ref().unwrap()).unwrap();
        assert_eq!(body, json!({"limit": 5, "tags": ["a", "b"]}));
        assert_eq!(plan.headers.get(CONTENT_TYPE).unwrap(), "application/json");
    }

    #[test]
    fn arrays_repeat_query_keys_and_query_map_renames() {
        let spec = json!({"method": "GET", "path": "/search", "query": ["tags"]});
        let plan =
            build_plan(&call(&spec, Some(&auth_none()), Some(BASE), &input(), None)).unwrap();
        let tags: Vec<String> = plan
            .url
            .query_pairs()
            .filter(|(k, _)| k == "tags")
            .map(|(_, v)| v.into_owned())
            .collect();
        assert_eq!(tags, vec!["a", "b"]);

        let spec = json!({
            "method": "GET",
            "path": "/search",
            "query": ["query"],
            "queryMap": {"query": "q"},
        });
        let input = json!({"query": "duck"});
        let plan = build_plan(&call(&spec, Some(&auth_none()), Some(BASE), &input, None)).unwrap();
        assert_eq!(plan.url.query(), Some("q=duck"));

        // spec.base_url overrides the provider base_url.
        let spec = json!({"method": "GET", "path": "/x", "base_url": "https://example.com"});
        let plan = build_plan(&call(
            &spec,
            Some(&auth_none()),
            Some(BASE),
            &json!({}),
            None,
        ))
        .unwrap();
        assert_eq!(plan.url.as_str(), "https://example.com/x");
    }

    #[test]
    fn spec_errors_carry_details() {
        let spec = json!({"method": "GET", "path": "/v1/{id}", "pathParams": ["id"]});
        let err = build_plan(&call(
            &spec,
            Some(&auth_none()),
            Some(BASE),
            &json!({}),
            None,
        ))
        .unwrap_err();
        assert_eq!(err.code, "invalid_spec");
        assert_eq!(err.details.unwrap()["param"], "id");

        let spec = json!({"method": "GET", "path": "/v1/{id}"});
        let err = build_plan(&call(
            &spec,
            Some(&auth_none()),
            Some(BASE),
            &json!({}),
            None,
        ))
        .unwrap_err();
        assert_eq!(err.code, "invalid_spec");
        assert_eq!(err.message, "spec.path has an unresolved placeholder");

        let spec = json!({"method": "TRACE", "path": "/x"});
        let err = build_plan(&call(
            &spec,
            Some(&auth_none()),
            Some(BASE),
            &json!({}),
            None,
        ))
        .unwrap_err();
        assert_eq!(err.message, "unsupported spec.method");
        assert_eq!(err.details.unwrap()["method"], "TRACE");

        let spec = json!({"method": "GET", "path": ""});
        let err = build_plan(&call(
            &spec,
            Some(&auth_none()),
            Some(BASE),
            &json!({}),
            None,
        ))
        .unwrap_err();
        assert_eq!(err.message, "spec.path must be a non-empty string");

        let spec = json!({"method": "GET", "path": "/x", "query": "q"});
        let err = build_plan(&call(
            &spec,
            Some(&auth_none()),
            Some(BASE),
            &json!({}),
            None,
        ))
        .unwrap_err();
        assert_eq!(err.message, "spec.query must be an array");
        assert_eq!(err.details.unwrap()["field"], "query");

        let spec = json!({"method": "GET", "path": "/x", "queryMap": []});
        let err = build_plan(&call(
            &spec,
            Some(&auth_none()),
            Some(BASE),
            &json!({}),
            None,
        ))
        .unwrap_err();
        assert_eq!(err.message, "spec.queryMap must be an object");
    }

    #[test]
    fn redaction_hides_secret_and_encoded_secret() {
        assert_eq!(
            redact("https://x.test/?k=a%2Fb&other=1", Some("a/b")),
            "https://x.test/?k=[redacted]&other=1"
        );
        assert_eq!(
            redact("https://x.test/?k=plain", Some("plain")),
            "https://x.test/?k=[redacted]"
        );
        assert_eq!(redact("https://x.test/?k=1", None), "https://x.test/?k=1");
    }

    #[test]
    fn ssrf_address_classification() {
        for private in [
            "10.0.0.1",
            "127.0.0.1",
            "0.0.0.0",
            "0.1.2.3",
            "169.254.169.254",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.1",
            "100.64.0.1",
            "100.127.255.255",
            "192.0.0.1",
            "198.18.0.1",
            "198.19.255.255",
            "224.0.0.1",
            "255.255.255.255",
            "::1",
            "::",
            "fe80::1",
            "fc00::1",
            "fd12::1",
            "::ffff:127.0.0.1",
        ] {
            assert!(
                is_private_ip(private.parse().unwrap()),
                "{private} should be private"
            );
        }
        for public in [
            "8.8.8.8",
            "1.1.1.1",
            "93.184.216.34",
            "172.15.255.255",
            "172.32.0.1",
            "100.63.255.255",
            "100.128.0.1",
            "198.17.0.1",
            "198.20.0.1",
            "2606:4700:4700::1111",
            "::ffff:8.8.8.8",
        ] {
            assert!(
                !is_private_ip(public.parse().unwrap()),
                "{public} should be public"
            );
        }
    }

    #[test]
    fn redirect_policy_refuses_cross_origin_and_downgrade() {
        let current = Url::parse("https://api.example.com/a").unwrap();
        let same = Url::parse("https://api.example.com/b").unwrap();
        assert!(check_redirect(&current, &same, "/b", 302).is_ok());

        let cross = Url::parse("https://evil.example.com/b").unwrap();
        let err = check_redirect(&current, &cross, "https://evil.example.com/b", 302).unwrap_err();
        assert_eq!(err.message, "refusing a cross-origin redirect");
        assert_eq!(err.details.unwrap()["status"], 302);

        let downgrade = Url::parse("http://api.example.com/b").unwrap();
        let err =
            check_redirect(&current, &downgrade, "http://api.example.com/b", 302).unwrap_err();
        assert_eq!(err.message, "refusing an https to http downgrade");

        let other_port = Url::parse("https://api.example.com:8443/b").unwrap();
        let err = check_redirect(&current, &other_port, "https://api.example.com:8443/b", 302)
            .unwrap_err();
        assert_eq!(err.message, "refusing a cross-origin redirect");
    }
}
