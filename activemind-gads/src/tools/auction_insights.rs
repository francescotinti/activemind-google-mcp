//! `gads_get_auction_insights` (no cap).
//!
//! Behaviours kept on purpose for output compatibility:
//! - the query always runs on `campaign` (never on campaign_audience_view);
//! - unset shares read as 0.0, never null: the 5 metric keys are ALWAYS
//!   emitted, and a brand campaign with a missing IS (0.0) triggers the
//!   `low_brand_is` alert;
//! - `campaign_id` is only trimmed (dashes are not removed);
//! - brand detection = substring match of the host's markers
//!   ([`AdsContext::brand_campaign_markers`], by default `brand`) against the
//!   lowercased name.

use crate::dates::{DateDefaults, DateWindow};
use crate::gaql;
use crate::metrics::{i64_of, round4_f64};
use crate::transport::results_from_chunks;
use activemind_utils::Error;
use serde_json::{json, Map, Value};

use activemind_utils::tool::Tool;

use crate::AdsContext;

fn is_brand_name(name: &str, markers: &[String]) -> bool {
    let lower = name.to_lowercase();
    markers.iter().any(|kw| lower.contains(kw.as_str()))
}

/// Percentage with 1 decimal: multiplies by 100 (double) and formats with
/// round-half-even.
fn pct1(x: f64) -> String {
    format!("{:.1}%", x * 100.0)
}

fn handler<C: AdsContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    let customer_id = gaql::clean_customer_id(args["customer_id"].as_str().unwrap_or(""));
    let window = DateWindow::from_args(args, &DateDefaults::Preset("LAST_30_DAYS"), ctx.today())?;
    let date_clause = window.gaql_clause();
    let status = gaql::validate_campaign_status_filter(args["campaign_status"].as_str())?;
    let status_clause = ctx.campaign_status_clause(status.as_deref());
    if customer_id.is_empty() {
        return Err(Error::invalid("missing customer_id"));
    }

    let mut gaql_query = format!(
        "SELECT campaign.id, campaign.name, metrics.search_impression_share, \
         metrics.search_rank_lost_impression_share, \
         metrics.search_budget_lost_impression_share, \
         metrics.search_top_impression_share, \
         metrics.search_absolute_top_impression_share FROM campaign \
         WHERE segments.date {date_clause} AND {status_clause} \
         AND campaign.advertising_channel_type = 'SEARCH'"
    );
    if let Some(cid) = args["campaign_id"].as_str() {
        if !cid.trim().is_empty() {
            let cid = gaql::numeric_id(cid, "campaign_id")?;
            gaql_query.push_str(&format!(" AND campaign.id = {cid}"));
        }
    }

    let rows = results_from_chunks(&ctx.ads().search_stream(&customer_id, &gaql_query)?)?;

    let brand_markers = ctx.brand_campaign_markers();
    let mut campaigns: Vec<Value> = Vec::new();
    let mut alerts: Vec<Value> = Vec::new();

    for row in &rows {
        let m = &row["metrics"];
        let name = row["campaign"]["name"].as_str().unwrap_or("").to_string();
        let cid = i64_of(&row["campaign"]["id"]).to_string();

        // REST doubles: absent when unset → 0.0.
        let is_val = m["searchImpressionShare"].as_f64().unwrap_or(0.0);
        let rank_lost = m["searchRankLostImpressionShare"].as_f64().unwrap_or(0.0);
        let budget_lost = m["searchBudgetLostImpressionShare"].as_f64().unwrap_or(0.0);
        let top_is = m["searchTopImpressionShare"].as_f64().unwrap_or(0.0);
        let abs_top_is = m["searchAbsoluteTopImpressionShare"]
            .as_f64()
            .unwrap_or(0.0);

        let mut entry = Map::new();
        entry.insert("campaign_id".into(), json!(cid));
        entry.insert("name".into(), json!(name));
        entry.insert("search_impression_share".into(), json!(round4_f64(is_val)));
        entry.insert("lost_rank".into(), json!(round4_f64(rank_lost)));
        entry.insert("lost_budget".into(), json!(round4_f64(budget_lost)));
        entry.insert("top_impression_share".into(), json!(round4_f64(top_is)));
        entry.insert(
            "abs_top_impression_share".into(),
            json!(round4_f64(abs_top_is)),
        );

        // Alert: brand campaigns should have IS > 80%
        if is_brand_name(&name, &brand_markers) && is_val < 0.80 {
            let mut alert = Map::new();
            alert.insert("campaign".into(), json!(name));
            alert.insert("campaign_id".into(), json!(cid));
            alert.insert("type".into(), json!("low_brand_is"));
            alert.insert("impression_share".into(), json!(round4_f64(is_val)));
            alert.insert(
                "message".into(),
                json!(format!("Brand campaign IS {} (below 80%)", pct1(is_val))),
            );
            alerts.push(Value::Object(alert));
        }

        // Alert: high loss to rank (aggressive competitors)
        if rank_lost > 0.30 {
            let mut alert = Map::new();
            alert.insert("campaign".into(), json!(name));
            alert.insert("campaign_id".into(), json!(cid));
            alert.insert("type".into(), json!("high_rank_loss"));
            alert.insert("lost_rank".into(), json!(round4_f64(rank_lost)));
            alert.insert(
                "message".into(),
                json!(format!(
                    "IS lost to rank {} — possible competitive pressure",
                    pct1(rank_lost)
                )),
            );
            alerts.push(Value::Object(alert));
        }

        campaigns.push(Value::Object(entry));
    }

    Ok(json!({
        "customer_id": customer_id,
        "date_range": window.label,
        "campaigns": campaigns,
        "competitive_alerts": alerts,
    }))
}

pub fn tools<C: AdsContext>() -> Vec<Tool<C>> {
    vec![Tool {
        name: "gads_get_auction_insights",
        description: "Impression share and competitive positioning for Search campaigns: IS, IS lost to rank/budget, top IS and absolute top IS per campaign. Detects competitive pressure with alerts on brand campaigns with IS < 80% and on high rank loss (> 30%). A brand campaign is one whose name contains one of the host's markers (by default the word brand). date_range: Google Ads preset LAST_7_DAYS | LAST_14_DAYS | LAST_30_DAYS | THIS_MONTH | LAST_MONTH | LAST_90_DAYS | TODAY | YESTERDAY | LAST_BUSINESS_WEEK | THIS_WEEK_SUN_TODAY | THIS_WEEK_MON_TODAY | LAST_WEEK_SUN_SAT | LAST_WEEK_MON_SUN (default LAST_30_DAYS), ignored when start_date/end_date are given (ISO, max 365 days, no future dates). campaign_id is an optional filter; campaign_status: ENABLED | ENABLED_AND_PAUSED.",
        input_schema: || {
            json!({
                "type": "object",
                "properties": {
                    "customer_id": { "type": "string", "description": "Account ID without dashes" },
                    "date_range": { "type": "string", "default": "LAST_30_DAYS" },
                    "start_date": { "type": ["string", "null"], "description": "YYYY-MM-DD" },
                    "end_date": { "type": ["string", "null"], "description": "YYYY-MM-DD" },
                    "campaign_id": { "type": ["string", "null"], "description": "Optional campaign ID to filter by" },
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
        let mut c = Context::new(Arc::new(Stub(body, Mutex::new(vec![]))));
        c.today = Arc::new(|| chrono::NaiveDate::from_ymd_opt(2026, 8, 18).unwrap());
        c
    }

    fn chunks(rows: Vec<Value>) -> Value {
        json!([{ "results": rows }])
    }

    fn row(cid: &str, name: &str, metrics: Value) -> Value {
        json!({ "campaign": { "id": cid, "name": name }, "metrics": metrics })
    }

    #[test]
    fn shape_order_keys_and_rounding() {
        let c = ctx(chunks(vec![row(
            "9",
            "Generic",
            json!({"searchImpressionShare": 0.4567891, "searchRankLostImpressionShare": 0.123456,
                    "searchBudgetLostImpressionShare": 0.05, "searchTopImpressionShare": 0.3,
                    "searchAbsoluteTopImpressionShare": 0.15}),
        )]));
        let out = handler(&c, &json!({"customer_id": "1"})).unwrap();
        let keys: Vec<&String> = out.as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            [
                "customer_id",
                "date_range",
                "campaigns",
                "competitive_alerts"
            ]
        );
        assert_eq!(out["date_range"], "LAST_30_DAYS");
        let camp = &out["campaigns"][0];
        let ckeys: Vec<&String> = camp.as_object().unwrap().keys().collect();
        assert_eq!(
            ckeys,
            [
                "campaign_id",
                "name",
                "search_impression_share",
                "lost_rank",
                "lost_budget",
                "top_impression_share",
                "abs_top_impression_share"
            ]
        );
        assert_eq!(camp["campaign_id"], "9");
        assert_eq!(camp["search_impression_share"], 0.4568);
        assert_eq!(camp["lost_rank"], 0.1235);
        assert_eq!(camp["lost_budget"], 0.05);
        assert_eq!(out["competitive_alerts"], json!([]));
    }

    #[test]
    fn missing_metrics_emitted_as_zero() {
        // unset → 0.0, keys ALWAYS present.
        let c = ctx(chunks(vec![row("9", "Generic", json!({}))]));
        let out = handler(&c, &json!({"customer_id": "1"})).unwrap();
        let camp = &out["campaigns"][0];
        assert_eq!(camp["search_impression_share"], 0.0);
        assert_eq!(camp["abs_top_impression_share"], 0.0);
    }

    #[test]
    fn alert_low_brand_is_and_message() {
        let mut c = ctx(chunks(vec![
            row("1", "Brand IT", json!({"searchImpressionShare": 0.4567891})),
            row("2", "Brand OK", json!({"searchImpressionShare": 0.95})),
            // brand by a marker of the host, with a missing IS (0.0): the alert fires
            row("3", "Search - B - core", json!({})),
        ]));
        c.brand_markers.push(" b ".to_string());
        let out = handler(&c, &json!({"customer_id": "1"})).unwrap();
        let alerts = out["competitive_alerts"].as_array().unwrap();
        assert_eq!(alerts.len(), 2);
        assert_eq!(alerts[0]["campaign"], "Brand IT");
        assert_eq!(alerts[0]["type"], "low_brand_is");
        assert_eq!(alerts[0]["impression_share"], 0.4568);
        assert_eq!(alerts[0]["message"], "Brand campaign IS 45.7% (below 80%)");
        let akeys: Vec<&String> = alerts[0].as_object().unwrap().keys().collect();
        assert_eq!(
            akeys,
            [
                "campaign",
                "campaign_id",
                "type",
                "impression_share",
                "message"
            ]
        );
        assert_eq!(alerts[1]["campaign_id"], "3");
        assert_eq!(alerts[1]["message"], "Brand campaign IS 0.0% (below 80%)");
    }

    #[test]
    fn alert_high_rank_loss() {
        let c = ctx(chunks(vec![row(
            "7",
            "Generic",
            json!({"searchImpressionShare": 0.9, "searchRankLostImpressionShare": 0.351234}),
        )]));
        let out = handler(&c, &json!({"customer_id": "1"})).unwrap();
        let alerts = out["competitive_alerts"].as_array().unwrap();
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0]["type"], "high_rank_loss");
        assert_eq!(alerts[0]["lost_rank"], 0.3512);
        assert_eq!(
            alerts[0]["message"],
            "IS lost to rank 35.1% — possible competitive pressure"
        );
        let akeys: Vec<&String> = alerts[0].as_object().unwrap().keys().collect();
        assert_eq!(
            akeys,
            ["campaign", "campaign_id", "type", "lost_rank", "message"]
        );
    }

    #[test]
    fn zero_rows() {
        let c = ctx(chunks(vec![]));
        let out = handler(&c, &json!({"customer_id": "1"})).unwrap();
        assert_eq!(out["campaigns"], json!([]));
        assert_eq!(out["competitive_alerts"], json!([]));
    }

    #[test]
    fn gaql_filters_and_channel_search() {
        let stub = Arc::new(Stub(chunks(vec![]), Mutex::new(vec![])));
        let mut c = Context::new(stub.clone());
        c.today = Arc::new(|| chrono::NaiveDate::from_ymd_opt(2026, 8, 18).unwrap());
        handler(
            &c,
            &json!({"customer_id": "1-2", "campaign_id": " 55 ",
                     "campaign_status": "enabled", "date_range": "last_90_days"}),
        )
        .unwrap();
        let gaql = stub.1.lock().unwrap()[0].clone();
        assert!(gaql.contains("segments.date BETWEEN '2026-05-20' AND '2026-08-17'"));
        assert!(gaql.contains("campaign.status = 'ENABLED'"));
        assert!(gaql.contains("campaign.advertising_channel_type = 'SEARCH'"));
        assert!(gaql.ends_with("AND campaign.id = 55"));
    }

    #[test]
    fn date_range_invalid_message_python() {
        let c = ctx(chunks(vec![]));
        let err = handler(&c, &json!({"customer_id": "1", "date_range": "LAST_YEAR"})).unwrap_err();
        assert_eq!(
            err,
            "invalid date_range: 'LAST_YEAR'. Allowed values: LAST_7_DAYS, \
             LAST_14_DAYS, LAST_30_DAYS, THIS_MONTH, LAST_MONTH, LAST_90_DAYS, TODAY, \
             YESTERDAY, LAST_BUSINESS_WEEK, THIS_WEEK_SUN_TODAY, THIS_WEEK_MON_TODAY, \
             LAST_WEEK_SUN_SAT, LAST_WEEK_MON_SUN"
        );
    }
}
