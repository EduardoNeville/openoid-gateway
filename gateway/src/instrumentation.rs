use std::collections::BTreeMap;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwap;
use axum::body::{Body, to_bytes};
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderMap, Method, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use serde_json::Value;

use crate::AppState;
use crate::config::CrawlerIpListConfig;
use crate::errors::GatewayError;
use crate::limits::client_ip;
use crate::registry::DiscoverQuery;

const KNOWN_BOTS: [&str; 8] = [
    "GPTBot",
    "OAI-SearchBot",
    "ChatGPT-User",
    "ClaudeBot",
    "Claude-SearchBot",
    "Claude-User",
    "PerplexityBot",
    "Perplexity-User",
];

/// Case-insensitive User-Agent classification for the eight GPT, Claude and
/// Perplexity crawler/fetcher user agents. Returns the canonical bot name.
pub fn classify_user_agent(user_agent: &str) -> Option<&'static str> {
    let ua = user_agent.to_ascii_lowercase();
    let patterns = [
        ("gptbot", "GPTBot"),
        ("oai-searchbot", "OAI-SearchBot"),
        ("chatgpt-user", "ChatGPT-User"),
        ("claudebot", "ClaudeBot"),
        ("claude-searchbot", "Claude-SearchBot"),
        ("claude-user", "Claude-User"),
        ("perplexitybot", "PerplexityBot"),
        ("perplexity-user", "Perplexity-User"),
    ];
    patterns
        .iter()
        .find(|(pattern, _)| ua.contains(pattern))
        .map(|(_, bot)| *bot)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cidr {
    V4 { network: u32, prefix: u8 },
    V6 { network: u128, prefix: u8 },
}

fn mask_v4(prefix: u8) -> u32 {
    if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - u32::from(prefix))
    }
}

fn mask_v6(prefix: u8) -> u128 {
    if prefix == 0 {
        0
    } else {
        u128::MAX << (128 - u32::from(prefix))
    }
}

impl Cidr {
    pub fn parse(raw: &str) -> Option<Self> {
        let raw = raw.trim();
        if raw.is_empty() {
            return None;
        }
        let (addr, prefix) = match raw.split_once('/') {
            Some((addr, prefix)) => (addr.trim(), Some(prefix.trim())),
            None => (raw, None),
        };
        match addr.parse::<IpAddr>().ok()? {
            IpAddr::V4(ip) => {
                let prefix = match prefix {
                    Some(p) => p.parse::<u8>().ok()?,
                    None => 32,
                };
                if prefix > 32 {
                    return None;
                }
                let network = u32::from(ip) & mask_v4(prefix);
                Some(Self::V4 { network, prefix })
            }
            IpAddr::V6(ip) => {
                let prefix = match prefix {
                    Some(p) => p.parse::<u8>().ok()?,
                    None => 128,
                };
                if prefix > 128 {
                    return None;
                }
                let network = u128::from(ip) & mask_v6(prefix);
                Some(Self::V6 { network, prefix })
            }
        }
    }

    pub fn contains(self, ip: IpAddr) -> bool {
        match (self, ip) {
            (Self::V4 { network, prefix }, IpAddr::V4(ip)) => {
                u32::from(ip) & mask_v4(prefix) == network
            }
            (Self::V6 { network, prefix }, IpAddr::V6(ip)) => {
                u128::from(ip) & mask_v6(prefix) == network
            }
            _ => false,
        }
    }
}

fn collect_prefixes(value: &Value, out: &mut Vec<Cidr>) {
    match value {
        Value::String(raw) => {
            if let Some(cidr) = Cidr::parse(raw) {
                out.push(cidr);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_prefixes(item, out);
            }
        }
        Value::Object(map) => {
            for key in ["ipv4Prefix", "ipv6Prefix", "prefix", "cidr"] {
                if let Some(raw) = map.get(key).and_then(Value::as_str)
                    && let Some(cidr) = Cidr::parse(raw)
                {
                    out.push(cidr);
                }
            }
            if let Some(prefixes) = map.get("prefixes") {
                collect_prefixes(prefixes, out);
            }
        }
        _ => {}
    }
}

/// Parses the common published crawler IP JSON shapes: `{"prefixes": [
/// {"ipv4Prefix"/"ipv6Prefix"}]}`, `{"prefixes": ["cidr"]}`, arrays of
/// `{"ipv4Prefix"}` and bare arrays of CIDR strings.
pub fn parse_crawler_prefixes(value: &Value) -> Vec<Cidr> {
    let mut out = Vec::new();
    collect_prefixes(value, &mut out);
    out
}

#[derive(Debug, Default)]
struct CrawlerIpState {
    bots: BTreeMap<String, Vec<Cidr>>,
}

pub struct CrawlerIpStore {
    state: ArcSwap<CrawlerIpState>,
    client: reqwest::Client,
}

impl CrawlerIpStore {
    pub fn new() -> anyhow::Result<Self> {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(2))
            .timeout(Duration::from_secs(5))
            .user_agent(format!("openoid-gateway/{}", env!("CARGO_PKG_VERSION")))
            .build()?;
        Ok(Self {
            state: ArcSwap::from_pointee(CrawlerIpState::default()),
            client,
        })
    }

    pub fn classify_ip(&self, ip: IpAddr) -> Option<String> {
        let state = self.state.load();
        for bot in KNOWN_BOTS {
            if state
                .bots
                .get(bot)
                .is_some_and(|prefixes| prefixes.iter().any(|cidr| cidr.contains(ip)))
            {
                return Some(bot.to_string());
            }
        }
        state
            .bots
            .iter()
            .find(|(_, prefixes)| prefixes.iter().any(|cidr| cidr.contains(ip)))
            .map(|(bot, _)| bot.clone())
    }

    pub fn bot_count(&self) -> usize {
        self.state.load().bots.len()
    }

    /// Fetches each unique URL once, assigns its prefixes to every configured
    /// bot name using that URL and keeps the previous prefixes for sources that
    /// fail. A failed refresh never affects request handling.
    pub async fn refresh(&self, lists: &[CrawlerIpListConfig]) -> anyhow::Result<()> {
        if lists.is_empty() {
            return Ok(());
        }
        let mut by_url: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for entry in lists {
            by_url
                .entry(entry.url.as_str())
                .or_default()
                .push(entry.name.as_str());
        }
        let mut next = self.state.load().bots.clone();
        let mut refreshed = 0usize;
        let mut failed = 0usize;
        for (url, names) in by_url {
            match fetch_prefixes(&self.client, url).await {
                Ok(prefixes) => {
                    for name in names {
                        next.insert(name.to_string(), prefixes.clone());
                    }
                    refreshed += 1;
                }
                Err(err) => {
                    failed += 1;
                    tracing::warn!(
                        url = %url,
                        error = %err,
                        "crawler ip list refresh failed; keeping previous prefixes"
                    );
                }
            }
        }
        if refreshed > 0 {
            self.state.store(Arc::new(CrawlerIpState { bots: next }));
            tracing::info!(
                refreshed,
                failed,
                bots = self.bot_count(),
                "crawler ip lists refreshed"
            );
        }
        if refreshed == 0 && failed > 0 {
            anyhow::bail!("all crawler ip list sources failed");
        }
        Ok(())
    }
}

async fn fetch_prefixes(client: &reqwest::Client, url: &str) -> anyhow::Result<Vec<Cidr>> {
    let response = client.get(url).send().await?;
    if !response.status().is_success() {
        anyhow::bail!("GET {url} returned {}", response.status());
    }
    let body = response.bytes().await?;
    let value: Value = serde_json::from_slice(&body)?;
    let prefixes = parse_crawler_prefixes(&value);
    if prefixes.is_empty() {
        anyhow::bail!("no CIDR prefixes found in {url}");
    }
    Ok(prefixes)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrawlerMatch {
    pub bot: String,
    pub source: &'static str,
}

pub fn classify_request(
    user_agent: &str,
    ip: Option<IpAddr>,
    store: &CrawlerIpStore,
) -> Option<CrawlerMatch> {
    if let Some(bot) = classify_user_agent(user_agent) {
        return Some(CrawlerMatch {
            bot: bot.to_string(),
            source: "ua",
        });
    }
    let ip = ip?;
    store
        .classify_ip(ip)
        .map(|bot| CrawlerMatch { bot, source: "ip" })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InitializeClientInfo {
    pub name: String,
    pub version: String,
}

/// Extracts `params.clientInfo.{name,version}` from a JSON-RPC `initialize`
/// request body. Non-initialize or malformed bodies return `None`.
pub fn parse_initialize_client_info(body: &[u8]) -> Option<InitializeClientInfo> {
    let value: Value = serde_json::from_slice(body).ok()?;
    find_initialize_client_info(&value)
}

fn find_initialize_client_info(value: &Value) -> Option<InitializeClientInfo> {
    match value {
        Value::Object(obj) => {
            if obj.get("method").and_then(Value::as_str) != Some("initialize") {
                return None;
            }
            let client = obj.get("params")?.get("clientInfo")?.as_object()?;
            let name = client.get("name")?.as_str()?.trim();
            if name.is_empty() {
                return None;
            }
            let version = client
                .get("version")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            Some(InitializeClientInfo {
                name: name.to_string(),
                version,
            })
        }
        Value::Array(items) => items.iter().find_map(find_initialize_client_info),
        _ => None,
    }
}

/// Keeps user-controlled log values on one line and bounds their size.
fn single_line(value: &str) -> String {
    let mut out: String = value
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(512)
        .collect();
    if value.chars().count() > 512 {
        out.push('…');
    }
    out
}

pub fn is_inference_doc_path(path: &str) -> bool {
    matches!(
        path,
        "/SKILL.md" | "/llms.txt" | "/llms-full.txt" | "/openapi.json"
    ) || path.starts_with("/.well-known/")
}

fn user_agent(headers: &HeaderMap) -> String {
    headers
        .get(header::USER_AGENT)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_string()
}

pub async fn middleware(State(state): State<Arc<AppState>>, req: Request, next: Next) -> Response {
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let ua = user_agent(req.headers());
    let ua_log = single_line(&ua);
    let peer = req
        .extensions()
        .get::<ConnectInfo<std::net::SocketAddr>>()
        .map(|info| info.0.ip());
    let ip = client_ip(req.headers(), peer, &state.config.limits);
    let client_ip_str = ip
        .map(|ip| ip.to_string())
        .unwrap_or_else(|| "unknown".to_string());
    let crawler = classify_request(&ua, ip, &state.crawler_ips);
    let crawler_bot = crawler
        .as_ref()
        .map(|m| m.bot.clone())
        .unwrap_or_else(|| "none".to_string());
    let crawler_source = crawler
        .as_ref()
        .map(|m| m.source.to_string())
        .unwrap_or_else(|| "none".to_string());

    if crawler.is_some() && path != "/health" {
        tracing::info!(
            event = "crawler_hit",
            stage = "crawler_hit",
            bot = %crawler_bot,
            source = %crawler_source,
            method = %method,
            path = %path,
            client_ip = %client_ip_str,
            user_agent = %ua_log,
            "crawler hit"
        );
    }
    if method == Method::GET && is_inference_doc_path(&path) {
        tracing::info!(
            event = "inference_fetch",
            stage = "inference_fetch",
            fetch_kind = "docs",
            path = %path,
            user_agent = %ua_log,
            crawler = %crawler_bot,
            crawler_source = %crawler_source,
            client_ip = %client_ip_str,
            "inference fetch"
        );
    }

    if method == Method::POST && path == "/mcp" {
        let (parts, body) = req.into_parts();
        let limit = state.config.limits.max_body_bytes;
        let bytes = match to_bytes(body, limit).await {
            Ok(bytes) => bytes,
            Err(_) => return GatewayError::payload_too_large().into_response(),
        };
        if let Some(info) = parse_initialize_client_info(&bytes) {
            let client_name = single_line(&info.name);
            let client_version = single_line(&info.version);
            tracing::info!(
                event = "mcp_initialize",
                stage = "mcp_initialize",
                client_name = %client_name,
                client_version = %client_version,
                user_agent = %ua_log,
                crawler = %crawler_bot,
                crawler_source = %crawler_source,
                client_ip = %client_ip_str,
                path = %path,
                "mcp initialize"
            );
            tracing::info!(
                event = "inference_fetch",
                stage = "inference_fetch",
                fetch_kind = "mcp_initialize",
                client_name = %client_name,
                client_version = %client_version,
                user_agent = %ua_log,
                crawler = %crawler_bot,
                crawler_source = %crawler_source,
                client_ip = %client_ip_str,
                path = %path,
                "inference fetch"
            );
        }
        let req = Request::from_parts(parts, Body::from(bytes));
        return next.run(req).await;
    }

    next.run(req).await
}

pub fn log_discover(source: &str, query: &DiscoverQuery, page: &Value) {
    let ids: Vec<&str> = page["items"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item["id"].as_str())
                .collect()
        })
        .unwrap_or_default();
    let count = page["count"].as_u64().unwrap_or(ids.len() as u64);
    let query_text = single_line(query.query.as_deref().unwrap_or(""));
    let provider = single_line(query.provider.as_deref().unwrap_or(""));
    let category = single_line(query.category.as_deref().unwrap_or(""));
    let tag = single_line(query.tag.as_deref().unwrap_or(""));
    tracing::info!(
        event = "discover",
        stage = "discover",
        source = %source,
        query = %query_text,
        provider = %provider,
        category = %category,
        tag = %tag,
        count = count,
        endpoint_ids = ?ids,
        "discover"
    );
}

pub fn log_inspect(source: &str, endpoint: &str, found: bool) {
    let endpoint = single_line(endpoint);
    tracing::info!(
        event = "inspect",
        stage = "inspect",
        source = %source,
        endpoint = %endpoint,
        found = found,
        "inspect"
    );
}

pub fn log_run(
    source: &str,
    endpoint: &str,
    provider: &str,
    anonymous: bool,
    outcome: &str,
    error_code: &str,
) {
    let endpoint = single_line(endpoint);
    let provider = single_line(provider);
    tracing::info!(
        event = "run",
        stage = "run",
        source = %source,
        endpoint = %endpoint,
        provider = %provider,
        anonymous = anonymous,
        outcome = %outcome,
        error_code = %error_code,
        "run"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Json;
    use axum::extract::Path;
    use axum::routing::get;
    use serde_json::json;

    #[test]
    fn ua_classifier_recognizes_all_eight_bots_and_ignores_browsers() {
        let cases = [
            (
                "Mozilla/5.0 AppleWebKit/537.36 (KHTML, like Gecko); compatible; GPTBot/1.4; +https://openai.com/gptbot",
                "GPTBot",
            ),
            (
                "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36; compatible; OAI-SearchBot/1.4; +https://openai.com/searchbot",
                "OAI-SearchBot",
            ),
            (
                "Mozilla/5.0 AppleWebKit/537.36 (KHTML, like Gecko); compatible; ChatGPT-User/1.0; +https://openai.com/bot",
                "ChatGPT-User",
            ),
            (
                "Mozilla/5.0 AppleWebKit/537.36 (KHTML, like Gecko); compatible; ClaudeBot/1.0; +claudebot@anthropic.com",
                "ClaudeBot",
            ),
            (
                "Mozilla/5.0 AppleWebKit/537.36 (KHTML, like Gecko); compatible; Claude-SearchBot/1.0",
                "Claude-SearchBot",
            ),
            (
                "Mozilla/5.0 AppleWebKit/537.36 (KHTML, like Gecko); compatible; Claude-User/1.0",
                "Claude-User",
            ),
            (
                "Mozilla/5.0 (compatible; PerplexityBot/1.0; +https://perplexity.ai/perplexitybot)",
                "PerplexityBot",
            ),
            (
                "Mozilla/5.0 (compatible; Perplexity-User/1.0; +https://perplexity.ai/perplexity-user)",
                "Perplexity-User",
            ),
        ];
        for (ua, expected) in cases {
            assert_eq!(classify_user_agent(ua), Some(expected), "ua {ua:?}");
        }
        let normal = [
            "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36",
            "curl/8.5.0",
            "",
        ];
        for ua in normal {
            assert_eq!(classify_user_agent(ua), None, "ua {ua:?}");
        }
    }

    #[test]
    fn cidr_parse_and_match_v4_v6_boundaries_and_invalid_input() {
        let cidr = Cidr::parse("203.0.113.0/24").unwrap();
        assert!(cidr.contains("203.0.113.0".parse().unwrap()));
        assert!(cidr.contains("203.0.113.255".parse().unwrap()));
        assert!(!cidr.contains("203.0.114.0".parse().unwrap()));
        assert!(!cidr.contains("2001:db8::1".parse().unwrap()));

        let host = Cidr::parse("203.0.113.7/32").unwrap();
        assert!(host.contains("203.0.113.7".parse().unwrap()));
        assert!(!host.contains("203.0.113.8".parse().unwrap()));
        assert_eq!(Cidr::parse("203.0.113.7"), Some(host));

        let all = Cidr::parse("0.0.0.0/0").unwrap();
        assert!(all.contains("198.51.100.1".parse().unwrap()));
        assert!(!all.contains("::1".parse().unwrap()));

        let cidr6 = Cidr::parse("2001:db8::/32").unwrap();
        assert!(cidr6.contains("2001:db8::1".parse().unwrap()));
        assert!(cidr6.contains("2001:db8:ffff::1".parse().unwrap()));
        assert!(!cidr6.contains("2001:db9::1".parse().unwrap()));
        assert!(!cidr6.contains("203.0.113.1".parse().unwrap()));

        let host6 = Cidr::parse("2001:db8::1/128").unwrap();
        assert!(host6.contains("2001:db8::1".parse().unwrap()));
        assert!(!host6.contains("2001:db8::2".parse().unwrap()));

        for bad in [
            "",
            "not-a-cidr",
            "203.0.113.0/33",
            "203.0.113.0/-1",
            "203.0.113.0/",
            "203.0.113.0/24/1",
            "2001:db8::/129",
            "999.1.1.1/24",
        ] {
            assert!(Cidr::parse(bad).is_none(), "should reject {bad:?}");
        }
    }

    #[test]
    fn parses_common_published_prefix_shapes() {
        let openai = json!({
            "creationTime": "2026-01-02T11:00:00.000000",
            "prefixes": [
                {"ipv4Prefix": "203.0.113.0/24"},
                {"ipv6Prefix": "2001:db8::/32"}
            ]
        });
        let parsed = parse_crawler_prefixes(&openai);
        assert_eq!(parsed.len(), 2);
        assert!(parsed[0].contains("203.0.113.9".parse().unwrap()));
        assert!(parsed[1].contains("2001:db8::9".parse().unwrap()));

        let strings = json!({"prefixes": ["198.51.100.0/24", "not-a-cidr"]});
        assert_eq!(parse_crawler_prefixes(&strings).len(), 1);

        let bare_array = json!(["192.0.2.0/24", "2001:db8::/48"]);
        assert_eq!(parse_crawler_prefixes(&bare_array).len(), 2);

        let object_array = json!([{"ipv4Prefix": "192.0.2.0/24"}]);
        assert_eq!(parse_crawler_prefixes(&object_array).len(), 1);

        assert!(parse_crawler_prefixes(&json!({"creationTime": "today"})).is_empty());
    }

    #[test]
    fn initialize_client_info_parser() {
        let valid = br#"{
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "Claude Desktop", "version": "1.2.3"}
            }
        }"#;
        assert_eq!(
            parse_initialize_client_info(valid),
            Some(InitializeClientInfo {
                name: "Claude Desktop".into(),
                version: "1.2.3".into()
            })
        );

        let missing_version = br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"clientInfo":{"name":"cli"}}}"#;
        assert_eq!(
            parse_initialize_client_info(missing_version),
            Some(InitializeClientInfo {
                name: "cli".into(),
                version: "".into()
            })
        );

        let not_initialize =
            br#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{"clientInfo":{"name":"x","version":"1"}}}"#;
        assert_eq!(parse_initialize_client_info(not_initialize), None);

        let missing_client = br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#;
        assert_eq!(parse_initialize_client_info(missing_client), None);

        let blank_name = br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"clientInfo":{"name":" ","version":"1"}}}"#;
        assert_eq!(parse_initialize_client_info(blank_name), None);

        assert_eq!(parse_initialize_client_info(b"not json"), None);
    }

    async fn fixture_bot(Path(bot): Path<String>) -> Json<Value> {
        let cidrs: Vec<(&str, &str)> = vec![
            ("GPTBot", "203.0.113.1/32"),
            ("OAI-SearchBot", "203.0.113.2/32"),
            ("ChatGPT-User", "203.0.113.3/32"),
            ("ClaudeBot", "203.0.113.4/32"),
            ("Claude-SearchBot", "203.0.113.5/32"),
            ("Claude-User", "203.0.113.6/32"),
            ("PerplexityBot", "203.0.113.7/32"),
            ("Perplexity-User", "2001:db8::8/128"),
        ];
        let cidr = cidrs
            .iter()
            .find(|(name, _)| *name == bot)
            .map(|(_, cidr)| *cidr);
        match cidr {
            Some(cidr) if cidr.contains(':') => Json(json!({"prefixes": [{"ipv6Prefix": cidr}]})),
            Some(cidr) => Json(json!({"prefixes": [{"ipv4Prefix": cidr}]})),
            None => Json(json!({"prefixes": []})),
        }
    }

    #[tokio::test]
    async fn crawler_ip_store_refreshes_and_classifies_each_bot() {
        let router = axum::Router::new().route("/bots/{bot}", get(fixture_bot));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });

        let store = CrawlerIpStore::new().unwrap();
        let lists: Vec<CrawlerIpListConfig> = KNOWN_BOTS
            .iter()
            .map(|bot| CrawlerIpListConfig {
                name: (*bot).to_string(),
                url: format!("http://{addr}/bots/{bot}"),
            })
            .collect();
        store.refresh(&lists).await.unwrap();
        assert_eq!(store.bot_count(), 8);

        let ips = [
            ("GPTBot", "203.0.113.1"),
            ("OAI-SearchBot", "203.0.113.2"),
            ("ChatGPT-User", "203.0.113.3"),
            ("ClaudeBot", "203.0.113.4"),
            ("Claude-SearchBot", "203.0.113.5"),
            ("Claude-User", "203.0.113.6"),
            ("PerplexityBot", "203.0.113.7"),
            ("Perplexity-User", "2001:db8::8"),
        ];
        for (bot, ip) in ips {
            let ip: IpAddr = ip.parse().unwrap();
            assert_eq!(store.classify_ip(ip).as_deref(), Some(bot), "ip {ip}");
            let matched = classify_request(
                "Mozilla/5.0 (X11; Linux x86_64) Firefox/131.0",
                Some(ip),
                &store,
            )
            .unwrap();
            assert_eq!(matched.bot, bot);
            assert_eq!(matched.source, "ip");
        }
        assert_eq!(store.classify_ip("198.51.100.1".parse().unwrap()), None);
        assert_eq!(
            classify_request("curl/8.5.0", Some("198.51.100.1".parse().unwrap()), &store),
            None
        );

        // A failed refresh keeps previously loaded prefixes.
        let failing = vec![CrawlerIpListConfig {
            name: "GPTBot".into(),
            url: format!("http://{addr}/missing.json"),
        }];
        assert!(store.refresh(&failing).await.is_err());
        assert_eq!(
            store.classify_ip("203.0.113.1".parse().unwrap()).as_deref(),
            Some("GPTBot")
        );
    }

    #[test]
    fn ua_classification_works_with_empty_ip_lists() {
        let store = CrawlerIpStore::new().unwrap();
        assert_eq!(store.bot_count(), 0);
        let matched = classify_request(
            "Mozilla/5.0 (compatible; Perplexity-User/1.0; +https://perplexity.ai/perplexity-user)",
            Some("198.51.100.1".parse().unwrap()),
            &store,
        )
        .unwrap();
        assert_eq!(matched.bot, "Perplexity-User");
        assert_eq!(matched.source, "ua");
        assert_eq!(
            classify_request(
                "Mozilla/5.0 AppleWebKit/537.36 (KHTML, like Gecko); compatible; ChatGPT-User/1.0",
                None,
                &store
            )
            .unwrap()
            .bot,
            "ChatGPT-User"
        );
    }

    struct CaptureSubscriber {
        events: Arc<std::sync::Mutex<Vec<BTreeMap<String, String>>>>,
    }

    impl tracing::Subscriber for CaptureSubscriber {
        fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
            true
        }

        fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }

        fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

        fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

        fn event(&self, event: &tracing::Event<'_>) {
            struct Fields(BTreeMap<String, String>);
            impl tracing::field::Visit for Fields {
                fn record_debug(
                    &mut self,
                    field: &tracing::field::Field,
                    value: &dyn std::fmt::Debug,
                ) {
                    self.0
                        .insert(field.name().to_string(), format!("{value:?}"));
                }

                fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                    self.0.insert(field.name().to_string(), value.to_string());
                }
            }
            let mut fields = Fields(BTreeMap::new());
            event.record(&mut fields);
            self.events.lock().unwrap().push(fields.0);
        }

        fn enter(&self, _span: &tracing::span::Id) {}

        fn exit(&self, _span: &tracing::span::Id) {}
    }

    fn field<'a>(event: &'a BTreeMap<String, String>, key: &str) -> &'a str {
        event
            .get(key)
            .unwrap_or_else(|| panic!("missing field {key} in {event:?}"))
            .trim_matches('"')
    }

    #[test]
    fn log_helpers_emit_stable_funnel_events() {
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let subscriber = CaptureSubscriber {
            events: events.clone(),
        };
        tracing::subscriber::with_default(subscriber, || {
            log_discover(
                "rest",
                &DiscoverQuery {
                    query: Some("stock quote".into()),
                    provider: Some("nasdaq".into()),
                    ..Default::default()
                },
                &json!({
                    "count": 1,
                    "items": [{"id": "nasdaq--get_stock_quote"}]
                }),
            );
            log_inspect("mcp", "nasdaq--get_stock_quote", true);
            log_run("mcp", "nasdaq--get_stock_quote", "nasdaq", false, "ok", "");
            log_run("rest", "missing", "", true, "error", "endpoint_not_found");
        });
        let events = events.lock().unwrap();
        assert_eq!(events.len(), 4);

        let discover = &events[0];
        assert_eq!(field(discover, "event"), "discover");
        assert_eq!(field(discover, "stage"), "discover");
        assert_eq!(field(discover, "source"), "rest");
        assert_eq!(field(discover, "query"), "stock quote");
        assert_eq!(field(discover, "provider"), "nasdaq");
        assert_eq!(field(discover, "count"), "1");
        assert!(discover["endpoint_ids"].contains("nasdaq--get_stock_quote"));

        let inspect = &events[1];
        assert_eq!(field(inspect, "event"), "inspect");
        assert_eq!(field(inspect, "source"), "mcp");
        assert_eq!(field(inspect, "endpoint"), "nasdaq--get_stock_quote");
        assert_eq!(field(inspect, "found"), "true");

        let run = &events[2];
        assert_eq!(field(run, "event"), "run");
        assert_eq!(field(run, "stage"), "run");
        assert_eq!(field(run, "source"), "mcp");
        assert_eq!(field(run, "endpoint"), "nasdaq--get_stock_quote");
        assert_eq!(field(run, "provider"), "nasdaq");
        assert_eq!(field(run, "anonymous"), "false");
        assert_eq!(field(run, "outcome"), "ok");
        assert_eq!(field(run, "error_code"), "");

        let anonymous = &events[3];
        assert_eq!(field(anonymous, "event"), "run");
        assert_eq!(field(anonymous, "source"), "rest");
        assert_eq!(field(anonymous, "anonymous"), "true");
        assert_eq!(field(anonymous, "error_code"), "endpoint_not_found");
    }

    #[test]
    fn inference_doc_paths_are_narrow() {
        for path in [
            "/SKILL.md",
            "/llms.txt",
            "/llms-full.txt",
            "/openapi.json",
            "/.well-known/agent-skills/index.json",
            "/.well-known/api-catalog",
        ] {
            assert!(is_inference_doc_path(path), "{path}");
        }
        for path in [
            "/health",
            "/v1/discover",
            "/v1/run",
            "/mcp",
            "/public/v1/stats",
        ] {
            assert!(!is_inference_doc_path(path), "{path}");
        }
    }
}
