//! `gads_get_budget_delivery`: budget pacing of the current day (`compact`
//! defaults to false).
//!
//! Quirks kept for output compatibility:
//! - `campaign.status` is in the budget SELECT but is never used;
//! - elapsed hours come from the UTC wall clock, not the account time zone (an
//!   accepted approximation);
//! - `recommended_budget` present only when its micros are non-zero (0 → null);
//! - `hours_elapsed < 1.0` → burn_rate null + "INSUFFICIENT_DATA".

use activemind_utils::Error;
use std::collections::HashMap;

use crate::gaql;
use crate::metrics::{i64_of, micros_to_decimal, quantize2_f64};
use crate::transport::results_from_chunks;
use chrono::Timelike;
use rust_decimal::prelude::*;
use rust_decimal::Decimal;
use serde_json::{json, Map, Value};

use activemind_utils::tool::Tool;

use crate::AdsContext;

/// Decimal → f64 with a correctly rounded conversion through its string
/// form (rust_decimal's `to_f64` can be off by 1 ULP on quotients with
/// many digits).
fn dec_to_f64_exact(d: Decimal) -> f64 {
    d.to_string().parse().unwrap_or(0.0)
}

/// Combines budgets and today's spend.
/// `hours_elapsed` is injected for testability (in production: UTC clock).
fn build_budget_delivery(
    budget_rows: &[Value],
    spend_rows: &[Value],
    compact: bool,
    hours_elapsed: f64,
) -> Vec<Value> {
    // Today's spend by campaign_id.
    let mut today_spend_map: HashMap<String, i64> = HashMap::new();
    for row in spend_rows {
        let cid = i64_of(&row["campaign"]["id"]).to_string();
        *today_spend_map.entry(cid).or_insert(0) += i64_of(&row["metrics"]["costMicros"]);
    }

    let mut results: Vec<Value> = Vec::new();
    for row in budget_rows {
        let cid = i64_of(&row["campaign"]["id"]).to_string();
        let budget = &row["campaignBudget"];

        let daily_budget = micros_to_decimal(i64_of(&budget["amountMicros"]));
        let recommended_micros = i64_of(&budget["recommendedBudgetAmountMicros"]);
        let recommended = if recommended_micros != 0 {
            Some(micros_to_decimal(recommended_micros))
        } else {
            None
        };

        let spend_micros = today_spend_map.get(&cid).copied().unwrap_or(0);
        let today_spend = micros_to_decimal(spend_micros);

        // Budget utilisation %
        let utilization = if daily_budget.is_zero() {
            0.0
        } else {
            quantize2_f64(today_spend / daily_budget * Decimal::from(100))
        };

        let remaining = daily_budget - today_spend;

        // Hourly burn rate and depletion estimate.
        let (hourly_burn, depletion): (Value, String) = if hours_elapsed < 1.0 {
            (Value::Null, "INSUFFICIENT_DATA".to_string())
        } else {
            // Decimal from the shortest-repr string of hours_elapsed.
            let he_dec = Decimal::from_str(&hours_elapsed.to_string()).unwrap_or(Decimal::ONE);
            if remaining <= Decimal::ZERO {
                (
                    json!(quantize2_f64(today_spend / he_dec)),
                    "EXCEEDED".to_string(),
                )
            } else {
                let hourly_burn_dec = today_spend / he_dec;
                let burn = json!(quantize2_f64(hourly_burn_dec));
                if hourly_burn_dec > Decimal::ZERO {
                    let hours_remaining = dec_to_f64_exact(remaining / hourly_burn_dec);
                    let depletion_hour = hours_elapsed + hours_remaining;
                    let depl = if depletion_hour >= 24.0 {
                        "BEYOND_MIDNIGHT".to_string()
                    } else {
                        let h = depletion_hour as i64;
                        let m = ((depletion_hour - h as f64) * 60.0) as i64;
                        format!("{h:02}:{m:02}")
                    };
                    (burn, depl)
                } else {
                    (burn, "NO_SPEND".to_string())
                }
            }
        };

        let mut entry = Map::new();
        if compact {
            entry.insert("id".into(), json!(cid));
            entry.insert(
                "name".into(),
                json!(row["campaign"]["name"].as_str().unwrap_or("")),
            );
            entry.insert("daily".into(), json!(quantize2_f64(daily_budget)));
            entry.insert("spend".into(), json!(quantize2_f64(today_spend)));
            entry.insert("util_pct".into(), json!(utilization));
            entry.insert("remaining".into(), json!(quantize2_f64(remaining)));
            entry.insert("burn_rate".into(), hourly_burn);
            entry.insert("depl_hr".into(), json!(depletion));
        } else {
            entry.insert("campaign_id".into(), json!(cid));
            entry.insert(
                "campaign_name".into(),
                json!(row["campaign"]["name"].as_str().unwrap_or("")),
            );
            entry.insert("budget_id".into(), json!(i64_of(&budget["id"]).to_string()));
            entry.insert("daily_budget".into(), json!(quantize2_f64(daily_budget)));
            entry.insert(
                "recommended_budget".into(),
                match recommended {
                    Some(r) => json!(quantize2_f64(r)),
                    None => Value::Null,
                },
            );
            entry.insert(
                "delivery_method".into(),
                json!(budget["deliveryMethod"].as_str().unwrap_or("UNSPECIFIED")),
            );
            entry.insert("today_spend".into(), json!(quantize2_f64(today_spend)));
            entry.insert("budget_utilization_pct".into(), json!(utilization));
            entry.insert("remaining_budget".into(), json!(quantize2_f64(remaining)));
            entry.insert("hourly_burn_rate".into(), hourly_burn);
            entry.insert("estimated_depletion_hour".into(), json!(depletion));
            entry.insert(
                "is_shared_budget".into(),
                json!(budget["explicitlyShared"].as_bool().unwrap_or(false)),
            );
        }
        results.push(Value::Object(entry));
    }

    results
}

fn handler<C: AdsContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    let status = gaql::validate_campaign_status_filter(args["campaign_status"].as_str())?;
    let customer_id = gaql::clean_customer_id(args["customer_id"].as_str().unwrap_or(""));
    if customer_id.is_empty() {
        return Err(Error::invalid("missing customer_id"));
    }
    let compact = args["compact"].as_bool().unwrap_or(false); // default: false
    let status_clause = ctx.campaign_status_clause(status.as_deref());

    let gaql_budget = format!(
        "SELECT campaign.id, campaign.name, campaign.status, campaign_budget.id, \
         campaign_budget.amount_micros, campaign_budget.recommended_budget_amount_micros, \
         campaign_budget.delivery_method, campaign_budget.explicitly_shared \
         FROM campaign WHERE {status_clause}"
    );
    let gaql_spend = format!(
        "SELECT campaign.id, metrics.cost_micros FROM campaign \
         WHERE segments.date DURING TODAY AND {status_clause}"
    );
    let budget_rows = results_from_chunks(&ctx.ads().search_stream(&customer_id, &gaql_budget)?)?;
    let spend_rows = results_from_chunks(&ctx.ads().search_stream(&customer_id, &gaql_spend)?)?;

    // Hours elapsed today (UTC, an approximation).
    let now = chrono::Utc::now();
    let hours_elapsed = f64::from(now.hour()) + f64::from(now.minute()) / 60.0;

    let campaigns = build_budget_delivery(&budget_rows, &spend_rows, compact, hours_elapsed);

    Ok(json!({
        "customer_id": customer_id,
        "campaigns": campaigns,
    }))
}

pub fn tools<C: AdsContext>() -> Vec<Tool<C>> {
    vec![Tool {
        name: "gads_get_budget_delivery",
        description: "Daily budget, current spend and estimated depletion hour per campaign. campaign_status: ENABLED (active only) | ENABLED_AND_PAUSED (active + paused, default). compact=true: short field names (daily/spend/util_pct/depl_hr). Returns JSON with budget, today's spend, hourly burn rate and estimated budget depletion hour.",
        input_schema: || {
            json!({
                "type": "object",
                "properties": {
                    "customer_id": { "type": "string", "description": "Account ID without dashes" },
                    "campaign_status": { "type": ["string", "null"] },
                    "compact": { "type": "boolean", "default": false }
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
    use std::sync::Arc;

    fn budget_row(cid: &str, amount_micros: &str) -> Value {
        json!({
            "campaign": { "id": cid, "name": format!("C{cid}"), "status": "ENABLED" },
            "campaignBudget": { "id": "500", "amountMicros": amount_micros,
                                 "deliveryMethod": "STANDARD" }
        })
    }

    fn spend_row(cid: &str, cost_micros: &str) -> Value {
        json!({ "campaign": { "id": cid }, "metrics": { "costMicros": cost_micros } })
    }

    #[test]
    fn shape_full_and_order_keys() {
        // budget 50, spend 40, 10h elapsed: burn 4.0, remaining 10 → 12:30
        let out = build_budget_delivery(
            &[budget_row("1", "50000000")],
            &[spend_row("1", "40000000")],
            false,
            10.0,
        );
        let c = &out[0];
        assert_eq!(c["campaign_id"], "1");
        assert_eq!(c["campaign_name"], "C1");
        assert_eq!(c["budget_id"], "500");
        assert_eq!(c["daily_budget"], 50.0);
        assert_eq!(c["recommended_budget"], Value::Null);
        assert_eq!(c["delivery_method"], "STANDARD");
        assert_eq!(c["today_spend"], 40.0);
        assert_eq!(c["budget_utilization_pct"], 80.0);
        assert_eq!(c["remaining_budget"], 10.0);
        assert_eq!(c["hourly_burn_rate"], 4.0);
        assert_eq!(c["estimated_depletion_hour"], "12:30");
        assert_eq!(c["is_shared_budget"], false);
        let keys: Vec<&String> = c.as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            [
                "campaign_id",
                "campaign_name",
                "budget_id",
                "daily_budget",
                "recommended_budget",
                "delivery_method",
                "today_spend",
                "budget_utilization_pct",
                "remaining_budget",
                "hourly_burn_rate",
                "estimated_depletion_hour",
                "is_shared_budget"
            ]
        );
    }

    #[test]
    fn shape_compact() {
        let out = build_budget_delivery(
            &[budget_row("1", "50000000")],
            &[spend_row("1", "40000000")],
            true,
            10.0,
        );
        let c = &out[0];
        let keys: Vec<&String> = c.as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            [
                "id",
                "name",
                "daily",
                "spend",
                "util_pct",
                "remaining",
                "burn_rate",
                "depl_hr"
            ]
        );
        assert_eq!(c["daily"], 50.0);
        assert_eq!(c["spend"], 40.0);
        assert_eq!(c["util_pct"], 80.0);
        assert_eq!(c["depl_hr"], "12:30");
    }

    #[test]
    fn insufficient_data_before_one_am() {
        let out = build_budget_delivery(
            &[budget_row("1", "50000000")],
            &[spend_row("1", "10000000")],
            false,
            0.5,
        );
        assert_eq!(out[0]["hourly_burn_rate"], Value::Null);
        assert_eq!(out[0]["estimated_depletion_hour"], "INSUFFICIENT_DATA");
    }

    #[test]
    fn exceeded_when_spend_exceeds_budget() {
        let out = build_budget_delivery(
            &[budget_row("1", "50000000")],
            &[spend_row("1", "60000000")],
            false,
            10.0,
        );
        assert_eq!(out[0]["hourly_burn_rate"], 6.0);
        assert_eq!(out[0]["estimated_depletion_hour"], "EXCEEDED");
        assert_eq!(out[0]["remaining_budget"], -10.0);
    }

    #[test]
    fn no_spend_is_zero() {
        let out = build_budget_delivery(&[budget_row("1", "50000000")], &[], false, 10.0);
        assert_eq!(out[0]["today_spend"], 0.0);
        assert_eq!(out[0]["budget_utilization_pct"], 0.0);
        assert_eq!(out[0]["hourly_burn_rate"], 0.0);
        assert_eq!(out[0]["estimated_depletion_hour"], "NO_SPEND");
    }

    #[test]
    fn beyond_midnight_and_spend_aggregated() {
        // budget 100, two spend rows of 5 each → 10 in 10h: burn 1.0,
        // remaining 90 → 10 + 90 = 100 >= 24 → BEYOND_MIDNIGHT
        let out = build_budget_delivery(
            &[budget_row("1", "100000000")],
            &[spend_row("1", "5000000"), spend_row("1", "5000000")],
            false,
            10.0,
        );
        assert_eq!(out[0]["today_spend"], 10.0);
        assert_eq!(out[0]["hourly_burn_rate"], 1.0);
        assert_eq!(out[0]["estimated_depletion_hour"], "BEYOND_MIDNIGHT");
    }

    #[test]
    fn recommended_and_shared() {
        let mut row = budget_row("1", "50000000");
        row["campaignBudget"]["recommendedBudgetAmountMicros"] = json!("75000000");
        row["campaignBudget"]["explicitlyShared"] = json!(true);
        let out = build_budget_delivery(&[row], &[], false, 10.0);
        assert_eq!(out[0]["recommended_budget"], 75.0);
        assert_eq!(out[0]["is_shared_budget"], true);
    }

    #[test]
    fn budget_zero_utilization_zero() {
        // campaignBudget missing: daily 0, util 0.0, EXCEEDED (remaining <= 0)
        let row = json!({ "campaign": { "id": "1", "name": "C1" } });
        let out = build_budget_delivery(&[row], &[spend_row("1", "1000000")], false, 10.0);
        assert_eq!(out[0]["daily_budget"], 0.0);
        assert_eq!(out[0]["budget_utilization_pct"], 0.0);
        assert_eq!(out[0]["budget_id"], "0");
        assert_eq!(out[0]["delivery_method"], "UNSPECIFIED");
        assert_eq!(out[0]["estimated_depletion_hour"], "EXCEEDED");
    }

    /// Sequential stub: budget query first, then spend query.
    struct SeqStub(Vec<Value>, AtomicUsize, std::sync::Mutex<Vec<String>>);
    impl AdsTransport for SeqStub {
        fn search_stream(&self, _cid: &str, gaql: &str) -> Result<Value, Error> {
            self.2.lock().unwrap().push(gaql.to_string());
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

    #[test]
    fn handler_two_query_and_shape() {
        let stub = Arc::new(SeqStub(
            vec![
                json!([{ "results": [budget_row("1", "50000000")] }]),
                json!([{ "results": [] }]),
            ],
            AtomicUsize::new(0),
            std::sync::Mutex::new(vec![]),
        ));
        let c = Context::new(stub.clone());
        let out = handler(
            &c,
            &json!({"customer_id": "9-9", "campaign_status": "enabled"}),
        )
        .unwrap();
        assert_eq!(out["customer_id"], "99");
        let keys: Vec<&String> = out.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["customer_id", "campaigns"]);
        // default compact=false → full keys
        assert_eq!(out["campaigns"][0]["campaign_id"], "1");
        // depl depends on the clock: one of the two no-spend states
        let depl = out["campaigns"][0]["estimated_depletion_hour"]
            .as_str()
            .unwrap();
        assert!(depl == "NO_SPEND" || depl == "INSUFFICIENT_DATA");
        let queries = stub.2.lock().unwrap().clone();
        assert_eq!(queries.len(), 2);
        assert!(queries[0].contains("campaign_budget.amount_micros"));
        assert!(queries[0].contains("campaign.status = 'ENABLED'"));
        assert!(queries[1].contains("DURING TODAY"));
    }

    #[test]
    fn campaign_status_invalid_message_python() {
        let c = Context::new(Arc::new(SeqStub(
            vec![],
            AtomicUsize::new(0),
            std::sync::Mutex::new(vec![]),
        )));
        let err = handler(
            &c,
            &json!({"customer_id": "1", "campaign_status": "PAUSED"}),
        )
        .unwrap_err();
        assert_eq!(
            err,
            "invalid campaign_status: 'PAUSED'. Allowed values: ENABLED, ENABLED_AND_PAUSED"
        );
    }
}
