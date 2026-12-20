//! `gads_get_policy_issues`: no row cap, full output.

use crate::gaql;
use crate::metrics::i64_of;
use crate::transport::results_from_chunks;
use activemind_utils::Error;
use serde_json::{json, Map, Value};

use activemind_utils::tool::Tool;

use crate::AdsContext;

/// Formats policy topics: in the REST JSON a zero enum is omitted, so a missing or "UNSPECIFIED"
/// `type` → "UNKNOWN". Empty/missing `topic` → "N/A".
fn format_policy_topics(entries: &Value) -> Value {
    let Some(items) = entries.as_array() else {
        return json!([]);
    };
    Value::Array(
        items
            .iter()
            .map(|entry| {
                let topic_type = match entry["type"].as_str() {
                    Some("UNSPECIFIED") | None => "UNKNOWN",
                    Some(name) => name,
                };
                let topic_name = match entry["topic"].as_str() {
                    Some(t) if !t.is_empty() => t,
                    _ => "N/A",
                };
                json!({
                    "type": topic_type,
                    "topic": topic_name,
                })
            })
            .collect(),
    )
}

/// Formats a policy issue (the key insertion order is part of the output).
fn format_policy_issue(row: &Value) -> Value {
    let ad = &row["adGroupAd"]["ad"];
    let ps = &row["adGroupAd"]["policySummary"];
    // Enums: missing/UNSPECIFIED → "UNKNOWN".
    let enum_or_unknown = |v: &Value| match v.as_str() {
        Some("UNSPECIFIED") | None => "UNKNOWN".to_string(),
        Some(name) => name.to_string(),
    };

    let mut result = Map::new();
    result.insert("ad_id".into(), json!(i64_of(&ad["id"]).to_string()));
    // REST field "type"
    result.insert("ad_type".into(), json!(ad["type"].as_str().unwrap_or("")));
    result.insert(
        "campaign_name".into(),
        json!(row["campaign"]["name"].as_str().unwrap_or("")),
    );
    result.insert(
        "campaign_id".into(),
        json!(i64_of(&row["campaign"]["id"]).to_string()),
    );
    result.insert(
        "ad_group_name".into(),
        json!(row["adGroup"]["name"].as_str().unwrap_or("")),
    );
    result.insert(
        "final_urls".into(),
        ad["finalUrls"]
            .as_array()
            .cloned()
            .map(Value::Array)
            .unwrap_or(json!([])),
    );
    result.insert(
        "review_status".into(),
        json!(enum_or_unknown(&ps["reviewStatus"])),
    );
    result.insert(
        "approval_status".into(),
        json!(enum_or_unknown(&ps["approvalStatus"])),
    );
    result.insert(
        "policy_topics".into(),
        format_policy_topics(&ps["policyTopicEntries"]),
    );
    Value::Object(result)
}

fn handler<C: AdsContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    let status = gaql::validate_campaign_status_filter(args["campaign_status"].as_str())?;
    let customer_id = gaql::clean_customer_id(args["customer_id"].as_str().unwrap_or(""));
    if customer_id.is_empty() {
        return Err(Error::invalid("missing customer_id"));
    }
    let status_clause = ctx.campaign_status_clause(status.as_deref());

    let gaql_query = format!(
        "SELECT ad_group_ad.ad.id, ad_group_ad.ad.type, ad_group_ad.ad.final_urls, \
         ad_group_ad.policy_summary.review_status, \
         ad_group_ad.policy_summary.approval_status, \
         ad_group_ad.policy_summary.policy_topic_entries, \
         ad_group.name, campaign.name, campaign.id \
         FROM ad_group_ad \
         WHERE ad_group_ad.policy_summary.approval_status != 'APPROVED' \
         AND {status_clause} AND ad_group_ad.status != 'REMOVED'"
    );
    let rows = results_from_chunks(&ctx.ads().search_stream(&customer_id, &gaql_query)?)?;
    let issues: Vec<Value> = rows.iter().map(format_policy_issue).collect();

    Ok(json!({
        "customer_id": customer_id,
        "total_issues": issues.len(),
        "issues": issues,
    }))
}

pub fn tools<C: AdsContext>() -> Vec<Tool<C>> {
    vec![Tool {
        name: "gads_get_policy_issues",
        description: "Active policy violations on ads. campaign_status: ENABLED | ENABLED_AND_PAUSED (default). Returns JSON with disapproved ads and their policy violations.",
        input_schema: || {
            json!({
                "type": "object",
                "properties": {
                    "customer_id": { "type": "string", "description": "Account ID without dashes" },
                    "campaign_status": { "type": ["string", "null"], "description": "ENABLED | ENABLED_AND_PAUSED (default)" }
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
    use std::sync::Arc;

    struct Stub(Value);
    impl AdsTransport for Stub {
        fn search_stream(&self, _c: &str, _g: &str) -> Result<Value, Error> {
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

    #[test]
    fn shape_issue_complete() {
        let body = json!([{ "results": [{
            "adGroupAd": {
                "ad": {
                    "id": "42",
                    "type": "RESPONSIVE_SEARCH_AD",
                    "finalUrls": ["https://example.com/"]
                },
                "policySummary": {
                    "reviewStatus": "REVIEWED",
                    "approvalStatus": "DISAPPROVED",
                    "policyTopicEntries": [
                        { "type": "PROHIBITED", "topic": "DANGEROUS_PRODUCTS" },
                        { "type": "LIMITED" }
                    ]
                }
            },
            "adGroup": { "name": "AG" },
            "campaign": { "id": "9", "name": "C" }
        }] }]);
        let c = ctx(body);
        let out = handler(&c, &json!({"customer_id": "123-456-7890"})).unwrap();
        assert_eq!(out["customer_id"], "1234567890");
        assert_eq!(out["total_issues"], 1);
        let issue = &out["issues"][0];
        assert_eq!(issue["ad_id"], "42");
        assert_eq!(issue["ad_type"], "RESPONSIVE_SEARCH_AD");
        assert_eq!(issue["campaign_name"], "C");
        assert_eq!(issue["campaign_id"], "9");
        assert_eq!(issue["ad_group_name"], "AG");
        assert_eq!(issue["final_urls"], json!(["https://example.com/"]));
        assert_eq!(issue["review_status"], "REVIEWED");
        assert_eq!(issue["approval_status"], "DISAPPROVED");
        assert_eq!(issue["policy_topics"][0]["type"], "PROHIBITED");
        assert_eq!(issue["policy_topics"][0]["topic"], "DANGEROUS_PRODUCTS");
        // missing topic → "N/A"
        assert_eq!(issue["policy_topics"][1]["topic"], "N/A");
        // key order of the output object
        let keys: Vec<_> = issue.as_object().unwrap().keys().cloned().collect();
        assert_eq!(
            keys,
            vec![
                "ad_id",
                "ad_type",
                "campaign_name",
                "campaign_id",
                "ad_group_name",
                "final_urls",
                "review_status",
                "approval_status",
                "policy_topics"
            ]
        );
    }

    #[test]
    fn fallback_unknown_and_lists_empty() {
        // policySummary without explicit statuses + no finalUrls/topics: enums → "UNKNOWN", lists →
        // [].
        let body = json!([{ "results": [{
            "adGroupAd": {
                "ad": { "id": "7", "type": "IMAGE_AD" },
                "policySummary": {}
            },
            "adGroup": { "name": "AG" },
            "campaign": { "id": "1", "name": "C" }
        }] }]);
        let c = ctx(body);
        let out = handler(&c, &json!({"customer_id": "1"})).unwrap();
        let issue = &out["issues"][0];
        assert_eq!(issue["review_status"], "UNKNOWN");
        assert_eq!(issue["approval_status"], "UNKNOWN");
        assert_eq!(issue["final_urls"], json!([]));
        assert_eq!(issue["policy_topics"], json!([]));
    }

    #[test]
    fn no_violation() {
        let c = ctx(json!([]));
        let out = handler(&c, &json!({"customer_id": "1"})).unwrap();
        assert_eq!(out["total_issues"], 0);
        assert_eq!(out["issues"], json!([]));
    }

    #[test]
    fn campaign_status_invalid() {
        let c = ctx(json!([]));
        let err = handler(
            &c,
            &json!({"customer_id": "1", "campaign_status": "PAUSED"}),
        )
        .unwrap_err();
        assert!(err.message.contains("invalid campaign_status"));
    }
}
