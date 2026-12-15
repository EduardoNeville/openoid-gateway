use std::time::Duration;

use anyhow::Context;
use reqwest::redirect::Policy;
use reqwest::{Client, Method, RequestBuilder};
use serde::Serialize;
use serde_json::{Value, json};

use crate::config::ControlConfig;
use crate::errors::GatewayError;
use crate::registry::CatalogSnapshot;

pub const TOKEN_ENV: &str = "OPENOID_INTERNAL_TOKEN";

#[derive(Debug)]
pub enum CatalogFetch {
    NotModified,
    Updated {
        etag: Option<String>,
        snapshot: CatalogSnapshot,
    },
}

#[derive(Debug, Clone, Serialize)]
pub struct ClaimRequest {
    pub account_id: Option<String>,
    pub endpoint: String,
    pub input: Value,
    pub idem_key: Option<String>,
}

#[derive(Debug)]
pub enum ClaimOutcome {
    New { run_id: String },
    Replay(Value),
}

#[derive(Debug, Clone, Serialize)]
pub struct FinishRequest {
    pub run_id: String,
    pub status: String,
    pub elapsed_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl FinishRequest {
    pub fn ok(run_id: String, elapsed_ms: u64, output: Value) -> Self {
        Self {
            run_id,
            status: "ok".into(),
            elapsed_ms,
            output: Some(output),
            error: None,
        }
    }

    pub fn error(run_id: String, elapsed_ms: u64, error: String) -> Self {
        Self {
            run_id,
            status: "error".into(),
            elapsed_ms,
            output: None,
            error: Some(error),
        }
    }
}

pub struct Control {
    client: Client,
    base_url: String,
    token: String,
}

impl Control {
    pub fn new(config: &ControlConfig) -> anyhow::Result<Self> {
        let client = Client::builder()
            .connect_timeout(Duration::from_secs(1))
            .timeout(config.request_timeout)
            .redirect(Policy::none())
            .user_agent(format!("openoid-gateway/{}", env!("CARGO_PKG_VERSION")))
            .build()
            .context("building control plane HTTP client")?;
        let token = std::env::var(TOKEN_ENV).unwrap_or_default();
        Ok(Self {
            client,
            base_url: config.url.trim_end_matches('/').to_string(),
            token,
        })
    }

    fn unavailable() -> GatewayError {
        GatewayError::upstream_unavailable("control plane unavailable")
    }

    fn builder(&self, method: Method, path: &str) -> Result<RequestBuilder, GatewayError> {
        if self.token.is_empty() {
            tracing::warn!(path, "control plane token is not configured");
            return Err(Self::unavailable());
        }
        Ok(self
            .client
            .request(method, format!("{}{}", self.base_url, path))
            .header("x-openoid-internal", &self.token))
    }

    async fn send(&self, builder: RequestBuilder) -> Result<reqwest::Response, GatewayError> {
        builder.send().await.map_err(|err| {
            tracing::warn!(error = %err, "control plane request failed");
            Self::unavailable()
        })
    }

    pub async fn catalog(&self, etag: Option<&str>) -> Result<CatalogFetch, GatewayError> {
        let mut builder = self.builder(Method::GET, "/internal/catalog")?;
        if let Some(etag) = etag {
            builder = builder.header("if-none-match", etag);
        }
        let response = self.send(builder).await?;
        let status = response.status();
        if status == reqwest::StatusCode::NOT_MODIFIED {
            return Ok(CatalogFetch::NotModified);
        }
        if !status.is_success() {
            tracing::warn!(
                status = status.as_u16(),
                "control catalog returned an error"
            );
            return Err(Self::unavailable());
        }
        let etag = response
            .headers()
            .get("etag")
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        let snapshot: CatalogSnapshot = response.json().await.map_err(|err| {
            tracing::warn!(error = %err, "control catalog returned invalid JSON");
            Self::unavailable()
        })?;
        Ok(CatalogFetch::Updated { etag, snapshot })
    }

    pub async fn auth(&self, key: &str) -> Result<Option<String>, GatewayError> {
        let builder = self.builder(Method::POST, "/internal/auth")?;
        let response = self.send(builder.json(&json!({ "key": key }))).await?;
        if response.status() == reqwest::StatusCode::UNAUTHORIZED {
            return Ok(None);
        }
        if !response.status().is_success() {
            tracing::warn!(
                status = response.status().as_u16(),
                "control auth returned an error"
            );
            return Err(Self::unavailable());
        }
        let body: Value = response.json().await.map_err(|_| Self::unavailable())?;
        let account_id = body
            .get("account_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_string)
            .ok_or_else(Self::unavailable)?;
        Ok(Some(account_id))
    }

    pub async fn provider_key(
        &self,
        account_id: &str,
        provider: &str,
    ) -> Result<Option<String>, GatewayError> {
        let builder = self.builder(Method::POST, "/internal/provider-key")?;
        let response = self
            .send(builder.json(&json!({
                "account_id": account_id,
                "provider": provider,
            })))
            .await?;
        let status = response.status();
        if status == reqwest::StatusCode::NOT_FOUND
            || status == reqwest::StatusCode::NOT_IMPLEMENTED
        {
            return Ok(None);
        }
        if !status.is_success() {
            tracing::warn!(
                status = status.as_u16(),
                "control provider-key returned an error"
            );
            return Err(Self::unavailable());
        }
        let body: Value = response.json().await.map_err(|_| Self::unavailable())?;
        let key = body
            .get("key")
            .and_then(Value::as_str)
            .filter(|key| !key.is_empty())
            .map(str::to_string)
            .ok_or_else(Self::unavailable)?;
        Ok(Some(key))
    }

    pub async fn claim(&self, req: &ClaimRequest) -> Result<ClaimOutcome, GatewayError> {
        let builder = self.builder(Method::POST, "/internal/runs/claim")?;
        let response = self.send(builder.json(req)).await?;
        if !response.status().is_success() {
            tracing::warn!(
                status = response.status().as_u16(),
                "control claim returned an error"
            );
            return Err(Self::unavailable());
        }
        let body: Value = response.json().await.map_err(|_| Self::unavailable())?;
        if let Some(replay) = body.get("replay").filter(|value| !value.is_null()) {
            return Ok(ClaimOutcome::Replay(replay.clone()));
        }
        let run_id = body
            .get("run_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_string)
            .ok_or_else(Self::unavailable)?;
        Ok(ClaimOutcome::New { run_id })
    }

    pub async fn finish(&self, req: &FinishRequest) -> Result<(), GatewayError> {
        let builder = self.builder(Method::POST, "/internal/runs/finish")?;
        let response = self.send(builder.json(req)).await?;
        if !response.status().is_success() {
            tracing::warn!(
                status = response.status().as_u16(),
                "control finish returned an error"
            );
            return Err(Self::unavailable());
        }
        Ok(())
    }
}
