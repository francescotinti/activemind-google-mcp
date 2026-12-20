//! `merchant_get_report` + `merchant_get_account_issues`.
//!
//! REST v1 on `merchantapi.googleapis.com` + recursive camelCase→snake_case
//! rename of the keys. Only populated fields are returned; enums are names,
//! int64 values are strings, Timestamps are RFC3339.
//!
//! Behaviour:
//! - `page_size` is a pagination HINT: reading continues past the first page
//!   (pageToken loop) up to the defensive cap of 200 rows; `truncated=true`
//!   when the cap is reached (even if nothing is left).
//! - `merchant_id` is passed RAW (no clean-up).
//! - auth not ready → `{"error": <reason>, "auth_ready": false}` with the
//!   messages of the auth gate ([`crate::check_auth_ready`]).
//! - API errors are propagated as the tool error (the text is the REST body).
//!
//! Known limit: the camel→snake rename assumes keys = proto field names (there
//! is no `map<string,...>` field in ReportRow/AccountIssue v1: if Google added
//! one, user keys would be rewritten).

use activemind_utils::Error;
use serde_json::{json, Value};

use activemind_utils::tool::Tool;

use crate::{MerchantContext, MerchantTransport};

/// Defensive cap on rows.
const MAX_ROWS: usize = 200;

/// Recursive camelCase→snake_case rename that restores the proto renames of
/// keyword-colliding fields (`type`→`type_`, `max`, `min`): the quirk also
/// applies to Merchant protos (e.g. `item_issues[].type_`); kept for output
/// compatibility.
use activemind_utils::keys::keys_to_snake as snake_keys;

/// Conservative percent-encoding for query params (timeZone contains '/').
fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn run_report_impl(t: &dyn MerchantTransport, args: &Value) -> Result<Value, Error> {
    let merchant_id = args["merchant_id"].as_str().unwrap_or("").to_string();
    let query = args["query"].as_str().unwrap_or("").to_string();
    let page_size = args["page_size"].as_i64().unwrap_or(100);
    let effective = page_size.min(MAX_ROWS as i64);

    let mut rows: Vec<Value> = Vec::new();
    let mut truncated = false;
    let mut page_token: Option<String> = None;
    loop {
        let mut body = json!({ "query": query, "pageSize": effective });
        if let Some(tok) = &page_token {
            body["pageToken"] = json!(tok);
        }
        let resp = t.post(
            &format!("reports/v1/accounts/{merchant_id}/reports:search"),
            &body,
        )?;
        for row in resp["results"].as_array().unwrap_or(&Vec::new()) {
            rows.push(snake_keys(row));
            if rows.len() >= MAX_ROWS {
                truncated = true;
                break;
            }
        }
        if truncated {
            break;
        }
        match resp["nextPageToken"].as_str().filter(|s| !s.is_empty()) {
            Some(tok) => page_token = Some(tok.to_string()),
            None => break,
        }
    }

    Ok(json!({
        "merchant_id": merchant_id,
        "query": query,
        "rows": rows,
        "row_count": rows.len(),
        "truncated": truncated,
    }))
}

/// `pub`: reusable by callers that hold a shared transport — same shape and cap
/// as the `merchant_get_account_issues` tool. `default_language` and
/// `default_time_zone` apply when the arguments name none (the tool takes them
/// from [`MerchantContext`]).
pub fn list_account_issues_impl(
    t: &dyn MerchantTransport,
    args: &Value,
    default_language: &str,
    default_time_zone: &str,
) -> Result<Value, Error> {
    let merchant_id = args["merchant_id"].as_str().unwrap_or("").to_string();
    let language_code = args["language_code"]
        .as_str()
        .unwrap_or(default_language)
        .to_string();
    let time_zone = args["time_zone"]
        .as_str()
        .unwrap_or(default_time_zone)
        .to_string();
    let page_size = 100i64.min(MAX_ROWS as i64);

    let mut issues: Vec<Value> = Vec::new();
    let mut truncated = false;
    let mut page_token: Option<String> = None;
    loop {
        let mut path = format!(
            "accounts/v1/accounts/{merchant_id}/issues?languageCode={}&timeZone={}&pageSize={page_size}",
            urlencode(&language_code),
            urlencode(&time_zone),
        );
        if let Some(tok) = &page_token {
            path.push_str(&format!("&pageToken={}", urlencode(tok)));
        }
        let resp = t.get(&path)?;
        for issue in resp["accountIssues"].as_array().unwrap_or(&Vec::new()) {
            issues.push(snake_keys(issue));
            if issues.len() >= MAX_ROWS {
                truncated = true;
                break;
            }
        }
        if truncated {
            break;
        }
        match resp["nextPageToken"].as_str().filter(|s| !s.is_empty()) {
            Some(tok) => page_token = Some(tok.to_string()),
            None => break,
        }
    }

    Ok(json!({
        "merchant_id": merchant_id,
        "issues": issues,
        "issue_count": issues.len(),
        "truncated": truncated,
    }))
}

/// Production wrapper: per-call auth gate; not ready → `auth_ready:false`
/// payload.
fn with_auth<C: MerchantContext>(
    ctx: &C,
    args: &Value,
    run: fn(&dyn MerchantTransport, &Value) -> Result<Value, Error>,
) -> Result<Value, Error> {
    match ctx.merchant() {
        Ok(t) => run(t, args),
        Err(reason) => Ok(json!({
            "error": reason.message,
            "error_code": reason.code.as_str(),
            "auth_ready": false,
        })),
    }
}

fn report_handler<C: MerchantContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    with_auth(ctx, args, run_report_impl)
}

fn issues_handler<C: MerchantContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    match ctx.merchant() {
        Ok(t) => list_account_issues_impl(t, args, &ctx.language_code(), &ctx.time_zone()),
        Err(reason) => Ok(json!({
            "error": reason.message,
            "error_code": reason.code.as_str(),
            "auth_ready": false,
        })),
    }
}

pub fn tools<C: MerchantContext>() -> Vec<Tool<C>> {
    vec![
        Tool {
            name: "merchant_get_report",
            description: "Runs a read-only Reports API v1 query (Merchant Query Language). Catch-all for the Merchant Center Reports views — the Merchant Center equivalent of gads_gaql_query. A single query unlocks the feed diagnostics: product_view → product-level issues/disapprovals (core feed health); competitive_visibility_*_view → competitor domains, visibility share; best_sellers_*_view → top products/brands by category×country; price_competitiveness_product_view → pricing vs benchmark. merchant_id: numeric Merchant Center ID (e.g. \"123456789\"). query: Merchant Query Language, SELECT ... FROM <view> [WHERE ...]. page_size: pagination hint, defensive row cap at 200. Returns: JSON with merchant_id, query, rows, row_count, truncated. Without auth: {error, auth_ready: false}.",
            input_schema: || {
                json!({
                    "type": "object",
                    "properties": {
                        "merchant_id": {
                            "type": "string",
                            "description": "Numeric Merchant Center ID (e.g. 123456789)"
                        },
                        "query": {
                            "type": "string",
                            "description": "Merchant Query Language: SELECT ... FROM <view> [WHERE ...]"
                        },
                        "page_size": {
                            "type": "integer",
                            "default": 100,
                            "description": "Pagination hint; defensive cap of 200 rows"
                        }
                    },
                    "required": ["merchant_id", "query"]
                })
            },
            handler: report_handler,
            cap: None,
            row_sink: None,
        },
        Tool {
            name: "merchant_get_account_issues",
            description: "Returns the account-level issues of the Merchant Center (data quality). Account-wide issues (not per product): e.g. verification problems, policy, missing shipping/tax, suspensions. Complements the product view. merchant_id: numeric Merchant Center ID. language_code: language of the messages (default: the host's, otherwise en). time_zone: time zone of the time fields (default: the host's, otherwise UTC). Returns: JSON with merchant_id, issues, issue_count, truncated. Without auth: {error, auth_ready: false}.",
            input_schema: || {
                json!({
                    "type": "object",
                    "properties": {
                        "merchant_id": {
                            "type": "string",
                            "description": "Numeric Merchant Center ID"
                        },
                        "language_code": {
                            "type": "string",
                            "description": "Language of the issue messages (BCP-47, e.g. en)"
                        },
                        "time_zone": {
                            "type": "string",
                            "description": "Time zone of the time fields (IANA, e.g. UTC)"
                        }
                    },
                    "required": ["merchant_id"]
                })
            },
            handler: issues_handler,
            cap: None,
            row_sink: None,
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct Stub {
        responses: Mutex<std::collections::VecDeque<Result<Value, Error>>>,
        calls: Mutex<Vec<(String, String, Option<Value>)>>,
    }

    impl Stub {
        fn new(responses: Vec<Result<Value, Error>>) -> Self {
            Self {
                responses: Mutex::new(responses.into()),
                calls: Mutex::new(Vec::new()),
            }
        }
        fn next(&self) -> Result<Value, Error> {
            self.responses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Err("stub exhausted".into()))
        }
    }

    impl MerchantTransport for Stub {
        fn post(&self, path: &str, body: &Value) -> Result<Value, Error> {
            self.calls
                .lock()
                .unwrap()
                .push(("POST".into(), path.to_string(), Some(body.clone())));
            self.next()
        }
        fn get(&self, path: &str) -> Result<Value, Error> {
            self.calls
                .lock()
                .unwrap()
                .push(("GET".into(), path.to_string(), None));
            self.next()
        }
    }

    #[test]
    fn snake_rename_recursive_with_wart_type() {
        // Real shape: item_issues[].type must be restored to the keyword-safe
        // name `type_`.
        let v = json!({
            "productView": {
                "aggregatedReportingContextStatus": "ELIGIBLE",
                "itemIssues": [{ "type": { "code": "x" }, "resolution": "MERCHANT_ACTION" }],
                "id": "en~IT~1"
            }
        });
        assert_eq!(
            snake_keys(&v),
            json!({
                "product_view": {
                    "aggregated_reporting_context_status": "ELIGIBLE",
                    "item_issues": [{ "type_": { "code": "x" }, "resolution": "MERCHANT_ACTION" }],
                    "id": "en~IT~1"
                }
            })
        );
    }

    #[test]
    fn report_shape_and_url() {
        let stub = Stub::new(vec![Ok(json!({
            "results": [
                { "productView": { "id": "a", "clickPotential": "HIGH" } }
            ]
        }))]);
        let out = run_report_impl(
            &stub,
            &json!({"merchant_id": "123456789",
                     "query": "SELECT product_view.id FROM product_view",
                     "page_size": 5}),
        )
        .unwrap();
        assert_eq!(out["merchant_id"], "123456789");
        assert_eq!(out["row_count"], 1);
        assert_eq!(out["truncated"], false);
        assert_eq!(out["rows"][0]["product_view"]["click_potential"], "HIGH");
        let keys: Vec<&String> = out.as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            ["merchant_id", "query", "rows", "row_count", "truncated"]
        );
        let calls = stub.calls.lock().unwrap();
        assert_eq!(calls[0].1, "reports/v1/accounts/123456789/reports:search");
        assert_eq!(
            calls[0].2,
            Some(json!({"query": "SELECT product_view.id FROM product_view", "pageSize": 5}))
        );
    }

    #[test]
    fn report_paginates_up_to_the_200_cap() {
        let page = |n: usize, token: Option<&str>| {
            let mut v = json!({
                "results": (0..n).map(|i| json!({"productView": {"id": i.to_string()}}))
                                 .collect::<Vec<_>>()
            });
            if let Some(t) = token {
                v["nextPageToken"] = json!(t);
            }
            Ok(v)
        };
        // 150 + 150 with a token: it stops at 200, truncated.
        let stub = Stub::new(vec![page(150, Some("t1")), page(150, None)]);
        let out = run_report_impl(
            &stub,
            &json!({"merchant_id": "1", "query": "q", "page_size": 300}),
        )
        .unwrap();
        assert_eq!(out["row_count"], 200);
        assert_eq!(out["truncated"], true);
        // pageSize capped at 200 (min(page_size, MAX_ROWS)), token propagated.
        let calls = stub.calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].2.as_ref().unwrap()["pageSize"], 200);
        assert_eq!(calls[1].2.as_ref().unwrap()["pageToken"], "t1");
    }

    #[test]
    fn report_error_api_propagates() {
        let stub = Stub::new(vec![Err("Merchant API HTTP 403: denied".into())]);
        let err = run_report_impl(&stub, &json!({"merchant_id": "1", "query": "q"})).unwrap_err();
        assert!(err.message.contains("HTTP 403"));
    }

    #[test]
    fn issues_shape_url_and_default() {
        let stub = Stub::new(vec![Ok(json!({
            "accountIssues": [{
                "name": "accounts/123456789/issues/x",
                "severity": "ERROR",
                "impactedDestinations": [],
                "documentationUri": "https://x"
            }]
        }))]);
        let out =
            list_account_issues_impl(&stub, &json!({"merchant_id": "123456789"}), "en", "UTC")
                .unwrap();
        assert_eq!(out["issue_count"], 1);
        assert_eq!(out["issues"][0]["documentation_uri"], "https://x");
        assert_eq!(out["issues"][0]["impacted_destinations"], json!([]));
        let keys: Vec<&String> = out.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["merchant_id", "issues", "issue_count", "truncated"]);
        let calls = stub.calls.lock().unwrap();
        assert_eq!(
            calls[0].1,
            "accounts/v1/accounts/123456789/issues?languageCode=en&timeZone=UTC&pageSize=100"
        );
    }

    #[test]
    fn issues_language_and_timezone_custom() {
        let stub = Stub::new(vec![Ok(json!({"accountIssues": []}))]);
        let out = list_account_issues_impl(
            &stub,
            &json!({"merchant_id": "1", "language_code": "fr", "time_zone": "Europe/Paris"}),
            "en",
            "UTC",
        )
        .unwrap();
        assert_eq!(out["issues"], json!([]));
        assert_eq!(out["issue_count"], 0);
        let calls = stub.calls.lock().unwrap();
        assert!(calls[0]
            .1
            .contains("languageCode=fr&timeZone=Europe%2FParis"));
    }
}
