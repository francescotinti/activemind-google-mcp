//! `gads_audit_sitelink_coverage`.
//!
//! Arguments: only `customer_id` + `campaign_status`; no result cap.
//!
//! 5 fault-tolerant GAQL queries, run in sequence: every error lands in
//! `query_errors[label]` and its section carries on empty.
//!
//! Behaviours kept for output compatibility, and notes:
//! - the GAQL sent is the template as written, NOT stripped (leading newline
//!   and indentation included), with `{campaign_status_filter}` replaced;
//! - `query_errors[label]` has the shape {error, source,
//!   errors:[{message,type}], gaql_snippet}; for errors that do not come from
//!   the API, `source` is "internal";
//! - STABLE sorts on search_audit, asset_groups and alerts; map insertion
//!   orders are preserved (first occurrence);
//! - `adgroup_sitelinks` is emitted in the Search entry only when non-empty;
//! - ad group name: the last row wins.

use activemind_utils::Error;
use std::collections::{HashMap, HashSet};

use crate::gaql;
use crate::transport::results_from_chunks;
use serde_json::{json, Map, Value};

use activemind_utils::tool::Tool;

use crate::AdsContext;

// ── Thresholds ────────────────────────────────────────────────────────

const MIN_SITELINKS_SEARCH: usize = 6;
const MIN_SITELINKS_PMAX: i64 = 6;

/// Asset types that mark a PMax asset group with creatives (not feed-only).
const PMAX_CREATIVE_TYPES: [&str; 10] = [
    "HEADLINE",
    "LONG_HEADLINE",
    "DESCRIPTION",
    "MARKETING_IMAGE",
    "SQUARE_MARKETING_IMAGE",
    "LOGO",
    "LANDSCAPE_LOGO",
    "YOUTUBE_VIDEO",
    "CALL_TO_ACTION_SELECTION",
    "BUSINESS_NAME",
];

// ── GAQL templates (sent as written, NOT stripped) ──

const GAQL_ACCOUNT_SITELINKS: &str = "
    SELECT
        asset.id,
        asset.sitelink_asset.link_text,
        asset.final_urls
    FROM customer_asset
    WHERE customer_asset.field_type = 'SITELINK'
      AND customer_asset.status != 'REMOVED'
";

const GAQL_CAMPAIGN_SITELINKS: &str = "
    SELECT
        asset.id,
        asset.sitelink_asset.link_text,
        asset.final_urls,
        campaign.id,
        campaign.name,
        campaign.status,
        campaign.serving_status,
        campaign.advertising_channel_type
    FROM campaign_asset
    WHERE campaign_asset.field_type = 'SITELINK'
      AND campaign_asset.status != 'REMOVED'
      AND {campaign_status_filter}
";

const GAQL_ADGROUP_SITELINKS: &str = "
    SELECT
        asset.id,
        asset.sitelink_asset.link_text,
        asset.final_urls,
        campaign.id,
        campaign.name,
        campaign.status,
        campaign.advertising_channel_type,
        ad_group.id,
        ad_group.name,
        ad_group.status
    FROM ad_group_asset
    WHERE ad_group_asset.field_type = 'SITELINK'
      AND ad_group_asset.status != 'REMOVED'
      AND {campaign_status_filter}
      AND ad_group.status != 'REMOVED'
      AND campaign.advertising_channel_type = 'SEARCH'
";

const GAQL_ALL_CAMPAIGNS: &str = "
    SELECT
        campaign.id,
        campaign.name,
        campaign.advertising_channel_type
    FROM campaign
    WHERE {campaign_status_filter}
      AND campaign.advertising_channel_type IN ('SEARCH', 'PERFORMANCE_MAX')
";

const GAQL_PMAX_ASSET_GROUP_ASSETS: &str = "
    SELECT
        asset_group.id,
        asset_group.name,
        asset_group_asset.field_type,
        campaign.id,
        campaign.name
    FROM asset_group_asset
    WHERE asset_group_asset.status != 'REMOVED'
      AND {campaign_status_filter}
      AND campaign.advertising_channel_type = 'PERFORMANCE_MAX'
";

// ── Helpers ──────────────────────────────────────────────────────

use activemind_utils::pyish::id_str;

/// Brief sitelink format (fixed key order).
fn format_sitelink_brief(row: &Value) -> Value {
    let asset = &row["asset"];
    let url = asset["finalUrls"]
        .as_array()
        .and_then(|urls| urls.first())
        .cloned()
        .unwrap_or(Value::Null);
    json!({
        "asset_id": id_str(&asset["id"]),
        "text": asset["sitelinkAsset"]["linkText"].as_str().unwrap_or(""),
        "url": url,
    })
}

/// Error entry plus `gaql_snippet` (200 chars): a Google Ads failure found in
/// the REST body of the transport error is reported with source
/// "google_ads_api", request_id and typed errors; anything else falls back
/// to "internal".
fn query_error_entry(err: &Error, gaql_text: &str) -> Value {
    let snippet: String = gaql_text.trim().chars().take(200).collect();
    let mut shape = crate::error::error_shape(err);
    shape["gaql_snippet"] = json!(snippet);
    shape
}

/// Ordered map insert: position of the first occurrence, name of the last
/// assignment.
fn upsert(vec: &mut Vec<(String, String)>, key: String, val: String) {
    match vec.iter_mut().find(|(k, _)| *k == key) {
        Some(entry) => entry.1 = val,
        None => vec.push((key, val)),
    }
}

fn status_rank_search(v: &Value) -> u8 {
    match v["status"].as_str() {
        Some("CRITICAL") => 0,
        Some("WARNING") => 1,
        Some("OK") => 2,
        _ => 9,
    }
}

fn status_rank_ag(v: &Value) -> u8 {
    match v["status"].as_str() {
        Some("CRITICAL") => 0,
        Some("WARNING") => 1,
        Some("OK") => 2,
        Some("SKIP") => 3,
        _ => 9,
    }
}

/// Aggregated state of a PMax asset group while scanning the rows.
struct AgData {
    id: String,
    name: String,
    campaign_id: String,
    // campaign_name is not stored: nothing downstream reads it.
    field_types: HashSet<String>,
    sitelink_count: i64,
}

// ── Main tool ────────────────────────────────────────────────────

fn handler<C: AdsContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    // Validation order: campaign_status first.
    let campaign_status = gaql::validate_campaign_status_filter(args["campaign_status"].as_str())?;
    let customer_id = gaql::clean_customer_id(args["customer_id"].as_str().unwrap_or(""));
    if customer_id.is_empty() {
        return Err(Error::invalid("missing customer_id"));
    }
    let status_clause = ctx.campaign_status_clause(campaign_status.as_deref());

    let query_specs: [(&str, String); 5] = [
        ("account_sitelinks", GAQL_ACCOUNT_SITELINKS.to_string()),
        (
            "campaign_sitelinks",
            GAQL_CAMPAIGN_SITELINKS.replace("{campaign_status_filter}", status_clause),
        ),
        (
            "adgroup_sitelinks",
            GAQL_ADGROUP_SITELINKS.replace("{campaign_status_filter}", status_clause),
        ),
        (
            "all_campaigns",
            GAQL_ALL_CAMPAIGNS.replace("{campaign_status_filter}", status_clause),
        ),
        (
            "pmax_asset_groups",
            GAQL_PMAX_ASSET_GROUP_ASSETS.replace("{campaign_status_filter}", status_clause),
        ),
    ];

    let mut query_errors = Map::new();
    let mut safe_rows: Vec<Vec<Value>> = Vec::with_capacity(query_specs.len());
    for (label, gaql_text) in &query_specs {
        match ctx
            .ads()
            .search_stream(&customer_id, gaql_text)
            .and_then(|body| results_from_chunks(&body))
        {
            Ok(rows) => safe_rows.push(rows),
            Err(exc) => {
                query_errors.insert((*label).to_string(), query_error_entry(&exc, gaql_text));
                safe_rows.push(Vec::new());
            }
        }
    }
    let rows_account = &safe_rows[0];
    let rows_campaign_sl = &safe_rows[1];
    let rows_adgroup_sl = &safe_rows[2];
    let rows_campaigns = &safe_rows[3];
    let rows_pmax_ag = &safe_rows[4];

    let mut alerts: Vec<Value> = Vec::new();

    // ── 1. Account-level sitelinks ────────────────────────────────

    let account_sitelinks: Vec<Value> = rows_account.iter().map(format_sitelink_brief).collect();

    // ── 2. Search and PMax campaign index (insertion order) ────────

    let mut search_campaigns: Vec<(String, String)> = Vec::new();
    let mut pmax_campaigns: Vec<(String, String)> = Vec::new();
    for row in rows_campaigns {
        let cid = id_str(&row["campaign"]["id"]);
        let cname = row["campaign"]["name"].as_str().unwrap_or("").to_string();
        match row["campaign"]["advertisingChannelType"].as_str() {
            Some("SEARCH") => upsert(&mut search_campaigns, cid, cname),
            Some("PERFORMANCE_MAX") => upsert(&mut pmax_campaigns, cid, cname),
            _ => {}
        }
    }

    // ── 3. Campaign-level sitelinks (Search + PMax) ───────────────

    let mut campaign_sitelinks: HashMap<String, Vec<Value>> = HashMap::new();
    for row in rows_campaign_sl {
        campaign_sitelinks
            .entry(id_str(&row["campaign"]["id"]))
            .or_default()
            .push(format_sitelink_brief(row));
    }

    // ── 4. Ad group-level sitelinks (Search) ──────────────────────

    // {campaign_id: [(adgroup_id, n_sitelinks)]} in insertion order.
    let mut adgroup_sitelinks: HashMap<String, Vec<(String, usize)>> = HashMap::new();
    let mut adgroup_names: HashMap<String, String> = HashMap::new();
    for row in rows_adgroup_sl {
        let cid = id_str(&row["campaign"]["id"]);
        let agid = id_str(&row["adGroup"]["id"]);
        adgroup_names.insert(
            agid.clone(),
            row["adGroup"]["name"].as_str().unwrap_or("").to_string(),
        );
        let per_campaign = adgroup_sitelinks.entry(cid).or_default();
        match per_campaign.iter_mut().find(|(k, _)| *k == agid) {
            Some(entry) => entry.1 += 1,
            None => per_campaign.push((agid, 1)),
        }
    }

    // ── 5. PMax asset group analysis (insertion order) ────────────

    let mut ag_data: Vec<AgData> = Vec::new();
    let mut ag_index: HashMap<String, usize> = HashMap::new();
    for row in rows_pmax_ag {
        let agid = id_str(&row["assetGroup"]["id"]);
        let idx = *ag_index.entry(agid.clone()).or_insert_with(|| {
            ag_data.push(AgData {
                id: agid.clone(),
                name: row["assetGroup"]["name"].as_str().unwrap_or("").to_string(),
                campaign_id: id_str(&row["campaign"]["id"]),
                field_types: HashSet::new(),
                sitelink_count: 0,
            });
            ag_data.len() - 1
        });
        let ft = row["assetGroupAsset"]["fieldType"]
            .as_str()
            .unwrap_or("")
            .to_string();
        if ft == "SITELINK" {
            ag_data[idx].sitelink_count += 1;
        }
        ag_data[idx].field_types.insert(ft);
    }

    // ── 6. Build Search campaign audit ────────────────────────────

    let mut search_audit: Vec<Value> = Vec::new();
    for (cid, cname) in &search_campaigns {
        let c_count = campaign_sitelinks.get(cid).map_or(0, Vec::len);

        let ag_entries: Vec<Value> = adgroup_sitelinks
            .get(cid)
            .map(|list| {
                list.iter()
                    .map(|(agid, n)| {
                        json!({
                            "adgroup_id": agid,
                            "adgroup_name": adgroup_names.get(agid).cloned().unwrap_or_default(),
                            "sitelinks": n,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();

        let status = if c_count >= MIN_SITELINKS_SEARCH {
            "OK"
        } else if c_count == 0 {
            if account_sitelinks.is_empty() {
                alerts.push(json!({
                    "level": "CRITICAL",
                    "campaign_id": cid,
                    "campaign_name": cname,
                    "type": "SEARCH",
                    "message": "0 campaign-level sitelinks AND 0 account sitelinks. \
                                No sitelink will be shown.",
                }));
                "CRITICAL"
            } else {
                alerts.push(json!({
                    "level": "WARNING",
                    "campaign_id": cid,
                    "campaign_name": cname,
                    "type": "SEARCH",
                    "message": format!(
                        "0 campaign-level sitelinks. Google will use the {} account sitelinks, \
                         which may not be relevant.",
                        account_sitelinks.len()
                    ),
                }));
                "WARNING"
            }
        } else {
            alerts.push(json!({
                "level": "WARNING",
                "campaign_id": cid,
                "campaign_name": cname,
                "type": "SEARCH",
                "message": format!(
                    "{c_count} campaign sitelinks (recommended minimum: {MIN_SITELINKS_SEARCH})."
                ),
            }));
            "WARNING"
        };

        let mut entry = Map::new();
        entry.insert("campaign_id".into(), json!(cid));
        entry.insert("campaign_name".into(), json!(cname));
        entry.insert("campaign_sitelinks".into(), json!(c_count));
        entry.insert("status".into(), json!(status));
        if !ag_entries.is_empty() {
            entry.insert("adgroup_sitelinks".into(), json!(ag_entries));
        }
        search_audit.push(Value::Object(entry));
    }

    // Sort: problems first (stable sort).
    search_audit.sort_by_key(status_rank_search);

    // ── 7. Build PMax audit ───────────────────────────────────────

    // Group asset groups by campaign, in the insertion order of ag_data.
    let mut pmax_by_campaign: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, data) in ag_data.iter().enumerate() {
        pmax_by_campaign
            .entry(data.campaign_id.clone())
            .or_default()
            .push(i);
    }

    let mut pmax_audit: Vec<Value> = Vec::new();
    for (cid, cname) in &pmax_campaigns {
        let empty: Vec<usize> = Vec::new();
        let ag_ids = pmax_by_campaign.get(cid).unwrap_or(&empty);
        let mut asset_groups_audit: Vec<Value> = Vec::new();

        for &i in ag_ids {
            let data = &ag_data[i];
            let has_creative = data
                .field_types
                .iter()
                .any(|ft| PMAX_CREATIVE_TYPES.contains(&ft.as_str()));
            let sl_count = data.sitelink_count;

            let ag_status = if has_creative {
                if sl_count >= MIN_SITELINKS_PMAX {
                    "OK"
                } else if sl_count == 0 {
                    alerts.push(json!({
                        "level": "CRITICAL",
                        "campaign_id": cid,
                        "campaign_name": cname,
                        "type": "PMAX",
                        "asset_group_id": data.id,
                        "asset_group_name": data.name,
                        "message": format!(
                            "Asset group with creatives but 0 sitelinks \
                             (minimum: {MIN_SITELINKS_PMAX})."
                        ),
                    }));
                    "CRITICAL"
                } else {
                    alerts.push(json!({
                        "level": "WARNING",
                        "campaign_id": cid,
                        "campaign_name": cname,
                        "type": "PMAX",
                        "asset_group_id": data.id,
                        "asset_group_name": data.name,
                        "message": format!(
                            "{sl_count} sitelinks (recommended minimum: {MIN_SITELINKS_PMAX})."
                        ),
                    }));
                    "WARNING"
                }
            } else {
                "SKIP" // Feed-only, sitelinks not required
            };

            asset_groups_audit.push(json!({
                "asset_group_id": data.id,
                "asset_group_name": data.name,
                "has_creative_assets": has_creative,
                "sitelinks": sl_count,
                "status": ag_status,
            }));
        }

        // Sort: problems first, skips last (stable sort).
        asset_groups_audit.sort_by_key(status_rank_ag);

        pmax_audit.push(json!({
            "campaign_id": cid,
            "campaign_name": cname,
            "campaign_sitelinks": campaign_sitelinks.get(cid).map_or(0, Vec::len),
            "asset_groups": asset_groups_audit,
        }));
    }

    // Sort alerts: CRITICAL first (stable sort).
    alerts.sort_by_key(|a| match a["level"].as_str() {
        Some("CRITICAL") => 0,
        Some("WARNING") => 1,
        _ => 9,
    });

    let partial_results = !query_errors.is_empty();
    Ok(json!({
        "customer_id": customer_id,
        "account_sitelinks": account_sitelinks.len(),
        "account_sitelink_details": account_sitelinks,
        "search_campaigns": search_audit,
        "pmax_campaigns": pmax_audit,
        "total_alerts": alerts.len(),
        "alerts": alerts,
        "query_errors": Value::Object(query_errors),
        "partial_results": partial_results,
    }))
}

pub fn tools<C: AdsContext>() -> Vec<Tool<C>> {
    vec![Tool {
        name: "gads_audit_sitelink_coverage",
        description: "Sitelink coverage audit: checks that Search and PMax campaigns have enough sitelinks at every level. Checks account-level sitelinks (the fallback Google uses when campaign-level ones are missing), Search campaigns (at least 6 campaign-level sitelinks + any ad group ones) and PMax asset groups with creatives (at least 6 sitelinks). campaign_status: ENABLED | ENABLED_AND_PAUSED (default). Returns JSON with the audit for Search and PMax, CRITICAL/WARNING alerts, and account sitelink details.",
        input_schema: || {
            json!({
                "type": "object",
                "properties": {
                    "customer_id": { "type": "string", "description": "Account ID without dashes, e.g. 1234567890" },
                    "campaign_status": { "type": ["string", "null"] }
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

    /// Sequential stub: one response (or error) per call, records the GAQL queries.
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

    fn sl_asset(id: &str, text: &str, url: Option<&str>) -> Value {
        let mut asset = json!({ "id": id, "sitelinkAsset": { "linkText": text } });
        if let Some(u) = url {
            asset["finalUrls"] = json!([u]);
        }
        asset
    }

    fn campaign_row(id: &str, name: &str, channel: &str) -> Value {
        json!({ "campaign": { "id": id, "name": name, "advertisingChannelType": channel } })
    }

    fn campaign_sl_rows(cid: &str, n: usize) -> Vec<Value> {
        (0..n)
            .map(|i| {
                json!({
                    "asset": sl_asset(&format!("a{cid}{i}"), "t", Some("https://x")),
                    "campaign": { "id": cid, "name": format!("C{cid}"),
                                  "advertisingChannelType": "SEARCH" }
                })
            })
            .collect()
    }

    fn pmax_ag_row(agid: &str, cid: &str, field_type: &str) -> Value {
        json!({
            "assetGroup": { "id": agid, "name": format!("AG{agid}") },
            "assetGroupAsset": { "fieldType": field_type },
            "campaign": { "id": cid, "name": format!("P{cid}") }
        })
    }

    #[test]
    fn audit_complete_shape_and_alert() {
        // account: 2 sitelinks; campaigns: S1 (6 sl, OK), S2 (0 sl → WARNING,
        // account fallback), P1 PMax; adgroup sl for S1; PMax AGs: creative +
        // 0 sitelinks (CRITICAL) and feed-only (SKIP).
        let account = chunks(vec![
            json!({"asset": sl_asset("10", "Company info", Some("https://a"))}),
            json!({"asset": sl_asset("11", "Contact", None)}),
        ]);
        let campaign_sl = chunks(campaign_sl_rows("1", 6));
        let adgroup_sl = chunks(vec![
            json!({"asset": sl_asset("20", "t", None),
                    "campaign": {"id": "1"},
                    "adGroup": {"id": "100", "name": "AdG hundred"}}),
            json!({"asset": sl_asset("21", "t", None),
                    "campaign": {"id": "1"},
                    "adGroup": {"id": "100", "name": "AdG hundred"}}),
        ]);
        let all_campaigns = chunks(vec![
            campaign_row("1", "Search one", "SEARCH"),
            campaign_row("2", "Search two", "SEARCH"),
            campaign_row("9", "PMax nine", "PERFORMANCE_MAX"),
        ]);
        let pmax_ag = chunks(vec![
            pmax_ag_row("500", "9", "HEADLINE"),
            pmax_ag_row("500", "9", "DESCRIPTION"),
            pmax_ag_row("501", "9", "PRODUCT_LISTING_GROUP"),
        ]);
        let (c, _) = ctx(vec![
            Ok(account),
            Ok(campaign_sl),
            Ok(adgroup_sl),
            Ok(all_campaigns),
            Ok(pmax_ag),
        ]);
        let out = handler(&c, &json!({"customer_id": "123"})).unwrap();

        // top-level key order
        let top: Vec<&String> = out.as_object().unwrap().keys().collect();
        assert_eq!(
            top,
            [
                "customer_id",
                "account_sitelinks",
                "account_sitelink_details",
                "search_campaigns",
                "pmax_campaigns",
                "total_alerts",
                "alerts",
                "query_errors",
                "partial_results"
            ]
        );
        assert_eq!(out["customer_id"], "123");
        assert_eq!(out["account_sitelinks"], 2);
        assert_eq!(
            out["account_sitelink_details"][0],
            json!({"asset_id": "10", "text": "Company info", "url": "https://a"})
        );
        assert_eq!(out["account_sitelink_details"][1]["url"], Value::Null);

        // Search: stable sort, problems first → S2 (WARNING) then S1 (OK)
        let s = out["search_campaigns"].as_array().unwrap();
        assert_eq!(s[0]["campaign_id"], "2");
        assert_eq!(s[0]["status"], "WARNING");
        assert!(s[0].get("adgroup_sitelinks").is_none());
        assert_eq!(s[1]["campaign_id"], "1");
        assert_eq!(s[1]["status"], "OK");
        assert_eq!(s[1]["campaign_sitelinks"], 6);
        assert_eq!(
            s[1]["adgroup_sitelinks"][0],
            json!({"adgroup_id": "100", "adgroup_name": "AdG hundred", "sitelinks": 2})
        );

        // PMax: CRITICAL AG first, SKIP last
        let p = &out["pmax_campaigns"][0];
        assert_eq!(p["campaign_id"], "9");
        assert_eq!(p["campaign_sitelinks"], 0);
        let ags = p["asset_groups"].as_array().unwrap();
        assert_eq!(ags[0]["asset_group_id"], "500");
        assert_eq!(ags[0]["status"], "CRITICAL");
        assert_eq!(ags[0]["has_creative_assets"], true);
        assert_eq!(ags[0]["sitelinks"], 0);
        assert_eq!(ags[1]["asset_group_id"], "501");
        assert_eq!(ags[1]["status"], "SKIP");
        assert_eq!(ags[1]["has_creative_assets"], false);

        // alerts: PMax CRITICAL first (stable sort) then Search WARNING
        assert_eq!(out["total_alerts"], 2);
        let a = out["alerts"].as_array().unwrap();
        assert_eq!(a[0]["level"], "CRITICAL");
        assert_eq!(a[0]["type"], "PMAX");
        assert_eq!(
            a[0]["message"],
            "Asset group with creatives but 0 sitelinks (minimum: 6)."
        );
        assert_eq!(
            a[0].as_object().unwrap().keys().collect::<Vec<_>>(),
            [
                "level",
                "campaign_id",
                "campaign_name",
                "type",
                "asset_group_id",
                "asset_group_name",
                "message"
            ]
        );
        assert_eq!(a[1]["level"], "WARNING");
        assert_eq!(
            a[1]["message"],
            "0 campaign-level sitelinks. Google will use the 2 account sitelinks, \
             which may not be relevant."
        );

        assert_eq!(out["query_errors"], json!({}));
        assert_eq!(out["partial_results"], false);
    }

    #[test]
    fn search_critical_without_sitelink_account() {
        let (c, _) = ctx(vec![
            Ok(chunks(vec![])),
            Ok(chunks(vec![])),
            Ok(chunks(vec![])),
            Ok(chunks(vec![campaign_row("1", "Alone", "SEARCH")])),
            Ok(chunks(vec![])),
        ]);
        let out = handler(&c, &json!({"customer_id": "1"})).unwrap();
        assert_eq!(out["search_campaigns"][0]["status"], "CRITICAL");
        assert_eq!(
            out["alerts"][0]["message"],
            "0 campaign-level sitelinks AND 0 account sitelinks. \
             No sitelink will be shown."
        );
    }

    #[test]
    fn search_warning_partial_and_pmax_warning() {
        let (c, _) = ctx(vec![
            Ok(chunks(vec![])),
            Ok(chunks(campaign_sl_rows("1", 3))),
            Ok(chunks(vec![])),
            Ok(chunks(vec![
                campaign_row("1", "S", "SEARCH"),
                campaign_row("9", "P", "PERFORMANCE_MAX"),
            ])),
            Ok(chunks(vec![
                pmax_ag_row("500", "9", "HEADLINE"),
                pmax_ag_row("500", "9", "SITELINK"),
                pmax_ag_row("500", "9", "SITELINK"),
            ])),
        ]);
        let out = handler(&c, &json!({"customer_id": "1"})).unwrap();
        assert_eq!(out["search_campaigns"][0]["status"], "WARNING");
        let msgs: Vec<&str> = out["alerts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["message"].as_str().unwrap())
            .collect();
        assert!(msgs.contains(&"3 campaign sitelinks (recommended minimum: 6)."));
        assert!(msgs.contains(&"2 sitelinks (recommended minimum: 6)."));
        let ag = &out["pmax_campaigns"][0]["asset_groups"][0];
        assert_eq!(ag["status"], "WARNING");
        assert_eq!(ag["sitelinks"], 2);
    }

    #[test]
    fn query_failed_section_partial() {
        let (c, _) = ctx(vec![
            Ok(chunks(vec![json!({"asset": sl_asset("10", "t", None)})])),
            Err("Google Ads API HTTP 400: INVALID_ARGUMENT".into()),
            Ok(chunks(vec![])),
            Ok(chunks(vec![campaign_row("1", "S", "SEARCH")])),
            Ok(chunks(vec![])),
        ]);
        let out = handler(&c, &json!({"customer_id": "1"})).unwrap();
        assert_eq!(out["partial_results"], true);
        let qe = &out["query_errors"]["campaign_sitelinks"];
        assert_eq!(qe["error"], true);
        assert_eq!(qe["source"], "internal");
        assert_eq!(
            qe["errors"][0]["message"],
            "Google Ads API HTTP 400: INVALID_ARGUMENT"
        );
        let snippet = qe["gaql_snippet"].as_str().unwrap();
        assert!(snippet.starts_with("SELECT"));
        assert!(snippet.chars().count() <= 200);
        // the other sections carry on: Search campaign without sl → WARNING
        // (account sitelinks present), no abort
        assert_eq!(out["account_sitelinks"], 1);
        assert_eq!(out["search_campaigns"][0]["status"], "WARNING");
    }

    #[test]
    fn status_clause_replaced_in_the_gaql() {
        let (c, stub) = ctx(vec![
            Ok(chunks(vec![])),
            Ok(chunks(vec![])),
            Ok(chunks(vec![])),
            Ok(chunks(vec![])),
            Ok(chunks(vec![])),
        ]);
        handler(
            &c,
            &json!({"customer_id": "1", "campaign_status": "enabled"}),
        )
        .unwrap();
        let gaqls = stub.2.lock().unwrap();
        assert_eq!(gaqls.len(), 5);
        // template NOT stripped
        assert!(gaqls[0].starts_with("\n    SELECT"));
        assert!(!gaqls[0].contains("{campaign_status_filter}"));
        for g in gaqls.iter().skip(1) {
            assert!(g.contains("campaign.status = 'ENABLED'"));
            assert!(!g.contains("{campaign_status_filter}"));
        }
        // default ENABLED_AND_PAUSED → status != 'REMOVED'
        drop(gaqls);
        let (c2, stub2) = ctx(vec![
            Ok(chunks(vec![])),
            Ok(chunks(vec![])),
            Ok(chunks(vec![])),
            Ok(chunks(vec![])),
            Ok(chunks(vec![])),
        ]);
        handler(&c2, &json!({"customer_id": "1"})).unwrap();
        assert!(stub2.2.lock().unwrap()[1].contains("campaign.status != 'REMOVED'"));
    }

    #[test]
    fn campaign_status_not_valid() {
        let (c, _) = ctx(vec![]);
        let err = handler(
            &c,
            &json!({"customer_id": "1", "campaign_status": "PAUSED"}),
        )
        .unwrap_err();
        assert!(err.message.contains("invalid campaign_status"));
    }

    #[test]
    fn all_the_query_failed_envelope_complete() {
        let (c, _) = ctx(vec![
            Err("e1".into()),
            Err("e2".into()),
            Err("e3".into()),
            Err("e4".into()),
            Err("e5".into()),
        ]);
        let out = handler(&c, &json!({"customer_id": "1"})).unwrap();
        assert_eq!(out["partial_results"], true);
        let labels: Vec<&String> = out["query_errors"].as_object().unwrap().keys().collect();
        assert_eq!(
            labels,
            [
                "account_sitelinks",
                "campaign_sitelinks",
                "adgroup_sitelinks",
                "all_campaigns",
                "pmax_asset_groups"
            ]
        );
        assert_eq!(out["account_sitelinks"], 0);
        assert_eq!(out["search_campaigns"], json!([]));
        assert_eq!(out["pmax_campaigns"], json!([]));
        assert_eq!(out["total_alerts"], 0);
    }
}
