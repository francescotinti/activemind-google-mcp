//! `gads_get_disapproved_entities`: disapproved ads, assets and other entities.
//!
//! Only customer_id/scope/campaign_status are exposed: `compact` is always
//! true, and the result is persisted only when a sink directory is configured.
//! Fail-soft per scope: a failed sub-query yields an `error` entity,
//! not a tool error.

use crate::gaql;
use crate::metrics::i64_of;
use crate::transport::{results_from_chunks, AdsTransport};
use activemind_utils::persist;
use activemind_utils::Error;
use serde_json::{json, Map, Value};

use activemind_utils::tool::Tool;

use crate::AdsContext;

const VALID_SCOPES: [&str; 4] = ["all", "ads", "keywords", "extensions"];

/// Asset→container link tables (the status lives on the links, not on the asset).
const ASSET_LINK_TABLES: [&str; 4] = [
    "campaign_asset",
    "ad_group_asset",
    "customer_asset",
    "asset_group_asset",
];

fn enum_or(v: &Value, default: &str) -> String {
    match v.as_str() {
        Some(s) if !s.is_empty() => s.to_string(),
        _ => default.to_string(),
    }
}

/// Formats the policy topic entries (REST: policyTopicEntries[].type/topic/
/// evidences[].textList.texts[]).
fn format_topic_entries(entries: &Value) -> Vec<Value> {
    let mut topics = Vec::new();
    let Some(list) = entries.as_array() else {
        return topics;
    };
    for entry in list {
        let topic_type = enum_or(&entry["type"], "UNKNOWN");
        let topic_name = entry["topic"].as_str().unwrap_or("").to_string();
        let mut evidences: Vec<String> = Vec::new();
        if let Some(evs) = entry["evidences"].as_array() {
            for ev in evs {
                if let Some(texts) = ev["textList"]["texts"].as_array() {
                    for txt in texts {
                        if let Some(t) = txt.as_str() {
                            if !t.is_empty() {
                                evidences.push(t.to_string());
                            }
                        }
                    }
                }
            }
        }
        topics.push(json!({
            "type": topic_type,
            "topic": topic_name,
            "evidences": evidences,
        }));
    }
    topics
}

/// Heuristic severity from the topic types: PROHIBITED→HIGH, LIMITED→MEDIUM.
fn severity_for_topics(topics: &[Value]) -> &'static str {
    if topics.is_empty() {
        return "UNKNOWN";
    }
    let types: Vec<&str> = topics.iter().filter_map(|t| t["type"].as_str()).collect();
    if types.contains(&"PROHIBITED") {
        return "HIGH";
    }
    if types.contains(&"LIMITED") || types.contains(&"FULLY_LIMITED") {
        return "MEDIUM";
    }
    "LOW"
}

fn primary_topic(topics: &[Value]) -> String {
    topics
        .first()
        .and_then(|t| t["topic"].as_str())
        .unwrap_or("")
        .to_string()
}

fn first_url(entity: &Value) -> String {
    entity["finalUrls"]
        .as_array()
        .and_then(|u| u.first())
        .and_then(|u| u.as_str())
        .unwrap_or("")
        .to_string()
}

fn evidence_text(topics: &[Value]) -> Vec<Value> {
    let mut out = Vec::new();
    for t in topics {
        if let Some(evs) = t["evidences"].as_array() {
            out.extend(evs.iter().cloned());
        }
    }
    out
}

fn format_ad(row: &Value) -> Value {
    let ad = &row["adGroupAd"]["ad"];
    let ps = &row["adGroupAd"]["policySummary"];
    let topics = format_topic_entries(&ps["policyTopicEntries"]);
    let mut out = Map::new();
    out.insert("entity_type".into(), json!("AD"));
    out.insert("entity_id".into(), json!(i64_of(&ad["id"]).to_string()));
    out.insert("ad_type".into(), json!(enum_or(&ad["type"], "UNKNOWN")));
    out.insert(
        "entity_status".into(),
        json!(enum_or(&row["adGroupAd"]["status"], "UNKNOWN")),
    );
    out.insert("url".into(), json!(first_url(ad)));
    out.insert("policy_topic".into(), json!(primary_topic(&topics)));
    out.insert(
        "campaign_id".into(),
        json!(i64_of(&row["campaign"]["id"]).to_string()),
    );
    out.insert(
        "campaign_name".into(),
        json!(row["campaign"]["name"].as_str().unwrap_or("")),
    );
    // Status of the hierarchy: an ENABLED ad in a PAUSED campaign is inert.
    out.insert(
        "campaign_status".into(),
        json!(enum_or(&row["campaign"]["status"], "UNKNOWN")),
    );
    out.insert(
        "adgroup_id".into(),
        json!(i64_of(&row["adGroup"]["id"]).to_string()),
    );
    out.insert(
        "adgroup_name".into(),
        json!(row["adGroup"]["name"].as_str().unwrap_or("")),
    );
    out.insert(
        "adgroup_status".into(),
        json!(enum_or(&row["adGroup"]["status"], "UNKNOWN")),
    );
    out.insert(
        "approval_status".into(),
        json!(enum_or(&ps["approvalStatus"], "UNKNOWN")),
    );
    out.insert(
        "review_status".into(),
        json!(enum_or(&ps["reviewStatus"], "UNKNOWN")),
    );
    out.insert("severity".into(), json!(severity_for_topics(&topics)));
    out.insert("evidence_text".into(), Value::Array(evidence_text(&topics)));
    out.insert("policy_topics".into(), Value::Array(topics));
    reorder_entity(out)
}

/// policy_topics/evidence_text come BEFORE severity in the output: the map
/// is rebuilt in that key order.
fn reorder_entity(mut m: Map<String, Value>) -> Value {
    let mut out = Map::new();
    let order = [
        "entity_type",
        "entity_id",
        "ad_type",
        "entity_status",
        "keyword_text",
        "match_type",
        "url",
        "policy_topic",
        "asset_name",
        "asset_type",
        "campaign_id",
        "campaign_name",
        "campaign_status",
        "adgroup_id",
        "adgroup_name",
        "adgroup_status",
        "approval_status",
        "review_status",
        "policy_topics",
        "evidence_text",
        "severity",
    ];
    for key in order {
        if let Some(v) = m.remove(key) {
            out.insert(key.to_string(), v);
        }
    }
    for (k, v) in m {
        out.insert(k, v);
    }
    Value::Object(out)
}

fn format_keyword(row: &Value) -> Value {
    let kw = &row["adGroupCriterion"];
    let reasons: Vec<Value> = kw["disapprovalReasons"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter(|r| r.as_str().is_some_and(|s| !s.is_empty()))
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    let severity = if reasons.is_empty() { "MEDIUM" } else { "HIGH" };
    let mut out = Map::new();
    out.insert("entity_type".into(), json!("KEYWORD"));
    out.insert(
        "entity_id".into(),
        json!(i64_of(&kw["criterionId"]).to_string()),
    );
    out.insert(
        "entity_status".into(),
        json!(enum_or(&kw["status"], "UNKNOWN")),
    );
    out.insert(
        "keyword_text".into(),
        json!(kw["keyword"]["text"].as_str().unwrap_or("")),
    );
    out.insert(
        "match_type".into(),
        json!(enum_or(&kw["keyword"]["matchType"], "UNKNOWN")),
    );
    out.insert(
        "campaign_id".into(),
        json!(i64_of(&row["campaign"]["id"]).to_string()),
    );
    out.insert(
        "campaign_name".into(),
        json!(row["campaign"]["name"].as_str().unwrap_or("")),
    );
    out.insert(
        "campaign_status".into(),
        json!(enum_or(&row["campaign"]["status"], "UNKNOWN")),
    );
    out.insert(
        "adgroup_id".into(),
        json!(i64_of(&row["adGroup"]["id"]).to_string()),
    );
    out.insert(
        "adgroup_name".into(),
        json!(row["adGroup"]["name"].as_str().unwrap_or("")),
    );
    out.insert(
        "adgroup_status".into(),
        json!(enum_or(&row["adGroup"]["status"], "UNKNOWN")),
    );
    out.insert(
        "approval_status".into(),
        json!(enum_or(&kw["approvalStatus"], "DISAPPROVED")),
    );
    out.insert("policy_topics".into(), json!([]));
    out.insert("evidence_text".into(), Value::Array(reasons));
    out.insert("severity".into(), json!(severity));
    reorder_entity(out)
}

fn asset_entity_status(
    asset_id: &str,
    link_map: Option<&std::collections::HashMap<String, Vec<String>>>,
) -> String {
    let Some(map) = link_map else {
        return "UNKNOWN".into();
    };
    match map.get(asset_id) {
        Some(statuses) if statuses.iter().any(|s| s == "ENABLED") => "ENABLED".into(),
        Some(statuses) if statuses.iter().any(|s| s == "PAUSED") => "PAUSED".into(),
        _ => "ORPHAN".into(),
    }
}

fn format_asset(
    row: &Value,
    link_map: Option<&std::collections::HashMap<String, Vec<String>>>,
) -> Value {
    let asset = &row["asset"];
    let ps = &asset["policySummary"];
    let topics = format_topic_entries(&ps["policyTopicEntries"]);
    let asset_id = i64_of(&asset["id"]).to_string();
    let mut out = Map::new();
    out.insert("entity_type".into(), json!("ASSET"));
    out.insert("entity_id".into(), json!(asset_id));
    out.insert(
        "entity_status".into(),
        json!(asset_entity_status(&asset_id, link_map)),
    );
    out.insert("url".into(), json!(first_url(asset)));
    out.insert("policy_topic".into(), json!(primary_topic(&topics)));
    out.insert(
        "asset_name".into(),
        json!(asset["name"].as_str().unwrap_or("")),
    );
    out.insert(
        "asset_type".into(),
        json!(enum_or(&asset["type"], "UNKNOWN")),
    );
    out.insert(
        "approval_status".into(),
        json!(enum_or(&ps["approvalStatus"], "UNKNOWN")),
    );
    out.insert(
        "review_status".into(),
        json!(enum_or(&ps["reviewStatus"], "UNKNOWN")),
    );
    out.insert("severity".into(), json!(severity_for_topics(&topics)));
    out.insert("evidence_text".into(), Value::Array(evidence_text(&topics)));
    out.insert("policy_topics".into(), Value::Array(topics));
    reorder_entity(out)
}

fn error_entity(entity_type: &str, err: &Error) -> Value {
    json!({
        "entity_type": entity_type,
        "error": format!("query failed: {}", err.message),
        "error_code": err.code.as_str(),
        "severity": "UNKNOWN",
    })
}

/// Compacts an entity: drops policy_topics/evidence_text, adds
/// topic_summary (unique sorted topic types, comma-separated).
fn compact_entity(entity: &Value) -> Value {
    let topics = entity["policy_topics"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let mut types: Vec<String> = topics
        .iter()
        .filter_map(|t| t["type"].as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    types.sort();
    let mut out = Map::new();
    if let Some(obj) = entity.as_object() {
        for (k, v) in obj {
            if k != "policy_topics" && k != "evidence_text" {
                out.insert(k.clone(), v.clone());
            }
        }
    }
    out.insert("topic_summary".into(), json!(types.join(", ")));
    Value::Object(out)
}

fn asset_link_statuses(
    ads: &dyn AdsTransport,
    customer_id: &str,
) -> Result<std::collections::HashMap<String, Vec<String>>, Error> {
    let mut link_map: std::collections::HashMap<String, Vec<String>> = Default::default();
    for table in ASSET_LINK_TABLES {
        // GAQL note: the status filtered in WHERE also stays in SELECT.
        let gaql_query = format!(
            "SELECT {table}.asset, {table}.status FROM {table} \
             WHERE {table}.status IN ('ENABLED', 'PAUSED')"
        );
        let rows = results_from_chunks(&ads.search_stream(customer_id, &gaql_query)?)?;
        // camelCase name of the table in the REST result
        let camel: String = {
            let mut out = String::new();
            let mut upper = false;
            for c in table.chars() {
                if c == '_' {
                    upper = true;
                } else if upper {
                    out.push(c.to_ascii_uppercase());
                    upper = false;
                } else {
                    out.push(c);
                }
            }
            out
        };
        for row in rows {
            let link = &row[&camel];
            let asset_id = link["asset"]
                .as_str()
                .and_then(|s| s.rsplit('/').next())
                .unwrap_or("")
                .to_string();
            let status = enum_or(&link["status"], "UNKNOWN");
            let entry = link_map.entry(asset_id).or_default();
            if !entry.contains(&status) {
                entry.push(status);
            }
        }
    }
    Ok(link_map)
}

fn handler<C: AdsContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    let customer_id = gaql::clean_customer_id(args["customer_id"].as_str().unwrap_or(""));
    if customer_id.is_empty() {
        return Err(Error::invalid("missing customer_id"));
    }
    let scope = args["scope"].as_str().unwrap_or("all").to_lowercase();
    if !VALID_SCOPES.contains(&scope.as_str()) {
        return Err(Error::invalid(format!(
            "invalid scope: '{scope}'. Allowed values: ['ads', 'all', 'extensions', 'keywords']"
        )));
    }
    let status = gaql::validate_campaign_status_filter(args["campaign_status"].as_str())?;
    let status_clause = ctx.campaign_status_clause(status.as_deref());
    let compact = true; // `compact` is not exposed: always true

    let mut entities: Vec<Value> = Vec::new();

    if scope == "all" || scope == "ads" {
        let gaql_query = format!(
            "SELECT ad_group_ad.ad.id, ad_group_ad.ad.type, ad_group_ad.ad.final_urls, \
             ad_group_ad.status, ad_group_ad.policy_summary.review_status, \
             ad_group_ad.policy_summary.approval_status, \
             ad_group_ad.policy_summary.policy_topic_entries, \
             ad_group.id, ad_group.name, ad_group.status, campaign.id, campaign.name, \
             campaign.status \
             FROM ad_group_ad \
             WHERE ad_group_ad.policy_summary.approval_status = 'DISAPPROVED' \
             AND {status_clause} AND ad_group_ad.status != 'REMOVED'"
        );
        match ctx
            .ads()
            .search_stream(&customer_id, &gaql_query)
            .and_then(|b| results_from_chunks(&b))
        {
            Ok(rows) => entities.extend(rows.iter().map(format_ad)),
            Err(e) => entities.push(error_entity("AD", &e)),
        }
    }

    if scope == "all" || scope == "keywords" {
        let gaql_query = format!(
            "SELECT ad_group_criterion.criterion_id, ad_group_criterion.keyword.text, \
             ad_group_criterion.keyword.match_type, ad_group_criterion.status, \
             ad_group_criterion.approval_status, ad_group_criterion.disapproval_reasons, \
             ad_group.id, ad_group.name, ad_group.status, campaign.id, campaign.name, \
             campaign.status \
             FROM ad_group_criterion \
             WHERE ad_group_criterion.approval_status = 'DISAPPROVED' \
             AND ad_group_criterion.type = 'KEYWORD' \
             AND {status_clause} AND ad_group_criterion.status != 'REMOVED'"
        );
        match ctx
            .ads()
            .search_stream(&customer_id, &gaql_query)
            .and_then(|b| results_from_chunks(&b))
        {
            Ok(rows) => entities.extend(rows.iter().map(format_keyword)),
            Err(e) => entities.push(error_entity("KEYWORD", &e)),
        }
    }

    if scope == "all" || scope == "extensions" {
        let gaql_query = "SELECT asset.id, asset.name, asset.type, asset.final_urls, \
             asset.policy_summary.review_status, asset.policy_summary.approval_status, \
             asset.policy_summary.policy_topic_entries FROM asset \
             WHERE asset.policy_summary.approval_status = 'DISAPPROVED'";
        match ctx
            .ads()
            .search_stream(&customer_id, gaql_query)
            .and_then(|b| results_from_chunks(&b))
        {
            Ok(rows) => {
                // no disapproved assets -> no link queries; failed links
                // -> None (fail-safe: status UNKNOWN, the entity stays in the report)
                let link_map = if rows.is_empty() {
                    None
                } else {
                    asset_link_statuses(ctx.ads(), &customer_id).ok()
                };
                entities.extend(rows.iter().map(|r| format_asset(r, link_map.as_ref())));
            }
            Err(e) => entities.push(error_entity("ASSET", &e)),
        }
    }

    let count = |etype: &str| {
        entities
            .iter()
            .filter(|e| e["entity_type"] == etype && e.get("error").is_none())
            .count()
    };
    let summary = json!({
        "ads": count("AD"),
        "keywords": count("KEYWORD"),
        "assets": count("ASSET"),
        "high_severity": entities.iter().filter(|e| e["severity"] == "HIGH").count(),
    });

    let entities: Vec<Value> = if compact {
        entities
            .iter()
            .map(|e| {
                if e.get("error").is_none() {
                    compact_entity(e)
                } else {
                    e.clone()
                }
            })
            .collect()
    } else {
        entities
    };

    let full_payload = json!({
        "customer_id": customer_id,
        "scope": scope,
        "total": entities.len(),
        "summary": summary,
        "entities": entities,
    });
    let mut compact_fields = Map::new();
    compact_fields.insert("customer_id".into(), json!(customer_id));
    compact_fields.insert("scope".into(), json!(scope));
    compact_fields.insert("total".into(), full_payload["total"].clone());
    compact_fields.insert("summary".into(), full_payload["summary"].clone());

    persist::apply_persist_or_skip(
        full_payload,
        args["persist_to"].as_str(),
        "disapp",
        compact_fields,
        Some(&customer_id),
        &persist::date_tag(ctx.today()),
        ctx.sink().auto_persist_dir.as_deref(),
    )
}

pub fn tools<C: AdsContext>() -> Vec<Tool<C>> {
    vec![Tool {
        name: "gads_get_disapproved_entities",
        description: "Detects disapproved entities (ads, keywords, assets/extensions) with a heuristic severity (HIGH=PROHIBITED, MEDIUM=LIMITED, LOW), primary policy topic and topic_summary. scope: all | ads | keywords | extensions (default all). campaign_status: ENABLED | ENABLED_AND_PAUSED (default). Asset status is derived from the links (ENABLED>PAUSED>ORPHAN, UNKNOWN if the link queries failed). When the host has a persist directory the full payload goes to <date>-disapp-<cid>.json and the response is compact (persisted_to+summary).",
        input_schema: || {
            json!({
                "type": "object",
                "properties": {
                    "customer_id": { "type": "string", "description": "Account ID without dashes" },
                    "scope": { "type": "string", "default": "all", "description": "all | ads | keywords | extensions" },
                    "campaign_status": { "type": ["string", "null"] },
                    "persist_to": { "type": ["string", "null"], "description": "Optional path: writes the full payload to a file and returns the compact response (the host may restrict where files can be written). If omitted, the payload is saved to the persist directory of the host, when one is set." }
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
    use crate::Context;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    struct SeqStub(Vec<Value>, AtomicUsize);
    impl AdsTransport for SeqStub {
        fn search_stream(&self, _c: &str, _g: &str) -> Result<Value, Error> {
            let i = self.1.fetch_add(1, Ordering::SeqCst);
            self.0
                .get(i)
                .cloned()
                .ok_or_else(|| "stub exhausted".into())
        }
        fn post(&self, _p: &str, _b: &Value) -> Result<Value, Error> {
            unimplemented!()
        }
        fn get(&self, _p: &str) -> Result<Value, Error> {
            unimplemented!()
        }
    }

    fn ctx(responses: Vec<Value>) -> Context {
        let mut c = Context::new(Arc::new(SeqStub(responses, AtomicUsize::new(0))));
        c.today = Arc::new(|| chrono::NaiveDate::from_ymd_opt(2026, 8, 18).unwrap());
        c
    }

    fn chunks(rows: Vec<Value>) -> Value {
        json!([{ "results": rows }])
    }

    fn ad_row(topic_type: &str, topic: &str) -> Value {
        json!({
            "adGroupAd": {
                "ad": { "id": "42", "type": "RESPONSIVE_SEARCH_AD",
                        "finalUrls": ["https://example.com/"] },
                "status": "ENABLED",
                "policySummary": {
                    "reviewStatus": "REVIEWED", "approvalStatus": "DISAPPROVED",
                    "policyTopicEntries": [{
                        "type": topic_type, "topic": topic,
                        "evidences": [{ "textList": { "texts": ["ev1", "ev2"] } }]
                    }]
                }
            },
            "adGroup": { "id": "5", "name": "AG" },
            "campaign": { "id": "9", "name": "C" },
        })
    }

    #[test]
    fn scope_ads_severity_and_compact() {
        // scope=ads: a single query
        let c = ctx(vec![chunks(vec![ad_row(
            "PROHIBITED",
            "DESTINATION_NOT_WORKING",
        )])]);
        let out = handler(&c, &json!({"customer_id": "1", "scope": "ads"})).unwrap();
        assert_eq!(out["persist_skipped"], true);
        assert_eq!(out["summary"]["ads"], 1);
        assert_eq!(out["summary"]["high_severity"], 1);
        let e = &out["entities"][0];
        assert_eq!(e["entity_type"], "AD");
        assert_eq!(e["policy_topic"], "DESTINATION_NOT_WORKING");
        assert_eq!(e["severity"], "HIGH");
        assert_eq!(e["topic_summary"], "PROHIBITED"); // compact
        assert!(e.get("policy_topics").is_none());
        assert!(e.get("evidence_text").is_none());
        // key order of the output
        let keys: Vec<&String> = e.as_object().unwrap().keys().collect();
        assert_eq!(keys[0], "entity_type");
        assert_eq!(*keys.last().unwrap(), "topic_summary");
    }

    #[test]
    fn scope_invalid() {
        let c = ctx(vec![]);
        let err = handler(&c, &json!({"customer_id": "1", "scope": "bogus"})).unwrap_err();
        assert!(err.message.contains("invalid scope"));
    }

    #[test]
    fn keywords_reasons_and_severity() {
        let kw = json!({
            "adGroupCriterion": { "criterionId": "77", "status": "ENABLED",
                "keyword": { "text": "kw", "matchType": "EXACT" },
                "approvalStatus": "DISAPPROVED",
                "disapprovalReasons": ["reason"] },
            "adGroup": { "id": "5", "name": "AG" },
            "campaign": { "id": "9", "name": "C" },
        });
        let c = ctx(vec![chunks(vec![kw])]);
        let out = handler(&c, &json!({"customer_id": "1", "scope": "keywords"})).unwrap();
        let e = &out["entities"][0];
        assert_eq!(e["severity"], "HIGH"); // reasons present
        assert_eq!(e["keyword_text"], "kw");
        assert_eq!(out["summary"]["keywords"], 1);
    }

    #[test]
    fn asset_status_from_link_and_orphan() {
        let asset = json!({
            "asset": { "id": "300", "name": "SL", "type": "SITELINK",
                "policySummary": { "reviewStatus": "REVIEWED",
                    "approvalStatus": "DISAPPROVED",
                    "policyTopicEntries": [{ "type": "LIMITED", "topic": "T" }] } },
        });
        let links = |rows: Vec<Value>| chunks(rows);
        let c = ctx(vec![
            chunks(vec![asset.clone()]), // disapproved assets
            links(vec![
                json!({"campaignAsset": {"asset": "customers/1/assets/300", "status": "ENABLED"}}),
            ]),
            links(vec![]), // ad_group_asset
            links(vec![]), // customer_asset
            links(vec![]), // asset_group_asset
        ]);
        let out = handler(&c, &json!({"customer_id": "1", "scope": "extensions"})).unwrap();
        let e = &out["entities"][0];
        assert_eq!(e["entity_status"], "ENABLED");
        assert_eq!(e["severity"], "MEDIUM");
        // same asset but no link → ORPHAN
        let c = ctx(vec![
            chunks(vec![asset]),
            links(vec![]),
            links(vec![]),
            links(vec![]),
            links(vec![]),
        ]);
        let out = handler(&c, &json!({"customer_id": "1", "scope": "extensions"})).unwrap();
        assert_eq!(out["entities"][0]["entity_status"], "ORPHAN");
    }

    #[test]
    fn query_failed_produces_error_entity() {
        // scope=all: all 3 queries fail (stub exhausted)
        let c = ctx(vec![]);
        let out = handler(&c, &json!({"customer_id": "1"})).unwrap();
        assert_eq!(out["total"], 3);
        assert_eq!(out["summary"]["ads"], 0);
        let e = &out["entities"][0];
        assert_eq!(e["entity_type"], "AD");
        assert!(e["error"].as_str().unwrap().starts_with("query failed:"));
        assert_eq!(e["severity"], "UNKNOWN");
        assert!(e.get("topic_summary").is_none()); // error entities are not compacted
    }

    #[test]
    fn persist_explicit_on_tmp() {
        let tmp = tempfile::tempdir().unwrap();
        // Compact shape with auto-persist from the sink of the context (the
        // explicit persist_to has a dedicated test).
        let mut c = ctx(vec![chunks(vec![ad_row("LIMITED", "T")])]);
        c.sink.auto_persist_dir = Some(tmp.path().to_path_buf());
        let out = handler(&c, &json!({"customer_id": "1", "scope": "ads"})).unwrap();
        assert_eq!(out["persist_skipped"], false);
        assert_eq!(out["auto_persisted"], true);
        let path = out["persisted_to"].as_str().unwrap();
        assert!(path.contains("20260818-disapp-1.json"));
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(saved["entities"][0]["entity_type"], "AD");
        assert!(out.get("entities").is_none()); // compact response without the bulky block
    }

    #[test]
    fn schema_exposes_persist_to() {
        let schema = (tools::<Context>()[0].input_schema)();
        assert!(
            schema["properties"]["persist_to"].is_object(),
            "persist_to missing from the MCP schema"
        );
    }

    #[test]
    fn explicit_persist_to_from_the_wrapper() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        let dest = dir.join("disapp-explicit.json");
        let c = ctx(vec![chunks(vec![ad_row("LIMITED", "T")])]);
        let out = handler(
            &c,
            &json!({"customer_id": "1", "scope": "ads",
                    "persist_to": dest.to_str().unwrap()}),
        )
        .unwrap();
        assert_eq!(out["persist_skipped"], false);
        assert_eq!(out["auto_persisted"], false);
        let path = out["persisted_to"].as_str().unwrap();
        assert!(path.ends_with("disapp-explicit.json"));
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(saved["entities"][0]["entity_type"], "AD");
    }
}
