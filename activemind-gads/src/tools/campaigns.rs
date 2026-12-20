//! `gads_get_campaign_performance`: campaign performance (`compact` defaults to
//! false; the host may cap the rows, sorted by `cost`).
//!
//! Quirks kept for output compatibility:
//! - non-compact with IS: emits BOTH `"is": null` AND `"impression_share"`;
//! - non-compact without compare: `"changes": null`;
//! - non-ENABLED campaigns with zero cost are left out of the output;
//! - conversions accumulated as Decimal from the shortest repr of the double.

use crate::dates::{self, DateDefaults, DateWindow};
use crate::gaql;
use crate::metrics::{
    awareness_metrics, compute_derived_metrics, dec_from_json_number, micros_to_decimal,
    quantize2_f64, round4_f64, safe_pct_change,
};
use crate::transport::results_from_chunks;
use activemind_utils::Error;
use rust_decimal::Decimal;
use serde_json::{json, Map, Value};

use activemind_utils::tool::{CapSpec, RowSink, Tool};

use crate::AdsContext;

const SELECT_FIELDS: &str = "campaign.id, campaign.name, campaign.status, \
    campaign.advertising_channel_type, metrics.impressions, metrics.clicks, \
    metrics.cost_micros, metrics.conversions, metrics.conversions_value, \
    metrics.search_impression_share, metrics.search_rank_lost_impression_share, \
    metrics.search_budget_lost_impression_share, metrics.search_top_impression_share, \
    metrics.search_absolute_top_impression_share, metrics.video_trueview_views";

/// (camelCase REST field, snake output key, compact key)
const IS_FIELDS: [(&str, &str, &str); 5] = [
    ("searchImpressionShare", "search_impression_share", "s"),
    (
        "searchRankLostImpressionShare",
        "search_rank_lost_impression_share",
        "rl",
    ),
    (
        "searchBudgetLostImpressionShare",
        "search_budget_lost_impression_share",
        "bl",
    ),
    (
        "searchTopImpressionShare",
        "search_top_impression_share",
        "t",
    ),
    (
        "searchAbsoluteTopImpressionShare",
        "search_absolute_top_impression_share",
        "at",
    ),
];

struct Agg {
    campaign_id: String,
    campaign_name: String,
    status: String,
    channel_type: String,
    impressions: i64,
    clicks: i64,
    cost_micros: i64,
    conversions: Decimal,
    conversions_value: Decimal,
    video_views: i64,
    is_count: u32,
    is_sums: [f64; 5],
}

fn i64_field(row: &Value, path: [&str; 2]) -> i64 {
    let v = &row[path[0]][path[1]];
    match v {
        Value::String(s) => s.parse().unwrap_or(0),
        Value::Number(n) => n.as_i64().unwrap_or(0),
        _ => 0,
    }
}

/// Groups the rows into per-campaign totals (first-occurrence order).
fn aggregate(rows: &[Value]) -> Vec<Agg> {
    let mut order: Vec<String> = Vec::new();
    let mut by_id: std::collections::HashMap<String, Agg> = std::collections::HashMap::new();
    for row in rows {
        let cid = match &row["campaign"]["id"] {
            Value::String(s) => s.clone(),
            Value::Number(n) => n.to_string(),
            _ => continue,
        };
        let agg = by_id.entry(cid.clone()).or_insert_with(|| {
            order.push(cid.clone());
            Agg {
                campaign_id: cid.clone(),
                campaign_name: row["campaign"]["name"].as_str().unwrap_or("").to_string(),
                status: row["campaign"]["status"].as_str().unwrap_or("").to_string(),
                channel_type: row["campaign"]["advertisingChannelType"]
                    .as_str()
                    .unwrap_or("")
                    .to_string(),
                impressions: 0,
                clicks: 0,
                cost_micros: 0,
                conversions: Decimal::ZERO,
                conversions_value: Decimal::ZERO,
                video_views: 0,
                is_count: 0,
                is_sums: [0.0; 5],
            }
        });
        agg.impressions += i64_field(row, ["metrics", "impressions"]);
        agg.clicks += i64_field(row, ["metrics", "clicks"]);
        agg.cost_micros += i64_field(row, ["metrics", "costMicros"]);
        agg.conversions += dec_from_json_number(&row["metrics"]["conversions"]);
        agg.conversions_value += dec_from_json_number(&row["metrics"]["conversionsValue"]);
        agg.video_views += i64_field(row, ["metrics", "videoTrueviewViews"]);

        // IS: a row counts only if search_impression_share is present and != 0;
        // then ALL 5 fields are summed (0.0 when missing).
        let is_share = row["metrics"]["searchImpressionShare"]
            .as_f64()
            .unwrap_or(0.0);
        if is_share != 0.0 {
            agg.is_count += 1;
            for (i, (rest_key, _, _)) in IS_FIELDS.iter().enumerate() {
                agg.is_sums[i] += row["metrics"][*rest_key].as_f64().unwrap_or(0.0);
            }
        }
    }
    order
        .into_iter()
        .map(|cid| by_id.remove(&cid).expect("id present"))
        .collect()
}

/// Finalises a campaign (fixed key order).
fn finalize(agg: &Agg, prev: Option<&Agg>, compact: bool) -> Value {
    let cost = micros_to_decimal(agg.cost_micros);
    let mut result = Map::new();

    if compact {
        result.insert("id".into(), json!(agg.campaign_id));
        result.insert("name".into(), json!(agg.campaign_name));
        result.insert("type".into(), json!(agg.channel_type));
        result.insert("imp".into(), json!(agg.impressions));
        result.insert("clk".into(), json!(agg.clicks));
        result.insert("cost".into(), json!(quantize2_f64(cost)));
        result.insert("conv".into(), json!(quantize2_f64(agg.conversions)));
        result.insert("val".into(), json!(quantize2_f64(agg.conversions_value)));
    } else {
        result.insert("campaign_id".into(), json!(agg.campaign_id));
        result.insert("campaign_name".into(), json!(agg.campaign_name));
        result.insert("status".into(), json!(agg.status));
        result.insert("channel_type".into(), json!(agg.channel_type));
        result.insert("impressions".into(), json!(agg.impressions));
        result.insert("clicks".into(), json!(agg.clicks));
        result.insert("cost".into(), json!(quantize2_f64(cost)));
        result.insert("conversions".into(), json!(quantize2_f64(agg.conversions)));
        result.insert(
            "conversions_value".into(),
            json!(quantize2_f64(agg.conversions_value)),
        );
        for (key, val) in compute_derived_metrics(
            agg.impressions,
            agg.clicks,
            cost,
            agg.conversions,
            agg.conversions_value,
        ) {
            result.insert(key.into(), json!(val));
        }
    }

    // Awareness KPIs: VIDEO/DEMAND_GEN ONLY (additive field).
    if let Some(aw) = awareness_metrics(&agg.channel_type, agg.impressions, agg.video_views, cost) {
        result.insert("awareness".into(), aw);
    }

    if agg.is_count > 0 {
        let mut is_data = Map::new();
        for (i, (_, full_key, short_key)) in IS_FIELDS.iter().enumerate() {
            let avg = round4_f64(agg.is_sums[i] / f64::from(agg.is_count));
            let key = if compact { *short_key } else { *full_key };
            is_data.insert(key.to_string(), json!(avg));
        }
        if !is_data.is_empty() {
            if compact {
                result.insert("is".into(), Value::Object(is_data));
            } else {
                // quirk: "is": null AND "impression_share" together
                result.insert("is".into(), Value::Null);
                result.insert("impression_share".into(), Value::Object(is_data));
            }
        }
    }

    if let Some(p) = prev {
        let prev_cost = micros_to_decimal(p.cost_micros);
        let chg = |cur: Decimal, before: Decimal| match safe_pct_change(cur, before) {
            Some(v) => json!(v),
            None => Value::Null,
        };
        if compact {
            result.insert(
                "chg".into(),
                json!({
                    "imp": chg(Decimal::from(agg.impressions), Decimal::from(p.impressions)),
                    "clk": chg(Decimal::from(agg.clicks), Decimal::from(p.clicks)),
                    "cost": chg(cost, prev_cost),
                    "conv": chg(agg.conversions, p.conversions),
                    "val": chg(agg.conversions_value, p.conversions_value),
                }),
            );
        } else {
            result.insert(
                "changes".into(),
                json!({
                    "impressions_pct": chg(Decimal::from(agg.impressions), Decimal::from(p.impressions)),
                    "clicks_pct": chg(Decimal::from(agg.clicks), Decimal::from(p.clicks)),
                    "cost_pct": chg(cost, prev_cost),
                    "conversions_pct": chg(agg.conversions, p.conversions),
                    "conversions_value_pct": chg(agg.conversions_value, p.conversions_value),
                }),
            );
        }
    } else if !compact {
        result.insert("changes".into(), Value::Null);
    }

    Value::Object(result)
}

fn handler<C: AdsContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    let compare = dates::validate_compare_range(args["compare_range"].as_str())?;
    let status = gaql::validate_campaign_status_filter(args["campaign_status"].as_str())?;
    let customer_id = gaql::clean_customer_id(args["customer_id"].as_str().unwrap_or(""));
    if customer_id.is_empty() {
        return Err(Error::invalid("missing customer_id"));
    }
    let compact = args["compact"].as_bool().unwrap_or(false); // default: false
    let window = DateWindow::from_args(args, &DateDefaults::Preset("LAST_30_DAYS"), ctx.today())?;

    let status_clause = ctx.campaign_status_clause(status.as_deref());
    let date_clause = window.gaql_clause();

    let gaql_main = format!(
        "SELECT {SELECT_FIELDS} FROM campaign \
         WHERE segments.date {date_clause} AND {status_clause}"
    );
    let current = aggregate(&results_from_chunks(
        &ctx.ads().search_stream(&customer_id, &gaql_main)?,
    )?);

    let previous: Option<Vec<Agg>> = match &compare {
        None => None,
        Some(cr) => {
            let prev_clause = window.previous(cr)?.gaql_clause();
            let gaql_prev = format!(
                "SELECT {SELECT_FIELDS} FROM campaign \
                 WHERE segments.date {prev_clause} AND {status_clause}"
            );
            Some(aggregate(&results_from_chunks(
                &ctx.ads().search_stream(&customer_id, &gaql_prev)?,
            )?))
        }
    };

    let mut campaigns: Vec<Value> = Vec::new();
    for agg in &current {
        if agg.status != "ENABLED" && agg.cost_micros == 0 {
            continue; // include PAUSED only if they spent
        }
        let prev_agg = previous
            .as_ref()
            .and_then(|p| p.iter().find(|a| a.campaign_id == agg.campaign_id));
        campaigns.push(finalize(agg, prev_agg, compact));
    }

    Ok(json!({
        "date_range": window.label,
        "compare_range": compare,
        "campaigns": campaigns,
    }))
}

pub fn tools<C: AdsContext>() -> Vec<Tool<C>> {
    vec![Tool {
        name: "gads_get_campaign_performance",
        description: "Per-campaign performance of a Google Ads account. date_range: Google Ads preset LAST_7_DAYS | LAST_14_DAYS | LAST_30_DAYS | THIS_MONTH | LAST_MONTH | LAST_90_DAYS | TODAY | YESTERDAY | LAST_BUSINESS_WEEK | THIS_WEEK_SUN_TODAY | THIS_WEEK_MON_TODAY | LAST_WEEK_SUN_SAT | LAST_WEEK_MON_SUN (default LAST_30_DAYS), ignored if start_date/end_date are given (ISO, max 365 days, no future dates). compare_range optional: PREVIOUS_PERIOD | PREVIOUS_MONTH | PREVIOUS_YEAR. campaign_status: ENABLED | ENABLED_AND_PAUSED (default). compact=true: abbreviated names, ~35% fewer tokens. Returns JSON with per-campaign metrics and % changes if compare_range is set.",
        input_schema: || {
            json!({
                "type": "object",
                "properties": {
                    "customer_id": { "type": "string", "description": "Account ID without dashes, e.g. 1234567890" },
                    "date_range": { "type": "string", "default": "LAST_30_DAYS" },
                    "compare_range": { "type": ["string", "null"] },
                    "campaign_status": { "type": ["string", "null"] },
                    "compact": { "type": "boolean", "default": false },
                    "start_date": { "type": ["string", "null"], "description": "YYYY-MM-DD" },
                    "end_date": { "type": ["string", "null"], "description": "YYYY-MM-DD" }
                },
                "required": ["customer_id"]
            })
        },
        handler,
        cap: Some(CapSpec {
            row_key: "campaigns",
            sort_field: Some("cost"),
        }),
        row_sink: Some(RowSink::export_only("campaigns", "campaign-perf", "campaigns")),
    }]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::AdsTransport;
    use crate::Context;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    /// Sequential stub: one response per call, records the GAQL queries.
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

    fn ctx(responses: Vec<Value>) -> Context {
        let mut c = Context::new(Arc::new(SeqStub(
            responses,
            AtomicUsize::new(0),
            std::sync::Mutex::new(vec![]),
        )));
        c.today = Arc::new(|| chrono::NaiveDate::from_ymd_opt(2026, 8, 18).unwrap());
        c
    }

    fn row(id: &str, status: &str, cost_micros: &str, is_share: Option<f64>) -> Value {
        let mut metrics = json!({
            "impressions": "100", "clicks": "10", "costMicros": cost_micros,
            "conversions": 2.5, "conversionsValue": 125.0,
        });
        if let Some(s) = is_share {
            metrics["searchImpressionShare"] = json!(s);
            metrics["searchTopImpressionShare"] = json!(s / 2.0);
        }
        json!({ "campaign": { "id": id, "name": format!("C{id}"), "status": status,
                              "advertisingChannelType": "SEARCH" },
                "metrics": metrics })
    }

    fn chunks(rows: Vec<Value>) -> Value {
        json!([{ "results": rows }])
    }

    #[test]
    fn shape_not_compact_with_warts() {
        let c = ctx(vec![chunks(vec![row(
            "1",
            "ENABLED",
            "5000000",
            Some(0.8),
        )])]);
        let out = handler(&c, &json!({"customer_id": "1"})).unwrap();
        assert_eq!(out["date_range"], "LAST_30_DAYS");
        assert_eq!(out["compare_range"], Value::Null);
        let camp = &out["campaigns"][0];
        assert_eq!(camp["cost"], 5.0);
        assert_eq!(camp["conversions"], 2.5);
        assert_eq!(camp["ctr_percent"], 10.0);
        assert_eq!(camp["cpa"], 2.0);
        assert_eq!(camp["roas"], 25.0);
        // quirks: "is": null + impression_share; changes: null without compare
        assert_eq!(camp["is"], Value::Null);
        assert_eq!(camp["impression_share"]["search_impression_share"], 0.8);
        assert_eq!(
            camp["impression_share"]["search_rank_lost_impression_share"],
            0.0
        );
        assert_eq!(camp["changes"], Value::Null);
        // key order of the output
        let keys: Vec<&String> = camp.as_object().unwrap().keys().collect();
        assert_eq!(keys[0], "campaign_id");
        assert_eq!(keys[9], "ctr_percent");
        assert_eq!(*keys.last().unwrap(), "changes");
    }

    #[test]
    fn compact_shape_and_is() {
        let c = ctx(vec![chunks(vec![row(
            "1",
            "ENABLED",
            "5000000",
            Some(0.8),
        )])]);
        let out = handler(&c, &json!({"customer_id": "1", "compact": true})).unwrap();
        let camp = &out["campaigns"][0];
        assert_eq!(camp["imp"], 100);
        assert_eq!(camp["is"]["s"], 0.8);
        assert_eq!(camp["is"]["t"], 0.4);
        assert!(camp.get("ctr_percent").is_none());
        assert!(camp.get("changes").is_none());
    }

    #[test]
    fn paused_at_zero_cost_excluded() {
        let c = ctx(vec![chunks(vec![
            row("1", "PAUSED", "0", None),
            row("2", "PAUSED", "1000000", None),
            row("3", "ENABLED", "0", None),
        ])]);
        let out = handler(&c, &json!({"customer_id": "1"})).unwrap();
        let ids: Vec<&str> = out["campaigns"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["campaign_id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["2", "3"]);
    }

    #[test]
    fn compare_period_changes() {
        let main = chunks(vec![row("1", "ENABLED", "6000000", None)]);
        let mut prev_row = row("1", "ENABLED", "5000000", None);
        prev_row["metrics"]["impressions"] = json!("80");
        prev_row["metrics"]["conversions"] = json!(0.0);
        let c = ctx(vec![main, chunks(vec![prev_row])]);
        let out = handler(
            &c,
            &json!({"customer_id": "1", "compare_range": "PREVIOUS_PERIOD"}),
        )
        .unwrap();
        assert_eq!(out["compare_range"], "PREVIOUS_PERIOD");
        let chg = &out["campaigns"][0]["changes"];
        assert_eq!(chg["impressions_pct"], 25.0);
        assert_eq!(chg["cost_pct"], 20.0);
        assert_eq!(chg["conversions_pct"], Value::Null); // previous zero → null
    }

    #[test]
    fn aggregation_multi_row_same_campaign() {
        let c = ctx(vec![chunks(vec![
            row("1", "ENABLED", "1000000", None),
            row("1", "ENABLED", "2000000", None),
        ])]);
        let out = handler(&c, &json!({"customer_id": "1"})).unwrap();
        let camp = &out["campaigns"][0];
        assert_eq!(camp["impressions"], 200);
        assert_eq!(camp["cost"], 3.0);
        assert_eq!(camp["conversions"], 5.0);
    }

    #[test]
    fn awareness_only_by_video_and_demand_gen() {
        let mut video = row("9", "ENABLED", "3000000", None);
        video["campaign"]["advertisingChannelType"] = json!("VIDEO");
        video["metrics"]["impressions"] = json!("2000");
        video["metrics"]["videoTrueviewViews"] = json!("600");
        let search = row("1", "ENABLED", "5000000", Some(0.8));
        let c = ctx(vec![chunks(vec![video.clone(), search.clone()])]);
        let out = handler(&c, &json!({"customer_id": "1"})).unwrap();
        let v = &out["campaigns"][0];
        let keys: Vec<&String> = v.as_object().unwrap().keys().collect();
        // after the derived fields (roas), before `changes`
        assert_eq!(keys[13], "awareness");
        assert_eq!(*keys.last().unwrap(), "changes");
        assert_eq!(
            v["awareness"],
            json!({"video_views": 600, "view_rate_pct": 30.0, "cpv": 0.0,
                   "cpm": 1.5, "impressions": 2000})
        );
        assert!(out["campaigns"][1].get("awareness").is_none());

        let c = ctx(vec![chunks(vec![video, search])]);
        let out = handler(&c, &json!({"customer_id": "1", "compact": true})).unwrap();
        let v = &out["campaigns"][0];
        let keys: Vec<&String> = v.as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            [
                "id",
                "name",
                "type",
                "imp",
                "clk",
                "cost",
                "conv",
                "val",
                "awareness"
            ]
        );
        assert!(out["campaigns"][1].get("awareness").is_none());
    }

    #[test]
    fn status_filter_and_custom_range_in_the_gaql() {
        let c = ctx(vec![chunks(vec![])]);
        let out = handler(
            &c,
            &json!({"customer_id": "1", "campaign_status": "enabled",
                     "start_date": "2026-08-01", "end_date": "2026-08-10"}),
        )
        .unwrap();
        assert_eq!(out["date_range"], "2026-08-01_to_2026-08-10");
        assert_eq!(out["campaigns"], json!([]));
    }
}
