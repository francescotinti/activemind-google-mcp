//! `gads_list_recommendations` — arguments `types`/`include_dismissed`/`limit=50`; NO
//! `compact` parameter is exposed → the output is always compact, so `resource_name` is NEVER
//! emitted; no result cap.
//!
//! Quirks kept on purpose for output compatibility:
//! - `impact_base`/`impact_potential` are ALWAYS the full zeroed object, even when `impact` is
//!   missing (a missing sub-message is formatted as its default);
//! - fallback without the impact fields when Google answers the FULL query with its
//!   `UNRECOGNIZED_FIELD` query error (decided on Google's code, see
//!   `is_impact_field_error`): the impact fields are all the FULL query adds;
//! - unknown `types` are NOT filtered out: the literal filter is applied as given;
//! - `type` enum missing in REST → "UNSPECIFIED" (the name of the default value).

use crate::gaql;
use crate::metrics::i64_of;
use crate::transport::results_from_chunks;
use activemind_utils::Error;
use serde_json::{json, Map, Value};

use activemind_utils::tool::Tool;

use crate::AdsContext;

/// The FULL query (whitespace is significant). The `recommendation.impact.*` sub-fields
/// are not selectable (UNRECOGNIZED_FIELD) — the whole message is selected.
const GAQL_RECOMMENDATIONS_FULL: &str = "SELECT
        recommendation.resource_name,
        recommendation.type,
        recommendation.dismissed,
        recommendation.campaign,
        recommendation.ad_group,
        recommendation.impact
    FROM recommendation";

/// The MINIMAL query, without the impact fields.
const GAQL_RECOMMENDATIONS_MINIMAL: &str = "SELECT
        recommendation.resource_name,
        recommendation.type,
        recommendation.dismissed,
        recommendation.campaign,
        recommendation.ad_group
    FROM recommendation";

/// Some accounts do not expose the impact fields: Google then answers the FULL
/// query with its `UNRECOGNIZED_FIELD` query error → retry without them. The
/// decision reads Google's own code, never the message; the FULL query differs
/// from the minimal one only by the impact fields, so a field unknown for any
/// other reason fails the retry too and is returned as it is.
fn is_impact_field_error(err: &Error) -> bool {
    crate::error::has_google_code(err.detail.as_ref(), "query_error", "UNRECOGNIZED_FIELD")
}

/// Builds the query: WHERE/AND with fixed whitespace + LIMIT.
fn build_gaql(base: &str, where_clauses: &[String], limit: i64) -> String {
    let mut gaql_text = base.to_string();
    if !where_clauses.is_empty() {
        gaql_text.push_str("\n    WHERE ");
        gaql_text.push_str(&where_clauses.join("\n      AND "));
    }
    gaql_text.push_str(&format!("\n    LIMIT {limit}"));
    gaql_text
}

/// Trailing numeric ID after `segment/` in a resource name.
fn parse_resource_id(resource_name: &str, segment: &str) -> Option<String> {
    if resource_name.is_empty() {
        return None;
    }
    let marker = format!("{segment}/");
    let idx = resource_name.find(&marker)?;
    let tail = &resource_name[idx + marker.len()..];
    Some(match tail.find('/') {
        Some(end) => tail[..end].to_string(),
        None => tail.to_string(),
    })
}

/// Formats the metrics with their defaults: full object, zeros when the fields (or
/// the whole object) are missing in REST.
fn format_metrics(metrics: &Value) -> Value {
    let mut out = Map::new();
    out.insert("impressions".into(), json!(i64_of(&metrics["impressions"])));
    out.insert("clicks".into(), json!(i64_of(&metrics["clicks"])));
    out.insert("cost_micros".into(), json!(i64_of(&metrics["costMicros"])));
    out.insert(
        "conversions".into(),
        json!(metrics["conversions"].as_f64().unwrap_or(0.0)),
    );
    Value::Object(out)
}

/// Formats one recommendation in compact form (key order is part of the output
/// contract; `resource_name` omitted because compact).
fn format_recommendation(row: &Value) -> Value {
    let rec = &row["recommendation"];
    let rec_type = rec["type"].as_str().unwrap_or("UNSPECIFIED");
    let resource_name = rec["resourceName"].as_str().unwrap_or("");

    let rec_id_marker = "/recommendations/";
    let rec_id: Value = match resource_name.find(rec_id_marker) {
        Some(pos) => json!(&resource_name[pos + rec_id_marker.len()..]),
        None => Value::Null,
    };
    let campaign_id = parse_resource_id(rec["campaign"].as_str().unwrap_or(""), "campaigns");
    let adgroup_id = parse_resource_id(rec["adGroup"].as_str().unwrap_or(""), "adGroups");

    let mut out = Map::new();
    out.insert("recommendation_id".into(), rec_id);
    out.insert("type".into(), json!(rec_type));
    out.insert(
        "dismissed".into(),
        json!(rec["dismissed"].as_bool().unwrap_or(false)),
    );
    out.insert("related_campaign_id".into(), json!(campaign_id));
    out.insert("related_adgroup_id".into(), json!(adgroup_id));
    out.insert(
        "impact_base".into(),
        format_metrics(&rec["impact"]["baseMetrics"]),
    );
    out.insert(
        "impact_potential".into(),
        format_metrics(&rec["impact"]["potentialMetrics"]),
    );
    Value::Object(out)
}

fn handler<C: AdsContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    let customer_id = gaql::clean_customer_id(args["customer_id"].as_str().unwrap_or(""));
    if customer_id.is_empty() {
        return Err(Error::invalid("missing customer_id"));
    }
    let limit = args["limit"].as_i64().unwrap_or(50); // default limit
    if limit <= 0 {
        return Err(Error::invalid("limit must be > 0"));
    }
    let include_dismissed = args["include_dismissed"].as_bool().unwrap_or(false);

    let mut where_clauses: Vec<String> = Vec::new();
    if !include_dismissed {
        where_clauses.push("recommendation.dismissed = FALSE".into());
    }
    if let Some(types) = args["types"].as_array() {
        let normalized: Vec<String> = types
            .iter()
            .filter_map(Value::as_str)
            .map(|t| t.trim().to_uppercase())
            .filter(|t| !t.is_empty())
            .map(|t| gaql::enum_name(&t, "types"))
            .collect::<Result<_, _>>()?;
        if !normalized.is_empty() {
            let joined = normalized
                .iter()
                .map(|t| format!("'{t}'"))
                .collect::<Vec<_>>()
                .join(", ");
            where_clauses.push(format!("recommendation.type IN ({joined})"));
        }
    }

    let mut impact_fields_dropped = false;
    let rows = match ctx.ads().search_stream(
        &customer_id,
        &build_gaql(GAQL_RECOMMENDATIONS_FULL, &where_clauses, limit),
    ) {
        Ok(body) => results_from_chunks(&body)?,
        Err(exc) => {
            if !is_impact_field_error(&exc) {
                return Err(exc);
            }
            impact_fields_dropped = true;
            results_from_chunks(&ctx.ads().search_stream(
                &customer_id,
                &build_gaql(GAQL_RECOMMENDATIONS_MINIMAL, &where_clauses, limit),
            )?)?
        }
    };

    let formatted: Vec<Value> = rows.iter().map(format_recommendation).collect();
    Ok(json!({
        "customer_id": customer_id,
        "total": formatted.len(),
        "recommendations": formatted,
        "impact_fields_available": !impact_fields_dropped,
    }))
}

pub fn tools<C: AdsContext>() -> Vec<Tool<C>> {
    vec![Tool {
        name: "gads_list_recommendations",
        description: "Lists the automatic Google Ads recommendations (Recommendation API). types: optional list of types (uppercase) to filter by: KEYWORD | KEYWORD_MATCH_TYPE | RESPONSIVE_SEARCH_AD_ASSET | CALLOUT_EXTENSION | SITELINK_EXTENSION | TARGET_ROAS_OPT_IN | MAXIMIZE_CONVERSIONS_OPT_IN | ENHANCED_CPC_OPT_IN | USE_BROAD_MATCH_KEYWORD | CAMPAIGN_BUDGET | TEXT_AD | ... include_dismissed=true includes dismissed recommendations (default false). limit: max recommendations returned, default 50. Returns JSON with recommendation_id, type, dismissed, related_campaign_id, related_adgroup_id and estimated impact (impact_base / impact_potential).",
        input_schema: || {
            json!({
                "type": "object",
                "properties": {
                    "customer_id": { "type": "string", "description": "Account ID without dashes, e.g. 1234567890" },
                    "types": { "type": ["array", "null"], "items": { "type": "string" } },
                    "include_dismissed": { "type": "boolean", "default": false },
                    "limit": { "type": "integer", "default": 50 }
                },
                "required": ["customer_id"]
            })
        },
        handler,
        cap: None,
        row_sink: None,
    }]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::AdsTransport;
    use crate::Context;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    /// Sequential stub: one response (or error) per call, records the GAQL texts.
    struct SeqStub(Vec<Result<Value, Error>>, AtomicUsize, Mutex<Vec<String>>);
    impl AdsTransport for SeqStub {
        fn search_stream(&self, _cid: &str, gaql: &str) -> Result<Value, Error> {
            self.2.lock().unwrap().push(gaql.to_string());
            let i = self.1.fetch_add(1, Ordering::SeqCst);
            self.0
                .get(i)
                .cloned()
                .unwrap_or_else(|| Err("stub exhausted".into()))
        }
        fn post(&self, _p: &str, _b: &Value) -> Result<Value, Error> {
            unimplemented!()
        }
        fn get(&self, _p: &str) -> Result<Value, Error> {
            unimplemented!()
        }
    }

    fn ctx(responses: Vec<Result<Value, Error>>) -> (Context, Arc<SeqStub>) {
        let stub = Arc::new(SeqStub(responses, AtomicUsize::new(0), Mutex::new(vec![])));
        let mut c = Context::new(stub.clone());
        c.today = Arc::new(|| chrono::NaiveDate::from_ymd_opt(2026, 8, 18).unwrap());
        (c, stub)
    }

    fn chunks(rows: Vec<Value>) -> Value {
        json!([{ "results": rows }])
    }

    fn rec_row() -> Value {
        json!({
            "recommendation": {
                "resourceName": "customers/123/recommendations/abc-42",
                "type": "CAMPAIGN_BUDGET",
                "dismissed": true,
                "campaign": "customers/123/campaigns/777",
                "adGroup": "customers/123/adGroups/888",
                "impact": {
                    "baseMetrics": {
                        "impressions": "100", "clicks": "10",
                        "costMicros": "5000000", "conversions": 2.5
                    },
                    "potentialMetrics": {
                        "impressions": "150", "clicks": "20",
                        "costMicros": "7000000", "conversions": 4.0
                    }
                }
            }
        })
    }

    #[test]
    fn shape_and_order_keys() {
        let (c, stub) = ctx(vec![Ok(chunks(vec![rec_row()]))]);
        let out = handler(&c, &json!({"customer_id": "1"})).unwrap();
        assert_eq!(out["customer_id"], "1");
        assert_eq!(out["total"], 1);
        assert_eq!(out["impact_fields_available"], true);
        let rec = &out["recommendations"][0];
        assert_eq!(rec["recommendation_id"], "abc-42");
        assert_eq!(rec["type"], "CAMPAIGN_BUDGET");
        assert_eq!(rec["dismissed"], true);
        assert_eq!(rec["related_campaign_id"], "777");
        assert_eq!(rec["related_adgroup_id"], "888");
        assert_eq!(rec["impact_base"]["cost_micros"], 5000000);
        assert_eq!(rec["impact_base"]["conversions"], 2.5);
        assert_eq!(rec["impact_potential"]["impressions"], 150);
        // always compact: resource_name NEVER emitted
        assert!(rec.get("resource_name").is_none());
        let keys: Vec<&String> = rec.as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            [
                "recommendation_id",
                "type",
                "dismissed",
                "related_campaign_id",
                "related_adgroup_id",
                "impact_base",
                "impact_potential"
            ]
        );
        // top-level key order is part of the output contract
        let top: Vec<&String> = out.as_object().unwrap().keys().collect();
        assert_eq!(
            top,
            [
                "customer_id",
                "total",
                "recommendations",
                "impact_fields_available"
            ]
        );
        // default GAQL: dismissed = FALSE + LIMIT 50, fixed whitespace
        let gaqls = stub.2.lock().unwrap();
        let expected = format!(
            "{GAQL_RECOMMENDATIONS_FULL}\n    WHERE recommendation.dismissed = FALSE\n    LIMIT 50"
        );
        assert_eq!(gaqls[0], expected);
    }

    #[test]
    fn types_normalized_and_include_dismissed() {
        let (c, stub) = ctx(vec![Ok(chunks(vec![]))]);
        let out = handler(
            &c,
            &json!({"customer_id": "1", "include_dismissed": true,
                     "types": [" keyword ", "", "campaign_budget"], "limit": 7}),
        )
        .unwrap();
        assert_eq!(out["total"], 0);
        let gaqls = stub.2.lock().unwrap();
        assert!(!gaqls[0].contains("dismissed = FALSE"));
        assert!(
            gaqls[0].contains("\n    WHERE recommendation.type IN ('KEYWORD', 'CAMPAIGN_BUDGET')")
        );
        assert!(gaqls[0].ends_with("\n    LIMIT 7"));
    }

    #[test]
    fn limit_not_positive_error_identical() {
        let (c, _) = ctx(vec![]);
        let err = handler(&c, &json!({"customer_id": "1", "limit": 0})).unwrap_err();
        assert_eq!(err, "limit must be > 0");
    }

    /// An error as the transport builds it from Google's answer.
    fn google_query_error(code: &str) -> Error {
        Error::invalid("Google Ads API HTTP 400 Bad Request").with_detail(Some(json!({
            "source": "google_ads_api",
            "errors": [{ "error_code_type": "query_error", "error_code": code }],
        })))
    }

    #[test]
    fn fallback_on_error_fields_impact() {
        let (c, stub) = ctx(vec![
            Err(google_query_error("UNRECOGNIZED_FIELD")),
            Ok(chunks(vec![json!({
                "recommendation": {
                    "resourceName": "customers/1/recommendations/9",
                    "type": "KEYWORD"
                }
            })])),
        ]);
        let out = handler(&c, &json!({"customer_id": "1"})).unwrap();
        assert_eq!(out["impact_fields_available"], false);
        let rec = &out["recommendations"][0];
        assert_eq!(rec["recommendation_id"], "9");
        // default quirk: full zeroed impact object even without impact
        assert_eq!(
            rec["impact_base"],
            json!({"impressions": 0, "clicks": 0, "cost_micros": 0, "conversions": 0.0})
        );
        assert_eq!(rec["related_campaign_id"], Value::Null);
        let gaqls = stub.2.lock().unwrap();
        assert_eq!(gaqls.len(), 2);
        assert!(gaqls[0].contains("recommendation.impact"));
        assert!(!gaqls[0].contains("impact.base_metrics")); // whole message selected
        assert!(!gaqls[1].contains("impact"));
    }

    #[test]
    fn error_not_impact_propagated() {
        let (c, stub) = ctx(vec![Err(
            "Google Ads API HTTP 403: PERMISSION_DENIED".into()
        )]);
        let err = handler(&c, &json!({"customer_id": "1"})).unwrap_err();
        assert_eq!(err, "Google Ads API HTTP 403: PERMISSION_DENIED");
        assert_eq!(stub.2.lock().unwrap().len(), 1); // no retry
    }

    #[test]
    fn fields_missing_and_resource_name_odd() {
        let (c, _) = ctx(vec![Ok(chunks(vec![json!({
            "recommendation": { "resourceName": "without-marker", "type": "TEXT_AD" }
        })]))]);
        let out = handler(&c, &json!({"customer_id": "123-456-7890"})).unwrap();
        assert_eq!(out["customer_id"], "1234567890");
        let rec = &out["recommendations"][0];
        assert_eq!(rec["recommendation_id"], Value::Null);
        assert_eq!(rec["dismissed"], false);
        assert_eq!(rec["related_campaign_id"], Value::Null);
        assert_eq!(rec["related_adgroup_id"], Value::Null);
    }

    #[test]
    fn is_impact_field_error_reads_the_code_of_google_never_the_text() {
        assert!(is_impact_field_error(&google_query_error(
            "UNRECOGNIZED_FIELD"
        )));
        assert!(!is_impact_field_error(&google_query_error("BAD_NUMBER")));
        // The same words without Google's code decide nothing.
        assert!(!is_impact_field_error(&Error::invalid(
            "UNRECOGNIZED_FIELD on recommendation.impact.base_metrics.clicks"
        )));
    }
}
