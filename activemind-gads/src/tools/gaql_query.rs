//! `gads_gaql_query`: the read-only catch-all.
//!
//! Output contract:
//! - rows in snake_case (REST answers in camelCase → key conversion; values pass through as they
//!   are: int64 as strings, enums as strings);
//! - NO `LIMIT` injected into the GAQL: client-side cap after the fetch
//!   (`truncated`/`hard_cap_hit`, hard cap 1000);
//! - textual `advisory` on high-cardinality tables queried without a LIMIT clause.
//!
//! Read-only by construction: searchStream only runs GAQL (no mutation is possible through a
//! query), so there is no extra guard.

use activemind_utils::Error;
use serde_json::{json, Value};

use activemind_utils::tool::{RowSink, Tool};

use crate::AdsContext;

/// Hard cap on the rows returned to the caller, applied after the fetch.
const MAX_ROWS_HARD_CAP: usize = 1000;

const HIGH_CARDINALITY_TABLES: [&str; 7] = [
    "keyword_view",
    "ad_group_criterion",
    "search_term_view",
    "shopping_performance_view",
    "geographic_view",
    "user_location_view",
    "click_view",
];

/// Matches `\bLIMIT\s+\d+` case-insensitively (without the regex crate): boundary before LIMIT, at
/// least one space, at least one digit.
pub fn has_limit_clause(gaql: &str) -> bool {
    let bytes = gaql.as_bytes();
    let lower = gaql.to_ascii_lowercase();
    let mut from = 0;
    while let Some(pos) = lower[from..].find("limit") {
        let start = from + pos;
        let end = start + 5;
        let boundary_before =
            start == 0 || !(bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_');
        if boundary_before {
            let rest = &bytes[end..];
            let ws = rest.iter().take_while(|c| c.is_ascii_whitespace()).count();
            if ws > 0 && rest.get(ws).is_some_and(u8::is_ascii_digit) {
                return true;
            }
        }
        from = end;
    }
    false
}

/// High-cardinality advisory; the text is part of the output contract.
pub fn high_cardinality_advisory(gaql: &str) -> Option<String> {
    if has_limit_clause(gaql) {
        return None;
    }
    let upper = gaql.to_uppercase();
    for table in HIGH_CARDINALITY_TABLES {
        if upper.contains(&format!("FROM {}", table.to_uppercase())) {
            return Some(format!(
                "GAQL reads `{table}` (high-cardinality) without a LIMIT clause — \
                 the API fetch can return thousands of rows (latency + quota). \
                 Add `LIMIT N` to the query (the hard cap of {MAX_ROWS_HARD_CAP} rows \
                 applies only after the fetch)."
            ));
        }
    }
    None
}

pub use activemind_utils::keys::keys_to_snake;

/// Flattens the searchStream chunks into a list of snake_case rows.
pub fn rows_from_chunks(body: &Value) -> Result<Vec<Value>, Error> {
    Ok(crate::transport::results_from_chunks(body)?
        .iter()
        .map(keys_to_snake)
        .collect())
}

fn handler<C: AdsContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    // Normalization: dashes removed, then trimmed.
    let customer_id = args["customer_id"]
        .as_str()
        .unwrap_or("")
        .replace('-', "")
        .trim()
        .to_string();
    if customer_id.is_empty() {
        return Err(Error::invalid("missing customer_id"));
    }
    // Fail closed on a missing `gaql`: without this check a call with the wrong key (e.g. `query`)
    // would reach Google as an empty string and come back as "unexpected end of query", an error
    // that looks like a bug of the tool.
    let gaql = args["gaql"].as_str().unwrap_or("").trim();
    if gaql.is_empty() {
        let extra: Vec<&str> = args
            .as_object()
            .map(|m| {
                m.keys()
                    .filter(|k| !matches!(k.as_str(), "customer_id" | "gaql" | "limit"))
                    .map(String::as_str)
                    .collect()
            })
            .unwrap_or_default();
        let hint = if extra.is_empty() {
            String::new()
        } else {
            format!(" (unrecognized parameters: {})", extra.join(", "))
        };
        return Err(Error::invalid(format!(
            "missing or empty gaql: the GAQL query goes in the `gaql` parameter{hint}"
        )));
    }
    // Default 100; a host row cap replaces it when the caller passes no limit.
    let limit = args["limit"].as_u64().unwrap_or(100) as usize;
    let effective_limit = limit.clamp(1, MAX_ROWS_HARD_CAP);

    let advisory = high_cardinality_advisory(gaql);

    let body = ctx.ads().search_stream(&customer_id, gaql)?;
    let mut rows = rows_from_chunks(&body)?;
    let truncated = rows.len() > effective_limit;
    rows.truncate(effective_limit);
    let row_count = rows.len();

    Ok(json!({
        "rows": rows,
        "row_count": row_count,
        "truncated": truncated,
        "hard_cap_hit": effective_limit == MAX_ROWS_HARD_CAP && truncated,
        "advisory": advisory,
    }))
}

pub fn tools<C: AdsContext>() -> Vec<Tool<C>> {
    vec![Tool {
        name: "gads_gaql_query",
        description: "Runs arbitrary GAQL (read-only catch-all) on a Google Ads account. Read-only by construction (searchStream). Protobuf-style snake_case rows (int64 as string, micros NOT converted); LIMIT N recommended on high-cardinality tables. Above a threshold the rows are written to a CSV (sunk_to+preview). For recurring queries prefer the dedicated tool.",
        input_schema: || {
            json!({
                "type": "object",
                "properties": {
                    "customer_id": { "type": "string", "description": "Account ID (with or without dashes)" },
                    "gaql": { "type": "string", "description": "GAQL query" },
                    "limit": { "type": "integer", "description": "Post-fetch row cap. The host may apply a default when omitted; hard cap 1000" }
                },
                "required": ["customer_id", "gaql"]
            })
        },
        handler,
        cap: None, // the cap of gads_gaql_query acts on the default limit, not after the fact
        row_sink: Some(RowSink::auto("rows", "gaql", "query")),
    }]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::AdsTransport;
    use crate::Context;
    use std::sync::Arc;

    struct Stub(Value);
    impl AdsTransport for Stub {
        fn search_stream(&self, _cid: &str, _gaql: &str) -> Result<Value, Error> {
            Ok(self.0.clone())
        }
        fn post(&self, _p: &str, _b: &Value) -> Result<Value, Error> {
            unimplemented!()
        }
        fn get(&self, _p: &str) -> Result<Value, Error> {
            unimplemented!()
        }
    }

    fn ctx(body: Value) -> Context {
        Context::new(Arc::new(Stub(body)))
    }

    fn chunks(n: usize) -> Value {
        let results: Vec<Value> = (0..n)
            .map(|i| {
                json!({ "campaign": { "id": i.to_string(), "resourceName": "x" },
                             "metrics": { "costMicros": "12345" } })
            })
            .collect();
        json!([{ "results": results, "fieldMask": "campaign.id" }])
    }

    /// A transport that fails with the given code.
    struct Failing(activemind_utils::ErrorCode);
    impl AdsTransport for Failing {
        fn search_stream(&self, _cid: &str, _gaql: &str) -> Result<Value, Error> {
            Err(Error::new(self.0, "refused"))
        }
        fn post(&self, _p: &str, _b: &Value) -> Result<Value, Error> {
            unimplemented!()
        }
        fn get(&self, _p: &str) -> Result<Value, Error> {
            unimplemented!()
        }
    }

    /// The code is what callers decide on: it must leave the tool as the
    /// transport raised it, and a bad argument must say so.
    #[test]
    fn the_error_code_leaves_the_tool() {
        use crate::transport::UnconfiguredAds;
        use activemind_utils::ErrorCode;
        let args = json!({ "customer_id": "1234567890", "gaql": "SELECT campaign.id FROM campaign LIMIT 1" });
        let err = handler(&Context::new(Arc::new(UnconfiguredAds)), &args).unwrap_err();
        assert_eq!(err.code, ErrorCode::NotConnected, "{err}");
        for code in [ErrorCode::RateLimited, ErrorCode::PermissionDenied] {
            let err = handler(&Context::new(Arc::new(Failing(code))), &args).unwrap_err();
            assert_eq!(err.code, code, "{err}");
        }
        let err = handler(&ctx(chunks(1)), &json!({ "customer_id": "1234567890" })).unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidArgument, "{err}");
    }

    #[test]
    fn limit_clause_detection() {
        assert!(has_limit_clause("SELECT x FROM y LIMIT 10"));
        assert!(has_limit_clause("select x from y limit  7"));
        assert!(!has_limit_clause("SELECT x FROM y"));
        assert!(!has_limit_clause("SELECT unlimited FROM y")); // boundary
        assert!(!has_limit_clause(
            "SELECT x FROM y WHERE a = 'limit 5'".trim_end_matches(" 5'")
        )); // LIMIT without digits
    }

    #[test]
    fn advisory_only_on_high_card_without_limit() {
        assert!(high_cardinality_advisory("SELECT x FROM keyword_view").is_some());
        assert!(high_cardinality_advisory("SELECT x FROM keyword_view LIMIT 5").is_none());
        assert!(high_cardinality_advisory("SELECT x FROM campaign").is_none());
        let msg = high_cardinality_advisory("SELECT x FROM search_term_view").unwrap();
        assert!(msg.contains("`search_term_view`"));
        assert!(msg.contains("hard cap of 1000"));
    }

    #[test]
    fn keys_converted_in_snake_case() {
        let rows = rows_from_chunks(&chunks(1)).unwrap();
        assert_eq!(rows[0]["campaign"]["resource_name"], "x");
        assert_eq!(rows[0]["metrics"]["cost_micros"], "12345");
    }

    #[test]
    fn keyword_renames_proto_python() {
        // ad_group_criterion.type → type_ (and max/min): same output as MessageToDict.
        let v = keys_to_snake(&json!({"type": "KEYWORD", "max": "1", "min": "2",
                                       "maxCpcBidMicros": "10"}));
        assert_eq!(v["type_"], "KEYWORD");
        assert_eq!(v["max_"], "1");
        assert_eq!(v["min_"], "2");
        assert_eq!(v["max_cpc_bid_micros"], "10");
    }

    #[test]
    fn handler_shape_parity_python() {
        let c = ctx(chunks(2));
        let out = handler(
            &c,
            &json!({"customer_id": "123-4567890", "gaql": "SELECT campaign.id FROM campaign"}),
        )
        .unwrap();
        assert_eq!(out["row_count"], 2);
        assert_eq!(out["truncated"], false);
        assert_eq!(out["hard_cap_hit"], false);
        assert_eq!(out["advisory"], Value::Null);
        // key order of the output object (serde_json preserve_order)
        let keys: Vec<&String> = out.as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            ["rows", "row_count", "truncated", "hard_cap_hit", "advisory"]
        );
    }

    #[test]
    fn truncation_client_side_without_limit_injection() {
        let c = ctx(chunks(5));
        let out = handler(
            &c,
            &json!({"customer_id": "1", "gaql": "SELECT x FROM campaign", "limit": 3}),
        )
        .unwrap();
        assert_eq!(out["row_count"], 3);
        assert_eq!(out["truncated"], true);
        assert_eq!(out["hard_cap_hit"], false);
    }

    #[test]
    fn hard_cap_hit_at_1000() {
        let c = ctx(chunks(1001));
        let out = handler(
            &c,
            &json!({"customer_id": "1", "gaql": "SELECT x FROM campaign", "limit": 5000}),
        )
        .unwrap();
        assert_eq!(out["row_count"], 1000);
        assert_eq!(out["truncated"], true);
        assert_eq!(out["hard_cap_hit"], true);
    }

    #[test]
    fn handler_customer_id_missing() {
        let c = ctx(chunks(1));
        assert!(handler(&c, &json!({"gaql": "SELECT x FROM y"})).is_err());
    }

    #[test]
    fn handler_missing_gaql_fails_before_the_network() {
        // The stub transport always answers Ok: an Err here proves that the handler stops BEFORE
        // calling Google with the empty query.
        let c = ctx(chunks(1));
        let err = handler(&c, &json!({"customer_id": "1"})).unwrap_err();
        assert!(err.message.contains("missing or empty gaql"), "{err}");
        let err = handler(&c, &json!({"customer_id": "1", "gaql": "   "})).unwrap_err();
        assert!(err.message.contains("missing or empty gaql"), "{err}");
    }

    #[test]
    fn handler_gaql_under_a_wrong_key_names_the_parameter() {
        let c = ctx(chunks(1));
        let err = handler(
            &c,
            &json!({"customer_id": "1", "query": "SELECT customer.id FROM customer"}),
        )
        .unwrap_err();
        assert!(err.message.contains("`gaql`"), "{err}");
        assert!(err.message.contains("query"), "{err}");
    }
}
