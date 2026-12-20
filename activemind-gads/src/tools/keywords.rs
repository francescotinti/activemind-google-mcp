//! `gads_get_keyword_performance`: keyword performance (`compact` defaults to
//! false, `limit` defaults to 100 unless the host sets a row cap;
//! rows exportable through the `keywords`/`keyword-perf` row sink).
//!
//! QS rule: UNKNOWN/UNSPECIFIED/missing components → null, NEVER
//! BELOW_AVERAGE; quality_score <= 0 → null.

use crate::dates::{DateDefaults, DateWindow};
use crate::gaql;
use crate::metrics::{base_metrics_from_rest, i64_of};
use crate::transport::results_from_chunks;
use activemind_utils::Error;
use serde_json::{json, Map, Value};

use activemind_utils::tool::{RowSink, Tool};

use crate::AdsContext;

const QS_COMPONENT_KNOWN: [&str; 3] = ["BELOW_AVERAGE", "AVERAGE", "ABOVE_AVERAGE"];

/// Normalises a QS component from the REST value (enum as a string,
/// missing when unset).
fn normalize_qs_component(v: &Value) -> Value {
    match v.as_str() {
        Some(name) if QS_COMPONENT_KNOWN.contains(&name) => json!(name),
        _ => Value::Null,
    }
}

fn format_keyword(row: &Value, compact: bool) -> Value {
    let kw = &row["adGroupCriterion"];
    let qi = &kw["qualityInfo"];
    let criterion_id = i64_of(&kw["criterionId"]).to_string();
    let qs_raw = i64_of(&qi["qualityScore"]);
    let quality_score = if qs_raw > 0 {
        json!(qs_raw)
    } else {
        Value::Null
    };
    let qs_ctr = normalize_qs_component(&qi["searchPredictedCtr"]);
    let qs_rel = normalize_qs_component(&qi["creativeQualityScore"]);
    let qs_lp = normalize_qs_component(&qi["postClickQualityScore"]);
    let campaign_id = i64_of(&row["campaign"]["id"]).to_string();
    let ad_group_id = i64_of(&row["adGroup"]["id"]).to_string();

    let mut result = Map::new();
    if compact {
        result.insert("criterion_id".into(), json!(criterion_id));
        result.insert(
            "kw".into(),
            json!(kw["keyword"]["text"].as_str().unwrap_or("")),
        );
        result.insert(
            "mt".into(),
            json!(kw["keyword"]["matchType"].as_str().unwrap_or("")),
        );
        result.insert("qs".into(), quality_score);
        result.insert("qs_ctr".into(), qs_ctr);
        result.insert("qs_rel".into(), qs_rel);
        result.insert("qs_lp".into(), qs_lp);
        result.insert("cid".into(), json!(campaign_id));
        result.insert("agid".into(), json!(ad_group_id));
        result.insert(
            "ag".into(),
            json!(row["adGroup"]["name"].as_str().unwrap_or("")),
        );
    } else {
        result.insert("criterion_id".into(), json!(criterion_id));
        result.insert(
            "keyword_text".into(),
            json!(kw["keyword"]["text"].as_str().unwrap_or("")),
        );
        result.insert(
            "match_type".into(),
            json!(kw["keyword"]["matchType"].as_str().unwrap_or("")),
        );
        result.insert("quality_score".into(), quality_score);
        result.insert("qs_expected_ctr".into(), qs_ctr);
        result.insert("qs_ad_relevance".into(), qs_rel);
        result.insert("qs_landing_page_experience".into(), qs_lp);
        result.insert(
            "campaign_name".into(),
            json!(row["campaign"]["name"].as_str().unwrap_or("")),
        );
        result.insert("campaign_id".into(), json!(campaign_id));
        result.insert("ad_group_id".into(), json!(ad_group_id));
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

fn handler<C: AdsContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    let window = DateWindow::from_args(args, &DateDefaults::Preset("LAST_30_DAYS"), ctx.today())?;
    let date_clause = window.gaql_clause();
    let status = gaql::validate_campaign_status_filter(args["campaign_status"].as_str())?;
    let customer_id = gaql::clean_customer_id(args["customer_id"].as_str().unwrap_or(""));
    if customer_id.is_empty() {
        return Err(Error::invalid("missing customer_id"));
    }
    let sort_field = gaql::validate_sort_by(args["sort_by"].as_str().unwrap_or("impressions"))?;
    let status_clause = ctx.campaign_status_clause(status.as_deref());
    let limit = args["limit"].as_u64().unwrap_or(100) as usize; // default; a host row cap replaces it
    let offset = args["offset"].as_u64().unwrap_or(0) as usize;
    let compact = args["compact"].as_bool().unwrap_or(false);

    let mut gaql_query = format!(
        "SELECT ad_group_criterion.criterion_id, ad_group_criterion.keyword.text, \
         ad_group_criterion.keyword.match_type, ad_group_criterion.quality_info.quality_score, \
         ad_group_criterion.quality_info.creative_quality_score, \
         ad_group_criterion.quality_info.post_click_quality_score, \
         ad_group_criterion.quality_info.search_predicted_ctr, \
         ad_group.id, ad_group.name, campaign.name, campaign.id, \
         metrics.impressions, metrics.clicks, metrics.cost_micros, \
         metrics.conversions, metrics.conversions_value \
         FROM keyword_view WHERE segments.date {date_clause} \
         AND {status_clause} AND ad_group_criterion.status != 'REMOVED'"
    );
    if let Some(cid_filter) = args["campaign_id"].as_str() {
        let cid_filter = cid_filter.replace('-', "");
        let cid_filter = cid_filter.trim();
        if !cid_filter.is_empty() {
            let cid_filter = gaql::numeric_id(cid_filter, "campaign_id")?;
            gaql_query.push_str(&format!(" AND campaign.id = {cid_filter}"));
        }
    }
    if let Some(min_cost) = args["min_cost"].as_f64() {
        if min_cost > 0.0 {
            let min_cost_micros = (min_cost * 1_000_000.0) as i64;
            gaql_query.push_str(&format!(" AND metrics.cost_micros >= {min_cost_micros}"));
        }
    }
    if args["zero_cost_only"].as_bool().unwrap_or(false) {
        gaql_query.push_str(" AND metrics.cost_micros = 0");
    }
    if let Some(min_imp) = args["min_impressions"].as_i64() {
        if min_imp > 0 {
            gaql_query.push_str(&format!(" AND metrics.impressions >= {min_imp}"));
        }
    }
    let fetch_limit = offset + limit;
    gaql_query.push_str(&format!(" ORDER BY {sort_field} DESC LIMIT {fetch_limit}"));

    let rows = results_from_chunks(&ctx.ads().search_stream(&customer_id, &gaql_query)?)?;
    let total_available = rows.len();
    let page = rows
        .iter()
        .skip(offset)
        .take(limit)
        .map(|r| format_keyword(r, compact))
        .collect::<Vec<_>>();

    Ok(json!({
        "total_available": total_available,
        "offset": offset,
        "has_more": offset + limit < total_available,
        "keywords": page,
    }))
}

pub fn tools<C: AdsContext>() -> Vec<Tool<C>> {
    vec![Tool {
        name: "gads_get_keyword_performance",
        description: "Keyword performance with Quality Score (aggregate + 3 components: expected CTR, ad relevance, landing page). Filters: campaign_id, min_cost (account currency, e.g. 0.01 = 'has spent'), min_impressions, zero_cost_only (wasted impressions). sort_by: impressions | clicks | cost | conversions. Pagination with limit/offset (the host may apply a default limit when omitted; hard fetch = offset+limit). compact=true omits the derived metrics. Above the threshold the rows are written to a CSV (sunk_to+preview).",
        input_schema: || {
            json!({
                "type": "object",
                "properties": {
                    "customer_id": { "type": "string", "description": "Account ID without dashes" },
                    "date_range": { "type": "string", "default": "LAST_30_DAYS" },
                    "campaign_id": { "type": ["string", "null"] },
                    "sort_by": { "type": "string", "default": "impressions" },
                    "campaign_status": { "type": ["string", "null"] },
                    "limit": { "type": "integer", "description": "Max keywords per page (the host may apply a default when omitted)" },
                    "offset": { "type": "integer", "default": 0 },
                    "compact": { "type": "boolean", "default": false },
                    "min_cost": { "type": ["number", "null"], "description": "Minimum cost in the account currency" },
                    "min_impressions": { "type": ["integer", "null"] },
                    "zero_cost_only": { "type": "boolean", "default": false },
                    "start_date": { "type": ["string", "null"], "description": "YYYY-MM-DD" },
                    "end_date": { "type": ["string", "null"], "description": "YYYY-MM-DD" }
                },
                "required": ["customer_id"]
            })
        },
        handler,
        cap: None, // a host row cap acts on the default limit
        row_sink: Some(RowSink::auto("keywords", "keyword-perf", "keywords")),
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

    fn kw_row(id: u64, qs: Option<i64>, ctr: Option<&str>) -> Value {
        let mut qi = json!({});
        if let Some(q) = qs {
            qi["qualityScore"] = json!(q);
        }
        if let Some(c) = ctr {
            qi["searchPredictedCtr"] = json!(c);
        }
        json!({
            "adGroupCriterion": { "criterionId": id.to_string(),
                "keyword": { "text": format!("kw{id}"), "matchType": "EXACT" },
                "qualityInfo": qi },
            "adGroup": { "id": "5", "name": "AG" },
            "campaign": { "id": "9", "name": "C" },
            "metrics": { "impressions": "10", "clicks": "1", "costMicros": "500000",
                          "conversions": 0.0, "conversionsValue": 0.0 }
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

    #[test]
    fn qs_normalization_unknown_to_null() {
        let c = ctx(vec![
            kw_row(1, Some(7), Some("ABOVE_AVERAGE")),
            kw_row(2, Some(0), Some("UNKNOWN")),
            kw_row(3, None, None),
        ]);
        let out = handler(&c, &json!({"customer_id": "1"})).unwrap();
        let kws = out["keywords"].as_array().unwrap();
        assert_eq!(kws[0]["quality_score"], 7);
        assert_eq!(kws[0]["qs_expected_ctr"], "ABOVE_AVERAGE");
        assert_eq!(kws[1]["quality_score"], Value::Null); // 0 → null
        assert_eq!(kws[1]["qs_expected_ctr"], Value::Null); // UNKNOWN → null
        assert_eq!(kws[2]["quality_score"], Value::Null); // missing → null
    }

    #[test]
    fn pagination_offset_and_has_more() {
        let c = ctx((0..8).map(|i| kw_row(i, None, None)).collect());
        let out = handler(&c, &json!({"customer_id": "1", "limit": 3, "offset": 3})).unwrap();
        assert_eq!(out["total_available"], 8);
        assert_eq!(out["offset"], 3);
        assert_eq!(out["has_more"], true);
        let kws = out["keywords"].as_array().unwrap();
        assert_eq!(kws.len(), 3);
        assert_eq!(kws[0]["criterion_id"], "3");
    }

    #[test]
    fn filters_in_the_gaql() {
        let (c, log) = ctx_with_log(vec![]);
        handler(
            &c,
            &json!({"customer_id": "1", "campaign_id": "9-9", "min_cost": 0.01,
                     "zero_cost_only": true, "min_impressions": 5, "sort_by": "cost",
                     "limit": 10, "offset": 5}),
        )
        .unwrap();
        let gaql = log.lock().unwrap()[0].clone();
        assert!(gaql.contains("AND campaign.id = 99"));
        assert!(gaql.contains("metrics.cost_micros >= 10000"));
        assert!(gaql.contains("metrics.cost_micros = 0"));
        assert!(gaql.contains("metrics.impressions >= 5"));
        assert!(gaql.ends_with("ORDER BY metrics.cost_micros DESC LIMIT 15"));
    }
}
