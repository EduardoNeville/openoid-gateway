use std::sync::LazyLock;

use regex::Regex;
use serde::Serialize;
use serde_json::{Map, Value};

static EMAIL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[^@\s]+@[^@\s]+\.[^@\s]+$").unwrap());
static UUID_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$").unwrap()
});
static DATE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(\d{4})-(\d{2})-(\d{2})$").unwrap());
static DATE_TIME_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(\d{4}-\d{2}-\d{2})[T ](\d{2}):(\d{2})(?::(\d{2})(?:\.\d+)?)?(?:Z|[+-]\d{2}:\d{2})?$",
    )
    .unwrap()
});

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Issue {
    pub path: String,
    pub message: String,
}

impl Issue {
    fn new(path: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            message: message.into(),
        }
    }
}

/// Port of Openoid's `validateInput`: the subset of JSON Schema the catalog declares.
/// Returns the input reduced to declared properties (with schema defaults applied).
pub fn validate_input(schema: &Value, raw: &Value) -> Result<Value, Vec<Issue>> {
    let empty = Value::Object(Map::new());
    let value = if raw.is_null() { &empty } else { raw };
    let Some(obj) = value.as_object() else {
        return Err(vec![Issue::new("", "input must be an object")]);
    };

    let mut issues = Vec::new();

    if let Some(required) = schema.get("required").and_then(Value::as_array) {
        for key in required.iter().filter_map(Value::as_str) {
            if !obj.contains_key(key) {
                issues.push(Issue::new(key, "is required"));
            }
        }
    }

    let props = schema
        .get("properties")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    if schema.get("additionalProperties").and_then(Value::as_bool) == Some(false) {
        for key in obj.keys() {
            if !props.contains_key(key) {
                issues.push(Issue::new(key, "is not a declared field"));
            }
        }
    }

    let mut out = Map::new();
    for (key, spec) in &props {
        let Some(v) = obj.get(key) else {
            if let Some(default) = spec.get("default") {
                out.insert(key.clone(), default.clone());
            }
            continue;
        };

        if let Some(expected) = spec.get("type").and_then(Value::as_str)
            && !check_type(expected, v)
        {
            issues.push(Issue::new(key, format!("must be {expected}")));
            continue;
        }

        if let Some(values) = spec.get("enum").and_then(Value::as_array)
            && !values.contains(v)
        {
            let list = values.iter().map(js_display).collect::<Vec<_>>().join(", ");
            issues.push(Issue::new(key, format!("must be one of {list}")));
        }

        if let Some(pattern) = spec.get("pattern").and_then(Value::as_str)
            && let Some(s) = v.as_str()
            && let Ok(re) = Regex::new(pattern)
            && !re.is_match(s)
        {
            issues.push(Issue::new(key, "has an invalid format"));
        }

        if let Some(n) = v.as_f64() {
            if let Some(min) = spec.get("minimum").and_then(Value::as_f64)
                && n < min
            {
                issues.push(Issue::new(
                    key,
                    format!("must be >= {}", js_display(spec.get("minimum").unwrap())),
                ));
            }
            if let Some(max) = spec.get("maximum").and_then(Value::as_f64)
                && n > max
            {
                issues.push(Issue::new(
                    key,
                    format!("must be <= {}", js_display(spec.get("maximum").unwrap())),
                ));
            }
        }

        if let Some(format) = spec.get("format").and_then(Value::as_str)
            && let Some(s) = v.as_str()
        {
            match format {
                "uri" => match reqwest::Url::parse(s) {
                    Ok(url) if matches!(url.scheme(), "http" | "https") => {}
                    Ok(_) => issues.push(Issue::new(key, "must be an http(s) URL")),
                    Err(_) => issues.push(Issue::new(key, "must be an absolute URL")),
                },
                "email" if !EMAIL_RE.is_match(s) => {
                    issues.push(Issue::new(key, "must be a valid email"))
                }
                "uuid" if !UUID_RE.is_match(s) => {
                    issues.push(Issue::new(key, "must be a valid uuid"))
                }
                "date" if !valid_date(s) => issues.push(Issue::new(key, "must be a valid date")),
                "date-time" if !valid_date_time(s) => {
                    issues.push(Issue::new(key, "must be a valid date-time"))
                }
                _ => {}
            }
        }

        out.insert(key.clone(), v.clone());
    }

    if issues.is_empty() {
        Ok(Value::Object(out))
    } else {
        Err(issues)
    }
}

fn check_type(expected: &str, value: &Value) -> bool {
    match expected {
        "string" => value.is_string(),
        "integer" => value.as_number().is_some_and(|n| n.is_i64() || n.is_u64()),
        "number" => value.is_number(),
        "boolean" => value.is_boolean(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        _ => true,
    }
}

fn js_display(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Null => "null".into(),
        other => other.to_string(),
    }
}

fn valid_date(s: &str) -> bool {
    let Some(caps) = DATE_RE.captures(s) else {
        return false;
    };
    let Some(year) = caps[1].parse::<i32>().ok() else {
        return false;
    };
    let Some(month) = caps[2].parse::<u32>().ok() else {
        return false;
    };
    let Some(day) = caps[3].parse::<u32>().ok() else {
        return false;
    };
    if !(1..=12).contains(&month) || day == 0 {
        return false;
    }
    let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    let max_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return false,
    };
    day <= max_day
}

fn valid_date_time(s: &str) -> bool {
    let Some(caps) = DATE_TIME_RE.captures(s) else {
        return false;
    };
    if !valid_date(&caps[1]) {
        return false;
    }
    let hour: u32 = caps[2].parse().unwrap_or(99);
    let minute: u32 = caps[3].parse().unwrap_or(99);
    let second: u32 = caps
        .get(4)
        .and_then(|m| m.as_str().parse().ok())
        .unwrap_or(0);
    hour < 24 && minute < 60 && second < 60
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn schema() -> Value {
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["symbol"],
            "properties": {
                "symbol": {"type": "string"},
                "asset_class": {"type": "string", "enum": ["stocks", "etf"]},
                "limit": {"type": "integer", "minimum": 1, "maximum": 50, "default": 10},
                "ratio": {"type": "number"},
                "flag": {"type": "boolean"},
                "tags": {"type": "array"}
            }
        })
    }

    fn messages(issues: &[Issue]) -> Vec<(&str, &str)> {
        issues
            .iter()
            .map(|i| (i.path.as_str(), i.message.as_str()))
            .collect()
    }

    #[test]
    fn required_and_extra_fields() {
        let issues = validate_input(&schema(), &json!({"bogus": 1})).unwrap_err();
        assert_eq!(
            messages(&issues),
            vec![
                ("symbol", "is required"),
                ("bogus", "is not a declared field"),
            ]
        );
    }

    #[test]
    fn type_enum_min_max() {
        let issues = validate_input(
            &schema(),
            &json!({"symbol": 5, "asset_class": "crypto", "limit": 0, "flag": "yes"}),
        )
        .unwrap_err();
        let got = messages(&issues);
        assert!(got.contains(&("symbol", "must be string")));
        assert!(got.contains(&("asset_class", "must be one of stocks, etf")));
        assert!(got.contains(&("limit", "must be >= 1")));
        assert!(got.contains(&("flag", "must be boolean")));

        let issues =
            validate_input(&schema(), &json!({"symbol": "AAPL", "limit": 51})).unwrap_err();
        assert_eq!(messages(&issues), vec![("limit", "must be <= 50")]);

        let issues =
            validate_input(&schema(), &json!({"symbol": "AAPL", "limit": 1.5})).unwrap_err();
        assert_eq!(messages(&issues), vec![("limit", "must be integer")]);
    }

    #[test]
    fn defaults_and_declared_fields_only() {
        let value = validate_input(&schema(), &json!({"symbol": "AAPL", "ratio": 1.5})).unwrap();
        assert_eq!(value, json!({"symbol": "AAPL", "limit": 10, "ratio": 1.5}));

        let value = validate_input(&schema(), &json!({"symbol": "AAPL"})).unwrap();
        assert_eq!(value["limit"], json!(10));
    }

    #[test]
    fn non_object_input_is_rejected() {
        let issues = validate_input(&schema(), &json!("AAPL")).unwrap_err();
        assert_eq!(messages(&issues), vec![("", "input must be an object")]);

        let issues = validate_input(&schema(), &json!([1, 2])).unwrap_err();
        assert_eq!(messages(&issues), vec![("", "input must be an object")]);

        // Missing/null input is treated as {} then checked for required fields.
        let issues = validate_input(&schema(), &Value::Null).unwrap_err();
        assert_eq!(messages(&issues), vec![("symbol", "is required")]);
    }

    #[test]
    fn pattern_uri_email_uuid_date_and_date_time_formats() {
        let pattern_schema = json!({
            "type": "object",
            "properties": {"vin": {"type": "string", "pattern": "^[A-HJ-NPR-Za-hj-npr-z0-9]{17}$"}}
        });
        assert!(validate_input(&pattern_schema, &json!({"vin": "1HGCM82633A004352"})).is_ok());
        let issues = validate_input(&pattern_schema, &json!({"vin": "SHORT"})).unwrap_err();
        assert_eq!(messages(&issues), vec![("vin", "has an invalid format")]);

        let format_schema = json!({
            "type": "object",
            "properties": {
                "url": {"type": "string", "format": "uri"},
                "email": {"type": "string", "format": "email"},
                "uuid": {"type": "string", "format": "uuid"},
                "date": {"type": "string", "format": "date"},
                "ts": {"type": "string", "format": "date-time"}
            }
        });
        assert!(
            validate_input(
                &format_schema,
                &json!({
                    "url": "https://example.com/jobs/1",
                    "email": "a@b.co",
                    "uuid": "3f9a1b2c-4d5e-4f6a-8b7c-9d0e1f2a3b4c",
                    "date": "2026-12-15",
                    "ts": "2026-12-15T12:30:00Z"
                })
            )
            .is_ok()
        );

        let issues = validate_input(
            &format_schema,
            &json!({
                "url": "ftp://example.com/x",
                "email": "not-an-email",
                "uuid": "nope",
                "date": "2026-02-30",
                "ts": "yesterday"
            }),
        )
        .unwrap_err();
        let got = messages(&issues);
        assert!(got.contains(&("url", "must be an http(s) URL")));
        assert!(got.contains(&("email", "must be a valid email")));
        assert!(got.contains(&("uuid", "must be a valid uuid")));
        assert!(got.contains(&("date", "must be a valid date")));
        assert!(got.contains(&("ts", "must be a valid date-time")));

        let issues = validate_input(&format_schema, &json!({"url": "not a url"})).unwrap_err();
        assert_eq!(messages(&issues), vec![("url", "must be an absolute URL")]);
    }

    #[test]
    fn unknown_type_keyword_passes() {
        let schema = json!({
            "type": "object",
            "additionalProperties": true,
            "properties": {}
        });
        let value = validate_input(&schema, &json!({"anything": 1})).unwrap();
        assert_eq!(value, json!({}));
    }
}
