//! `gads_batch_performance_snapshot` (no cap).
//!
//! Behaviours kept for output compatibility, and notes:
//! - per-query fault tolerance: queries run in sequence (current/previous
//!   for each period); every error lands in `query_errors[label]` and the
//!   row list stays empty;
//! - `periods` are NOT validated against a whitelist: every 'd' is removed
//!   and the rest parsed as an integer, error message included
//!   (e.g. "1w" → error);
//! - the GAQL sent is the template as written, NOT stripped (newline and
//!   indentation);
//! - "chg"/"trend" are computed only when the campaign exists in the
//!   previous period (and the previous period is not empty), but the keys
//!   are ALWAYS emitted (null) in the per-campaign view;
//! - divergence alert only with >= 2 periods: short = first, long = LAST.

use activemind_utils::Error;
use std::collections::HashMap;

use crate::gaql;
use crate::metrics::{
    awareness_metrics, dec_from_json_number, i64_of, micros_to_decimal, quantize2_f64,
    safe_pct_change,
};
use crate::transport::results_from_chunks;
use rust_decimal::Decimal;
use serde_json::{json, Map, Value};

use activemind_utils::tool::Tool;

use crate::AdsContext;

// Template sent as written, NOT stripped.
const GAQL_PERF: &str = "
    SELECT
        campaign.id,
        campaign.name,
        campaign.status,
        campaign.advertising_channel_type,
        metrics.impressions,
        metrics.clicks,
        metrics.cost_micros,
        metrics.conversions,
        metrics.conversions_value,
        metrics.video_trueview_views
    FROM campaign
    WHERE segments.date BETWEEN '{start}' AND '{end}'
      AND {campaign_status_filter}
";

/// Trend class from the change percentage (threshold ±10, None → flat).
fn classify_trend(change_pct: Option<f64>) -> &'static str {
    match change_pct {
        None => "flat",
        Some(c) if c > 10.0 => "up",
        Some(c) if c < -10.0 => "down",
        Some(_) => "flat",
    }
}

/// Removes EVERY lowercase 'd' and parses the rest as an integer; the error
/// message is kept for output compatibility.
fn parse_period_days(p: &str) -> Result<i64, Error> {
    let s = p.replace('d', "");
    s.trim()
        .parse::<i64>()
        .map_err(|_| Error::invalid(format!("invalid literal for int() with base 10: '{s}'")))
}

struct PAgg {
    name: String,
    ctype: String,
    imp: i64,
    clk: i64,
    cost_micros: i64,
    conv: Decimal,
    val: Decimal,
    views: i64,
}

/// Aggregates rows by campaign_id, in first-occurrence order.
fn aggregate(rows: &[Value]) -> Vec<(String, PAgg)> {
    let mut order: Vec<String> = Vec::new();
    let mut by_id: HashMap<String, PAgg> = HashMap::new();
    for row in rows {
        let cid = match &row["campaign"]["id"] {
            Value::String(s) => s.clone(),
            Value::Number(n) => n.to_string(),
            _ => continue,
        };
        let agg = by_id.entry(cid.clone()).or_insert_with(|| {
            order.push(cid.clone());
            PAgg {
                name: row["campaign"]["name"].as_str().unwrap_or("").to_string(),
                ctype: row["campaign"]["advertisingChannelType"]
                    .as_str()
                    .unwrap_or("")
                    .to_string(),
                imp: 0,
                clk: 0,
                cost_micros: 0,
                conv: Decimal::ZERO,
                val: Decimal::ZERO,
                views: 0,
            }
        });
        let m = &row["metrics"];
        agg.imp += i64_of(&m["impressions"]);
        agg.clk += i64_of(&m["clicks"]);
        agg.cost_micros += i64_of(&m["costMicros"]);
        agg.conv += dec_from_json_number(&m["conversions"]);
        agg.val += dec_from_json_number(&m["conversionsValue"]);
        agg.views += i64_of(&m["videoTrueviewViews"]);
    }
    order
        .into_iter()
        .map(|cid| {
            let agg = by_id.remove(&cid).expect("cid present");
            (cid, agg)
        })
        .collect()
}

fn opt_f64(v: Option<f64>) -> Value {
    v.map_or(Value::Null, Value::from)
}

fn handler<C: AdsContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    let customer_id = gaql::clean_customer_id(args["customer_id"].as_str().unwrap_or(""));
    let status = gaql::validate_campaign_status_filter(args["campaign_status"].as_str())?;
    let status_clause = ctx.campaign_status_clause(status.as_deref());
    if customer_id.is_empty() {
        return Err(Error::invalid("missing customer_id"));
    }

    // Missing OR empty `periods` → ["7d", "30d"].
    let periods: Vec<String> = match args["periods"].as_array() {
        Some(a) if !a.is_empty() => a
            .iter()
            .map(|v| match v {
                Value::String(s) => s.clone(),
                Value::Number(n) => n.to_string(),
                _ => String::new(),
            })
            .collect(),
        _ => vec!["7d".to_string(), "30d".to_string()],
    };

    let today = ctx.today();
    let yesterday = today - chrono::Duration::days(1);

    // Date config for each period (current + equivalent previous).
    struct PeriodCfg {
        label: String,
        current: (chrono::NaiveDate, chrono::NaiveDate),
        previous: (chrono::NaiveDate, chrono::NaiveDate),
    }
    let mut period_configs: Vec<PeriodCfg> = Vec::new();
    for p in &periods {
        let days = parse_period_days(p)?;
        let current_start = today - chrono::Duration::days(days);
        let current_end = yesterday;
        let prev_end = current_start - chrono::Duration::days(1);
        let prev_start = prev_end - chrono::Duration::days(days - 1);
        period_configs.push(PeriodCfg {
            label: p.clone(),
            current: (current_start, current_end),
            previous: (prev_start, prev_end),
        });
    }

    // Queries in sequence (current, previous for each period), fail-soft per label.
    let mut query_errors = Map::new();
    let mut results: Vec<Vec<Value>> = Vec::new();
    for pc in &period_configs {
        for (bounds, suffix) in [(pc.current, "current"), (pc.previous, "previous")] {
            let (start, end) = bounds;
            let gaql_text = GAQL_PERF
                .replace("{start}", &start.to_string())
                .replace("{end}", &end.to_string())
                .replace("{campaign_status_filter}", status_clause);
            match ctx
                .ads()
                .search_stream(&customer_id, &gaql_text)
                .and_then(|body| results_from_chunks(&body))
            {
                Ok(rows) => results.push(rows),
                Err(err) => {
                    query_errors.insert(
                        format!("{}_{suffix}", pc.label),
                        crate::error::error_shape(&err),
                    );
                    results.push(Vec::new());
                }
            }
        }
    }

    // Per-campaign view with all the periods.
    let mut by_campaign: Map<String, Value> = Map::new();
    for (i, pc) in period_configs.iter().enumerate() {
        let current = aggregate(&results[i * 2]);
        let previous = aggregate(&results[i * 2 + 1]);
        let prev_map: HashMap<&str, &PAgg> =
            previous.iter().map(|(id, a)| (id.as_str(), a)).collect();

        for (cid, agg) in &current {
            let cost = micros_to_decimal(agg.cost_micros);
            let mut chg: Option<Value> = None;
            let mut trend: Option<Value> = None;
            // `previous` must be non-empty and contain the campaign.
            if !previous.is_empty() {
                if let Some(prev) = prev_map.get(cid.as_str()) {
                    let prev_cost = micros_to_decimal(prev.cost_micros);
                    let chg_imp = safe_pct_change(Decimal::from(agg.imp), Decimal::from(prev.imp));
                    let chg_clk = safe_pct_change(Decimal::from(agg.clk), Decimal::from(prev.clk));
                    let chg_cost = safe_pct_change(cost, prev_cost);
                    let chg_conv = safe_pct_change(agg.conv, prev.conv);
                    let chg_val = safe_pct_change(agg.val, prev.val);
                    chg = Some(json!({
                        "imp": opt_f64(chg_imp),
                        "clk": opt_f64(chg_clk),
                        "cost": opt_f64(chg_cost),
                        "conv": opt_f64(chg_conv),
                        "val": opt_f64(chg_val),
                    }));
                    trend = Some(json!({
                        "imp": classify_trend(chg_imp),
                        "conv": classify_trend(chg_conv),
                        "cost": classify_trend(chg_cost),
                    }));
                }
            }

            let camp = by_campaign.entry(cid.clone()).or_insert_with(|| {
                json!({
                    "campaign_id": cid,
                    "name": agg.name,
                    "type": agg.ctype,
                    "periods": {},
                })
            });
            camp["periods"][pc.label.as_str()] = json!({
                "imp": agg.imp,
                "clk": agg.clk,
                "cost": quantize2_f64(cost),
                "conv": quantize2_f64(agg.conv),
                "val": quantize2_f64(agg.val),
                "chg": chg.unwrap_or(Value::Null),
                "trend": trend.unwrap_or(Value::Null),
            });
            // Awareness KPIs: ONLY VIDEO/DEMAND_GEN (additive field).
            if let Some(aw) = awareness_metrics(&agg.ctype, agg.imp, agg.views, cost) {
                camp["periods"][pc.label.as_str()]["awareness"] = aw;
            }
        }
    }

    // Divergences between the shortest period (first) and the longest (last).
    let mut alerts: Vec<Value> = Vec::new();
    if periods.len() >= 2 {
        let short = periods.first().expect("periods is not empty").as_str();
        let long = periods.last().expect("periods is not empty").as_str();
        for (cid, camp) in &by_campaign {
            let short_trend = camp["periods"][short]["trend"]["conv"].as_str();
            let long_trend = camp["periods"][long]["trend"]["conv"].as_str();
            if let (Some(st), Some(lt)) = (short_trend, long_trend) {
                if st != lt {
                    let alert_type = if st == "down" && lt == "up" {
                        "retracement"
                    } else if st == "up" && lt == "down" {
                        "recovery"
                    } else {
                        "divergence"
                    };
                    alerts.push(json!({
                        "campaign": camp["name"],
                        "campaign_id": cid,
                        "type": alert_type,
                        "short_trend": st,
                        "long_trend": lt,
                    }));
                }
            }
        }
    }

    let partial = !query_errors.is_empty();
    let campaigns: Vec<Value> = by_campaign.into_iter().map(|(_, v)| v).collect();
    Ok(json!({
        "customer_id": customer_id,
        "periods": periods,
        "campaigns": campaigns,
        "divergence_alerts": alerts,
        "query_errors": Value::Object(query_errors),
        "partial_results": partial,
    }))
}

pub fn tools<C: AdsContext>() -> Vec<Tool<C>> {
    vec![Tool {
        name: "gads_batch_performance_snapshot",
        description: "Multi-timeframe performance snapshot with automatic trend classification. Compares each period with the equivalent previous one and classifies trends as up/down/flat (±10% threshold). Detects divergences between periods. periods: \"7d\" | \"14d\" | \"30d\" | \"90d\" (default [\"7d\", \"30d\"]). campaign_status: ENABLED | ENABLED_AND_PAUSED. Returns JSON with per-campaign metrics for each period, trend classification (up/down/flat) and divergence alerts (e.g. 7d down + 30d up).",
        input_schema: || {
            json!({
                "type": "object",
                "properties": {
                    "customer_id": { "type": "string", "description": "Account ID without dashes" },
                    "campaign_status": { "type": ["string", "null"] },
                    "periods": { "type": ["array", "null"], "items": { "type": "string" },
                                 "description": "Periods to analyze, e.g. [\"7d\", \"30d\"]" }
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

    fn stub(responses: Vec<Result<Value, Error>>) -> Arc<SeqStub> {
        Arc::new(SeqStub(responses, AtomicUsize::new(0), Mutex::new(vec![])))
    }

    fn ctx_with(stub: Arc<SeqStub>) -> Context {
        let mut c = Context::new(stub);
        c.today = Arc::new(|| chrono::NaiveDate::from_ymd_opt(2026, 8, 18).unwrap());
        c
    }

    fn row(id: &str, imp: &str, clk: &str, cost_micros: &str, conv: f64, val: f64) -> Value {
        json!({
            "campaign": { "id": id, "name": format!("C{id}"), "status": "ENABLED",
                          "advertisingChannelType": "SEARCH" },
            "metrics": { "impressions": imp, "clicks": clk, "costMicros": cost_micros,
                          "conversions": conv, "conversionsValue": val }
        })
    }

    fn ok_chunks(rows: Vec<Value>) -> Result<Value, Error> {
        Ok(json!([{ "results": rows }]))
    }

    #[test]
    fn default_periods_shape_and_gaql() {
        // 7d: conv 2 → 4 (down -50%); 30d: conv 8 ← 4 (up +100%) → retracement
        let s = stub(vec![
            ok_chunks(vec![row("1", "110", "10", "5000000", 2.0, 100.0)]),
            ok_chunks(vec![row("1", "100", "10", "4000000", 4.0, 200.0)]),
            ok_chunks(vec![row("1", "500", "50", "20000000", 8.0, 400.0)]),
            ok_chunks(vec![row("1", "400", "40", "16000000", 4.0, 200.0)]),
        ]);
        let c = ctx_with(s.clone());
        let out = handler(&c, &json!({"customer_id": "123-456-7890"})).unwrap();

        // GAQL: 4 queries in current/previous order for each period, exact dates
        let gaqls = s.2.lock().unwrap().clone();
        assert_eq!(gaqls.len(), 4);
        assert!(gaqls[0].contains("BETWEEN '2026-08-11' AND '2026-08-17'"));
        assert!(gaqls[1].contains("BETWEEN '2026-08-04' AND '2026-08-10'"));
        assert!(gaqls[2].contains("BETWEEN '2026-07-19' AND '2026-08-17'"));
        assert!(gaqls[3].contains("BETWEEN '2026-06-19' AND '2026-07-18'"));
        assert!(gaqls[0].contains("campaign.status != 'REMOVED'"));
        // template not stripped: leading newline + indentation
        assert!(gaqls[0].starts_with("\n    SELECT"));

        assert_eq!(out["customer_id"], "1234567890");
        assert_eq!(out["periods"], json!(["7d", "30d"]));
        let keys: Vec<&String> = out.as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            [
                "customer_id",
                "periods",
                "campaigns",
                "divergence_alerts",
                "query_errors",
                "partial_results"
            ]
        );
        assert_eq!(out["partial_results"], false);
        assert_eq!(out["query_errors"], json!({}));

        let camp = &out["campaigns"][0];
        let ckeys: Vec<&String> = camp.as_object().unwrap().keys().collect();
        assert_eq!(ckeys, ["campaign_id", "name", "type", "periods"]);
        assert_eq!(camp["campaign_id"], "1");
        assert_eq!(camp["name"], "C1");
        assert_eq!(camp["type"], "SEARCH");

        let p7 = &camp["periods"]["7d"];
        let pkeys: Vec<&String> = p7.as_object().unwrap().keys().collect();
        assert_eq!(pkeys, ["imp", "clk", "cost", "conv", "val", "chg", "trend"]);
        assert_eq!(p7["imp"], 110);
        assert_eq!(p7["cost"], 5.0);
        assert_eq!(p7["conv"], 2.0);
        assert_eq!(p7["chg"]["imp"], 10.0);
        assert_eq!(p7["chg"]["cost"], 25.0);
        assert_eq!(p7["chg"]["conv"], -50.0);
        assert_eq!(p7["trend"]["conv"], "down");
        assert_eq!(p7["trend"]["imp"], "flat"); // +10% does NOT exceed the threshold (>10)
        let p30 = &camp["periods"]["30d"];
        assert_eq!(p30["chg"]["conv"], 100.0);
        assert_eq!(p30["trend"]["conv"], "up");

        let alert = &out["divergence_alerts"][0];
        let akeys: Vec<&String> = alert.as_object().unwrap().keys().collect();
        assert_eq!(
            akeys,
            [
                "campaign",
                "campaign_id",
                "type",
                "short_trend",
                "long_trend"
            ]
        );
        assert_eq!(alert["campaign"], "C1");
        assert_eq!(alert["type"], "retracement");
        assert_eq!(alert["short_trend"], "down");
        assert_eq!(alert["long_trend"], "up");
    }

    #[test]
    fn campaign_missing_in_the_previous_chg_null() {
        let s = stub(vec![
            ok_chunks(vec![
                row("1", "100", "10", "5000000", 2.0, 100.0),
                row("2", "50", "5", "1000000", 1.0, 10.0),
            ]),
            // previous: only campaign 1 (campaign 2 is new)
            ok_chunks(vec![row("1", "100", "10", "5000000", 2.0, 100.0)]),
            ok_chunks(vec![row("1", "100", "10", "5000000", 2.0, 100.0)]),
            ok_chunks(vec![row("1", "100", "10", "5000000", 2.0, 100.0)]),
        ]);
        let c = ctx_with(s);
        let out = handler(&c, &json!({"customer_id": "1"})).unwrap();
        let c2 = &out["campaigns"][1];
        assert_eq!(c2["campaign_id"], "2");
        assert_eq!(c2["periods"]["7d"]["chg"], Value::Null);
        assert_eq!(c2["periods"]["7d"]["trend"], Value::Null);
        // campaign 2 has no 30d → periods only contains 7d, no alert for it
        assert!(c2["periods"].get("30d").is_none());
        // campaign 1 has identical trends (flat/flat) → no alert
        assert_eq!(out["divergence_alerts"], json!([]));
    }

    #[test]
    fn fail_soft_on_query_previous() {
        let s = stub(vec![
            ok_chunks(vec![row("1", "100", "10", "5000000", 2.0, 100.0)]),
            Err("connection refused".into()),
            ok_chunks(vec![row("1", "400", "40", "16000000", 8.0, 400.0)]),
            ok_chunks(vec![row("1", "400", "40", "16000000", 4.0, 200.0)]),
        ]);
        let c = ctx_with(s);
        let out = handler(&c, &json!({"customer_id": "1"})).unwrap();
        assert_eq!(out["partial_results"], true);
        let qe = &out["query_errors"]["7d_previous"];
        assert_eq!(qe["error"], true);
        assert_eq!(qe["source"], "internal");
        assert_eq!(qe["errors"][0]["type"], "TransportError");
        assert_eq!(qe["errors"][0]["message"], "connection refused");
        // the 7d period stays (no chg: empty previous), the 30d one is complete
        let camp = &out["campaigns"][0];
        assert_eq!(camp["periods"]["7d"]["imp"], 100);
        assert_eq!(camp["periods"]["7d"]["chg"], Value::Null);
        assert_eq!(camp["periods"]["30d"]["chg"]["conv"], 100.0);
    }

    #[test]
    fn period_single_no_alert() {
        let s = stub(vec![
            ok_chunks(vec![row("1", "100", "10", "5000000", 2.0, 100.0)]),
            ok_chunks(vec![row("1", "80", "8", "4000000", 4.0, 200.0)]),
        ]);
        let c = ctx_with(s.clone());
        let out = handler(&c, &json!({"customer_id": "1", "periods": ["14d"]})).unwrap();
        assert_eq!(out["periods"], json!(["14d"]));
        assert_eq!(out["divergence_alerts"], json!([]));
        let gaqls = s.2.lock().unwrap().clone();
        assert_eq!(gaqls.len(), 2);
        assert!(gaqls[0].contains("BETWEEN '2026-08-04' AND '2026-08-17'"));
        assert!(gaqls[1].contains("BETWEEN '2026-07-21' AND '2026-08-03'"));
    }

    #[test]
    fn types_alert_recovery_and_divergence() {
        // 7d up (+100%), 30d down (-50%) → recovery
        let s = stub(vec![
            ok_chunks(vec![row("1", "100", "10", "5000000", 4.0, 100.0)]),
            ok_chunks(vec![row("1", "100", "10", "5000000", 2.0, 100.0)]),
            ok_chunks(vec![row("1", "100", "10", "5000000", 2.0, 100.0)]),
            ok_chunks(vec![row("1", "100", "10", "5000000", 4.0, 100.0)]),
        ]);
        let out = handler(&ctx_with(s), &json!({"customer_id": "1"})).unwrap();
        assert_eq!(out["divergence_alerts"][0]["type"], "recovery");

        // 7d flat (+5%), 30d up (+100%) → generic divergence
        let s = stub(vec![
            ok_chunks(vec![row("1", "100", "10", "5000000", 4.2, 100.0)]),
            ok_chunks(vec![row("1", "100", "10", "5000000", 4.0, 100.0)]),
            ok_chunks(vec![row("1", "100", "10", "5000000", 8.0, 100.0)]),
            ok_chunks(vec![row("1", "100", "10", "5000000", 4.0, 100.0)]),
        ]);
        let out = handler(&ctx_with(s), &json!({"customer_id": "1"})).unwrap();
        assert_eq!(out["divergence_alerts"][0]["type"], "divergence");
        assert_eq!(out["divergence_alerts"][0]["short_trend"], "flat");
    }

    #[test]
    fn aggregation_multi_row_and_quantization() {
        let s = stub(vec![
            ok_chunks(vec![
                row("1", "100", "10", "1234567", 1.25, 10.005),
                row("1", "50", "5", "1000000", 1.25, 10.005),
            ]),
            ok_chunks(vec![]),
            ok_chunks(vec![]),
            ok_chunks(vec![]),
        ]);
        let out = handler(&ctx_with(s), &json!({"customer_id": "1"})).unwrap();
        let p7 = &out["campaigns"][0]["periods"]["7d"];
        assert_eq!(p7["imp"], 150);
        assert_eq!(p7["clk"], 15);
        assert_eq!(p7["cost"], 2.23); // 2.234567 → 2.23
        assert_eq!(p7["conv"], 2.5);
        assert_eq!(p7["val"], 20.01);
        // empty previous (falsy) → no chg even though the period exists
        assert_eq!(p7["chg"], Value::Null);
    }

    #[test]
    fn awareness_only_by_video_and_demand_gen() {
        let mut video = row("7", "1000", "20", "5000000", 0.0, 0.0);
        video["campaign"]["advertisingChannelType"] = json!("VIDEO");
        video["metrics"]["videoTrueviewViews"] = json!("250");
        let mut dg = row("8", "400", "40", "2000000", 1.0, 10.0);
        dg["campaign"]["advertisingChannelType"] = json!("DEMAND_GEN");
        dg["metrics"]["videoTrueviewViews"] = json!("0");
        let search = row("1", "100", "10", "5000000", 2.0, 100.0);
        let s = stub(vec![ok_chunks(vec![video, dg, search]), ok_chunks(vec![])]);
        let c = ctx_with(s.clone());
        let out = handler(&c, &json!({"customer_id": "1", "periods": ["7d"]})).unwrap();
        assert!(s.2.lock().unwrap()[0].contains("metrics.video_trueview_views"));
        let p7 = &out["campaigns"][0]["periods"]["7d"];
        let keys: Vec<&String> = p7.as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            [
                "imp",
                "clk",
                "cost",
                "conv",
                "val",
                "chg",
                "trend",
                "awareness"
            ]
        );
        assert_eq!(
            p7["awareness"],
            json!({"video_views": 250, "view_rate_pct": 25.0, "cpv": 0.02,
                   "cpm": 5.0, "impressions": 1000})
        );
        // DEMAND_GEN without views: null cpv, cpm/view rate computed
        let dgp = &out["campaigns"][1]["periods"]["7d"]["awareness"];
        assert_eq!(dgp["video_views"], 0);
        assert_eq!(dgp["view_rate_pct"], 0.0);
        assert_eq!(dgp["cpv"], Value::Null);
        assert_eq!(dgp["cpm"], 5.0);
        // SEARCH: no new field (existing outputs unchanged)
        assert!(out["campaigns"][2]["periods"]["7d"]
            .get("awareness")
            .is_none());
    }

    #[test]
    fn period_invalid_message_int_python() {
        let s = stub(vec![]);
        let err = handler(
            &ctx_with(s),
            &json!({"customer_id": "1", "periods": ["1w"]}),
        )
        .unwrap_err();
        assert_eq!(err, "invalid literal for int() with base 10: '1w'");
    }

    #[test]
    fn campaign_status_enabled_in_the_gaql() {
        let s = stub(vec![
            ok_chunks(vec![]),
            ok_chunks(vec![]),
            ok_chunks(vec![]),
            ok_chunks(vec![]),
        ]);
        let c = ctx_with(s.clone());
        handler(
            &c,
            &json!({"customer_id": "1", "campaign_status": "enabled"}),
        )
        .unwrap();
        let gaqls = s.2.lock().unwrap().clone();
        assert!(gaqls[0].contains("campaign.status = 'ENABLED'"));
    }

    #[test]
    fn campaign_status_invalid_message_python() {
        let s = stub(vec![]);
        let err = handler(
            &ctx_with(s),
            &json!({"customer_id": "1", "campaign_status": "PAUSED"}),
        )
        .unwrap_err();
        assert_eq!(
            err,
            "invalid campaign_status: 'PAUSED'. Allowed values: ENABLED, ENABLED_AND_PAUSED"
        );
    }
}
