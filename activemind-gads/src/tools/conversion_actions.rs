//! `gads_get_conversion_actions`: lists the conversion actions of an account.
//!
//! Enums: in REST an unset enum is missing, so the fallback here is "UNSPECIFIED".
//! `attribution_model_settings`/`tag_snippets`: an empty
//! message or an empty list → key omitted (in REST: object missing or empty, array missing).

use crate::gaql;
use crate::metrics::i64_of;
use crate::transport::results_from_chunks;
use activemind_utils::Error;
use serde_json::{json, Map, Value};

use activemind_utils::tool::Tool;

use crate::AdsContext;

use activemind_utils::pyish::enum_name;

/// Formats a conversion action.
fn format_action(row: &Value) -> Value {
    let ca = &row["conversionAction"];

    let mut result = Map::new();
    result.insert("id".into(), json!(i64_of(&ca["id"]).to_string()));
    result.insert("name".into(), json!(ca["name"].as_str().unwrap_or("")));
    result.insert("status".into(), json!(enum_name(&ca["status"])));
    result.insert("type".into(), json!(enum_name(&ca["type"])));
    result.insert("category".into(), json!(enum_name(&ca["category"])));
    result.insert(
        "counting_type".into(),
        json!(enum_name(&ca["countingType"])),
    );
    result.insert(
        "include_in_conversions".into(),
        json!(ca["includeInConversionsMetric"].as_bool().unwrap_or(false)),
    );

    // Attribution model (empty message → omitted)
    let ams = &ca["attributionModelSettings"];
    if ams.as_object().is_some_and(|o| !o.is_empty()) {
        result.insert(
            "attribution_model".into(),
            json!(enum_name(&ams["attributionModel"])),
        );
    }

    // Tag snippets (for diagnostics)
    if let Some(tag_snippets) = ca["tagSnippets"].as_array() {
        if !tag_snippets.is_empty() {
            let snippets: Vec<Value> = tag_snippets
                .iter()
                .map(|snippet| {
                    let mut s = Map::new();
                    s.insert("type".into(), json!(enum_name(&snippet["type"])));
                    s.insert(
                        "page_format".into(),
                        json!(enum_name(&snippet["pageFormat"])),
                    );
                    Value::Object(s)
                })
                .collect();
            result.insert("tag_snippets".into(), Value::Array(snippets));
        }
    }

    Value::Object(result)
}

fn handler<C: AdsContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    let customer_id = gaql::clean_customer_id(args["customer_id"].as_str().unwrap_or(""));
    if customer_id.is_empty() {
        return Err(Error::invalid("missing customer_id"));
    }
    let include_inactive = args["include_inactive"].as_bool().unwrap_or(false);

    let mut gaql_query = String::from(
        "SELECT conversion_action.id, conversion_action.name, \
         conversion_action.status, conversion_action.type, \
         conversion_action.category, conversion_action.counting_type, \
         conversion_action.attribution_model_settings.attribution_model, \
         conversion_action.tag_snippets, \
         conversion_action.include_in_conversions_metric FROM conversion_action",
    );
    if !include_inactive {
        gaql_query.push_str(" WHERE conversion_action.status = 'ENABLED'");
    }
    gaql_query.push_str(" ORDER BY conversion_action.name");

    let rows = results_from_chunks(&ctx.ads().search_stream(&customer_id, &gaql_query)?)?;

    let mut actions: Vec<Value> = Vec::new();
    let mut by_status: Map<String, Value> = Map::new();
    let mut by_type: Map<String, Value> = Map::new();
    let mut included_count: i64 = 0;

    for row in &rows {
        let formatted = format_action(row);

        let status = formatted["status"].as_str().unwrap_or("").to_string();
        let count = by_status.get(&status).and_then(Value::as_i64).unwrap_or(0);
        by_status.insert(status, json!(count + 1));

        let action_type = formatted["type"].as_str().unwrap_or("").to_string();
        let count = by_type
            .get(&action_type)
            .and_then(Value::as_i64)
            .unwrap_or(0);
        by_type.insert(action_type, json!(count + 1));

        if formatted["include_in_conversions"]
            .as_bool()
            .unwrap_or(false)
        {
            included_count += 1;
        }

        actions.push(formatted);
    }

    Ok(json!({
        "customer_id": customer_id,
        "total_actions": actions.len(),
        "included_in_conversions": included_count,
        "by_status": Value::Object(by_status),
        "by_type": Value::Object(by_type),
        "actions": actions,
    }))
}

pub fn tools<C: AdsContext>() -> Vec<Tool<C>> {
    vec![Tool {
        name: "gads_get_conversion_actions",
        description: "Lists the account's conversion actions for tracking diagnostics. include_inactive=true also includes HIDDEN and REMOVED (default: ENABLED only). Returns JSON with the list of conversion actions (id, name, status, type, category, counting_type, attribution_model, tag_snippets) and a summary by status/type.",
        input_schema: || {
            json!({
                "type": "object",
                "properties": {
                    "customer_id": { "type": "string", "description": "Account ID without dashes" },
                    "include_inactive": { "type": "boolean", "default": false, "description": "If true, also includes HIDDEN and REMOVED" }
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
    use std::sync::{Arc, Mutex};

    struct Stub(Value, Mutex<Vec<String>>);
    impl AdsTransport for Stub {
        fn search_stream(&self, _c: &str, gaql: &str) -> Result<Value, Error> {
            self.1.lock().unwrap().push(gaql.to_string());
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
        Context::new(Arc::new(Stub(body, Mutex::new(vec![]))))
    }

    fn chunks(rows: Vec<Value>) -> Value {
        json!([{ "results": rows }])
    }

    #[test]
    fn action_complete_order_keys() {
        let c = ctx(chunks(vec![json!({ "conversionAction": {
            "id": "111", "name": "Purchase", "status": "ENABLED",
            "type": "WEBPAGE", "category": "PURCHASE",
            "countingType": "ONE_PER_CLICK",
            "attributionModelSettings": { "attributionModel": "GOOGLE_SEARCH_ATTRIBUTION_DATA_DRIVEN" },
            "tagSnippets": [
                { "type": "WEBPAGE", "pageFormat": "HTML" },
                { "type": "WEBPAGE_ONCLICK", "pageFormat": "AMP" }
            ],
            "includeInConversionsMetric": true
        }})]));
        let out = handler(&c, &json!({"customer_id": "1"})).unwrap();
        let keys: Vec<&String> = out.as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            [
                "customer_id",
                "total_actions",
                "included_in_conversions",
                "by_status",
                "by_type",
                "actions"
            ]
        );
        let a = &out["actions"][0];
        let akeys: Vec<&String> = a.as_object().unwrap().keys().collect();
        assert_eq!(
            akeys,
            [
                "id",
                "name",
                "status",
                "type",
                "category",
                "counting_type",
                "include_in_conversions",
                "attribution_model",
                "tag_snippets"
            ]
        );
        assert_eq!(a["id"], "111");
        assert_eq!(a["type"], "WEBPAGE");
        assert_eq!(
            a["attribution_model"],
            "GOOGLE_SEARCH_ATTRIBUTION_DATA_DRIVEN"
        );
        assert_eq!(
            a["tag_snippets"],
            json!([{ "type": "WEBPAGE", "page_format": "HTML" },
                    { "type": "WEBPAGE_ONCLICK", "page_format": "AMP" }])
        );
        assert_eq!(out["total_actions"], 1);
        assert_eq!(out["included_in_conversions"], 1);
    }

    #[test]
    fn fields_missing_default_unspecified_and_keys_omitted() {
        let c = ctx(chunks(vec![json!({ "conversionAction": { "id": "5" } })]));
        let out = handler(&c, &json!({"customer_id": "1"})).unwrap();
        let a = &out["actions"][0];
        assert_eq!(a["name"], "");
        assert_eq!(a["status"], "UNSPECIFIED");
        assert_eq!(a["type"], "UNSPECIFIED");
        assert_eq!(a["counting_type"], "UNSPECIFIED");
        assert_eq!(a["include_in_conversions"], false);
        // empty/missing message and empty list → keys omitted
        assert!(a.get("attribution_model").is_none());
        assert!(a.get("tag_snippets").is_none());
        assert_eq!(out["included_in_conversions"], 0);
    }

    #[test]
    fn ams_empty_omitted_tag_snippets_empty_omitted() {
        let c = ctx(chunks(vec![json!({ "conversionAction": {
            "id": "5", "attributionModelSettings": {}, "tagSnippets": []
        }})]));
        let out = handler(&c, &json!({"customer_id": "1"})).unwrap();
        let a = &out["actions"][0];
        assert!(a.get("attribution_model").is_none());
        assert!(a.get("tag_snippets").is_none());
    }

    #[test]
    fn counts_by_status_and_by_type_order_insertion() {
        let mk = |id: &str, status: &str, t: &str, included: bool| {
            json!({ "conversionAction": { "id": id, "status": status, "type": t,
                     "includeInConversionsMetric": included } })
        };
        let c = ctx(chunks(vec![
            mk("1", "ENABLED", "WEBPAGE", true),
            mk("2", "HIDDEN", "GOOGLE_ANALYTICS_4_PURCHASE", false),
            mk("3", "ENABLED", "WEBPAGE", true),
        ]));
        let out = handler(&c, &json!({"customer_id": "1", "include_inactive": true})).unwrap();
        assert_eq!(out["by_status"], json!({"ENABLED": 2, "HIDDEN": 1}));
        let skeys: Vec<&String> = out["by_status"].as_object().unwrap().keys().collect();
        assert_eq!(skeys, ["ENABLED", "HIDDEN"]);
        assert_eq!(
            out["by_type"],
            json!({"WEBPAGE": 2, "GOOGLE_ANALYTICS_4_PURCHASE": 1})
        );
        assert_eq!(out["total_actions"], 3);
        assert_eq!(out["included_in_conversions"], 2);
    }

    #[test]
    fn gaql_filters_enabled_by_default() {
        let stub = Arc::new(Stub(chunks(vec![]), Mutex::new(vec![])));
        let c = Context::new(stub.clone());
        handler(&c, &json!({"customer_id": "1-1"})).unwrap();
        handler(&c, &json!({"customer_id": "11", "include_inactive": true})).unwrap();
        let log = stub.1.lock().unwrap();
        assert!(log[0].contains("WHERE conversion_action.status = 'ENABLED'"));
        assert!(log[0].ends_with("ORDER BY conversion_action.name"));
        assert!(!log[1].contains("WHERE"));
        assert!(log[1].ends_with("ORDER BY conversion_action.name"));
    }

    #[test]
    fn zero_rows() {
        let c = ctx(chunks(vec![]));
        let out = handler(&c, &json!({"customer_id": "1"})).unwrap();
        assert_eq!(out["total_actions"], 0);
        assert_eq!(out["included_in_conversions"], 0);
        assert_eq!(out["by_status"], json!({}));
        assert_eq!(out["by_type"], json!({}));
        assert_eq!(out["actions"], json!([]));
    }
}
