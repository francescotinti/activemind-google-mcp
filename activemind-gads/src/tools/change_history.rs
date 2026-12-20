//! `gads_get_change_history` — account change events. The default `limit` is 100 unless
//! the host sets a row cap; `persist_to` is exposed in the schema.
//!
//! REST value semantics:
//! - missing enum → "UNSPECIFIED" (the name of the default value 0);
//! - `changed_fields` (FieldMask) is a string "a,b,c" in the REST JSON → split on ',' to get
//!   the list of paths;
//! - `client` is omitted when the enum is unset (0 = UNSPECIFIED);
//! - `campaign_id`/`campaign_name` only when `campaign.id` != 0.

use crate::gaql;
use crate::metrics::{i64_of, micros_to_decimal, quantize2_f64};
use crate::transport::results_from_chunks;
use activemind_utils::Error;
use serde_json::{json, Map, Value};

use activemind_utils::tool::Tool;

use crate::AdsContext;

/// The change event query; its text is kept byte for byte.
const GAQL_CHANGE_EVENT: &str = "\n    SELECT\n        change_event.change_date_time,\n        change_event.change_resource_type,\n        change_event.change_resource_name,\n        change_event.resource_change_operation,\n        change_event.changed_fields,\n        change_event.user_email,\n        change_event.client_type,\n        change_event.old_resource,\n        change_event.new_resource,\n        campaign.id,\n        campaign.name\n    FROM change_event\n    WHERE change_event.change_date_time >= '{start_date}'\n      AND change_event.change_date_time <= '{end_date}'\n";

/// Resource type map (unmapped key → pass-through).
const RESOURCE_TYPE_MAP: [(&str, &str); 8] = [
    ("CAMPAIGN", "CAMPAIGN"),
    ("AD_GROUP", "AD_GROUP"),
    ("AD", "AD_GROUP_AD"),
    ("KEYWORD", "AD_GROUP_CRITERION"),
    ("BUDGET", "CAMPAIGN_BUDGET"),
    ("BID", "AD_GROUP_BID_MODIFIER"),
    ("FEED", "FEED"),
    ("ASSET", "ASSET"),
];

use activemind_utils::pyish::enum_name;

fn str_of(v: &Value) -> &str {
    v.as_str().unwrap_or("")
}

/// Micros → currency units, quantized to 2 decimals, as a float.
fn micros_2dp(v: &Value) -> f64 {
    quantize2_f64(micros_to_decimal(i64_of(v)))
}

fn status_change(changes: &mut Map<String, Value>, old_r: &Value, new_r: &Value) {
    let old_s = enum_name(&old_r["status"]);
    let new_s = enum_name(&new_r["status"]);
    if old_s != new_s {
        changes.insert("status".into(), json!({ "old": old_s, "new": new_s }));
    }
}

fn cpc_bid_change(changes: &mut Map<String, Value>, old_r: &Value, new_r: &Value) {
    if i64_of(&old_r["cpcBidMicros"]) != i64_of(&new_r["cpcBidMicros"]) {
        changes.insert(
            "cpc_bid".into(),
            json!({
                "old": micros_2dp(&old_r["cpcBidMicros"]),
                "new": micros_2dp(&new_r["cpcBidMicros"]),
            }),
        );
    }
}

/// Extracts the old/new values of a change (keys and order are part of the output).
fn extract_old_new(ce: &Value) -> Option<Map<String, Value>> {
    let mut changes = Map::new();
    let resource_type = enum_name(&ce["changeResourceType"]);

    match resource_type {
        "CAMPAIGN" => {
            let old_r = &ce["oldResource"]["campaign"];
            let new_r = &ce["newResource"]["campaign"];
            status_change(&mut changes, old_r, new_r);
            let old_name = str_of(&old_r["name"]);
            let new_name = str_of(&new_r["name"]);
            if old_name != new_name {
                changes.insert("name".into(), json!({ "old": old_name, "new": new_name }));
            }
        }
        "CAMPAIGN_BUDGET" => {
            let old_r = &ce["oldResource"]["campaignBudget"];
            let new_r = &ce["newResource"]["campaignBudget"];
            if i64_of(&old_r["amountMicros"]) != i64_of(&new_r["amountMicros"]) {
                changes.insert(
                    "daily_budget".into(),
                    json!({
                        "old": micros_2dp(&old_r["amountMicros"]),
                        "new": micros_2dp(&new_r["amountMicros"]),
                    }),
                );
            }
        }
        "AD_GROUP" => {
            let old_r = &ce["oldResource"]["adGroup"];
            let new_r = &ce["newResource"]["adGroup"];
            status_change(&mut changes, old_r, new_r);
            cpc_bid_change(&mut changes, old_r, new_r);
        }
        "AD_GROUP_AD" => {
            let old_r = &ce["oldResource"]["adGroupAd"];
            let new_r = &ce["newResource"]["adGroupAd"];
            status_change(&mut changes, old_r, new_r);
        }
        "AD_GROUP_CRITERION" => {
            let old_r = &ce["oldResource"]["adGroupCriterion"];
            let new_r = &ce["newResource"]["adGroupCriterion"];
            status_change(&mut changes, old_r, new_r);
            cpc_bid_change(&mut changes, old_r, new_r);
        }
        _ => {}
    }

    if changes.is_empty() {
        None
    } else {
        Some(changes)
    }
}

/// Formats one change event (key order is part of the output contract).
fn format_change(row: &Value) -> Value {
    let ce = &row["changeEvent"];

    let mut result = Map::new();
    result.insert("date".into(), json!(str_of(&ce["changeDateTime"])));
    result.insert(
        "resource_type".into(),
        json!(enum_name(&ce["changeResourceType"])),
    );
    result.insert(
        "operation".into(),
        json!(enum_name(&ce["resourceChangeOperation"])),
    );

    // Campaign info: only when the campaign has a non-zero id (int64)
    let campaign_id = i64_of(&row["campaign"]["id"]);
    if campaign_id != 0 {
        result.insert("campaign_id".into(), json!(campaign_id.to_string()));
        result.insert(
            "campaign_name".into(),
            json!(str_of(&row["campaign"]["name"])),
        );
    }

    // User info
    let user_email = str_of(&ce["userEmail"]);
    if !user_email.is_empty() {
        result.insert("user".into(), json!(user_email));
    }
    // Client type: an unset enum (0 = UNSPECIFIED) is skipped
    if let Some(client) = ce["clientType"].as_str() {
        if client != "UNSPECIFIED" {
            result.insert("client".into(), json!(client));
        }
    }

    // Changed fields: REST FieldMask = string "a,b,c" → list of paths.
    // REST serializes the paths in lowerCamelCase ("cpcBidMicros"); they are
    // exposed in snake_case — normalized segment by segment with the same
    // `snake_key` as gaql_query (restoring type_/max_/min_ too).
    if let Some(mask) = ce["changedFields"].as_str() {
        if !mask.is_empty() {
            let paths: Vec<String> = mask
                .split(',')
                .map(|path| {
                    path.split('.')
                        .map(activemind_utils::keys::snake_key)
                        .collect::<Vec<_>>()
                        .join(".")
                })
                .collect();
            result.insert("fields".into(), json!(paths));
        }
    }

    if let Some(old_new) = extract_old_new(ce) {
        result.insert("changes".into(), Value::Object(old_new));
    }

    Value::Object(result)
}

fn handler<C: AdsContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    let customer_id = gaql::clean_customer_id(args["customer_id"].as_str().unwrap_or(""));
    if customer_id.is_empty() {
        return Err(Error::invalid("missing customer_id"));
    }

    // Clamp: <1 → 1, >30 → 30.
    let days_back = args["days_back"].as_i64().unwrap_or(7).clamp(1, 30);

    let today = ctx.today();
    let start = today - chrono::Duration::days(days_back);
    let end_date = today + chrono::Duration::days(1); // include today

    let mut gaql_query = GAQL_CHANGE_EVENT
        .replace(
            "{start_date}",
            &format!("{} 00:00:00", start.format("%Y-%m-%d")),
        )
        .replace(
            "{end_date}",
            &format!("{} 00:00:00", end_date.format("%Y-%m-%d")),
        );

    if let Some(resource_type) = args["resource_type"].as_str() {
        if !resource_type.is_empty() {
            let upper = gaql::enum_name(resource_type, "resource_type")?;
            let rt = upper.as_str();
            let mapped = RESOURCE_TYPE_MAP
                .iter()
                .find(|(key, _)| *key == rt)
                .map_or(rt, |(_, mapped)| *mapped);
            gaql_query.push_str(&format!(
                "      AND change_event.change_resource_type = '{mapped}'\n"
            ));
        }
    }

    if let Some(campaign_id) = args["campaign_id"].as_str() {
        if !campaign_id.is_empty() {
            let campaign_id = gaql::numeric_id(campaign_id, "campaign_id")?;
            gaql_query.push_str(&format!("      AND campaign.id = {campaign_id}\n"));
        }
    }

    let limit = args["limit"].as_u64().unwrap_or(100); // default; a host row cap replaces it
    gaql_query.push_str(&format!(
        "    ORDER BY change_event.change_date_time DESC\n    LIMIT {limit}"
    ));

    let rows = results_from_chunks(&ctx.ads().search_stream(&customer_id, &gaql_query)?)?;

    let mut events: Vec<Value> = Vec::new();
    let mut by_type: Map<String, Value> = Map::new();
    let mut by_operation: Map<String, Value> = Map::new();

    for row in &rows {
        let formatted = format_change(row);
        let rt = formatted["resource_type"]
            .as_str()
            .unwrap_or("")
            .to_string();
        let op = formatted["operation"].as_str().unwrap_or("").to_string();
        events.push(formatted);

        let count = by_type.get(&rt).and_then(Value::as_i64).unwrap_or(0);
        by_type.insert(rt, json!(count + 1));
        let count = by_operation.get(&op).and_then(Value::as_i64).unwrap_or(0);
        by_operation.insert(op, json!(count + 1));
    }

    let total_events = events.len();
    let mut full_payload = Map::new();
    full_payload.insert("customer_id".into(), json!(customer_id));
    full_payload.insert("days_back".into(), json!(days_back));
    full_payload.insert("total_events".into(), json!(total_events));
    full_payload.insert("by_resource_type".into(), Value::Object(by_type.clone()));
    full_payload.insert("by_operation".into(), Value::Object(by_operation.clone()));
    full_payload.insert("events".into(), Value::Array(events));

    let mut compact_fields = Map::new();
    compact_fields.insert("customer_id".into(), json!(customer_id));
    compact_fields.insert("days_back".into(), json!(days_back));
    compact_fields.insert("total_events".into(), json!(total_events));
    compact_fields.insert("by_resource_type".into(), Value::Object(by_type));
    compact_fields.insert("by_operation".into(), Value::Object(by_operation));

    activemind_utils::persist::apply_persist_or_skip(
        Value::Object(full_payload),
        args["persist_to"].as_str(),
        "changes",
        compact_fields,
        Some(&customer_id),
        &activemind_utils::persist::date_tag(ctx.today()),
        ctx.sink().auto_persist_dir.as_deref(),
    )
}

pub fn tools<C: AdsContext>() -> Vec<Tool<C>> {
    vec![Tool {
        name: "gads_get_change_history",
        description: "Account change history (change_event): who changed what and when. Useful to tell drops caused by intentional changes from anomalies. days_back: days to look back (1-30, default 7). resource_type: CAMPAIGN | AD_GROUP | AD | KEYWORD | BUDGET | BID (all when omitted). campaign_id: optional campaign ID to filter by. limit: max events returned (the host may apply a default when omitted; an explicit value always wins; the tool's own default is 100). Returns JSON with the event list (date, user, type, old/new value) and a summary by resource type and operation.",
        input_schema: || {
            json!({
                "type": "object",
                "properties": {
                    "customer_id": { "type": "string", "description": "Account ID without dashes, e.g. 1234567890" },
                    "days_back": { "type": "integer", "default": 7, "description": "Days to look back (1-30)" },
                    "resource_type": { "type": ["string", "null"], "description": "CAMPAIGN | AD_GROUP | AD | KEYWORD | BUDGET | BID" },
                    "campaign_id": { "type": ["string", "null"] },
                    "limit": { "type": "integer", "description": "Max events returned (the host may apply a default when omitted)" },
                    "persist_to": { "type": ["string", "null"], "description": "Optional path: writes the full payload to a file and returns the compact response (the host may restrict where files can be written). When omitted, the payload is saved to the persist directory of the host, when one is set." }
                },
                "required": ["customer_id"]
            })
        },
        handler,
        cap: None, // a host row cap acts on the default limit
        row_sink: None,
    }]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::AdsTransport;
    use crate::Context;
    use std::sync::Arc;

    #[test]
    fn schema_exposes_persist_to() {
        let schema = (tools::<Context>()[0].input_schema)();
        assert!(
            schema["properties"]["persist_to"].is_object(),
            "persist_to missing from the MCP schema"
        );
    }

    struct Stub(Value, Arc<std::sync::Mutex<Vec<String>>>);
    impl AdsTransport for Stub {
        fn search_stream(&self, _cid: &str, gaql: &str) -> Result<Value, Error> {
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

    fn ctx_with_log(rows: Vec<Value>) -> (Context, Arc<std::sync::Mutex<Vec<String>>>) {
        let log = Arc::new(std::sync::Mutex::new(vec![]));
        let mut c = Context::new(Arc::new(Stub(json!([{ "results": rows }]), log.clone())));
        c.today = Arc::new(|| chrono::NaiveDate::from_ymd_opt(2026, 8, 18).unwrap());
        (c, log)
    }

    fn ctx(rows: Vec<Value>) -> Context {
        ctx_with_log(rows).0
    }

    fn campaign_status_row() -> Value {
        json!({
            "changeEvent": {
                "changeDateTime": "2026-08-17 10:00:00",
                "changeResourceType": "CAMPAIGN",
                "resourceChangeOperation": "UPDATE",
                "changedFields": "status,name",
                "userEmail": "user@example.com",
                "clientType": "GOOGLE_ADS_WEB_CLIENT",
                "oldResource": { "campaign": { "status": "ENABLED", "name": "Old" } },
                "newResource": { "campaign": { "status": "PAUSED", "name": "New" } },
            },
            "campaign": { "id": "111", "name": "Brand IT" },
        })
    }

    fn budget_row() -> Value {
        json!({
            "changeEvent": {
                "changeDateTime": "2026-08-16 09:30:00",
                "changeResourceType": "CAMPAIGN_BUDGET",
                "resourceChangeOperation": "UPDATE",
                "changedFields": "amount_micros",
                "oldResource": { "campaignBudget": { "amountMicros": "10000000" } },
                "newResource": { "campaignBudget": { "amountMicros": "12500000" } },
            },
            "campaign": { "id": "111", "name": "Brand IT" },
        })
    }

    fn keyword_create_row() -> Value {
        json!({
            "changeEvent": {
                "changeDateTime": "2026-08-15 08:00:00",
                "changeResourceType": "AD_GROUP_CRITERION",
                "resourceChangeOperation": "CREATE",
                "oldResource": { "adGroupCriterion": {} },
                "newResource": { "adGroupCriterion": { "status": "ENABLED",
                                                        "cpcBidMicros": "500000" } },
            },
            "campaign": {},
        })
    }

    #[test]
    fn shape_events_and_summary() {
        let c = ctx(vec![
            campaign_status_row(),
            budget_row(),
            keyword_create_row(),
        ]);
        let out = handler(&c, &json!({ "customer_id": "123-4567890" })).unwrap();

        // full payload envelope (persist skipped, env not set)
        assert_eq!(out["customer_id"], "1234567890");
        assert_eq!(out["days_back"], 7);
        assert_eq!(out["total_events"], 3);
        assert_eq!(out["by_resource_type"]["CAMPAIGN"], 1);
        assert_eq!(out["by_resource_type"]["CAMPAIGN_BUDGET"], 1);
        assert_eq!(out["by_resource_type"]["AD_GROUP_CRITERION"], 1);
        assert_eq!(out["by_operation"]["UPDATE"], 2);
        assert_eq!(out["by_operation"]["CREATE"], 1);
        assert_eq!(out["persist_skipped"], true);
        // payload key order is part of the contract (persist_skipped last)
        let keys: Vec<&String> = out.as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            [
                "customer_id",
                "days_back",
                "total_events",
                "by_resource_type",
                "by_operation",
                "events",
                "persist_skipped"
            ]
        );

        // CAMPAIGN event: all fields + status/name changes
        let ev = &out["events"][0];
        let ev_keys: Vec<&String> = ev.as_object().unwrap().keys().collect();
        assert_eq!(
            ev_keys,
            [
                "date",
                "resource_type",
                "operation",
                "campaign_id",
                "campaign_name",
                "user",
                "client",
                "fields",
                "changes"
            ]
        );
        assert_eq!(ev["date"], "2026-08-17 10:00:00");
        assert_eq!(ev["campaign_id"], "111");
        assert_eq!(ev["campaign_name"], "Brand IT");
        assert_eq!(ev["user"], "user@example.com");
        assert_eq!(ev["client"], "GOOGLE_ADS_WEB_CLIENT");
        assert_eq!(ev["fields"], json!(["status", "name"]));
        assert_eq!(
            ev["changes"]["status"],
            json!({ "old": "ENABLED", "new": "PAUSED" })
        );
        assert_eq!(ev["changes"]["name"], json!({ "old": "Old", "new": "New" }));

        // BUDGET event: daily_budget in currency units with 2 decimals
        let ev = &out["events"][1];
        assert_eq!(
            ev["changes"]["daily_budget"],
            json!({ "old": 10.0, "new": 12.5 })
        );

        // KEYWORD CREATE event: campaign.id missing → no campaign_id;
        // user/client/fields missing; empty old → status UNSPECIFIED→ENABLED
        let ev = &out["events"][2];
        assert!(ev.get("campaign_id").is_none());
        assert!(ev.get("user").is_none());
        assert!(ev.get("client").is_none());
        assert!(ev.get("fields").is_none());
        assert_eq!(
            ev["changes"]["status"],
            json!({ "old": "UNSPECIFIED", "new": "ENABLED" })
        );
        assert_eq!(ev["changes"]["cpc_bid"], json!({ "old": 0.0, "new": 0.5 }));
    }

    #[test]
    fn changed_fields_camel_normalized_snake() {
        // REST serializes the FieldMask paths in lowerCamelCase; the output
        // exposes them in snake_case, including the renamed reserved
        // keywords (type_).
        let row = json!({
            "changeEvent": {
                "changeDateTime": "2026-08-22 08:00:00",
                "changeResourceType": "CAMPAIGN_CRITERION",
                "resourceChangeOperation": "UPDATE",
                "changedFields": "cpcBidMicros,maximizeConversionValue.targetRoas,type",
            }
        });
        let ev = format_change(&row);
        assert_eq!(
            ev["fields"],
            json!([
                "cpc_bid_micros",
                "maximize_conversion_value.target_roas",
                "type_"
            ])
        );
    }

    #[test]
    fn event_without_diff_omits_changes() {
        let row = json!({
            "changeEvent": {
                "changeDateTime": "2026-08-17 11:00:00",
                "changeResourceType": "AD_GROUP_AD",
                "resourceChangeOperation": "UPDATE",
                "oldResource": { "adGroupAd": { "status": "ENABLED" } },
                "newResource": { "adGroupAd": { "status": "ENABLED" } },
            },
            "campaign": { "id": "5", "name": "C" },
        });
        let c = ctx(vec![row]);
        let out = handler(&c, &json!({ "customer_id": "1" })).unwrap();
        let ev = &out["events"][0];
        assert!(ev.get("changes").is_none());
        // resource type not handled by the old/new extraction → no changes
        assert_eq!(out["by_resource_type"]["AD_GROUP_AD"], 1);
    }

    #[test]
    fn gaql_date_filters_and_limit() {
        let (c, log) = ctx_with_log(vec![]);
        handler(
            &c,
            &json!({ "customer_id": "1", "days_back": 7, "resource_type": "keyword",
                     "campaign_id": " 123 ", "limit": 50 }),
        )
        .unwrap();
        let gaql = log.lock().unwrap()[0].clone();
        // fixed today 2026-08-18: start = -7 days, end = +1 day (include today)
        assert!(gaql.contains("change_event.change_date_time >= '2026-08-11 00:00:00'"));
        assert!(gaql.contains("change_event.change_date_time <= '2026-08-19 00:00:00'"));
        // resource_type "keyword" → upper + map AD_GROUP_CRITERION
        assert!(gaql.contains("AND change_event.change_resource_type = 'AD_GROUP_CRITERION'"));
        // campaign_id trimmed
        assert!(gaql.contains("AND campaign.id = 123\n"));
        assert!(gaql.ends_with("    ORDER BY change_event.change_date_time DESC\n    LIMIT 50"));
    }

    #[test]
    fn days_back_clamp_and_default_limit() {
        let (c, log) = ctx_with_log(vec![]);
        let out = handler(&c, &json!({ "customer_id": "1", "days_back": 90 })).unwrap();
        assert_eq!(out["days_back"], 30);
        let out = handler(&c, &json!({ "customer_id": "1", "days_back": 0 })).unwrap();
        assert_eq!(out["days_back"], 1);
        let guard = log.lock().unwrap();
        assert!(guard[0].contains(">= '2026-07-19 00:00:00'")); // clamp 30
        assert!(guard[1].contains(">= '2026-08-17 00:00:00'")); // clamp 1
                                                                // no limit → tool default 100
        assert!(guard[0].ends_with("LIMIT 100"));
        // unmapped resource_type → pass-through
        drop(guard);
        handler(
            &c,
            &json!({ "customer_id": "1", "resource_type": "campaign_budget" }),
        )
        .unwrap();
        assert!(log.lock().unwrap()[2]
            .contains("AND change_event.change_resource_type = 'CAMPAIGN_BUDGET'"));
    }

    #[test]
    fn persist_explicit_writes_file_and_compacts() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("gads-change-history-test.json");
        let c = ctx(vec![campaign_status_row(), budget_row()]);
        let out = handler(
            &c,
            &json!({ "customer_id": "123-4567890",
                     "persist_to": dest.to_str().unwrap() }),
        )
        .unwrap();

        // compact response: no events block, persist meta first
        assert!(out.get("events").is_none());
        assert_eq!(out["persist_skipped"], false);
        assert_eq!(out["auto_persisted"], false);
        assert_eq!(out["customer_id"], "1234567890");
        assert_eq!(out["days_back"], 7);
        assert_eq!(out["total_events"], 2);
        assert_eq!(out["by_resource_type"]["CAMPAIGN"], 1);
        assert_eq!(out["by_operation"]["UPDATE"], 2);
        let keys: Vec<&String> = out.as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            [
                "persisted_to",
                "persist_skipped",
                "auto_persisted",
                "customer_id",
                "days_back",
                "total_events",
                "by_resource_type",
                "by_operation"
            ]
        );

        // the file holds the full payload (with events, without persist_skipped)
        let written = out["persisted_to"].as_str().unwrap();
        let content: Value =
            serde_json::from_str(&std::fs::read_to_string(written).unwrap()).unwrap();
        assert_eq!(content["total_events"], 2);
        assert_eq!(content["events"].as_array().unwrap().len(), 2);
        assert_eq!(content["events"][0]["campaign_id"], "111");
        assert!(content.get("persist_skipped").is_none());
    }

    #[test]
    fn auto_persist_from_ctx_in_the_dispatcher_path() {
        // Auto-persist comes from the context sink, not from the environment.
        let tmp = tempfile::tempdir().unwrap();
        let mut c = ctx(vec![budget_row()]);
        c.sink.auto_persist_dir = Some(tmp.path().to_path_buf());
        let out = handler(&c, &json!({ "customer_id": "1" }));
        let out = out.unwrap();
        assert_eq!(out["persist_skipped"], false);
        assert_eq!(out["auto_persisted"], true);
        // filename <YYYYMMDD>-changes-<cid>.json with the date of ctx.today
        let written = out["persisted_to"].as_str().unwrap();
        assert!(written.ends_with("20260818-changes-1.json"));
    }
}
