use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use reqwest::Client;
use serde_json::{Value, json};
use tokio::sync::Semaphore;

use crate::breaker::Breaker;
use crate::errors::GatewayError;
use crate::registry::{Endpoint, Exec};

pub struct Backend {
    pub name: String,
    pub base_url: String,
    pub breaker: Breaker,
    pub semaphore: Semaphore,
    pub up: AtomicBool,
}

pub struct Upstream {
    pub client: Client,
    pub backends: Vec<Backend>,
    pub index: HashMap<String, usize>,
    pub request_timeout: Duration,
}

impl Upstream {
    pub fn new(
        client: Client,
        servers: &std::collections::BTreeMap<String, String>,
        failures_to_open: u32,
        open_for: Duration,
        max_inflight_per_backend: usize,
        request_timeout: Duration,
    ) -> Self {
        let mut backends = Vec::with_capacity(servers.len());
        let mut index = HashMap::with_capacity(servers.len());
        for (name, base_url) in servers {
            index.insert(name.clone(), backends.len());
            backends.push(Backend {
                name: name.clone(),
                base_url: base_url.trim_end_matches('/').to_string(),
                breaker: Breaker::new(failures_to_open, open_for),
                semaphore: Semaphore::new(max_inflight_per_backend.max(1)),
                // Assume up until the first health probe flips it.
                up: AtomicBool::new(true),
            });
        }
        Self {
            client,
            backends,
            index,
            request_timeout,
        }
    }

    pub fn backend_index(&self, name: &str) -> Option<usize> {
        self.index.get(name).copied()
    }

    pub fn is_up(&self, name: &str) -> bool {
        self.index
            .get(name)
            .is_some_and(|&i| self.backends[i].up.load(Ordering::Relaxed))
    }

    pub fn counts(&self) -> (usize, usize) {
        let up = self
            .backends
            .iter()
            .filter(|b| b.up.load(Ordering::Relaxed))
            .count();
        (up, self.backends.len() - up)
    }

    pub async fn run(&self, endpoint: &Endpoint, input: Value) -> Result<Value, GatewayError> {
        let (backend_name, target) = match &endpoint.exec {
            Exec::Hosted { backend, repo_id } => (backend.as_str(), repo_id.as_str()),
            Exec::Native { backend } => (backend.as_str(), endpoint.id.as_str()),
            Exec::Connector { .. } => {
                return Err(GatewayError::internal_error(
                    "connector endpoints are not backend calls",
                ));
            }
        };
        let backend_idx = self.index.get(backend_name).copied().ok_or_else(|| {
            if matches!(endpoint.exec, Exec::Native { .. }) {
                GatewayError::upstream_unavailable(format!(
                    "backend {backend_name} is not configured"
                ))
            } else {
                GatewayError::internal_error("endpoint backend is not configured")
            }
        })?;
        let backend = &self.backends[backend_idx];

        if !backend.up.load(Ordering::Relaxed) {
            return Err(GatewayError::upstream_unavailable(format!(
                "backend {} is unavailable",
                backend.name
            )));
        }
        // No queue: a full backend makes the caller fall over to 503 immediately.
        let _permit = backend.semaphore.try_acquire().map_err(|_| {
            GatewayError::upstream_unavailable(format!(
                "backend {} has too many in-flight requests",
                backend.name
            ))
        })?;
        if !backend.breaker.allow() {
            return Err(GatewayError::upstream_unavailable(format!(
                "backend {} circuit is open",
                backend.name
            )));
        }

        let url = format!("{}/v1/run", backend.base_url);
        let body = json!({ "endpoint": target, "input": input });
        let response = match self
            .client
            .post(&url)
            .json(&body)
            .timeout(self.request_timeout)
            .send()
            .await
        {
            Ok(response) => response,
            Err(err) => {
                backend.breaker.record_failure();
                return Err(if err.is_timeout() {
                    GatewayError::upstream_timeout(format!("backend {} timed out", backend.name))
                } else {
                    tracing::warn!(backend = %backend.name, error = %err, "backend request failed");
                    GatewayError::upstream_error(
                        format!("backend {} request failed", backend.name),
                        None,
                    )
                });
            }
        };

        let status = response.status();
        let bytes = match response.bytes().await {
            Ok(bytes) => bytes,
            Err(err) => {
                backend.breaker.record_failure();
                return Err(if err.is_timeout() {
                    GatewayError::upstream_timeout(format!("backend {} timed out", backend.name))
                } else {
                    tracing::warn!(backend = %backend.name, error = %err, "reading backend response failed");
                    GatewayError::upstream_error(
                        format!("backend {} response failed", backend.name),
                        None,
                    )
                });
            }
        };

        let parsed: Option<Value> = serde_json::from_slice(&bytes).ok();
        if let Some(obj) = parsed.as_ref().and_then(Value::as_object) {
            match obj.get("ok").and_then(Value::as_bool) {
                Some(true) if status.is_success() => {
                    backend.breaker.record_success();
                    return Ok(obj.get("data").cloned().unwrap_or(Value::Null));
                }
                Some(false) => {
                    let error = obj.get("error");
                    let code = error
                        .and_then(|e| e.get("code"))
                        .and_then(Value::as_str)
                        .filter(|c| !c.is_empty())
                        .unwrap_or("upstream_error");
                    let message = error
                        .and_then(|e| e.get("message"))
                        .and_then(Value::as_str)
                        .unwrap_or("backend error");
                    if status.is_server_error() {
                        backend.breaker.record_failure();
                    } else {
                        backend.breaker.record_success();
                    }
                    return Err(GatewayError::from_backend_error(code, message));
                }
                _ => {}
            }
        }

        backend.breaker.record_failure();
        Err(GatewayError::upstream_error(
            format!("backend {} returned an unexpected response", backend.name),
            Some(json!({ "status": status.as_u16() })),
        ))
    }
}
