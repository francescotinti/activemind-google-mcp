//! `gads_get_account_summary` — account totals (date_range defaults to LAST_30_DAYS, no cap,
//! no row-sink).
//!
//! Numeric rules: conversions/value are accumulated as exact decimals, every float metric is
//! quantized HALF_EVEN to 2 decimals; the derived metrics (ctr/cpc/cpa/roas) come from
//! `compute_derived_metrics`.

use crate::dates::{DateDefaults, DateWindow};
use crate::gaql;
use crate::metrics::{
    compute_derived_metrics, dec_from_json_number, i64_of, micros_to_decimal, quantize2_f64,
};
use crate::transport::results_from_chunks;
use activemind_utils::Error;
use rust_decimal::Decimal;
use serde_json::{json, Map, Value};

use activemind_utils::tool::Tool;

use crate::AdsContext;

/// Builds the summary (key order is part of the output contract).
fn build_summary(rows: &[Value]) -> Value {
    let mut impressions: i64 = 0;
    let mut clicks: i64 = 0;
    let mut cost_micros: i64 = 0;
    let mut conversions = Decimal::ZERO;
    let mut conversions_value = Decimal::ZERO;

    for row in rows {
        let m = &row["metrics"];
        impressions += i64_of(&m["impressions"]);
        clicks += i64_of(&m["clicks"]);
        cost_micros += i64_of(&m["costMicros"]);
        conversions += dec_from_json_number(&m["conversions"]);
        conversions_value += dec_from_json_number(&m["conversionsValue"]);
    }

    let cost = micros_to_decimal(cost_micros);

    let mut out = Map::new();
    out.insert("impressions".into(), json!(impressions));
    out.insert("clicks".into(), json!(clicks));
    out.insert("cost".into(), json!(quantize2_f64(cost)));
    out.insert("conversions".into(), json!(quantize2_f64(conversions)));
    out.insert(
        "conversions_value".into(),
        json!(quantize2_f64(conversions_value)),
    );
    for (key, val) in
        compute_derived_metrics(impressions, clicks, cost, conversions, conversions_value)
    {
        out.insert(key.into(), json!(val));
    }
    Value::Object(out)
}

fn handler<C: AdsContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    // Period before customer_id: the order of the validation errors is fixed.
    let window = DateWindow::from_args(args, &DateDefaults::Preset("LAST_30_DAYS"), ctx.today())?;
    let date_clause = window.gaql_clause();
    let customer_id = gaql::clean_customer_id(args["customer_id"].as_str().unwrap_or(""));
    if customer_id.is_empty() {
        return Err(Error::invalid("missing customer_id"));
    }

    let gaql_query = format!(
        "SELECT metrics.impressions, metrics.clicks, metrics.cost_micros, \
         metrics.conversions, metrics.conversions_value \
         FROM customer WHERE segments.date {date_clause}"
    );
    let rows = results_from_chunks(&ctx.ads().search_stream(&customer_id, &gaql_query)?)?;
    Ok(build_summary(&rows))
}

pub fn tools<C: AdsContext>() -> Vec<Tool<C>> {
    vec![Tool {
        name: "gads_get_account_summary",
        description: "Performance summary of a Google Ads account. date_range: Google Ads preset LAST_7_DAYS | LAST_14_DAYS | LAST_30_DAYS | THIS_MONTH | LAST_MONTH | LAST_90_DAYS | TODAY | YESTERDAY | LAST_BUSINESS_WEEK | THIS_WEEK_SUN_TODAY | THIS_WEEK_MON_TODAY | LAST_WEEK_SUN_SAT | LAST_WEEK_MON_SUN (default LAST_30_DAYS), ignored if start_date/end_date are given (ISO, max 365 days, no future dates). Returns JSON with: impressions, clicks, cost, conversions, conversions_value, ctr_percent, avg_cpc, cpa, roas.",
        input_schema: || {
            json!({
                "type": "object",
                "properties": {
                    "customer_id": { "type": "string", "description": "Account ID without dashes, e.g. 1234567890" },
                    "date_range": { "type": "string", "default": "LAST_30_DAYS" },
                    "start_date": { "type": ["string", "null"], "description": "YYYY-MM-DD" },
                    "end_date": { "type": ["string", "null"], "description": "YYYY-MM-DD" }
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

    /// Stub: one fixed response, records the GAQL texts received.
    struct Stub(Value, std::sync::Mutex<Vec<String>>);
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

    fn ctx_with(stub: Stub) -> (Context, Arc<Stub>) {
        let stub = Arc::new(stub);
        let mut c = Context::new(stub.clone());
        c.today = Arc::new(|| chrono::NaiveDate::from_ymd_opt(2026, 8, 18).unwrap());
        (c, stub)
    }

    fn metrics_row(imp: &str, clk: &str, cost: &str, conv: f64, val: f64) -> Value {
        json!({ "metrics": { "impressions": imp, "clicks": clk, "costMicros": cost,
                             "conversions": conv, "conversionsValue": val } })
    }

    fn chunks(rows: Vec<Value>) -> Value {
        json!([{ "results": rows }])
    }

    #[test]
    fn summary_shape_values_and_order_keys() {
        let (c, stub) = ctx_with(Stub(
            chunks(vec![metrics_row("100", "10", "5000000", 2.5, 125.0)]),
            std::sync::Mutex::new(vec![]),
        ));
        let out = handler(&c, &json!({"customer_id": "123"})).unwrap();
        assert_eq!(out["impressions"], 100);
        assert_eq!(out["clicks"], 10);
        assert_eq!(out["cost"], 5.0);
        assert_eq!(out["conversions"], 2.5);
        assert_eq!(out["conversions_value"], 125.0);
        assert_eq!(out["ctr_percent"], 10.0);
        assert_eq!(out["avg_cpc"], 0.5);
        assert_eq!(out["cpa"], 2.0);
        assert_eq!(out["roas"], 25.0);
        let keys: Vec<&String> = out.as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            [
                "impressions",
                "clicks",
                "cost",
                "conversions",
                "conversions_value",
                "ctr_percent",
                "avg_cpc",
                "cpa",
                "roas"
            ]
        );
        // GAQL: native DURING for LAST_30_DAYS, FROM customer
        let gaqls = stub.1.lock().unwrap();
        assert!(gaqls[0].contains("FROM customer WHERE segments.date DURING LAST_30_DAYS"));
    }

    #[test]
    fn aggregation_multi_row() {
        let (c, _) = ctx_with(Stub(
            chunks(vec![
                metrics_row("100", "10", "1000000", 1.0, 50.0),
                metrics_row("200", "20", "2000000", 2.0, 100.0),
            ]),
            std::sync::Mutex::new(vec![]),
        ));
        let out = handler(&c, &json!({"customer_id": "123"})).unwrap();
        assert_eq!(out["impressions"], 300);
        assert_eq!(out["clicks"], 30);
        assert_eq!(out["cost"], 3.0);
        assert_eq!(out["conversions"], 3.0);
        assert_eq!(out["conversions_value"], 150.0);
    }

    #[test]
    fn zero_rows_all_metrics_at_zero() {
        let (c, _) = ctx_with(Stub(chunks(vec![]), std::sync::Mutex::new(vec![])));
        let out = handler(&c, &json!({"customer_id": "123"})).unwrap();
        assert_eq!(out["impressions"], 0);
        assert_eq!(out["cost"], 0.0);
        assert_eq!(out["ctr_percent"], 0.0);
        assert_eq!(out["cpa"], 0.0);
        assert_eq!(out["roas"], 0.0);
    }

    #[test]
    fn last_90_days_uses_between() {
        let (c, stub) = ctx_with(Stub(chunks(vec![]), std::sync::Mutex::new(vec![])));
        handler(
            &c,
            &json!({"customer_id": "123", "date_range": "last_90_days"}),
        )
        .unwrap();
        let gaqls = stub.1.lock().unwrap();
        assert!(gaqls[0].contains("BETWEEN '2026-05-20' AND '2026-08-17'"));
    }

    #[test]
    fn preset_new_and_range_custom_output_flat() {
        let (c, stub) = ctx_with(Stub(chunks(vec![]), std::sync::Mutex::new(vec![])));
        let a = handler(
            &c,
            &json!({"customer_id": "123", "date_range": "LAST_WEEK_MON_SUN"}),
        )
        .unwrap();
        let b = handler(
            &c,
            &json!({"customer_id": "123", "start_date": "2026-08-01", "end_date": "2026-08-17"}),
        )
        .unwrap();
        let gaqls = stub.1.lock().unwrap();
        assert!(gaqls[0].contains("FROM customer WHERE segments.date DURING LAST_WEEK_MON_SUN"));
        assert!(gaqls[1]
            .contains("FROM customer WHERE segments.date BETWEEN '2026-08-01' AND '2026-08-17'"));
        // flat output unchanged: no period key added
        assert_eq!(a.as_object().unwrap().len(), 9);
        assert!(b.get("date_range").is_none());
    }

    #[test]
    fn date_range_invalid_error_identical_to_python() {
        let (c, _) = ctx_with(Stub(chunks(vec![]), std::sync::Mutex::new(vec![])));
        let err = handler(&c, &json!({"customer_id": "123", "date_range": "FOO"})).unwrap_err();
        assert_eq!(
            err,
            "invalid date_range: 'FOO'. Allowed values: LAST_7_DAYS, \
             LAST_14_DAYS, LAST_30_DAYS, THIS_MONTH, LAST_MONTH, LAST_90_DAYS, TODAY, \
             YESTERDAY, LAST_BUSINESS_WEEK, THIS_WEEK_SUN_TODAY, THIS_WEEK_MON_TODAY, \
             LAST_WEEK_SUN_SAT, LAST_WEEK_MON_SUN"
        );
    }
}
