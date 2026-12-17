use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, bail};
use axum::http::HeaderValue;
use serde::{Deserialize, Deserializer};

#[derive(Debug, Clone, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct Config {
    pub server: ServerConfig,
    pub registry: RegistryConfig,
    pub upstream: UpstreamConfig,
    pub breaker: BreakerConfig,
    pub connector: ConnectorConfig,
    pub limits: LimitsConfig,
    pub mcp: McpConfig,
    pub control: ControlConfig,
    pub instrumentation: InstrumentationConfig,
    pub metrics: MetricsConfig,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(default)]
pub struct ServerConfig {
    pub bind: String,
    pub public_origin: String,
    /// Exact browser origins allowed by CORS (the website's playground).
    pub cors_origins: Vec<String>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            bind: "0.0.0.0:8892".into(),
            public_origin: "https://gateway.openoid.dev".into(),
            cors_origins: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(default)]
pub struct RegistryConfig {
    pub path: String,
    pub servers: String,
    #[serde(deserialize_with = "deserialize_duration")]
    pub probe_interval: Duration,
}

impl Default for RegistryConfig {
    fn default() -> Self {
        Self {
            path: "/etc/openoid/registry.json".into(),
            servers: "/etc/openoid/servers.json".into(),
            probe_interval: Duration::from_secs(15),
        }
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(default)]
pub struct UpstreamConfig {
    #[serde(deserialize_with = "deserialize_duration")]
    pub connect_timeout: Duration,
    #[serde(deserialize_with = "deserialize_duration")]
    pub request_timeout: Duration,
    pub max_inflight_per_backend: usize,
}

impl Default for UpstreamConfig {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(1),
            request_timeout: Duration::from_secs(25),
            max_inflight_per_backend: 16,
        }
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(default)]
pub struct BreakerConfig {
    pub failures_to_open: u32,
    #[serde(deserialize_with = "deserialize_duration")]
    pub open_for: Duration,
}

impl Default for BreakerConfig {
    fn default() -> Self {
        Self {
            failures_to_open: 5,
            open_for: Duration::from_secs(15),
        }
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(default)]
pub struct ConnectorConfig {
    pub max_inflight_per_provider: usize,
    pub failures_to_open: u32,
    #[serde(deserialize_with = "deserialize_duration")]
    pub open_for: Duration,
}

impl Default for ConnectorConfig {
    fn default() -> Self {
        Self {
            max_inflight_per_provider: 4,
            failures_to_open: 5,
            open_for: Duration::from_secs(15),
        }
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(default)]
pub struct LimitsConfig {
    pub max_body_bytes: usize,
    pub rate_limit_per_min: u32,
    pub rate_limit_burst: u32,
    /// Per-account token bucket for authenticated callers, enforced once auth
    /// resolves an `account_id` (keys of one account share the bucket). Set
    /// both to 0 to disable per-account limiting.
    pub per_account_rate_limit_per_min: u32,
    pub per_account_rate_limit_burst: u32,
    pub trust_forwarded_for: bool,
    /// Single-IP client headers trusted in order when the TCP peer is local or
    /// private (the docker proxy path); `X-Forwarded-For` is handled separately.
    pub trust_headers: Vec<String>,
}

impl Default for LimitsConfig {
    fn default() -> Self {
        Self {
            max_body_bytes: 1_048_576,
            rate_limit_per_min: 120,
            rate_limit_burst: 40,
            per_account_rate_limit_per_min: 300,
            per_account_rate_limit_burst: 60,
            trust_forwarded_for: true,
            trust_headers: vec!["cf-connecting-ip".into()],
        }
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct McpConfig {
    pub public_hosts: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(default)]
pub struct ControlConfig {
    pub url: String,
    #[serde(deserialize_with = "deserialize_duration")]
    pub request_timeout: Duration,
    #[serde(deserialize_with = "deserialize_duration")]
    pub catalog_refresh: Duration,
}

impl Default for ControlConfig {
    fn default() -> Self {
        Self {
            url: "http://openoid:8890".into(),
            request_timeout: Duration::from_secs(2),
            catalog_refresh: Duration::from_secs(30),
        }
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct CrawlerIpListConfig {
    /// Canonical crawler bot name matched by the classifier (e.g. `GPTBot`).
    pub name: String,
    /// Published JSON list of CIDR prefixes for that bot.
    pub url: String,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(default)]
pub struct InstrumentationConfig {
    pub crawler_ip_lists: Vec<CrawlerIpListConfig>,
    #[serde(deserialize_with = "deserialize_duration")]
    pub crawler_ip_refresh: Duration,
}

impl Default for InstrumentationConfig {
    fn default() -> Self {
        Self {
            crawler_ip_lists: default_crawler_ip_lists(),
            crawler_ip_refresh: Duration::from_secs(6 * 3600),
        }
    }
}

fn default_crawler_ip_lists() -> Vec<CrawlerIpListConfig> {
    let entries = [
        ("GPTBot", "https://openai.com/gptbot.json"),
        ("OAI-SearchBot", "https://openai.com/searchbot.json"),
        ("ChatGPT-User", "https://openai.com/chatgpt-user.json"),
        ("ClaudeBot", "https://claude.com/crawling/bots.json"),
        ("Claude-SearchBot", "https://claude.com/crawling/bots.json"),
        ("Claude-User", "https://claude.com/crawling/bots.json"),
        (
            "PerplexityBot",
            "https://www.perplexity.ai/perplexitybot.json",
        ),
        (
            "Perplexity-User",
            "https://www.perplexity.ai/perplexity-user.json",
        ),
    ];
    entries
        .into_iter()
        .map(|(name, url)| CrawlerIpListConfig {
            name: name.to_string(),
            url: url.to_string(),
        })
        .collect()
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(default)]
pub struct MetricsConfig {
    /// Prometheus listener bind address; empty disables the listener.
    pub bind: String,
}

impl Default for MetricsConfig {
    fn default() -> Self {
        Self {
            bind: "127.0.0.1:9090".into(),
        }
    }
}

impl Config {
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading config {}", path.display()))?;
        let config: Config =
            toml::from_str(&text).with_context(|| format!("parsing config {}", path.display()))?;
        config.validate()?;
        Ok(config)
    }

    pub fn bind_addr(&self) -> anyhow::Result<SocketAddr> {
        self.server
            .bind
            .parse()
            .with_context(|| format!("invalid server.bind {:?}", self.server.bind))
    }

    pub fn metrics_addr(&self) -> anyhow::Result<Option<SocketAddr>> {
        let raw = self.metrics.bind.trim();
        if raw.is_empty() {
            return Ok(None);
        }
        let addr = raw
            .parse()
            .with_context(|| format!("invalid metrics.bind {:?}", self.metrics.bind))?;
        Ok(Some(addr))
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        self.bind_addr()?;
        self.metrics_addr()?;
        let origin = reqwest::Url::parse(&self.server.public_origin).with_context(|| {
            format!(
                "invalid server.public_origin {:?}",
                self.server.public_origin
            )
        })?;
        if !matches!(origin.scheme(), "http" | "https") || origin.host().is_none() {
            bail!(
                "server.public_origin must be an http(s) URL, got {:?}",
                self.server.public_origin
            );
        }
        if self.server.public_origin.ends_with('/') {
            bail!("server.public_origin must not have a trailing slash");
        }
        for origin in &self.server.cors_origins {
            let parsed = reqwest::Url::parse(origin)
                .with_context(|| format!("invalid server.cors_origins entry {origin:?}"))?;
            if !matches!(parsed.scheme(), "http" | "https")
                || parsed.host().is_none()
                || origin.ends_with('/')
                || parsed.path() != "/"
                || parsed.query().is_some()
                || parsed.fragment().is_some()
            {
                bail!("server.cors_origins entries must be bare http(s) origins, got {origin:?}");
            }
            HeaderValue::from_str(origin).with_context(|| {
                format!("server.cors_origins entry {origin:?} is not a header value")
            })?;
        }
        if self.registry.path.trim().is_empty() {
            bail!("registry.path must not be empty");
        }
        if self.registry.servers.trim().is_empty() {
            bail!("registry.servers must not be empty");
        }
        if self.registry.probe_interval.is_zero() {
            bail!("registry.probe_interval must be greater than zero");
        }
        if self.upstream.connect_timeout.is_zero() {
            bail!("upstream.connect_timeout must be greater than zero");
        }
        if self.upstream.request_timeout.is_zero() {
            bail!("upstream.request_timeout must be greater than zero");
        }
        if self.upstream.max_inflight_per_backend == 0 {
            bail!("upstream.max_inflight_per_backend must be at least 1");
        }
        if self.breaker.failures_to_open == 0 {
            bail!("breaker.failures_to_open must be at least 1");
        }
        if self.breaker.open_for.is_zero() {
            bail!("breaker.open_for must be greater than zero");
        }
        if self.connector.max_inflight_per_provider == 0 {
            bail!("connector.max_inflight_per_provider must be at least 1");
        }
        if self.connector.failures_to_open == 0 {
            bail!("connector.failures_to_open must be at least 1");
        }
        if self.connector.open_for.is_zero() {
            bail!("connector.open_for must be greater than zero");
        }
        if self.limits.max_body_bytes == 0 {
            bail!("limits.max_body_bytes must be greater than zero");
        }
        if self.limits.rate_limit_burst == 0 {
            bail!("limits.rate_limit_burst must be at least 1");
        }
        let account_disabled = self.limits.per_account_rate_limit_per_min == 0
            && self.limits.per_account_rate_limit_burst == 0;
        if !account_disabled
            && (self.limits.per_account_rate_limit_per_min == 0
                || self.limits.per_account_rate_limit_burst == 0)
        {
            bail!(
                "limits.per_account_rate_limit_per_min and limits.per_account_rate_limit_burst must both be greater than zero, or both zero to disable"
            );
        }
        if self.limits.trust_headers.iter().any(|name| {
            name.is_empty()
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
        }) {
            bail!("limits.trust_headers must contain valid header names");
        }
        if self
            .mcp
            .public_hosts
            .iter()
            .any(|h| h.trim().is_empty() || h.contains("://"))
        {
            bail!("mcp.public_hosts must contain bare host names");
        }
        if self.control.url.trim().is_empty() {
            bail!("control.url must not be empty");
        }
        let control_url = reqwest::Url::parse(&self.control.url)
            .with_context(|| format!("invalid control.url {:?}", self.control.url))?;
        if !matches!(control_url.scheme(), "http" | "https") || control_url.host().is_none() {
            bail!(
                "control.url must be an http(s) URL, got {:?}",
                self.control.url
            );
        }
        if self.control.request_timeout.is_zero() {
            bail!("control.request_timeout must be greater than zero");
        }
        if self.control.catalog_refresh.is_zero() {
            bail!("control.catalog_refresh must be greater than zero");
        }
        if self.instrumentation.crawler_ip_refresh.is_zero() {
            bail!("instrumentation.crawler_ip_refresh must be greater than zero");
        }
        for entry in &self.instrumentation.crawler_ip_lists {
            if entry.name.trim().is_empty() {
                bail!("instrumentation.crawler_ip_lists entries must have a non-empty name");
            }
            let url = reqwest::Url::parse(&entry.url)
                .with_context(|| format!("invalid crawler IP list URL {:?}", entry.url))?;
            if !matches!(url.scheme(), "http" | "https") || url.host().is_none() {
                bail!(
                    "instrumentation.crawler_ip_lists entries must be http(s) URLs, got {:?}",
                    entry.url
                );
            }
        }
        Ok(())
    }

    pub fn healthcheck_host(&self) -> anyhow::Result<String> {
        let addr = self.bind_addr()?;
        Ok(match addr.ip() {
            IpAddr::V4(ip) if ip.is_unspecified() => format!("127.0.0.1:{}", addr.port()),
            IpAddr::V6(ip) if ip.is_unspecified() => format!("[::1]:{}", addr.port()),
            IpAddr::V4(ip) => format!("{ip}:{}", addr.port()),
            IpAddr::V6(ip) => format!("[{ip}]:{}", addr.port()),
        })
    }
}

pub fn parse_duration(raw: &str) -> anyhow::Result<Duration> {
    let s = raw.trim();
    let (digits, unit) = if let Some(v) = s.strip_suffix("ms") {
        (v, "ms")
    } else if let Some(v) = s.strip_suffix('s') {
        (v, "s")
    } else if let Some(v) = s.strip_suffix('m') {
        (v, "m")
    } else if let Some(v) = s.strip_suffix('h') {
        (v, "h")
    } else {
        (s, "s")
    };
    let n: u64 = digits
        .trim()
        .parse()
        .with_context(|| format!("invalid duration {raw:?}"))?;
    Ok(match unit {
        "ms" => Duration::from_millis(n),
        "s" => Duration::from_secs(n),
        "m" => Duration::from_secs(n.saturating_mul(60)),
        "h" => Duration::from_secs(n.saturating_mul(3600)),
        _ => unreachable!(),
    })
}

fn deserialize_duration<'de, D>(deserializer: D) -> Result<Duration, D::Error>
where
    D: Deserializer<'de>,
{
    let raw = String::deserialize(deserializer)?;
    parse_duration(&raw).map_err(serde::de::Error::custom)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"
[server]
bind = "0.0.0.0:8892"
public_origin = "https://gateway.openoid.dev"
cors_origins = ["https://openoid.dev"]

[registry]
path = "/etc/openoid/registry.json"
servers = "/etc/openoid/servers.json"
probe_interval = "15s"

[upstream]
connect_timeout = "1s"
request_timeout = "25s"
max_inflight_per_backend = 16

[breaker]
failures_to_open = 5
open_for = "15s"

[connector]
max_inflight_per_provider = 4
failures_to_open = 5
open_for = "15s"

[limits]
max_body_bytes = 1048576
rate_limit_per_min = 120
rate_limit_burst = 40
per_account_rate_limit_per_min = 300
per_account_rate_limit_burst = 60
trust_forwarded_for = true
trust_headers = ["cf-connecting-ip"]

[mcp]
public_hosts = ["gateway.openoid.dev"]

[control]
url = "http://openoid:8890"
request_timeout = "2s"
catalog_refresh = "30s"

[instrumentation]
crawler_ip_lists = [{ name = "GPTBot", url = "https://openai.com/gptbot.json" }]
crawler_ip_refresh = "1h"

[metrics]
bind = "127.0.0.1:9090"
"#;

    #[test]
    fn parses_full_config() {
        let cfg: Config = toml::from_str(SAMPLE).unwrap();
        assert_eq!(cfg.server.bind, "0.0.0.0:8892");
        assert_eq!(
            cfg.server.cors_origins,
            vec!["https://openoid.dev".to_string()]
        );
        assert_eq!(cfg.registry.probe_interval, Duration::from_secs(15));
        assert_eq!(cfg.upstream.connect_timeout, Duration::from_secs(1));
        assert_eq!(cfg.upstream.request_timeout, Duration::from_secs(25));
        assert_eq!(cfg.upstream.max_inflight_per_backend, 16);
        assert_eq!(cfg.breaker.failures_to_open, 5);
        assert_eq!(cfg.breaker.open_for, Duration::from_secs(15));
        assert_eq!(cfg.connector.max_inflight_per_provider, 4);
        assert_eq!(cfg.connector.failures_to_open, 5);
        assert_eq!(cfg.connector.open_for, Duration::from_secs(15));
        assert_eq!(cfg.limits.max_body_bytes, 1_048_576);
        assert_eq!(cfg.limits.rate_limit_per_min, 120);
        assert_eq!(cfg.limits.rate_limit_burst, 40);
        assert_eq!(cfg.limits.per_account_rate_limit_per_min, 300);
        assert_eq!(cfg.limits.per_account_rate_limit_burst, 60);
        assert!(cfg.limits.trust_forwarded_for);
        assert_eq!(cfg.limits.trust_headers, vec!["cf-connecting-ip"]);
        assert_eq!(
            cfg.mcp.public_hosts,
            vec!["gateway.openoid.dev".to_string()]
        );
        assert_eq!(cfg.control.url, "http://openoid:8890");
        assert_eq!(cfg.control.request_timeout, Duration::from_secs(2));
        assert_eq!(cfg.control.catalog_refresh, Duration::from_secs(30));
        assert_eq!(cfg.instrumentation.crawler_ip_lists.len(), 1);
        assert_eq!(cfg.instrumentation.crawler_ip_lists[0].name, "GPTBot");
        assert_eq!(
            cfg.instrumentation.crawler_ip_lists[0].url,
            "https://openai.com/gptbot.json"
        );
        assert_eq!(
            cfg.instrumentation.crawler_ip_refresh,
            Duration::from_secs(3600)
        );
        assert_eq!(cfg.metrics.bind, "127.0.0.1:9090");
        cfg.validate().unwrap();
    }

    #[test]
    fn missing_sections_use_defaults() {
        let cfg: Config = toml::from_str("[server]\nbind = \"127.0.0.1:9000\"\n").unwrap();
        assert_eq!(cfg.server.bind, "127.0.0.1:9000");
        assert!(cfg.server.cors_origins.is_empty());
        assert_eq!(cfg.registry.probe_interval, Duration::from_secs(15));
        assert_eq!(cfg.upstream.request_timeout, Duration::from_secs(25));
        assert_eq!(cfg.breaker.failures_to_open, 5);
        assert_eq!(cfg.connector.max_inflight_per_provider, 4);
        assert_eq!(cfg.connector.failures_to_open, 5);
        assert_eq!(cfg.connector.open_for, Duration::from_secs(15));
        assert_eq!(cfg.limits.max_body_bytes, 1_048_576);
        assert_eq!(cfg.limits.per_account_rate_limit_per_min, 300);
        assert_eq!(cfg.limits.per_account_rate_limit_burst, 60);
        assert_eq!(cfg.limits.trust_headers, vec!["cf-connecting-ip"]);
        assert!(cfg.mcp.public_hosts.is_empty());
        assert_eq!(cfg.control.request_timeout, Duration::from_secs(2));
        assert_eq!(cfg.control.catalog_refresh, Duration::from_secs(30));
        assert_eq!(cfg.instrumentation.crawler_ip_lists.len(), 8);
        assert_eq!(
            cfg.instrumentation.crawler_ip_refresh,
            Duration::from_secs(6 * 3600)
        );
        assert_eq!(cfg.metrics.bind, "127.0.0.1:9090");
        cfg.validate().unwrap();
    }

    #[test]
    fn parses_duration_units() {
        assert_eq!(parse_duration("250ms").unwrap(), Duration::from_millis(250));
        assert_eq!(parse_duration("15s").unwrap(), Duration::from_secs(15));
        assert_eq!(parse_duration("2m").unwrap(), Duration::from_secs(120));
        assert_eq!(parse_duration("1h").unwrap(), Duration::from_secs(3600));
        assert_eq!(parse_duration("7").unwrap(), Duration::from_secs(7));
        assert!(parse_duration("").is_err());
        assert!(parse_duration("soon").is_err());
    }

    #[test]
    fn rejects_empty_connector_config_values() {
        for config in [
            "[connector]\nmax_inflight_per_provider = \"\"\n",
            "[connector]\nfailures_to_open = \"\"\n",
            "[connector]\nopen_for = \"\"\n",
            "[connector]\nopen_for = \"soon\"\n",
        ] {
            assert!(
                toml::from_str::<Config>(config).is_err(),
                "should reject {config:?}"
            );
        }
    }

    #[test]
    fn rejects_invalid_values() {
        let mut cfg = Config::default();
        cfg.server.bind = "not-an-addr".into();
        assert!(cfg.validate().is_err());

        let mut cfg = Config::default();
        cfg.server.public_origin = "ftp://example.com".into();
        assert!(cfg.validate().is_err());

        let mut cfg = Config::default();
        cfg.server.public_origin = "https://example.com/".into();
        assert!(cfg.validate().is_err());

        for bad in [
            "*",
            "https://example.com/",
            "https://example.com/x",
            "example.com",
        ] {
            let mut cfg = Config::default();
            cfg.server.cors_origins = vec![bad.into()];
            assert!(
                cfg.validate().is_err(),
                "cors origin {bad:?} should be rejected"
            );
        }

        let mut cfg = Config::default();
        cfg.upstream.request_timeout = Duration::ZERO;
        assert!(cfg.validate().is_err());

        let mut cfg = Config::default();
        cfg.breaker.failures_to_open = 0;
        assert!(cfg.validate().is_err());

        let mut cfg = Config::default();
        cfg.connector.max_inflight_per_provider = 0;
        assert!(cfg.validate().is_err());

        let mut cfg = Config::default();
        cfg.connector.failures_to_open = 0;
        assert!(cfg.validate().is_err());

        let mut cfg = Config::default();
        cfg.connector.open_for = Duration::ZERO;
        assert!(cfg.validate().is_err());

        let mut cfg = Config::default();
        cfg.mcp.public_hosts = vec!["https://example.com".into()];
        assert!(cfg.validate().is_err());

        let mut cfg = Config::default();
        cfg.limits.trust_headers = vec!["bad header".into()];
        assert!(cfg.validate().is_err());

        // Account limits must be both positive or both zero (disabled).
        let mut cfg = Config::default();
        cfg.limits.per_account_rate_limit_per_min = 0;
        assert!(cfg.validate().is_err());
        let mut cfg = Config::default();
        cfg.limits.per_account_rate_limit_burst = 0;
        assert!(cfg.validate().is_err());
        let mut cfg = Config::default();
        cfg.limits.per_account_rate_limit_per_min = 0;
        cfg.limits.per_account_rate_limit_burst = 0;
        cfg.validate().unwrap();

        let mut cfg = Config::default();
        cfg.control.url = "ftp://openoid".into();
        assert!(cfg.validate().is_err());

        let mut cfg = Config::default();
        cfg.control.request_timeout = Duration::ZERO;
        assert!(cfg.validate().is_err());

        let mut cfg = Config::default();
        cfg.control.catalog_refresh = Duration::ZERO;
        assert!(cfg.validate().is_err());

        let mut cfg = Config::default();
        cfg.instrumentation.crawler_ip_refresh = Duration::ZERO;
        assert!(cfg.validate().is_err());

        let mut cfg = Config::default();
        cfg.instrumentation.crawler_ip_lists[0].name = "  ".into();
        assert!(cfg.validate().is_err());

        let mut cfg = Config::default();
        cfg.instrumentation.crawler_ip_lists[0].url = "ftp://example.com/bots.json".into();
        assert!(cfg.validate().is_err());

        let mut cfg = Config::default();
        cfg.metrics.bind = "not-an-addr".into();
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn metrics_bind_defaults_and_can_be_disabled() {
        let cfg = Config::default();
        assert_eq!(
            cfg.metrics_addr().unwrap(),
            Some("127.0.0.1:9090".parse().unwrap())
        );
        let mut cfg = Config::default();
        cfg.metrics.bind = String::new();
        assert_eq!(cfg.metrics_addr().unwrap(), None);
        cfg.validate().unwrap();
    }

    #[test]
    fn deploy_config_parses_and_validates() {
        // CI mounts only gateway/ as /src, so the companion deploy file is
        // optional in that environment; validate it when the repo root exists.
        let Ok(text) = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../deploy/gateway.toml"
        )) else {
            return;
        };
        let cfg: Config = toml::from_str(&text).unwrap();
        assert_eq!(cfg.instrumentation.crawler_ip_lists.len(), 8);
        assert_eq!(cfg.metrics.bind, "0.0.0.0:9090");
        cfg.validate().unwrap();
    }

    #[test]
    fn healthcheck_host_replaces_unspecified_bind() {
        let cfg = Config::default();
        assert_eq!(cfg.healthcheck_host().unwrap(), "127.0.0.1:8892");
        let mut cfg = Config::default();
        cfg.server.bind = "127.0.0.1:9100".into();
        assert_eq!(cfg.healthcheck_host().unwrap(), "127.0.0.1:9100");
        let mut cfg = Config::default();
        cfg.server.bind = "[::]:8892".into();
        assert_eq!(cfg.healthcheck_host().unwrap(), "[::1]:8892");
    }
}
