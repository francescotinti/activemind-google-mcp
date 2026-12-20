//! `gads_list_shared_sets` + `gads_list_shared_set_criteria` +
//! `gads_list_campaign_shared_sets`: the read side of shared sets.
//! Mutations (create/delete/add/remove/attach/detach/ensure) are not part
//! of this module.
//!
//! REST naming: the type of a shared set / shared criterion is the "type" field.

use crate::gaql;
use crate::metrics::i64_of;
use crate::transport::results_from_chunks;
use activemind_utils::Error;
use serde_json::{json, Value};

use activemind_utils::tool::Tool;

use crate::AdsContext;

/// Default row limit (`limit` is not exposed as a parameter).
const DEFAULT_LIMIT: i64 = 200;

use activemind_utils::pyish::enum_name;

fn list_shared_sets_handler<C: AdsContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    let customer_id = gaql::clean_customer_id(args["customer_id"].as_str().unwrap_or(""));
    if customer_id.is_empty() {
        return Err(Error::invalid("missing customer_id"));
    }

    let query = format!(
        "SELECT shared_set.id, shared_set.name, shared_set.type, \
         shared_set.status, shared_set.member_count, shared_set.reference_count \
         FROM shared_set \
         WHERE shared_set.status != 'REMOVED' \
         LIMIT {DEFAULT_LIMIT}"
    );
    let rows = results_from_chunks(&ctx.ads().search_stream(&customer_id, &query)?)?;

    let shared_sets: Vec<Value> = rows
        .iter()
        .map(|row| {
            let ss = &row["sharedSet"];
            json!({
                "id": i64_of(&ss["id"]).to_string(),
                "name": ss["name"].as_str().unwrap_or(""),
                "type": enum_name(&ss["type"]),
                "status": enum_name(&ss["status"]),
                "member_count": i64_of(&ss["memberCount"]),
                "reference_count": i64_of(&ss["referenceCount"]),
            })
        })
        .collect();

    Ok(json!({ "shared_sets": shared_sets }))
}

fn list_shared_set_criteria_handler<C: AdsContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    let customer_id = gaql::clean_customer_id(args["customer_id"].as_str().unwrap_or(""));
    if customer_id.is_empty() {
        return Err(Error::invalid("missing customer_id"));
    }
    let shared_set_id = gaql::numeric_id(
        args["shared_set_id"].as_str().unwrap_or(""),
        "shared_set_id",
    )?;

    let query = format!(
        "SELECT shared_criterion.criterion_id, shared_criterion.keyword.text, \
         shared_criterion.keyword.match_type, shared_criterion.type \
         FROM shared_criterion \
         WHERE shared_criterion.shared_set = \
         'customers/{customer_id}/sharedSets/{shared_set_id}' \
         LIMIT {DEFAULT_LIMIT}"
    );
    let rows = results_from_chunks(&ctx.ads().search_stream(&customer_id, &query)?)?;

    let criteria: Vec<Value> = rows
        .iter()
        .map(|row| {
            let sc = &row["sharedCriterion"];
            let keyword = &sc["keyword"];
            // keyword message missing in REST (e.g. a non-keyword criterion)
            // → match_type ""; present but with matchType unset → "UNSPECIFIED".
            // Kept for output compatibility.
            let match_type = if keyword.is_object() {
                enum_name(&keyword["matchType"])
            } else {
                ""
            };
            json!({
                "criterion_id": i64_of(&sc["criterionId"]).to_string(),
                "keyword_text": keyword["text"].as_str().unwrap_or(""),
                "match_type": match_type,
                "type": enum_name(&sc["type"]),
            })
        })
        .collect();

    Ok(json!({
        "shared_set_id": shared_set_id,
        "criteria": criteria,
    }))
}

fn list_campaign_shared_sets_handler<C: AdsContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    let customer_id = gaql::clean_customer_id(args["customer_id"].as_str().unwrap_or(""));
    if customer_id.is_empty() {
        return Err(Error::invalid("missing customer_id"));
    }

    let mut where_clause = String::from("campaign_shared_set.status != 'REMOVED'");
    if let Some(cid) = args["campaign_id"].as_str() {
        if !cid.is_empty() {
            // campaign_id must parse as an integer (error message included).
            let n: i64 = cid.trim().parse().map_err(|_| {
                Error::invalid(format!("invalid literal for int() with base 10: '{cid}'"))
            })?;
            where_clause.push_str(&format!(" AND campaign.id = {n}"));
        }
    }

    let query = format!(
        "SELECT campaign_shared_set.campaign, campaign_shared_set.shared_set, \
         campaign_shared_set.status, campaign.id, campaign.name, \
         shared_set.id, shared_set.name, shared_set.type \
         FROM campaign_shared_set \
         WHERE {where_clause} \
         LIMIT {DEFAULT_LIMIT}"
    );
    let rows = results_from_chunks(&ctx.ads().search_stream(&customer_id, &query)?)?;

    let associations: Vec<Value> = rows
        .iter()
        .map(|row| {
            let css = &row["campaignSharedSet"];
            let campaign = &row["campaign"];
            let shared_set = &row["sharedSet"];
            json!({
                "campaign_id": i64_of(&campaign["id"]).to_string(),
                "campaign_name": campaign["name"].as_str().unwrap_or(""),
                "shared_set_id": i64_of(&shared_set["id"]).to_string(),
                "shared_set_name": shared_set["name"].as_str().unwrap_or(""),
                "shared_set_type": enum_name(&shared_set["type"]),
                "status": enum_name(&css["status"]),
            })
        })
        .collect();

    Ok(json!({ "associations": associations }))
}

pub fn tools<C: AdsContext>() -> Vec<Tool<C>> {
    vec![
        Tool {
            name: "gads_list_shared_sets",
            description: "Lists all the shared negative lists active on the account: id, name, type, status, member_count, reference_count.",
            input_schema: || {
                json!({
                    "type": "object",
                    "properties": {
                        "customer_id": { "type": "string", "description": "Account ID without dashes" }
                    },
                    "required": ["customer_id"]
                })
            },
            handler: list_shared_sets_handler,
            cap: None,
            row_sink: None,
        },
        Tool {
            name: "gads_list_shared_set_criteria",
            description: "Lists the criteria (keywords) in a shared list: criterion_id, keyword_text, match_type, type.",
            input_schema: || {
                json!({
                    "type": "object",
                    "properties": {
                        "customer_id": { "type": "string", "description": "Account ID without dashes" },
                        "shared_set_id": { "type": "string", "description": "ID of the shared list" }
                    },
                    "required": ["customer_id", "shared_set_id"]
                })
            },
            handler: list_shared_set_criteria_handler,
            cap: None,
            row_sink: None,
        },
        Tool {
            name: "gads_list_campaign_shared_sets",
            description: "Lists the campaign-shared list associations (campaign_id, campaign_name, shared_set_id, shared_set_name, shared_set_type, status); campaign_id optional, to filter on one campaign.",
            input_schema: || {
                json!({
                    "type": "object",
                    "properties": {
                        "customer_id": { "type": "string", "description": "Account ID without dashes" },
                        "campaign_id": { "type": ["string", "null"], "description": "Filter by campaign" }
                    },
                    "required": ["customer_id"]
                })
            },
            handler: list_campaign_shared_sets_handler,
            cap: None,
            row_sink: None,
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::AdsTransport;
    use crate::Context;
    use std::sync::{Arc, Mutex};

    struct Stub {
        body: Value,
        last_query: Mutex<String>,
    }
    impl AdsTransport for Stub {
        fn search_stream(&self, _c: &str, g: &str) -> Result<Value, Error> {
            *self.last_query.lock().unwrap() = g.to_string();
            Ok(self.body.clone())
        }
        fn post(&self, _p: &str, _b: &Value) -> Result<Value, Error> {
            unimplemented!()
        }
        fn get(&self, _p: &str) -> Result<Value, Error> {
            unimplemented!()
        }
    }

    fn ctx_with(rows: Vec<Value>) -> (Context, Arc<Stub>) {
        let stub = Arc::new(Stub {
            body: json!([{ "results": rows }]),
            last_query: Mutex::new(String::new()),
        });
        (Context::new(stub.clone()), stub)
    }

    #[test]
    fn shared_sets_shape() {
        let (c, stub) = ctx_with(vec![json!({ "sharedSet": {
            "id": "700", "name": "Global negatives", "type": "NEGATIVE_KEYWORDS",
            "status": "ENABLED", "memberCount": "12", "referenceCount": "3"
        }})]);
        let out = list_shared_sets_handler(&c, &json!({"customer_id": "1"})).unwrap();
        let ss = &out["shared_sets"][0];
        assert_eq!(ss["id"], "700");
        assert_eq!(ss["name"], "Global negatives");
        assert_eq!(ss["type"], "NEGATIVE_KEYWORDS");
        assert_eq!(ss["member_count"], 12);
        assert_eq!(ss["reference_count"], 3);
        let q = stub.last_query.lock().unwrap().clone();
        assert!(q.contains("shared_set.status != 'REMOVED'"));
        assert!(q.ends_with("LIMIT 200"));
    }

    #[test]
    fn shared_sets_missing_counts_as_zero() {
        let (c, _) = ctx_with(vec![json!({ "sharedSet": {
            "id": "701", "name": "Empty", "type": "NEGATIVE_KEYWORDS", "status": "ENABLED"
        }})]);
        let out = list_shared_sets_handler(&c, &json!({"customer_id": "1"})).unwrap();
        assert_eq!(out["shared_sets"][0]["member_count"], 0);
        assert_eq!(out["shared_sets"][0]["reference_count"], 0);
    }

    #[test]
    fn criteria_shape_and_resource_name() {
        let (c, stub) = ctx_with(vec![json!({ "sharedCriterion": {
            "criterionId": "888", "type": "KEYWORD",
            "keyword": { "text": "free", "matchType": "PHRASE" }
        }})]);
        let out = list_shared_set_criteria_handler(
            &c,
            &json!({"customer_id": "1", "shared_set_id": "700"}),
        )
        .unwrap();
        assert_eq!(out["shared_set_id"], "700");
        let cr = &out["criteria"][0];
        assert_eq!(cr["criterion_id"], "888");
        assert_eq!(cr["keyword_text"], "free");
        assert_eq!(cr["match_type"], "PHRASE");
        assert_eq!(cr["type"], "KEYWORD");
        assert!(stub
            .last_query
            .lock()
            .unwrap()
            .contains("'customers/1/sharedSets/700'"));
    }

    #[test]
    fn criteria_keyword_missing_match_type_empty() {
        // keyword missing in REST → match_type "".
        let (c, _) = ctx_with(vec![json!({ "sharedCriterion": {
            "criterionId": "889", "type": "KEYWORD"
        }})]);
        let out = list_shared_set_criteria_handler(
            &c,
            &json!({"customer_id": "1", "shared_set_id": "700"}),
        )
        .unwrap();
        assert_eq!(out["criteria"][0]["keyword_text"], "");
        assert_eq!(out["criteria"][0]["match_type"], "");
    }

    #[test]
    fn criteria_keyword_present_match_type_unset() {
        // keyword present (text) but matchType unset →
        // name of the enum's zero value: "UNSPECIFIED".
        let (c, _) = ctx_with(vec![json!({ "sharedCriterion": {
            "criterionId": "890", "type": "KEYWORD",
            "keyword": { "text": "text only" }
        }})]);
        let out = list_shared_set_criteria_handler(
            &c,
            &json!({"customer_id": "1", "shared_set_id": "700"}),
        )
        .unwrap();
        assert_eq!(out["criteria"][0]["keyword_text"], "text only");
        assert_eq!(out["criteria"][0]["match_type"], "UNSPECIFIED");
    }

    #[test]
    fn campaign_shared_sets_filter_and_shape() {
        let (c, stub) = ctx_with(vec![json!({
            "campaignSharedSet": { "status": "ENABLED" },
            "campaign": { "id": "9", "name": "Brand" },
            "sharedSet": { "id": "700", "name": "Neg", "type": "NEGATIVE_KEYWORDS" }
        })]);
        let out =
            list_campaign_shared_sets_handler(&c, &json!({"customer_id": "1", "campaign_id": "9"}))
                .unwrap();
        let a = &out["associations"][0];
        assert_eq!(a["campaign_id"], "9");
        assert_eq!(a["campaign_name"], "Brand");
        assert_eq!(a["shared_set_id"], "700");
        assert_eq!(a["shared_set_type"], "NEGATIVE_KEYWORDS");
        assert_eq!(a["status"], "ENABLED");
        assert!(stub
            .last_query
            .lock()
            .unwrap()
            .contains("AND campaign.id = 9"));

        // no filter: only the status clause
        list_campaign_shared_sets_handler(&c, &json!({"customer_id": "1"})).unwrap();
        assert!(!stub.last_query.lock().unwrap().contains("campaign.id ="));
    }

    #[test]
    fn campaign_id_not_numeric_error_style_python() {
        let (c, _) = ctx_with(vec![]);
        let err = list_campaign_shared_sets_handler(
            &c,
            &json!({"customer_id": "1", "campaign_id": "abc"}),
        )
        .unwrap_err();
        assert_eq!(err, "invalid literal for int() with base 10: 'abc'");
    }
}
