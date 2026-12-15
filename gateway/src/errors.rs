use axum::body::Body;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

#[derive(Debug, Clone)]
pub struct GatewayError {
    pub status: StatusCode,
    pub code: String,
    pub message: String,
    pub details: Option<Value>,
    pub retry_after: Option<u64>,
}

impl GatewayError {
    fn new(status: StatusCode, code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            status,
            code: code.into(),
            message: message.into(),
            details: None,
            retry_after: None,
        }
    }

    pub fn invalid_input(message: impl Into<String>, details: Option<Value>) -> Self {
        Self {
            details,
            ..Self::new(StatusCode::BAD_REQUEST, "invalid_input", message)
        }
    }

    pub fn payload_too_large() -> Self {
        Self::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "payload_too_large",
            "request body exceeds the configured limit",
        )
    }

    pub fn endpoint_not_found(endpoint: &str) -> Self {
        Self::new(
            StatusCode::NOT_FOUND,
            "endpoint_not_found",
            format!("no endpoint {endpoint}"),
        )
    }

    pub fn not_found() -> Self {
        Self::new(StatusCode::NOT_FOUND, "not_found", "not found")
    }

    pub fn method_not_allowed() -> Self {
        Self::new(
            StatusCode::METHOD_NOT_ALLOWED,
            "method_not_allowed",
            "method not allowed",
        )
    }

    pub fn unauthorized(message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, "unauthorized", message)
    }

    pub fn invalid_api_key() -> Self {
        Self::unauthorized("invalid api key")
    }

    pub fn api_key_required() -> Self {
        Self::unauthorized(
            "send Authorization: Bearer <api key>; free tools need no key, mint one at https://openoid.eduardoneville.com",
        )
    }

    pub fn rate_limited() -> Self {
        Self {
            retry_after: Some(1),
            ..Self::new(
                StatusCode::TOO_MANY_REQUESTS,
                "rate_limited",
                "rate limit exceeded",
            )
        }
    }

    pub fn upstream_rate_limited(message: impl Into<String>) -> Self {
        Self {
            retry_after: Some(1),
            ..Self::new(
                StatusCode::TOO_MANY_REQUESTS,
                "upstream_rate_limited",
                message,
            )
        }
    }

    pub fn upstream_unavailable(message: impl Into<String>) -> Self {
        Self::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "upstream_unavailable",
            message,
        )
    }

    pub fn upstream_timeout(message: impl Into<String>) -> Self {
        Self::new(StatusCode::GATEWAY_TIMEOUT, "upstream_timeout", message)
    }

    pub fn upstream_error(message: impl Into<String>, details: Option<Value>) -> Self {
        Self {
            details,
            ..Self::new(StatusCode::BAD_GATEWAY, "upstream_error", message)
        }
    }

    /// Connector executor errors keep their code and details at HTTP 422.
    pub fn unprocessable(
        code: impl Into<String>,
        message: impl Into<String>,
        details: Option<Value>,
    ) -> Self {
        Self {
            details,
            ..Self::new(StatusCode::UNPROCESSABLE_ENTITY, code, message)
        }
    }

    pub fn internal_error(message: impl Into<String>) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "internal_error", message)
    }

    /// Openoid maps handler failures from backends to 422, keeping the backend code.
    pub fn from_backend_error(code: &str, message: &str) -> Self {
        match code {
            "invalid_input" => Self::invalid_input(message, None),
            "rate_limited" => Self::upstream_rate_limited(message),
            other => Self::new(StatusCode::UNPROCESSABLE_ENTITY, other, message),
        }
    }

    pub fn body(&self) -> Value {
        let mut error = json!({
            "code": self.code,
            "message": self.message,
        });
        if let Some(details) = &self.details {
            error["details"] = details.clone();
        }
        json!({ "error": error })
    }
}

pub fn json_response(value: &Value, status: StatusCode) -> Response {
    let body = serde_json::to_vec(value).unwrap_or_else(|_| {
        br#"{"error":{"code":"internal_error","message":"serialization failed"}}"#.to_vec()
    });
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

impl IntoResponse for GatewayError {
    fn into_response(self) -> Response {
        let mut response = json_response(&self.body(), self.status);
        if let Some(secs) = self.retry_after
            && let Ok(value) = HeaderValue::from_str(&secs.to_string())
        {
            response.headers_mut().insert(header::RETRY_AFTER, value);
        }
        response
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_status_table() {
        let cases: Vec<(GatewayError, u16, &str)> = vec![
            (
                GatewayError::invalid_input("bad", None),
                400,
                "invalid_input",
            ),
            (GatewayError::payload_too_large(), 413, "payload_too_large"),
            (
                GatewayError::endpoint_not_found("x--y"),
                404,
                "endpoint_not_found",
            ),
            (GatewayError::not_found(), 404, "not_found"),
            (
                GatewayError::method_not_allowed(),
                405,
                "method_not_allowed",
            ),
            (
                GatewayError::unauthorized("invalid api key"),
                401,
                "unauthorized",
            ),
            (GatewayError::rate_limited(), 429, "rate_limited"),
            (
                GatewayError::upstream_rate_limited("slow down"),
                429,
                "upstream_rate_limited",
            ),
            (
                GatewayError::upstream_unavailable("down"),
                503,
                "upstream_unavailable",
            ),
            (
                GatewayError::upstream_timeout("timed out"),
                504,
                "upstream_timeout",
            ),
            (
                GatewayError::upstream_error("bad", None),
                502,
                "upstream_error",
            ),
            (GatewayError::internal_error("oops"), 500, "internal_error"),
        ];
        for (err, status, code) in cases {
            assert_eq!(err.status.as_u16(), status, "status for {code}");
            assert_eq!(err.code, code);
            assert_eq!(err.body()["error"]["code"], code);
            assert_eq!(err.body()["error"]["message"], err.message);
        }
    }

    #[test]
    fn unauthorized_helpers_carry_exact_messages() {
        let invalid = GatewayError::invalid_api_key();
        assert_eq!(invalid.status, StatusCode::UNAUTHORIZED);
        assert_eq!(invalid.code, "unauthorized");
        assert_eq!(invalid.message, "invalid api key");

        let required = GatewayError::api_key_required();
        assert_eq!(required.status, StatusCode::UNAUTHORIZED);
        assert_eq!(
            required.message,
            "send Authorization: Bearer <api key>; free tools need no key, mint one at https://openoid.eduardoneville.com"
        );
    }

    #[test]
    fn backend_error_mapping() {
        let e = GatewayError::from_backend_error("invalid_input", "symbol is required");
        assert_eq!(e.status, StatusCode::BAD_REQUEST);
        assert_eq!(e.code, "invalid_input");
        assert_eq!(e.message, "symbol is required");

        let e = GatewayError::from_backend_error("rate_limited", "upstream throttled");
        assert_eq!(e.status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(e.code, "upstream_rate_limited");

        for code in [
            "not_found",
            "upstream_invalid",
            "upstream_error",
            "upstream_changed",
            "stale_input",
            "blocked_target",
            "dns_failure",
            "fetch_failure",
            "upstream_forbidden",
            "upstream_unavailable",
            "timeout",
            "payload_too_large",
            "unknown_endpoint",
            "something_else",
        ] {
            let e = GatewayError::from_backend_error(code, "detail");
            assert_eq!(e.status, StatusCode::UNPROCESSABLE_ENTITY, "code {code}");
            assert_eq!(e.code, code);
            assert_eq!(e.message, "detail");
        }
    }

    #[test]
    fn error_body_includes_details_only_when_present() {
        let err = GatewayError::invalid_input(
            "input does not match the endpoint schema",
            Some(json!({"issues": [{"path": "symbol", "message": "is required"}]})),
        );
        let body = err.body();
        assert_eq!(body["error"]["details"]["issues"][0]["path"], "symbol");
        assert!(
            GatewayError::not_found().body()["error"]
                .get("details")
                .is_none()
        );
    }

    #[test]
    fn response_headers_and_retry_after() {
        let response = GatewayError::rate_limited().into_response();
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE).unwrap(),
            "application/json; charset=utf-8"
        );
        assert_eq!(
            response.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store"
        );
        assert_eq!(response.headers().get(header::RETRY_AFTER).unwrap(), "1");
    }
}
