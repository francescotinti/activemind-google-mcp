//! `gads_get_conversion_lag` (no cap).
//!
//! Output contract:
//! - decimal accumulation (`dec_from_json_number`) and HALF_EVEN quantize:
//!   0.1 for percentages, 0.01 for conversions/value;
//! - `pct`/`cumulative_pct`/`pct_within_1d` are the INT 0 (not 0.0) when the
//!   total is zero;
//! - unknown buckets: label passed through, days_max 999; stable sort by
//!   days_max;
//! - `campaign_id` is only trimmed (dashes are not removed);
//! - by_campaign: STABLE desc sort on the already quantized float (not on
//!   the decimal), top 10.

use activemind_utils::Error;
use std::collections::HashMap;

use crate::dates::{DateDefaults, DateWindow};
use crate::gaql;
use crate::metrics::{dec_from_json_number, i64_of, quantize2_f64};
use crate::transport::results_from_chunks;
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::{Decimal, RoundingStrategy};
use serde_json::{json, Map, Value};

use activemind_utils::tool::Tool;

use crate::AdsContext;

/// (enum name, readable label, max days used for sorting).
const BUCKETS: [(&str, &str, i64); 21] = [
    ("LESS_THAN_ONE_DAY", "< 1 day", 1),
    ("ONE_TO_TWO_DAYS", "1-2 days", 2),
    ("TWO_TO_THREE_DAYS", "2-3 days", 3),
    ("THREE_TO_FOUR_DAYS", "3-4 days", 4),
    ("FOUR_TO_FIVE_DAYS", "4-5 days", 5),
    ("FIVE_TO_SIX_DAYS", "5-6 days", 6),
    ("SIX_TO_SEVEN_DAYS", "6-7 days", 7),
    ("SEVEN_TO_EIGHT_DAYS", "7-8 days", 8),
    ("EIGHT_TO_NINE_DAYS", "8-9 days", 9),
    ("NINE_TO_TEN_DAYS", "9-10 days", 10),
    ("TEN_TO_ELEVEN_DAYS", "10-11 days", 11),
    ("ELEVEN_TO_TWELVE_DAYS", "11-12 days", 12),
    ("TWELVE_TO_THIRTEEN_DAYS", "12-13 days", 13),
    ("THIRTEEN_TO_FOURTEEN_DAYS", "13-14 days", 14),
    ("FOURTEEN_TO_TWENTY_ONE_DAYS", "14-21 days", 21),
    ("TWENTY_ONE_TO_THIRTY_DAYS", "21-30 days", 30),
    ("THIRTY_TO_FORTY_FIVE_DAYS", "30-45 days", 45),
    ("FORTY_FIVE_TO_SIXTY_DAYS", "45-60 days", 60),
    ("SIXTY_TO_NINETY_DAYS", "60-90 days", 90),
    ("UNKNOWN", "unknown", 999),
    ("UNSPECIFIED", "UNSPECIFIED", 999), // explicit passthrough (unset in REST)
];

fn bucket_label(name: &str) -> &str {
    BUCKETS
        .iter()
        .find(|(k, _, _)| *k == name)
        .map_or(name, |(_, label, _)| *label)
}

fn bucket_days(name: &str) -> i64 {
    BUCKETS
        .iter()
        .find(|(k, _, _)| *k == name)
        .map_or(999, |(_, _, days)| *days)
}

/// Quantize to 0.1 with HALF_EVEN rounding, as f64.
fn quantize1_f64(d: Decimal) -> f64 {
    d.round_dp_with_strategy(1, RoundingStrategy::MidpointNearestEven)
        .to_f64()
        .unwrap_or(0.0)
}

/// `(num / den * 100)` quantized to 0.1; the INT 0 when `den` is zero.
fn pct_of(num: Decimal, den: Decimal) -> Value {
    if den.is_zero() {
        json!(0)
    } else {
        json!(quantize1_f64(num / den * Decimal::from(100)))
    }
}

#[derive(Default, Clone, Copy)]
struct Agg {
    conv: Decimal,
    val: Decimal,
}

struct CampData {
    name: String,
    bucket_order: Vec<String>,
    buckets: HashMap<String, Agg>,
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
        "SELECT campaign.id, campaign.name, segments.conversion_lag_bucket, \
         metrics.conversions, metrics.conversions_value FROM campaign \
         WHERE segments.date {date_clause} AND {status_clause} \
         AND metrics.conversions > 0"
    );
    if let Some(cid) = args["campaign_id"].as_str() {
        let cid = cid.trim();
        if !cid.is_empty() {
            let cid = gaql::numeric_id(cid, "campaign_id")?;
            gaql_query.push_str(&format!(" AND campaign.id = {cid}"));
        }
    }

    let rows = results_from_chunks(&ctx.ads().search_stream(&customer_id, &gaql_query)?)?;

    // Aggregate by account and by campaign (first-occurrence order).
    let mut account_order: Vec<String> = Vec::new();
    let mut account_buckets: HashMap<String, Agg> = HashMap::new();
    let mut camp_order: Vec<String> = Vec::new();
    let mut campaign_data: HashMap<String, CampData> = HashMap::new();

    for row in &rows {
        let bucket = row["segments"]["conversionLagBucket"]
            .as_str()
            .unwrap_or("UNSPECIFIED")
            .to_string();
        let conv = dec_from_json_number(&row["metrics"]["conversions"]);
        let val = dec_from_json_number(&row["metrics"]["conversionsValue"]);
        let cid = i64_of(&row["campaign"]["id"]).to_string();

        let acc = account_buckets.entry(bucket.clone()).or_insert_with(|| {
            account_order.push(bucket.clone());
            Agg::default()
        });
        acc.conv += conv;
        acc.val += val;

        let camp = campaign_data.entry(cid.clone()).or_insert_with(|| {
            camp_order.push(cid.clone());
            CampData {
                name: row["campaign"]["name"].as_str().unwrap_or("").to_string(),
                bucket_order: Vec::new(),
                buckets: HashMap::new(),
            }
        });
        let cb = camp.buckets.entry(bucket.clone()).or_insert_with(|| {
            camp.bucket_order.push(bucket.clone());
            Agg::default()
        });
        cb.conv += conv;
        cb.val += val;
    }

    // Format the account output
    let total_conv: Decimal = account_buckets.values().map(|b| b.conv).sum();
    let mut sorted_buckets = account_order.clone();
    sorted_buckets.sort_by_key(|k| bucket_days(k)); // stable
    let mut account_distribution: Vec<Value> = Vec::new();
    let mut cumulative = Decimal::ZERO;

    for bucket in &sorted_buckets {
        let b = &account_buckets[bucket];
        cumulative += b.conv;
        let mut entry = Map::new();
        entry.insert("bucket".into(), json!(bucket_label(bucket)));
        entry.insert("days_max".into(), json!(bucket_days(bucket)));
        entry.insert("conversions".into(), json!(quantize2_f64(b.conv)));
        entry.insert("value".into(), json!(quantize2_f64(b.val)));
        entry.insert("pct".into(), pct_of(b.conv, total_conv));
        entry.insert("cumulative_pct".into(), pct_of(cumulative, total_conv));
        account_distribution.push(Value::Object(entry));
    }

    // Diagnostics: % within 1, 3, 7 days
    let sum_within = |days: i64| -> Decimal {
        account_order
            .iter()
            .filter(|k| bucket_days(k) <= days)
            .map(|k| account_buckets[k.as_str()].conv)
            .sum()
    };

    let mut diagnostics = Map::new();
    if !total_conv.is_zero() {
        let hundred = Decimal::from(100);
        let pct_1d = quantize1_f64(sum_within(1) / total_conv * hundred);
        let pct_3d = quantize1_f64(sum_within(3) / total_conv * hundred);
        let pct_7d = quantize1_f64(sum_within(7) / total_conv * hundred);
        diagnostics.insert("pct_within_1d".into(), json!(pct_1d));
        diagnostics.insert("pct_within_3d".into(), json!(pct_3d));
        diagnostics.insert("pct_within_7d".into(), json!(pct_7d));
        diagnostics.insert("total_conversions".into(), json!(quantize2_f64(total_conv)));

        // Recommendation
        if pct_1d < 50.0 {
            diagnostics.insert(
                "recommendation".into(),
                json!(
                    "Less than 50% of conversions arrive within 1 day. \
                     Data from the last 1-2 days is highly unreliable. \
                     Wait at least 3 days before judging drops."
                ),
            );
        } else if pct_3d < 80.0 {
            diagnostics.insert(
                "recommendation".into(),
                json!(
                    "Less than 80% of conversions arrive within 3 days. \
                     Data from the last 2-3 days may be underestimated."
                ),
            );
        }
    }

    // Format campaigns (top 10 by volume)
    let mut campaigns_list: Vec<Value> = Vec::new();
    for cid in &camp_order {
        let cd = &campaign_data[cid];
        let camp_total: Decimal = cd.buckets.values().map(|b| b.conv).sum();
        let camp_1d: Decimal = cd
            .bucket_order
            .iter()
            .filter(|k| bucket_days(k) <= 1)
            .map(|k| cd.buckets[k.as_str()].conv)
            .sum();
        let mut entry = Map::new();
        entry.insert("campaign_id".into(), json!(cid));
        entry.insert("name".into(), json!(cd.name));
        entry.insert("total_conversions".into(), json!(quantize2_f64(camp_total)));
        entry.insert("pct_within_1d".into(), pct_of(camp_1d, camp_total));
        campaigns_list.push(Value::Object(entry));
    }
    // Stable desc sort on the quantized float.
    campaigns_list.sort_by(|a, b| {
        let av = a["total_conversions"].as_f64().unwrap_or(0.0);
        let bv = b["total_conversions"].as_f64().unwrap_or(0.0);
        bv.total_cmp(&av)
    });
    campaigns_list.truncate(10);

    Ok(json!({
        "customer_id": customer_id,
        "date_range": window.label,
        "account_distribution": account_distribution,
        "diagnostics": Value::Object(diagnostics),
        "by_campaign": campaigns_list,
    }))
}

pub fn tools<C: AdsContext>() -> Vec<Tool<C>> {
    vec![Tool {
        name: "gads_get_conversion_lag",
        description: "Conversion lag distribution: how many days between click and conversion. Shows the % of conversions within 1, 3, 7 days — useful to tell whether a recent drop is real or is attribution lag (incomplete data). date_range: Google Ads preset LAST_7_DAYS | LAST_14_DAYS | LAST_30_DAYS | THIS_MONTH | LAST_MONTH | LAST_90_DAYS | TODAY | YESTERDAY | LAST_BUSINESS_WEEK | THIS_WEEK_SUN_TODAY | THIS_WEEK_MON_TODAY | LAST_WEEK_SUN_SAT | LAST_WEEK_MON_SUN (default LAST_30_DAYS), ignored when start_date/end_date are given (ISO, max 365 days, no future dates). campaign_id optional, to filter; campaign_status: ENABLED | ENABLED_AND_PAUSED. Returns JSON with the lag distribution by bucket (< 1 day, 1-2 days, ...), cumulative %, diagnostics (% within 1/3/7 days) and a recommendation.",
        input_schema: || {
            json!({
                "type": "object",
                "properties": {
                    "customer_id": { "type": "string", "description": "Account ID without dashes" },
                    "date_range": { "type": "string", "default": "LAST_30_DAYS" },
                    "start_date": { "type": ["string", "null"], "description": "YYYY-MM-DD" },
                    "end_date": { "type": ["string", "null"], "description": "YYYY-MM-DD" },
                    "campaign_id": { "type": ["string", "null"], "description": "Optional campaign ID to filter on" },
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

    fn row(cid: &str, name: &str, bucket: &str, conv: f64, val: f64) -> Value {
        json!({
            "campaign": { "id": cid, "name": name },
            "segments": { "conversionLagBucket": bucket },
            "metrics": { "conversions": conv, "conversionsValue": val }
        })
    }

    #[test]
    fn distribution_sorted_label_and_pct() {
        // Inserted in scattered order: the output is sorted by days_max.
        let c = ctx(chunks(vec![
            row("1", "C1", "SEVEN_TO_EIGHT_DAYS", 1.0, 10.0),
            row("1", "C1", "LESS_THAN_ONE_DAY", 6.0, 60.0),
            row("1", "C1", "ONE_TO_TWO_DAYS", 2.0, 20.0),
            row("1", "C1", "LESS_THAN_ONE_DAY", 1.0, 15.0),
        ]));
        let out = handler(&c, &json!({"customer_id": "1"})).unwrap();
        let keys: Vec<&String> = out.as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            [
                "customer_id",
                "date_range",
                "account_distribution",
                "diagnostics",
                "by_campaign"
            ]
        );
        let dist = out["account_distribution"].as_array().unwrap();
        assert_eq!(dist.len(), 3);
        assert_eq!(dist[0]["bucket"], "< 1 day");
        assert_eq!(dist[0]["days_max"], 1);
        assert_eq!(dist[0]["conversions"], 7.0);
        assert_eq!(dist[0]["value"], 75.0);
        assert_eq!(dist[0]["pct"], 70.0);
        assert_eq!(dist[0]["cumulative_pct"], 70.0);
        assert_eq!(dist[1]["bucket"], "1-2 days");
        assert_eq!(dist[1]["pct"], 20.0);
        assert_eq!(dist[1]["cumulative_pct"], 90.0);
        assert_eq!(dist[2]["bucket"], "7-8 days");
        assert_eq!(dist[2]["cumulative_pct"], 100.0);
        let ekeys: Vec<&String> = dist[0].as_object().unwrap().keys().collect();
        assert_eq!(
            ekeys,
            [
                "bucket",
                "days_max",
                "conversions",
                "value",
                "pct",
                "cumulative_pct"
            ]
        );
    }

    #[test]
    fn diagnostics_and_recommendation_below_50() {
        let c = ctx(chunks(vec![
            row("1", "C1", "LESS_THAN_ONE_DAY", 4.0, 0.0),
            row("1", "C1", "TWO_TO_THREE_DAYS", 3.0, 0.0),
            row("1", "C1", "SIX_TO_SEVEN_DAYS", 2.0, 0.0),
            row("1", "C1", "TWENTY_ONE_TO_THIRTY_DAYS", 1.0, 0.0),
        ]));
        let out = handler(&c, &json!({"customer_id": "1"})).unwrap();
        let d = &out["diagnostics"];
        assert_eq!(d["pct_within_1d"], 40.0);
        assert_eq!(d["pct_within_3d"], 70.0);
        assert_eq!(d["pct_within_7d"], 90.0);
        assert_eq!(d["total_conversions"], 10.0);
        assert_eq!(
            d["recommendation"],
            "Less than 50% of conversions arrive within 1 day. \
             Data from the last 1-2 days is highly unreliable. \
             Wait at least 3 days before judging drops."
        );
        let dkeys: Vec<&String> = d.as_object().unwrap().keys().collect();
        assert_eq!(
            dkeys,
            [
                "pct_within_1d",
                "pct_within_3d",
                "pct_within_7d",
                "total_conversions",
                "recommendation"
            ]
        );
    }

    #[test]
    fn recommendation_below_80_at_3_days() {
        let c = ctx(chunks(vec![
            row("1", "C1", "LESS_THAN_ONE_DAY", 6.0, 0.0),
            row("1", "C1", "FOUR_TO_FIVE_DAYS", 4.0, 0.0),
        ]));
        let out = handler(&c, &json!({"customer_id": "1"})).unwrap();
        assert_eq!(out["diagnostics"]["pct_within_1d"], 60.0);
        assert_eq!(
            out["diagnostics"]["recommendation"],
            "Less than 80% of conversions arrive within 3 days. \
             Data from the last 2-3 days may be underestimated."
        );
    }

    #[test]
    fn no_recommendation_if_lag_healthy() {
        let c = ctx(chunks(vec![
            row("1", "C1", "LESS_THAN_ONE_DAY", 9.0, 0.0),
            row("1", "C1", "ONE_TO_TWO_DAYS", 1.0, 0.0),
        ]));
        let out = handler(&c, &json!({"customer_id": "1"})).unwrap();
        assert!(out["diagnostics"].get("recommendation").is_none());
    }

    #[test]
    fn by_campaign_top10_sort_desc_stable() {
        let mut rows = vec![];
        for i in 0..12 {
            rows.push(row(
                &format!("{i}"),
                &format!("C{i}"),
                "LESS_THAN_ONE_DAY",
                f64::from(i) + 0.5,
                0.0,
            ));
        }
        let c = ctx(chunks(rows));
        let out = handler(&c, &json!({"customer_id": "1"})).unwrap();
        let camps = out["by_campaign"].as_array().unwrap();
        assert_eq!(camps.len(), 10);
        assert_eq!(camps[0]["campaign_id"], "11");
        assert_eq!(camps[0]["total_conversions"], 11.5);
        assert_eq!(camps[0]["pct_within_1d"], 100.0);
        assert_eq!(camps[9]["campaign_id"], "2");
        let ckeys: Vec<&String> = camps[0].as_object().unwrap().keys().collect();
        assert_eq!(
            ckeys,
            ["campaign_id", "name", "total_conversions", "pct_within_1d"]
        );
    }

    #[test]
    fn bucket_unknown_passthrough_and_999() {
        let c = ctx(chunks(vec![
            row("1", "C1", "NINETY_TO_ONE_TWENTY_DAYS", 1.0, 0.0),
            row("1", "C1", "UNKNOWN", 1.0, 0.0),
            row("1", "C1", "LESS_THAN_ONE_DAY", 2.0, 0.0),
        ]));
        let out = handler(&c, &json!({"customer_id": "1"})).unwrap();
        let dist = out["account_distribution"].as_array().unwrap();
        assert_eq!(dist[0]["bucket"], "< 1 day");
        // tie at 999: insertion order preserved (stable sort)
        assert_eq!(dist[1]["bucket"], "NINETY_TO_ONE_TWENTY_DAYS");
        assert_eq!(dist[1]["days_max"], 999);
        assert_eq!(dist[2]["bucket"], "unknown");
    }

    #[test]
    fn total_zero_pct_int_and_diagnostics_empty() {
        // conversions at 0 (only possible in stubs: the GAQL filters > 0):
        // pct is the INT 0, diagnostics stays {}.
        let c = ctx(chunks(vec![row("1", "C1", "LESS_THAN_ONE_DAY", 0.0, 0.0)]));
        let out = handler(&c, &json!({"customer_id": "1"})).unwrap();
        assert_eq!(out["diagnostics"], json!({}));
        let dist = out["account_distribution"].as_array().unwrap();
        assert!(dist[0]["pct"].is_i64());
        assert_eq!(dist[0]["pct"], json!(0));
        assert_eq!(out["by_campaign"][0]["pct_within_1d"], json!(0));
    }

    #[test]
    fn zero_rows() {
        let c = ctx(chunks(vec![]));
        let out = handler(&c, &json!({"customer_id": "1"})).unwrap();
        assert_eq!(out["account_distribution"], json!([]));
        assert_eq!(out["diagnostics"], json!({}));
        assert_eq!(out["by_campaign"], json!([]));
    }

    #[test]
    fn gaql_filters() {
        let stub = Arc::new(Stub(chunks(vec![]), Mutex::new(vec![])));
        let mut c = Context::new(stub.clone());
        c.today = Arc::new(|| chrono::NaiveDate::from_ymd_opt(2026, 8, 18).unwrap());
        handler(
            &c,
            &json!({"customer_id": "1", "campaign_id": " 42 ", "campaign_status": "ENABLED"}),
        )
        .unwrap();
        let gaql = stub.1.lock().unwrap()[0].clone();
        assert!(gaql.contains("segments.date DURING LAST_30_DAYS"));
        assert!(gaql.contains("campaign.status = 'ENABLED'"));
        assert!(gaql.contains("metrics.conversions > 0"));
        assert!(gaql.ends_with("AND campaign.id = 42"));
    }
}
