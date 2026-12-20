//! `gads_get_hourly_performance`: hourly performance per campaign, with no row cap.
//!
//! Quirks kept on purpose for output compatibility:
//! - `metrics.conversions_value` is in the SELECT but is NEVER used;
//! - `campaign_id` is only trimmed (dashes are not removed, unlike other tools);
//! - depletion only if last_active_hour < 20 AND >= 3 zero hours afterwards;
//! - all 24 hours are ALWAYS emitted (zero-filled when missing).

use activemind_utils::Error;
use std::collections::HashMap;

use crate::dates::{DateDefaults, DateWindow};
use crate::gaql;
use crate::metrics::{dec_from_json_number, i64_of, micros_to_decimal, quantize2_f64};
use crate::transport::results_from_chunks;
use rust_decimal::Decimal;
use serde_json::{json, Map, Value};

use activemind_utils::tool::Tool;

use crate::AdsContext;

struct HourAgg {
    imp: i64,
    clk: i64,
    cost_micros: i64,
    conv: Decimal,
}

struct CampAgg {
    name: String,
    hours: HashMap<i64, HourAgg>,
    total_cost_micros: i64,
}

fn handler<C: AdsContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    let customer_id = gaql::clean_customer_id(args["customer_id"].as_str().unwrap_or(""));
    let window = DateWindow::from_args(args, &DateDefaults::Preset("LAST_7_DAYS"), ctx.today())?;
    let date_clause = window.gaql_clause();
    let status = gaql::validate_campaign_status_filter(args["campaign_status"].as_str())?;
    let status_clause = ctx.campaign_status_clause(status.as_deref());
    if customer_id.is_empty() {
        return Err(Error::invalid("missing customer_id"));
    }

    let mut gaql_query = format!(
        "SELECT campaign.id, campaign.name, segments.hour, metrics.impressions, \
         metrics.clicks, metrics.cost_micros, metrics.conversions, \
         metrics.conversions_value FROM campaign \
         WHERE segments.date {date_clause} AND {status_clause}"
    );
    if let Some(cid) = args["campaign_id"].as_str() {
        let cid = cid.trim();
        if !cid.is_empty() {
            let cid = gaql::numeric_id(cid, "campaign_id")?;
            gaql_query.push_str(&format!(" AND campaign.id = {cid}"));
        }
    }
    gaql_query.push_str(" ORDER BY campaign.id, segments.hour");

    let rows = results_from_chunks(&ctx.ads().search_stream(&customer_id, &gaql_query)?)?;

    // Aggregate by campaign and hour (first-occurrence order).
    let mut order: Vec<String> = Vec::new();
    let mut by_id: HashMap<String, CampAgg> = HashMap::new();
    for row in &rows {
        let cid = i64_of(&row["campaign"]["id"]).to_string();
        let hour = i64_of(&row["segments"]["hour"]);
        let m = &row["metrics"];

        let camp = by_id.entry(cid.clone()).or_insert_with(|| {
            order.push(cid.clone());
            CampAgg {
                name: row["campaign"]["name"].as_str().unwrap_or("").to_string(),
                hours: HashMap::new(),
                total_cost_micros: 0,
            }
        });
        let h = camp.hours.entry(hour).or_insert(HourAgg {
            imp: 0,
            clk: 0,
            cost_micros: 0,
            conv: Decimal::ZERO,
        });
        h.imp += i64_of(&m["impressions"]);
        h.clk += i64_of(&m["clicks"]);
        h.cost_micros += i64_of(&m["costMicros"]);
        h.conv += dec_from_json_number(&m["conversions"]);
        camp.total_cost_micros += i64_of(&m["costMicros"]);
    }

    // Format the output and detect depletion.
    let mut result_campaigns: Vec<Value> = Vec::new();
    let mut depletion_alerts: Vec<Value> = Vec::new();

    for cid in &order {
        let c = &by_id[cid];
        let mut hourly: Vec<Value> = Vec::new();
        let mut has_activity = false;
        let mut last_active_hour: i64 = -1;

        for hour in 0..24i64 {
            let mut entry = Map::new();
            entry.insert("hour".into(), json!(hour));
            if let Some(h) = c.hours.get(&hour) {
                entry.insert("imp".into(), json!(h.imp));
                entry.insert("clk".into(), json!(h.clk));
                entry.insert(
                    "cost".into(),
                    json!(quantize2_f64(micros_to_decimal(h.cost_micros))),
                );
                entry.insert("conv".into(), json!(quantize2_f64(h.conv)));
                if h.imp > 0 {
                    has_activity = true;
                    last_active_hour = hour;
                }
            } else {
                entry.insert("imp".into(), json!(0));
                entry.insert("clk".into(), json!(0));
                entry.insert("cost".into(), json!(0.0));
                entry.insert("conv".into(), json!(0.0));
            }
            hourly.push(Value::Object(entry));
        }

        // Depletion: hours with activity followed by >= 3 hours with zero impressions.
        if has_activity && last_active_hour < 20 {
            let zero_hours_after = hourly
                .iter()
                .filter(|h| i64_of(&h["hour"]) > last_active_hour && i64_of(&h["imp"]) == 0)
                .count() as i64;
            if zero_hours_after >= 3 {
                let mut alert = Map::new();
                alert.insert("campaign".into(), json!(c.name));
                alert.insert("campaign_id".into(), json!(cid));
                alert.insert("last_active_hour".into(), json!(last_active_hour));
                alert.insert("inactive_hours".into(), json!(zero_hours_after));
                depletion_alerts.push(Value::Object(alert));
            }
        }

        let mut camp = Map::new();
        camp.insert("campaign_id".into(), json!(cid));
        camp.insert("name".into(), json!(c.name));
        camp.insert(
            "total_cost".into(),
            json!(quantize2_f64(micros_to_decimal(c.total_cost_micros))),
        );
        camp.insert("hourly".into(), Value::Array(hourly));
        result_campaigns.push(Value::Object(camp));
    }

    Ok(json!({
        "customer_id": customer_id,
        "date_range": window.label,
        "campaigns": result_campaigns,
        "depletion_alerts": depletion_alerts,
    }))
}

pub fn tools<C: AdsContext>() -> Vec<Tool<C>> {
    vec![Tool {
        name: "gads_get_hourly_performance",
        description: "Performance segmented by hour of day (0-23). Useful to detect budget depletion (zero impressions in the evening hours) and to analyse traffic distribution. date_range: Google Ads preset LAST_7_DAYS | LAST_14_DAYS | LAST_30_DAYS | THIS_MONTH | LAST_MONTH | LAST_90_DAYS | TODAY | YESTERDAY | LAST_BUSINESS_WEEK | THIS_WEEK_SUN_TODAY | THIS_WEEK_MON_TODAY | LAST_WEEK_SUN_SAT | LAST_WEEK_MON_SUN (default LAST_7_DAYS), ignored if start_date/end_date are given (ISO, max 365 days, no future dates). campaign_id optional, to filter. campaign_status: ENABLED | ENABLED_AND_PAUSED. Returns JSON with the hourly distribution per campaign (impressions, clicks, cost, conversions for each hour 0-23) and depletion alerts (campaigns with zero impressions in the evening hours).",
        input_schema: || {
            json!({
                "type": "object",
                "properties": {
                    "customer_id": { "type": "string", "description": "Account ID without dashes" },
                    "date_range": { "type": "string", "default": "LAST_7_DAYS" },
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
    use std::sync::Arc;
    use std::sync::Mutex;

    /// Single-response stub that records the GAQL queries received.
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

    fn row(cid: &str, hour: i64, imp: &str, cost_micros: &str, conv: f64) -> Value {
        json!({
            "campaign": { "id": cid, "name": format!("C{cid}") },
            "segments": { "hour": hour },
            "metrics": { "impressions": imp, "clicks": "2",
                          "costMicros": cost_micros, "conversions": conv,
                          "conversionsValue": 10.0 }
        })
    }

    fn chunks(rows: Vec<Value>) -> Value {
        json!([{ "results": rows }])
    }

    #[test]
    fn shape_24_hours_and_order_keys() {
        let c = ctx(chunks(vec![
            row("1", 9, "10", "1500000", 1.5),
            row("1", 10, "20", "2500000", 0.5),
        ]));
        let out = handler(&c, &json!({"customer_id": "1"})).unwrap();
        assert_eq!(out["customer_id"], "1");
        assert_eq!(out["date_range"], "LAST_7_DAYS");
        // top-level key order
        let keys: Vec<&String> = out.as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            ["customer_id", "date_range", "campaigns", "depletion_alerts"]
        );

        let camp = &out["campaigns"][0];
        assert_eq!(camp["campaign_id"], "1");
        assert_eq!(camp["name"], "C1");
        assert_eq!(camp["total_cost"], 4.0);
        let hourly = camp["hourly"].as_array().unwrap();
        assert_eq!(hourly.len(), 24);
        // hour without data: zeros with float cost/conv
        assert_eq!(
            hourly[0],
            json!({"hour": 0, "imp": 0, "clk": 0, "cost": 0.0, "conv": 0.0})
        );
        // hour with data
        assert_eq!(
            hourly[9],
            json!({"hour": 9, "imp": 10, "clk": 2, "cost": 1.5, "conv": 1.5})
        );
        // key order of the hourly entry
        let hkeys: Vec<&String> = hourly[9].as_object().unwrap().keys().collect();
        assert_eq!(hkeys, ["hour", "imp", "clk", "cost", "conv"]);
        // key order of the campaign
        let ckeys: Vec<&String> = camp.as_object().unwrap().keys().collect();
        assert_eq!(ckeys, ["campaign_id", "name", "total_cost", "hourly"]);
    }

    #[test]
    fn aggregation_same_hour_multi_row() {
        let c = ctx(chunks(vec![
            row("1", 9, "10", "1000000", 0.5),
            row("1", 9, "5", "2000000", 0.25),
        ]));
        let out = handler(&c, &json!({"customer_id": "1"})).unwrap();
        let h9 = &out["campaigns"][0]["hourly"][9];
        assert_eq!(h9["imp"], 15);
        assert_eq!(h9["clk"], 4);
        assert_eq!(h9["cost"], 3.0);
        assert_eq!(h9["conv"], 0.75);
        assert_eq!(out["campaigns"][0]["total_cost"], 3.0);
    }

    #[test]
    fn depletion_alert_on_early_stop() {
        // activity until 10, then zero: 13 inactive hours → alert
        let c = ctx(chunks(vec![
            row("1", 8, "10", "1000000", 0.0),
            row("1", 10, "10", "1000000", 0.0),
        ]));
        let out = handler(&c, &json!({"customer_id": "1"})).unwrap();
        let alert = &out["depletion_alerts"][0];
        assert_eq!(alert["campaign"], "C1");
        assert_eq!(alert["campaign_id"], "1");
        assert_eq!(alert["last_active_hour"], 10);
        assert_eq!(alert["inactive_hours"], 13);
        let akeys: Vec<&String> = alert.as_object().unwrap().keys().collect();
        assert_eq!(
            akeys,
            [
                "campaign",
                "campaign_id",
                "last_active_hour",
                "inactive_hours"
            ]
        );
    }

    #[test]
    fn no_alert_if_active_after_8pm() {
        let c = ctx(chunks(vec![row("1", 21, "10", "1000000", 0.0)]));
        let out = handler(&c, &json!({"customer_id": "1"})).unwrap();
        assert_eq!(out["depletion_alerts"], json!([]));
    }

    #[test]
    fn zero_rows() {
        let c = ctx(chunks(vec![]));
        let out = handler(&c, &json!({"customer_id": "1"})).unwrap();
        assert_eq!(out["campaigns"], json!([]));
        assert_eq!(out["depletion_alerts"], json!([]));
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

    #[test]
    fn preset_new_and_range_custom_in_the_gaql() {
        let stub = Arc::new(Stub(chunks(vec![]), Mutex::new(vec![])));
        let mut c = Context::new(stub.clone());
        c.today = Arc::new(|| chrono::NaiveDate::from_ymd_opt(2026, 8, 18).unwrap());
        let out = handler(&c, &json!({"customer_id": "1", "date_range": "today"})).unwrap();
        assert_eq!(out["date_range"], "TODAY");
        let out = handler(
            &c,
            &json!({"customer_id": "1", "start_date": "2026-08-03", "end_date": "2026-08-09"}),
        )
        .unwrap();
        assert_eq!(out["date_range"], "2026-08-03_to_2026-08-09");
        let gaqls = stub.1.lock().unwrap();
        assert!(gaqls[0].contains("WHERE segments.date DURING TODAY AND"));
        assert!(gaqls[1].contains("WHERE segments.date BETWEEN '2026-08-03' AND '2026-08-09' AND"));
        assert!(gaqls[1].contains("segments.hour"));
    }

    #[test]
    fn filter_campaign_id_in_the_gaql() {
        let stub = Arc::new(Stub(chunks(vec![]), Mutex::new(vec![])));
        let mut c = Context::new(stub.clone());
        c.today = Arc::new(|| chrono::NaiveDate::from_ymd_opt(2026, 8, 18).unwrap());
        handler(&c, &json!({"customer_id": "1", "campaign_id": " 123 "})).unwrap();
        let gaql = stub.1.lock().unwrap()[0].clone();
        assert!(gaql.contains("AND campaign.id = 123"));
        assert!(gaql.ends_with("ORDER BY campaign.id, segments.hour"));
    }
}
