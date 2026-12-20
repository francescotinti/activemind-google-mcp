//! Error formatting: from the transport's error string
//! (`"Google Ads API HTTP <status>: <body JSON>"`) builds the output shape
//! `{error: true, source: "google_ads_api", request_id, errors: [{message,
//! error_code_type, error_code, field}]}`; fallback `source: "internal"`.

use serde_json::{json, Map, Value};

fn camel_to_snake(key: &str) -> String {
    let mut out = String::with_capacity(key.len() + 4);
    for c in key.chars() {
        if c.is_ascii_uppercase() {
            out.push('_');
            out.push(c.to_ascii_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

fn find_failure(body: &Value) -> Option<&Value> {
    body["error"]["details"].as_array()?.iter().find(|d| {
        d["@type"]
            .as_str()
            .is_some_and(|t| t.ends_with("errors.GoogleAdsFailure"))
    })
}

/// Builds one entry of `errors` (the camelCase key of the `errorCode` object,
/// i.e. the oneof field that is set, converted to snake_case).
fn format_error_entry(err: &Value) -> Value {
    let mut entry = Map::new();
    entry.insert(
        "message".into(),
        json!(err["message"].as_str().unwrap_or("")),
    );
    if let Some(code_obj) = err["errorCode"].as_object() {
        if let Some((which, value)) = code_obj.iter().next() {
            entry.insert("error_code_type".into(), json!(camel_to_snake(which)));
            entry.insert(
                "error_code".into(),
                json!(value
                    .as_str()
                    .map_or_else(|| value.to_string(), str::to_string)),
            );
        }
    }
    if let Some(elements) = err["location"]["fieldPathElements"].as_array() {
        let field: Vec<&str> = elements
            .iter()
            .filter_map(|fp| fp["fieldName"].as_str())
            .filter(|s| !s.is_empty())
            .collect();
        if !field.is_empty() {
            entry.insert("field".into(), json!(field.join(".")));
        }
    }
    Value::Object(entry)
}

/// `internal` shape, for errors that do not come from the Google Ads API.
pub(crate) fn internal_error_shape(message: &str, type_name: &str) -> Value {
    json!({
        "error": true,
        "source": "internal",
        "errors": [{ "message": message, "type": type_name }],
    })
}

/// The structured detail of a failed response: `{source, request_id, errors}`
/// with the errors as Google typed them, or `None` when the body carries no
/// `GoogleAdsFailure`. searchStream wraps the error in an array of chunks.
pub(crate) fn failure_detail(payload: &Value) -> Option<Value> {
    let body = match payload {
        Value::Array(items) => items.first()?,
        other => other,
    };
    let failure = find_failure(body)?;
    let errors: Vec<Value> = failure["errors"]
        .as_array()
        .map(|a| a.iter().map(format_error_entry).collect())
        .unwrap_or_default();
    Some(json!({
        "source": "google_ads_api",
        "request_id": failure["requestId"].as_str(),
        "errors": errors,
    }))
}

/// Whether Google typed one of the errors of `detail` with this code
/// (`error_code_type` is the kind, e.g. `query_error`; `error_code` its value).
pub(crate) fn has_google_code(detail: Option<&Value>, kind: &str, code: &str) -> bool {
    detail
        .and_then(|d| d["errors"].as_array())
        .is_some_and(|errors| {
            errors
                .iter()
                .any(|e| e["error_code_type"] == kind && e["error_code"] == code)
        })
}

/// The shape of an error carried INSIDE a result (one failed query among
/// many): the output shape of [`format_gads_error_from_transport`] plus
/// `error_code`, the stable code a caller decides on.
pub(crate) fn error_shape(err: &activemind_utils::Error) -> Value {
    let mut shape = format_gads_error_from_transport(&err.message);
    shape["error_code"] = json!(err.code.as_str());
    shape
}

/// From the transport's string to the output shape. If the body holds a
/// GoogleAdsFailure → `source: "google_ads_api"` with typed errors;
/// otherwise the `internal` fallback with the whole string.
pub fn format_gads_error_from_transport(err: &str) -> Value {
    // searchStream wraps the error in an ARRAY of chunks: start from the first
    // '[' or '{' and, if it is an array, use the first element.
    let start = err.find(['[', '{']);
    let parsed: Option<Value> = start.and_then(|i| serde_json::from_str(&err[i..]).ok());
    let body = parsed.map(|v| match v {
        Value::Array(items) => items.into_iter().next().unwrap_or(Value::Null),
        other => other,
    });
    if let Some(body) = body {
        if let Some(failure) = find_failure(&body) {
            let errors: Vec<Value> = failure["errors"]
                .as_array()
                .map(|a| a.iter().map(format_error_entry).collect())
                .unwrap_or_default();
            return json!({
                "error": true,
                "source": "google_ads_api",
                "request_id": failure["requestId"].as_str(),
                "errors": errors,
            });
        }
    }
    internal_error_shape(err, "TransportError")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A real answer of the API (searchStream, unknown field).
    #[test]
    fn the_detail_keeps_the_codes_google_gave() {
        let payload: Value = serde_json::from_str(r#"[{"error":{"code":400,"message":"Request contains an invalid argument.","status":"INVALID_ARGUMENT","details":[{"@type":"type.googleapis.com/google.ads.googleads.v25.errors.GoogleAdsFailure","errors":[{"errorCode":{"queryError":"UNRECOGNIZED_FIELD"},"message":"Unrecognized field in the query: 'recommendation.impact.x'."}],"requestId":"r9"}]}}]"#).unwrap();
        let detail = failure_detail(&payload);
        assert!(has_google_code(
            detail.as_ref(),
            "query_error",
            "UNRECOGNIZED_FIELD"
        ));
        assert!(!has_google_code(
            detail.as_ref(),
            "query_error",
            "BAD_NUMBER"
        ));
        assert_eq!(detail.unwrap()["request_id"], "r9");
        assert!(failure_detail(&json!({"error": {"code": 500}})).is_none());
        assert!(!has_google_code(None, "query_error", "UNRECOGNIZED_FIELD"));
    }

    #[test]
    fn rest_failure_mapped_to_the_python_shape() {
        let body = r#"Google Ads API HTTP 400 Bad Request: {"error":{"code":400,"status":"INVALID_ARGUMENT","details":[{"@type":"type.googleapis.com/google.ads.googleads.v24.errors.GoogleAdsFailure","requestId":"abc123","errors":[{"errorCode":{"queryError":"UNRECOGNIZED_FIELD"},"message":"Error in query","location":{"fieldPathElements":[{"fieldName":"campaign"},{"fieldName":"status"}]}}]}]}}"#;
        let out = format_gads_error_from_transport(body);
        assert_eq!(out["source"], "google_ads_api");
        assert_eq!(out["request_id"], "abc123");
        let e = &out["errors"][0];
        assert_eq!(e["message"], "Error in query");
        assert_eq!(e["error_code_type"], "query_error");
        assert_eq!(e["error_code"], "UNRECOGNIZED_FIELD");
        assert_eq!(e["field"], "campaign.status");
    }

    #[test]
    fn failure_in_a_searchstream_chunk_array() {
        let body = r#"Google Ads API HTTP 400 Bad Request: [{"error":{"code":400,"details":[{"@type":"type.googleapis.com/google.ads.googleads.v24.errors.GoogleAdsFailure","requestId":"r1","errors":[{"errorCode":{"queryError":"EXPECTED_REFERENCED_FIELD_IN_SELECT_CLAUSE"},"message":"missing fields"}]}]}}]"#;
        let out = format_gads_error_from_transport(body);
        assert_eq!(out["source"], "google_ads_api");
        assert_eq!(out["request_id"], "r1");
        assert_eq!(out["errors"][0]["message"], "missing fields");
    }

    #[test]
    fn without_failure_falls_back_to_internal() {
        let out = format_gads_error_from_transport("connection refused");
        assert_eq!(out["source"], "internal");
        assert_eq!(out["errors"][0]["type"], "TransportError");
        assert_eq!(out["errors"][0]["message"], "connection refused");
    }
}
