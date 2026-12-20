//! `gads_get_search_terms`: search terms report (`compact` defaults to false,
//! `mode` defaults to "summary", `limit` defaults to 200 unless the host
//! sets a row cap).
//!
//! Behaviour notes:
//! - "summary" mode ignores offset/pagination, but the GAQL still fetches
//!   `offset + limit` rows;
//! - `has_more = offset + limit < total_available`, where total_available =
//!   rows fetched (never above the LIMIT: in practice always false on real data);
//! - stable descending sorts (equal keys keep their original order);
//! - `waste_cost_top20` / cannibalization `total_cost` = f64 sum in list
//!   order, then rounded to 2 decimals half-even.

use activemind_utils::Error;
use std::collections::HashMap;

use crate::dates::{DateDefaults, DateWindow};
use crate::gaql;
use crate::metrics::{
    base_metrics_from_rest, dec_from_json_number, i64_of, micros_to_decimal, quantize2_f64,
};
use crate::transport::results_from_chunks;
use rust_decimal::Decimal;
use serde_json::{json, Map, Value};

use activemind_utils::tool::{RowSink, Tool};

use crate::AdsContext;

const VALID_MODES: [&str; 2] = ["detail", "summary"];

use activemind_utils::pyish::py_round2;

/// Formats a search term from the camelCase REST row.
fn format_search_term(row: &Value, compact: bool) -> Value {
    let term = row["searchTermView"]["searchTerm"].as_str().unwrap_or("");
    let cid = i64_of(&row["campaign"]["id"]).to_string();
    let agid = i64_of(&row["adGroup"]["id"]).to_string();
    let mut result = Map::new();
    if compact {
        result.insert("st".into(), json!(term));
        result.insert("cid".into(), json!(cid));
        result.insert("agid".into(), json!(agid));
    } else {
        result.insert("search_term".into(), json!(term));
        result.insert("campaign_id".into(), json!(cid));
        result.insert("ad_group_id".into(), json!(agid));
        result.insert(
            "campaign_name".into(),
            json!(row["campaign"]["name"].as_str().unwrap_or("")),
        );
        result.insert(
            "ad_group_name".into(),
            json!(row["adGroup"]["name"].as_str().unwrap_or("")),
        );
    }
    for (key, val) in base_metrics_from_rest(&row["metrics"], compact) {
        result.insert(key.into(), val);
    }
    Value::Object(result)
}

/// Builds the id → name lookup (first occurrence wins, order preserved).
fn build_lookup(page: &[&Value]) -> (Map<String, Value>, Map<String, Value>) {
    let mut campaigns = Map::new();
    let mut ad_groups = Map::new();
    for row in page {
        let cid = i64_of(&row["campaign"]["id"]).to_string();
        let agid = i64_of(&row["adGroup"]["id"]).to_string();
        campaigns
            .entry(cid.clone())
            .or_insert_with(|| json!(row["campaign"]["name"].as_str().unwrap_or("")));
        ad_groups.entry(agid).or_insert_with(|| {
            json!({
                "name": row["adGroup"]["name"].as_str().unwrap_or(""),
                "campaign_id": cid,
            })
        });
    }
    (campaigns, ad_groups)
}

struct CampAgg {
    name: String,
    terms: i64,
    impressions: i64,
    clicks: i64,
    cost_micros: i64,
    conversions: Decimal,
    conversions_value: Decimal,
}

struct AgEntry {
    agid: String,
    campaign: String,
    ad_group: String,
    impressions: i64,
    cost: f64,
    conversions: f64,
}

struct TermAgg {
    term: String,
    ad_groups: Vec<AgEntry>,
}

/// Builds the summary (pre-aggregated report).
fn build_summary(rows: &[Value]) -> Value {
    let mut total_imp: i64 = 0;
    let mut total_clicks: i64 = 0;
    let mut total_cost_micros: i64 = 0;
    let mut total_conv = Decimal::ZERO;
    let mut total_conv_value = Decimal::ZERO;

    let mut campaigns: Vec<CampAgg> = Vec::new();
    let mut camp_idx: HashMap<String, usize> = HashMap::new();
    // (cost, entry) / (impressions, entry): the sort key stays typed.
    let mut high_cost_zero_conv: Vec<(f64, Value)> = Vec::new();
    let mut zero_click_items: Vec<(i64, Value)> = Vec::new();
    let mut terms_agg: Vec<TermAgg> = Vec::new();
    let mut term_idx: HashMap<String, usize> = HashMap::new();

    for row in rows {
        let m = &row["metrics"];
        let cid = i64_of(&row["campaign"]["id"]).to_string();
        let agid = i64_of(&row["adGroup"]["id"]).to_string();
        let term = row["searchTermView"]["searchTerm"].as_str().unwrap_or("");
        let campaign_name = row["campaign"]["name"].as_str().unwrap_or("");
        let adgroup_name = row["adGroup"]["name"].as_str().unwrap_or("");
        let impressions = i64_of(&m["impressions"]);
        let clicks = i64_of(&m["clicks"]);
        let cost_micros = i64_of(&m["costMicros"]);
        let conv = dec_from_json_number(&m["conversions"]);
        let conv_value = dec_from_json_number(&m["conversionsValue"]);

        total_imp += impressions;
        total_clicks += clicks;
        total_cost_micros += cost_micros;
        total_conv += conv;
        total_conv_value += conv_value;

        // By campaign (first-occurrence order)
        let idx = *camp_idx.entry(cid.clone()).or_insert_with(|| {
            campaigns.push(CampAgg {
                name: campaign_name.to_string(),
                terms: 0,
                impressions: 0,
                clicks: 0,
                cost_micros: 0,
                conversions: Decimal::ZERO,
                conversions_value: Decimal::ZERO,
            });
            campaigns.len() - 1
        });
        let bc = &mut campaigns[idx];
        bc.terms += 1;
        bc.impressions += impressions;
        bc.clicks += clicks;
        bc.cost_micros += cost_micros;
        bc.conversions += conv;
        bc.conversions_value += conv_value;

        // High cost zero conv
        if conv.is_zero() && cost_micros > 0 {
            let cost = quantize2_f64(micros_to_decimal(cost_micros));
            high_cost_zero_conv.push((
                cost,
                json!({
                    "term": term,
                    "campaign": campaign_name,
                    "ad_group": adgroup_name,
                    "impressions": impressions,
                    "clicks": clicks,
                    "cost": cost,
                }),
            ));
        }

        // Zero click
        if clicks == 0 && impressions >= 3 {
            zero_click_items.push((
                impressions,
                json!({
                    "term": term,
                    "campaign": campaign_name,
                    "ad_group": adgroup_name,
                    "impressions": impressions,
                }),
            ));
        }

        // Cannibalization (map assignment: overwrites the same agid
        // keeping its insertion position)
        if impressions >= 3 {
            let entry = AgEntry {
                agid: agid.clone(),
                campaign: campaign_name.to_string(),
                ad_group: adgroup_name.to_string(),
                impressions,
                cost: quantize2_f64(micros_to_decimal(cost_micros)),
                conversions: quantize2_f64(conv),
            };
            let t_idx = *term_idx.entry(term.to_string()).or_insert_with(|| {
                terms_agg.push(TermAgg {
                    term: term.to_string(),
                    ad_groups: Vec::new(),
                });
                terms_agg.len() - 1
            });
            let ags = &mut terms_agg[t_idx].ad_groups;
            match ags.iter_mut().find(|a| a.agid == agid) {
                Some(existing) => *existing = entry,
                None => ags.push(entry),
            }
        }
    }

    // Finalise by_campaign
    let campaigns_list: Vec<Value> = campaigns
        .iter()
        .map(|bc| {
            json!({
                "campaign": bc.name,
                "terms": bc.terms,
                "impressions": bc.impressions,
                "clicks": bc.clicks,
                "cost": quantize2_f64(micros_to_decimal(bc.cost_micros)),
                "conversions": quantize2_f64(bc.conversions),
                "conversions_value": quantize2_f64(bc.conversions_value),
            })
        })
        .collect();

    // Sort by cost desc (stable), top 20
    high_cost_zero_conv.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    high_cost_zero_conv.truncate(20);

    // Sort by impressions desc (stable), top 30
    zero_click_items.sort_by_key(|item| std::cmp::Reverse(item.0));
    zero_click_items.truncate(30);

    // Cannibalization: only terms in 2+ ad groups
    let mut cannibalization: Vec<(i64, Value)> = Vec::new();
    for t in &terms_agg {
        if t.ad_groups.len() >= 2 {
            let total_imp_term: i64 = t.ad_groups.iter().map(|ag| ag.impressions).sum();
            let total_cost_term: f64 = t.ad_groups.iter().map(|ag| ag.cost).sum();
            let total_conv_term: f64 = t.ad_groups.iter().map(|ag| ag.conversions).sum();
            cannibalization.push((
                total_imp_term,
                json!({
                    "term": t.term,
                    "ad_group_count": t.ad_groups.len(),
                    "total_impressions": total_imp_term,
                    "total_cost": py_round2(total_cost_term),
                    "total_conversions": py_round2(total_conv_term),
                    "ad_groups": t.ad_groups.iter().map(|ag| json!({
                        "campaign": ag.campaign,
                        "ad_group": ag.ad_group,
                        "impressions": ag.impressions,
                        "cost": ag.cost,
                    })).collect::<Vec<_>>(),
                }),
            ));
        }
    }
    cannibalization.sort_by_key(|item| std::cmp::Reverse(item.0));

    let waste_cost: f64 = high_cost_zero_conv.iter().map(|(c, _)| *c).sum();

    json!({
        "total_terms": rows.len(),
        "total_impressions": total_imp,
        "total_clicks": total_clicks,
        "total_cost": quantize2_f64(micros_to_decimal(total_cost_micros)),
        "total_conversions": quantize2_f64(total_conv),
        "total_conversions_value": quantize2_f64(total_conv_value),
        "waste_cost_top20": py_round2(waste_cost),
        "by_campaign": campaigns_list,
        "high_cost_zero_conv": high_cost_zero_conv.into_iter().map(|(_, v)| v).collect::<Vec<_>>(),
        "zero_click_high_imp": zero_click_items.into_iter().map(|(_, v)| v).collect::<Vec<_>>(),
        "cannibalization": cannibalization.into_iter().map(|(_, v)| v).collect::<Vec<_>>(),
    })
}

fn handler<C: AdsContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    let window = DateWindow::from_args(args, &DateDefaults::Preset("LAST_30_DAYS"), ctx.today())?;
    let date_clause = window.gaql_clause();
    let status = gaql::validate_campaign_status_filter(args["campaign_status"].as_str())?;
    let customer_id = gaql::clean_customer_id(args["customer_id"].as_str().unwrap_or(""));
    if customer_id.is_empty() {
        return Err(Error::invalid("missing customer_id"));
    }
    let status_clause = ctx.campaign_status_clause(status.as_deref());

    let mode = args["mode"]
        .as_str()
        .unwrap_or("summary")
        .to_lowercase()
        .trim()
        .to_string();
    if !VALID_MODES.contains(&mode.as_str()) {
        return Err(Error::invalid(format!(
            "invalid mode: '{mode}'. Allowed values: {}",
            VALID_MODES.join(", ")
        )));
    }

    let limit = args["limit"].as_u64().unwrap_or(200) as usize; // default; a host row cap replaces it
    let offset = args["offset"].as_u64().unwrap_or(0) as usize;
    let compact = args["compact"].as_bool().unwrap_or(false);

    let mut gaql_query = format!(
        "SELECT search_term_view.search_term, campaign.name, campaign.id, \
         ad_group.name, ad_group.id, metrics.impressions, metrics.clicks, \
         metrics.cost_micros, metrics.conversions, metrics.conversions_value \
         FROM search_term_view WHERE segments.date {date_clause} AND {status_clause}"
    );
    if let Some(cid_filter) = args["campaign_id"].as_str() {
        if !cid_filter.is_empty() {
            let cleaned = gaql::numeric_id(cid_filter, "campaign_id")?;
            gaql_query.push_str(&format!(" AND campaign.id = {cleaned}"));
        }
    }
    // Ad group filter: absent = the GAQL is unchanged.
    if let Some(ag_filter) = args["ad_group_id"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
    {
        let cleaned = ag_filter.trim();
        if !cleaned.bytes().all(|b| b.is_ascii_digit()) {
            return Err(Error::invalid("ad_group_id must be numeric"));
        }
        gaql_query.push_str(&format!(" AND ad_group.id = {cleaned}"));
    }
    if let Some(min_imp) = args["min_impressions"].as_i64() {
        if min_imp > 0 {
            gaql_query.push_str(&format!(" AND metrics.impressions >= {min_imp}"));
        }
    }
    // Term filters (appended to WHERE; default = no clause)
    let min_clicks = match &args["min_clicks"] {
        Value::Null => 0,
        v => v
            .as_i64()
            .filter(|n| *n >= 0)
            .ok_or_else(|| "min_clicks must be an integer ≥ 0".to_string())
            .map_err(Error::invalid)?,
    };
    let zero_conv_only = args["zero_conversions_only"].as_bool().unwrap_or(false);
    let sort_key = args["sort_by"]
        .as_str()
        .unwrap_or("impressions")
        .trim()
        .to_lowercase();
    let sort_field = gaql::validate_sort_by(&sort_key)?;
    if min_clicks > 0 {
        gaql_query.push_str(&format!(" AND metrics.clicks >= {min_clicks}"));
    }
    if zero_conv_only {
        gaql_query.push_str(" AND metrics.conversions = 0");
    }
    let filters = (min_clicks > 0 || zero_conv_only || sort_key != "impressions").then(|| {
        json!({
            "min_clicks": min_clicks,
            "zero_conversions_only": zero_conv_only,
            "sort_by": sort_key,
        })
    });

    // Fetch offset + limit rows, then slice
    let fetch_limit = offset + limit;
    gaql_query.push_str(&format!(" ORDER BY {sort_field} DESC LIMIT {fetch_limit}"));

    let rows = results_from_chunks(&ctx.ads().search_stream(&customer_id, &gaql_query)?)?;

    if mode == "summary" {
        // Summary uses ALL the fetched rows (not paginated)
        let mut out = build_summary(&rows);
        if let Some(f) = filters {
            out["filters"] = f;
        }
        return Ok(out);
    }

    // Detail mode: pagination
    let total_available = rows.len();
    let page: Vec<&Value> = rows.iter().skip(offset).take(limit).collect();

    let mut out = if compact {
        let (campaigns, ad_groups) = build_lookup(&page);
        json!({
            "total_available": total_available,
            "offset": offset,
            "has_more": offset + limit < total_available,
            "campaigns": campaigns,
            "ad_groups": ad_groups,
            "search_terms": page.iter().map(|r| format_search_term(r, true)).collect::<Vec<_>>(),
        })
    } else {
        json!({
            "total_available": total_available,
            "offset": offset,
            "has_more": offset + limit < total_available,
            "search_terms": page.iter().map(|r| format_search_term(r, false)).collect::<Vec<_>>(),
        })
    };
    if let Some(f) = filters {
        out["filters"] = f;
    }
    Ok(out)
}

/// `export: true` wants the full list: the summary has no
/// exportable rows, so the export forces `mode: "detail"`, and
/// `compact: false`, so that the CSV carries campaign and ad group names
/// instead of the lookup ids.
fn export_args(args: &mut Value) {
    args["mode"] = Value::String("detail".into());
    args["compact"] = Value::Bool(false);
}

pub fn tools<C: AdsContext>() -> Vec<Tool<C>> {
    vec![Tool {
        name: "gads_get_search_terms",
        description: "Search terms report. mode=summary (default): pre-aggregated report with totals, by_campaign, high_cost_zero_conv (top 20), zero_click_high_imp (top 30) and cannibalization (same term in 2+ ad groups). mode=detail: full list, pageable with limit/offset (the host may apply a default limit when it is omitted), compact=true uses a cid/agid lookup table without derived metrics (about 50% less output). Filters: campaign_id, ad_group_id (a single ad group), min_impressions, min_clicks, zero_conversions_only (on metrics.conversions: which conversion metric is the account's source of truth is left to the reader), campaign_status (ENABLED | ENABLED_AND_PAUSED); sort_by impressions|clicks|cost|conversions (default impressions). With at least one non-default filter/sort the response reports `filters`. In summary mode with active filters the aggregates are computed on the first `limit` rows in `sort_by` order (the `filters` field flags it). Period: date_range or ISO start_date/end_date (max 365 days).",
        input_schema: || {
            json!({
                "type": "object",
                "properties": {
                    "customer_id": { "type": "string", "description": "Account ID without dashes" },
                    "date_range": { "type": "string", "default": "LAST_30_DAYS" },
                    "campaign_id": { "type": ["string", "null"] },
                    "ad_group_id": { "type": ["string", "null"], "description": "Only the terms of this ad group (numeric ID)" },
                    "min_impressions": { "type": "integer", "default": 0 },
                    "campaign_status": { "type": ["string", "null"] },
                    "limit": { "type": "integer", "description": "Max results per page (the host may apply a default when omitted)" },
                    "offset": { "type": "integer", "default": 0 },
                    "compact": { "type": "boolean", "default": false },
                    "mode": { "type": "string", "default": "summary", "description": "summary | detail" },
                    "start_date": { "type": ["string", "null"], "description": "YYYY-MM-DD" },
                    "end_date": { "type": ["string", "null"], "description": "YYYY-MM-DD" },
                    "min_clicks": { "type": "integer", "default": 0, "description": "Minimum click threshold (>= 0)" },
                    "zero_conversions_only": { "type": "boolean", "default": false, "description": "Only terms with metrics.conversions = 0; which conversion metric is the account's source of truth is left to the reader" },
                    "sort_by": { "type": "string", "default": "impressions", "description": "impressions | clicks | cost | conversions (descending order)" }
                },
                "required": ["customer_id"]
            })
        },
        handler,
        cap: None, // a host row cap acts on the default limit
        row_sink: Some(RowSink::export_only("search_terms", "search-terms", "search-terms").with_on_export(export_args)),
    }]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::AdsTransport;
    use crate::Context;
    use std::sync::Arc;

    struct Stub(Value, Arc<std::sync::Mutex<Vec<String>>>);
    impl AdsTransport for Stub {
        fn search_stream(&self, _c: &str, g: &str) -> Result<Value, Error> {
            self.1.lock().unwrap().push(g.to_string());
            Ok(self.0.clone())
        }
        fn post(&self, _p: &str, _b: &Value) -> Result<Value, Error> {
            unimplemented!()
        }
        fn get(&self, _p: &str) -> Result<Value, Error> {
            unimplemented!()
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn st_row(
        term: &str,
        cid: &str,
        cname: &str,
        agid: &str,
        agname: &str,
        imp: i64,
        clicks: i64,
        cost_micros: i64,
        conv: f64,
        conv_value: f64,
    ) -> Value {
        json!({
            "searchTermView": { "searchTerm": term },
            "campaign": { "id": cid, "name": cname },
            "adGroup": { "id": agid, "name": agname },
            "metrics": {
                "impressions": imp.to_string(),
                "clicks": clicks.to_string(),
                "costMicros": cost_micros.to_string(),
                "conversions": conv,
                "conversionsValue": conv_value,
            }
        })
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

    fn fixture() -> Vec<Value> {
        vec![
            st_row(
                "red shoes",
                "9",
                "Camp A",
                "5",
                "AG1",
                100,
                10,
                5_000_000,
                2.0,
                100.0,
            ),
            st_row(
                "red shoes",
                "9",
                "Camp A",
                "6",
                "AG2",
                50,
                0,
                2_000_000,
                0.0,
                0.0,
            ),
            st_row(
                "slippers", "10", "Camp B", "7", "AG3", 2, 1, 1_000_000, 0.0, 0.0,
            ),
        ]
    }

    #[test]
    fn summary_totals_and_sections() {
        let c = ctx(fixture());
        let out = handler(&c, &json!({"customer_id": "1"})).unwrap();
        assert_eq!(out["total_terms"], 3);
        assert_eq!(out["total_impressions"], 152);
        assert_eq!(out["total_clicks"], 11);
        assert_eq!(out["total_cost"], 8.0);
        assert_eq!(out["total_conversions"], 2.0);
        assert_eq!(out["total_conversions_value"], 100.0);
        assert_eq!(out["waste_cost_top20"], 3.0);

        let bc = out["by_campaign"].as_array().unwrap();
        assert_eq!(bc.len(), 2);
        assert_eq!(bc[0]["campaign"], "Camp A");
        assert_eq!(bc[0]["terms"], 2);
        assert_eq!(bc[0]["impressions"], 150);
        assert_eq!(bc[0]["cost"], 7.0);
        assert_eq!(bc[1]["campaign"], "Camp B");
        assert_eq!(bc[1]["cost"], 1.0);

        // sorted by cost desc
        let hc = out["high_cost_zero_conv"].as_array().unwrap();
        assert_eq!(hc.len(), 2);
        assert_eq!(hc[0]["term"], "red shoes");
        assert_eq!(hc[0]["cost"], 2.0);
        assert_eq!(hc[1]["term"], "slippers");
        assert_eq!(hc[1]["cost"], 1.0);

        let zc = out["zero_click_high_imp"].as_array().unwrap();
        assert_eq!(zc.len(), 1);
        assert_eq!(zc[0]["term"], "red shoes");
        assert_eq!(zc[0]["impressions"], 50);
    }

    #[test]
    fn summary_cannibalization_only_terms_multi_adgroup() {
        let c = ctx(fixture());
        let out = handler(&c, &json!({"customer_id": "1"})).unwrap();
        let cann = out["cannibalization"].as_array().unwrap();
        // "slippers" has imp 2 < 3 → excluded; "red shoes" in 2 ad groups
        assert_eq!(cann.len(), 1);
        assert_eq!(cann[0]["term"], "red shoes");
        assert_eq!(cann[0]["ad_group_count"], 2);
        assert_eq!(cann[0]["total_impressions"], 150);
        assert_eq!(cann[0]["total_cost"], 7.0);
        assert_eq!(cann[0]["total_conversions"], 2.0);
        let ags = cann[0]["ad_groups"].as_array().unwrap();
        assert_eq!(ags[0]["ad_group"], "AG1");
        assert_eq!(ags[0]["cost"], 5.0);
        assert_eq!(ags[1]["ad_group"], "AG2");
        assert_eq!(ags[1]["impressions"], 50);
        // ad_groups does NOT expose clicks/conversions
        assert!(ags[0].get("clicks").is_none());
    }

    #[test]
    fn detail_compact_lookup_and_pagination() {
        let c = ctx(fixture());
        let out = handler(
            &c,
            &json!({"customer_id": "1", "mode": "detail", "compact": true,
                     "limit": 2, "offset": 1}),
        )
        .unwrap();
        assert_eq!(out["total_available"], 3);
        assert_eq!(out["offset"], 1);
        assert_eq!(out["has_more"], false); // 1 + 2 >= 3
        let sts = out["search_terms"].as_array().unwrap();
        assert_eq!(sts.len(), 2);
        assert_eq!(sts[0]["st"], "red shoes");
        assert_eq!(sts[0]["cid"], "9");
        assert_eq!(sts[0]["agid"], "6");
        assert_eq!(sts[0]["cost"], 2.0);
        assert!(sts[0].get("ctr_percent").is_none()); // compact: no derived fields
                                                      // lookup built on the PAGE, not all rows
        assert_eq!(out["campaigns"]["9"], "Camp A");
        assert_eq!(out["campaigns"]["10"], "Camp B");
        assert_eq!(out["ad_groups"]["6"]["name"], "AG2");
        assert_eq!(out["ad_groups"]["6"]["campaign_id"], "9");
        assert!(out["ad_groups"].get("5").is_none()); // outside the page
    }

    #[test]
    fn detail_verbose_fields_extended_and_derived() {
        let c = ctx(fixture());
        let out = handler(&c, &json!({"customer_id": "1", "mode": "detail"})).unwrap();
        let sts = out["search_terms"].as_array().unwrap();
        assert_eq!(sts.len(), 3);
        assert_eq!(sts[0]["search_term"], "red shoes");
        assert_eq!(sts[0]["campaign_id"], "9");
        assert_eq!(sts[0]["ad_group_id"], "5");
        assert_eq!(sts[0]["campaign_name"], "Camp A");
        assert_eq!(sts[0]["ad_group_name"], "AG1");
        assert_eq!(sts[0]["ctr_percent"], 10.0);
        assert_eq!(sts[0]["roas"], 20.0);
        assert!(out.get("campaigns").is_none()); // no lookup in verbose
    }

    #[test]
    fn mode_not_valid_error_exact() {
        let c = ctx(vec![]);
        let err = handler(&c, &json!({"customer_id": "1", "mode": "Full"})).unwrap_err();
        assert_eq!(err, "invalid mode: 'full'. Allowed values: detail, summary");
    }

    #[test]
    fn filters_and_limit_in_the_gaql() {
        let (c, log) = ctx_with_log(vec![]);
        handler(
            &c,
            &json!({"customer_id": "1", "campaign_id": "9-9", "min_impressions": 5,
                     "campaign_status": "ENABLED", "limit": 10, "offset": 5}),
        )
        .unwrap();
        let gaql = log.lock().unwrap()[0].clone();
        assert!(gaql.contains("segments.date DURING LAST_30_DAYS"));
        assert!(gaql.contains("campaign.status = 'ENABLED'"));
        assert!(gaql.contains("AND campaign.id = 99"));
        assert!(gaql.contains("metrics.impressions >= 5"));
        assert!(gaql.ends_with("ORDER BY metrics.impressions DESC LIMIT 15"));
    }

    #[test]
    fn filter_by_ad_group() {
        let (c, log) = ctx_with_log(vec![]);
        handler(
            &c,
            &json!({"customer_id": "1", "campaign_id": "9", "ad_group_id": " 55 "}),
        )
        .unwrap();
        handler(&c, &json!({"customer_id": "1", "ad_group_id": ""})).unwrap();
        let log = log.lock().unwrap();
        assert!(log[0].contains("AND campaign.id = 9 AND ad_group.id = 55 ORDER BY"));
        assert!(!log[1].contains("ad_group.id ="));
        let err = handler(&c, &json!({"customer_id": "1", "ad_group_id": "5 OR 1=1"})).unwrap_err();
        assert_eq!(err, "ad_group_id must be numeric");
    }

    #[test]
    fn summary_ignores_offset_but_fetches_offset_plus_limit() {
        let (c, log) = ctx_with_log(fixture());
        let out = handler(&c, &json!({"customer_id": "1", "limit": 10, "offset": 5})).unwrap();
        // summary aggregated over ALL the stub rows, not paginated
        assert_eq!(out["total_terms"], 3);
        assert!(log.lock().unwrap()[0].ends_with("LIMIT 15"));
    }

    #[test]
    fn term_filters_appended_to_where_and_order_by() {
        let (c, log) = ctx_with_log(vec![]);
        handler(
            &c,
            &json!({"customer_id": "1", "min_impressions": 5, "min_clicks": 4,
                     "zero_conversions_only": true, "sort_by": "Cost"}),
        )
        .unwrap();
        let gaql = log.lock().unwrap()[0].clone();
        assert!(gaql.ends_with(
            "AND metrics.impressions >= 5 AND metrics.clicks >= 4 \
             AND metrics.conversions = 0 ORDER BY metrics.cost_micros DESC LIMIT 200"
        ));
    }

    #[test]
    fn filters_default_gaql_unchanged_and_no_echo() {
        let (c, log) = ctx_with_log(fixture());
        let out = handler(
            &c,
            &json!({"customer_id": "1", "min_clicks": 0, "zero_conversions_only": false,
                     "sort_by": "impressions", "mode": "detail"}),
        )
        .unwrap();
        let gaql = log.lock().unwrap()[0].clone();
        assert!(!gaql.contains("metrics.clicks >="));
        assert!(!gaql.contains("metrics.conversions = 0"));
        assert!(gaql.ends_with("ORDER BY metrics.impressions DESC LIMIT 200"));
        assert!(out.get("filters").is_none());
        let s = handler(&c, &json!({"customer_id": "1"})).unwrap();
        assert!(s.get("filters").is_none());
    }

    #[test]
    fn filters_echo_in_detail_and_summary() {
        let c = ctx(fixture());
        let expected =
            json!({"min_clicks": 0, "zero_conversions_only": true, "sort_by": "impressions"});
        let d = handler(
            &c,
            &json!({"customer_id": "1", "mode": "detail", "zero_conversions_only": true}),
        )
        .unwrap();
        assert_eq!(d["filters"], expected);
        let d = handler(
            &c,
            &json!({"customer_id": "1", "mode": "detail", "compact": true,
                     "zero_conversions_only": true}),
        )
        .unwrap();
        assert_eq!(d["filters"], expected);
        let s = handler(
            &c,
            &json!({"customer_id": "1", "min_clicks": 3, "sort_by": "clicks"}),
        )
        .unwrap();
        assert_eq!(
            s["filters"],
            json!({"min_clicks": 3, "zero_conversions_only": false, "sort_by": "clicks"})
        );
    }

    #[test]
    fn filters_errors_exact() {
        let c = ctx(vec![]);
        for bad in [json!(-1), json!(2.5), json!("3"), json!(true)] {
            let err = handler(&c, &json!({"customer_id": "1", "min_clicks": bad})).unwrap_err();
            assert_eq!(err, "min_clicks must be an integer ≥ 0");
        }
        let err = handler(&c, &json!({"customer_id": "1", "sort_by": "Bogus"})).unwrap_err();
        assert_eq!(
            err,
            "invalid sort_by: 'bogus'. Allowed values: impressions, clicks, cost, conversions"
        );
    }

    /// `export: true` → `on_export` descriptor: detail and not compact
    /// (the CSV carries names, not the lookup ids).
    #[test]
    fn on_export_forces_detail_and_not_compact() {
        let tool = &tools::<Context>()[0];
        let on_export = tool.row_sink.as_ref().unwrap().on_export.unwrap();
        let mut args = serde_json::json!({"customer_id": "1", "mode": "summary", "compact": true});
        on_export(&mut args);
        assert_eq!(args["mode"], "detail");
        assert_eq!(args["compact"], false);
    }
}
