//! `gads_get_ad_performance_weekly`: per-ad performance segmented by week,
//! with a fatigue signal. The weekly PMax variant lives in
//! `gads_get_pmax_asset_group_performance`.
//!
//! Behaviour notes:
//! - default dates from `ctx.today()`: end = yesterday, start = today - 30 days
//!   (the LAST_30_DAYS preset of `DateWindow`; free dates and the 13 presets are
//!   accepted, with the common limits: both dates, at most 365 days, no future);
//! - `segments.week` = ISO Monday; a week is partial with < 5 days in the range;
//! - fatigue on CTR quantised to 2 decimals (drop computed on the rounded floats);
//! - conversions with weeks>=4: average of W(n-1)+W(n) vs W1+W2 (attribution lag);
//! - fatigue messages formatted with 1 or 0 decimals (half-even);
//! - stable sort of ads by fatigue (EXPIRED first), unknown=99;
//! - `by_fatigue`/`by_recommendation` carry ALL the keys (even at 0)
//!   in a fixed order.

use activemind_utils::Error;
use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::dates::{DateDefaults, DateWindow};
use crate::gaql;
use crate::metrics::{dec_from_json_number, i64_of, micros_to_decimal, quantize2_f64, safe_divide};
use crate::transport::results_from_chunks;
use chrono::{Days, NaiveDate};
use rust_decimal::Decimal;
use serde_json::{json, Value};

use activemind_utils::tool::{RowSink, Tool};

use crate::AdsContext;

/// Fatigue signal order (EXPIRED first, by priority). The key order is
/// also the emission order of `by_fatigue` in the summary.
const FATIGUE_ORDER: [&str; 7] = [
    "EXPIRED",
    "SEVERE",
    "MODERATE",
    "EARLY",
    "NONE",
    "INSUFFICIENT_DATA",
    "LOW_VOLUME",
];

const RECOMMENDATION_KEYS: [&str; 5] = ["KEEP", "MONITOR", "REFRESH", "PAUSE", "REPLACE"];

fn fatigue_rank(signal: &str) -> usize {
    FATIGUE_ORDER
        .iter()
        .position(|s| *s == signal)
        .unwrap_or(99)
}

use activemind_utils::pyish::py_round;

/// Parses the ISO date of the `segments.week` returned by the API
/// (the error message is kept for output compatibility).
fn parse_iso(value: &str) -> Result<NaiveDate, Error> {
    NaiveDate::parse_from_str(value, "%Y-%m-%d")
        .map_err(|_| Error::upstream(format!("Invalid isoformat string: '{value}'")))
}

#[derive(Default)]
struct WeekAgg {
    impressions: i64,
    clicks: i64,
    cost_micros: i64,
    conversions: Decimal,
    conversions_value: Decimal,
}

struct AdAgg {
    meta: Value,
    // BTreeMap = keys already in chronological order (ISO dates sort
    // lexicographically).
    weeks: BTreeMap<String, WeekAgg>,
}

/// Builds the entry of one week (including the partial-week flag).
fn build_week_entry(
    agg: &WeekAgg,
    week_start: &str,
    start: NaiveDate,
    end: NaiveDate,
) -> Result<Value, Error> {
    let cost = micros_to_decimal(agg.cost_micros);
    let ctr_pct = quantize2_f64(
        safe_divide(Decimal::from(agg.clicks), Decimal::from(agg.impressions)) * Decimal::from(100),
    );
    let avg_cpc = quantize2_f64(safe_divide(cost, Decimal::from(agg.clicks)));
    let cost_rounded = quantize2_f64(cost);
    let conv_f = quantize2_f64(agg.conversions);
    let conv_value = quantize2_f64(agg.conversions_value);
    let cpa = quantize2_f64(safe_divide(cost, agg.conversions));
    let roas = quantize2_f64(safe_divide(agg.conversions_value, cost));

    let mut entry = json!({
        "week_start": week_start,
        "impressions": agg.impressions,
        "clicks": agg.clicks,
        "ctr_pct": ctr_pct,
        "avg_cpc": avg_cpc,
        "cost": cost_rounded,
        "conversions": conv_f,
        "conv_value": conv_value,
        "cpa": cpa,
        "roas": roas,
    });

    // Partial week: fewer than 5 days of the week (Mon→Sun) in the range
    let wk = parse_iso(week_start)?;
    let wk_end = wk + Days::new(6);
    let effective_start = wk.max(start);
    let effective_end = wk_end.min(end);
    let days_in_range = (effective_end - effective_start).num_days() + 1;
    if days_in_range < 5 {
        entry["partial_week"] = json!(true);
    }
    Ok(entry)
}

/// Computes (fatigue_signal, recommendation, reason).
/// Shared with `placements`.
pub(crate) fn compute_fatigue(
    weeks: &[Value],
    min_weekly_impressions: i64,
) -> (&'static str, &'static str, String) {
    if weeks.is_empty() {
        return ("INSUFFICIENT_DATA", "MONITOR", "No weeks with data".into());
    }
    let weeks_count = weeks.len();

    let max_imp = weeks
        .iter()
        .map(|w| w["impressions"].as_i64().unwrap_or(0))
        .max()
        .unwrap_or(0);
    if max_imp < min_weekly_impressions {
        return (
            "LOW_VOLUME",
            "KEEP",
            format!("Max {max_imp} impressions/week (threshold: {min_weekly_impressions})"),
        );
    }

    if weeks_count < 2 {
        return (
            "INSUFFICIENT_DATA",
            "MONITOR",
            "Fewer than 2 weeks with data".into(),
        );
    }

    let conv_of = |w: &Value| w["conversions"].as_f64().unwrap_or(0.0);
    let ctr_w1 = weeks[0]["ctr_pct"].as_f64().unwrap_or(0.0);
    let ctr_wlast = weeks[weeks_count - 1]["ctr_pct"].as_f64().unwrap_or(0.0);
    let conv_w1 = conv_of(&weeks[0]);
    let conv_wlast = conv_of(&weeks[weeks_count - 1]);

    let ctr_drop = if ctr_w1 == 0.0 {
        0.0
    } else {
        (ctr_w1 - ctr_wlast) / ctr_w1 * 100.0
    };

    // Average of the last 2 vs the first 2 weeks (click-date attribution bias)
    let conv_declining = if weeks_count >= 4 {
        let recent_avg =
            (conv_of(&weeks[weeks_count - 1]) + conv_of(&weeks[weeks_count - 2])) / 2.0;
        let early_avg = (conv_of(&weeks[0]) + conv_of(&weeks[1])) / 2.0;
        if early_avg > 0.0 {
            recent_avg < early_avg * 0.7
        } else {
            false
        }
    } else if conv_w1 > 0.0 {
        conv_wlast < conv_w1 * 0.7
    } else {
        false
    };

    let week_label = format!("W1→W{weeks_count}");
    let conv_drop = || {
        if conv_w1 > 0.0 {
            (conv_w1 - conv_wlast) / conv_w1 * 100.0
        } else {
            0.0
        }
    };

    if ctr_drop <= 0.0 {
        (
            "NONE",
            "KEEP",
            format!("CTR stable/rising {week_label}: {ctr_w1:.1}%→{ctr_wlast:.1}%"),
        )
    } else if ctr_drop < 15.0 {
        (
            "EARLY",
            "MONITOR",
            format!("CTR -{ctr_drop:.0}% {week_label}: {ctr_w1:.1}%→{ctr_wlast:.1}%"),
        )
    } else if ctr_drop < 30.0 {
        if conv_declining {
            let cd = conv_drop();
            (
                "MODERATE",
                "PAUSE",
                format!(
                    "CTR -{ctr_drop:.0}% {week_label}: {ctr_w1:.1}%→{ctr_wlast:.1}%, conversions -{cd:.0}% {week_label}"
                ),
            )
        } else {
            (
                "MODERATE",
                "REFRESH",
                format!(
                    "CTR -{ctr_drop:.0}% {week_label}: {ctr_w1:.1}%→{ctr_wlast:.1}%, conversions stable"
                ),
            )
        }
    } else if !conv_declining {
        (
            "SEVERE",
            "REFRESH",
            format!(
                "CTR -{ctr_drop:.0}% {week_label}: {ctr_w1:.1}%→{ctr_wlast:.1}%, conversions stable"
            ),
        )
    } else {
        let cd = conv_drop();
        (
            "EXPIRED",
            "REPLACE",
            format!(
                "CTR -{ctr_drop:.0}% {week_label}: {ctr_w1:.1}%→{ctr_wlast:.1}%, conversions -{cd:.0}% {week_label}"
            ),
        )
    }
}

/// Builds the analysis block. Shared with `placements`.
pub(crate) fn build_analysis(weeks: &[Value], min_weekly_impressions: i64) -> Value {
    let weeks_count = weeks.len();
    let total_impressions: i64 = weeks
        .iter()
        .map(|w| w["impressions"].as_i64().unwrap_or(0))
        .sum();
    let total_cost = py_round(
        weeks
            .iter()
            .map(|w| w["cost"].as_f64().unwrap_or(0.0))
            .sum(),
        2,
    );
    let total_conv = py_round(
        weeks
            .iter()
            .map(|w| w["conversions"].as_f64().unwrap_or(0.0))
            .sum(),
        2,
    );

    let ctr_w1 = weeks
        .first()
        .map_or(0.0, |w| w["ctr_pct"].as_f64().unwrap_or(0.0));
    let ctr_wlast = weeks
        .last()
        .map_or(0.0, |w| w["ctr_pct"].as_f64().unwrap_or(0.0));
    let conv_w1 = weeks
        .first()
        .map_or(0.0, |w| w["conversions"].as_f64().unwrap_or(0.0));
    let conv_wlast = weeks
        .last()
        .map_or(0.0, |w| w["conversions"].as_f64().unwrap_or(0.0));

    let ctr_delta_pct = if ctr_w1 == 0.0 {
        0.0
    } else {
        py_round((ctr_wlast - ctr_w1) / ctr_w1 * 100.0, 1)
    };
    let conv_delta_pct = if conv_w1 == 0.0 {
        0.0
    } else {
        py_round((conv_wlast - conv_w1) / conv_w1 * 100.0, 1)
    };

    let (fatigue_signal, recommendation, fatigue_reason) =
        compute_fatigue(weeks, min_weekly_impressions);

    json!({
        "weeks_with_data": weeks_count,
        "total_impressions": total_impressions,
        "total_cost": total_cost,
        "total_conversions": total_conv,
        "ctr_w1_pct": ctr_w1,
        "ctr_w4_pct": ctr_wlast,
        "ctr_delta_pct": ctr_delta_pct,
        "conv_w1": conv_w1,
        "conv_w4": conv_wlast,
        "conv_delta_pct": conv_delta_pct,
        "fatigue_signal": fatigue_signal,
        "recommendation": recommendation,
        "fatigue_reason": fatigue_reason,
    })
}

/// Builds the summary.
fn build_summary(ads: &[Value]) -> Value {
    let mut by_fatigue: HashMap<&str, i64> = HashMap::new();
    let mut by_recommendation: HashMap<&str, i64> = HashMap::new();
    for ad in ads {
        let sig = ad["analysis"]["fatigue_signal"].as_str().unwrap_or("");
        let rec = ad["analysis"]["recommendation"].as_str().unwrap_or("");
        if let Some(k) = FATIGUE_ORDER.iter().find(|k| **k == sig) {
            *by_fatigue.entry(k).or_insert(0) += 1;
        }
        if let Some(k) = RECOMMENDATION_KEYS.iter().find(|k| **k == rec) {
            *by_recommendation.entry(k).or_insert(0) += 1;
        }
    }

    let count = |m: &HashMap<&str, i64>, k: &str| *m.get(k).unwrap_or(&0);
    let ads_needing_attention = count(&by_fatigue, "MODERATE")
        + count(&by_fatigue, "SEVERE")
        + count(&by_fatigue, "EXPIRED");

    // Top 5 by ctr_delta_pct (most negative = most fatigued); stable sort
    let mut attention_ads: Vec<&Value> = ads
        .iter()
        .filter(|a| {
            matches!(
                a["analysis"]["fatigue_signal"].as_str().unwrap_or(""),
                "MODERATE" | "SEVERE" | "EXPIRED"
            )
        })
        .collect();
    attention_ads.sort_by(|a, b| {
        let da = a["analysis"]["ctr_delta_pct"].as_f64().unwrap_or(0.0);
        let db = b["analysis"]["ctr_delta_pct"].as_f64().unwrap_or(0.0);
        da.partial_cmp(&db).unwrap_or(std::cmp::Ordering::Equal)
    });
    let top_fatigued: Vec<Value> = attention_ads
        .iter()
        .take(5)
        .map(|a| {
            json!({
                "ad_id": a["ad_id"],
                "ad_name": a.get("ad_name").cloned().unwrap_or_else(|| json!("")),
                "campaign_name": a["campaign_name"],
                "adgroup_name": a["adgroup_name"],
                "fatigue_signal": a["analysis"]["fatigue_signal"],
                "recommendation": a["analysis"]["recommendation"],
                "ctr_delta_pct": a["analysis"]["ctr_delta_pct"],
            })
        })
        .collect();

    let mut by_fatigue_out = serde_json::Map::new();
    for k in FATIGUE_ORDER {
        by_fatigue_out.insert(k.into(), json!(count(&by_fatigue, k)));
    }
    let mut by_reco_out = serde_json::Map::new();
    for k in RECOMMENDATION_KEYS {
        by_reco_out.insert(k.into(), json!(count(&by_recommendation, k)));
    }

    json!({
        "by_fatigue": by_fatigue_out,
        "by_recommendation": by_reco_out,
        "ads_needing_attention": ads_needing_attention,
        "top_fatigued": top_fatigued,
    })
}

fn handler<C: AdsContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    let customer_id = gaql::clean_customer_id(args["customer_id"].as_str().unwrap_or(""));
    if customer_id.is_empty() {
        return Err(Error::invalid("missing customer_id"));
    }

    // Common period (default LAST_30_DAYS = today - 30 days → yesterday); the
    // query works on week boundaries, hence always BETWEEN.
    let window = DateWindow::from_args(args, &DateDefaults::Preset("LAST_30_DAYS"), ctx.today())?;
    let (sd, ed) = (window.start, window.end);
    let start_date = sd.to_string();
    let end_date = ed.to_string();
    let date_clause = window.between_clause();

    let include_paused = args["include_paused"].as_bool().unwrap_or(false);
    let status_filter = if include_paused {
        "'ENABLED', 'PAUSED'"
    } else {
        "'ENABLED'"
    };
    let min_weekly_impressions = args["min_weekly_impressions"].as_i64().unwrap_or(100);

    let mut gaql_query = format!(
        "SELECT ad_group_ad.ad.id, ad_group_ad.ad.name, ad_group_ad.ad.type, \
         ad_group_ad.status, campaign.id, campaign.name, ad_group.id, ad_group.name, \
         segments.week, metrics.impressions, metrics.clicks, metrics.ctr, \
         metrics.average_cpc, metrics.cost_micros, metrics.conversions, \
         metrics.conversions_value, metrics.all_conversions, \
         metrics.view_through_conversions \
         FROM ad_group_ad WHERE segments.date {date_clause} \
         AND ad_group_ad.status IN ({status_filter})"
    );
    if let Some(cid) = args["campaign_id"].as_str() {
        if !cid.is_empty() {
            let cleaned = gaql::numeric_id(cid, "campaign_id")?;
            gaql_query.push_str(&format!(" AND campaign.id = {cleaned}"));
        }
    }
    if let Some(agid) = args["adgroup_id"].as_str() {
        if !agid.is_empty() {
            let cleaned = gaql::numeric_id(agid, "adgroup_id")?;
            gaql_query.push_str(&format!(" AND ad_group.id = {cleaned}"));
        }
    }
    if let Some(ad_type) = args["ad_type"].as_str() {
        if !ad_type.is_empty() {
            let cleaned = gaql::enum_name(ad_type, "ad_type")?;
            gaql_query.push_str(&format!(" AND ad_group_ad.ad.type = '{cleaned}'"));
        }
    }
    gaql_query.push_str(" ORDER BY ad_group_ad.ad.id, segments.week");

    let rows = results_from_chunks(&ctx.ads().search_stream(&customer_id, &gaql_query)?)?;

    // Group by (ad_id, week), ads in first-occurrence order
    let mut order: Vec<String> = Vec::new();
    let mut ad_data: HashMap<String, AdAgg> = HashMap::new();
    for row in &rows {
        let ad = &row["adGroupAd"]["ad"];
        let ad_id = i64_of(&ad["id"]).to_string();
        let week_start = row["segments"]["week"].as_str().unwrap_or("").to_string();

        let agg = ad_data.entry(ad_id.clone()).or_insert_with(|| {
            order.push(ad_id.clone());
            AdAgg {
                meta: json!({
                    "ad_id": ad_id,
                    "ad_name": ad["name"].as_str().unwrap_or(""),
                    "ad_type": ad["type"].as_str().unwrap_or("UNSPECIFIED"),
                    "status": row["adGroupAd"]["status"].as_str().unwrap_or("UNSPECIFIED"),
                    "campaign_id": i64_of(&row["campaign"]["id"]).to_string(),
                    "campaign_name": row["campaign"]["name"].as_str().unwrap_or(""),
                    "adgroup_id": i64_of(&row["adGroup"]["id"]).to_string(),
                    "adgroup_name": row["adGroup"]["name"].as_str().unwrap_or(""),
                }),
                weeks: BTreeMap::new(),
            }
        });
        let wk = agg.weeks.entry(week_start).or_default();
        let m = &row["metrics"];
        wk.impressions += i64_of(&m["impressions"]);
        wk.clicks += i64_of(&m["clicks"]);
        wk.cost_micros += i64_of(&m["costMicros"]);
        wk.conversions += dec_from_json_number(&m["conversions"]);
        wk.conversions_value += dec_from_json_number(&m["conversionsValue"]);
    }

    // Build the output of each ad
    let mut ads_out: Vec<Value> = Vec::new();
    for ad_id in &order {
        let agg = &ad_data[ad_id];
        let mut weeks_list: Vec<Value> = Vec::new();
        for (week_start, wk) in &agg.weeks {
            weeks_list.push(build_week_entry(wk, week_start, sd, ed)?);
        }
        let analysis = build_analysis(&weeks_list, min_weekly_impressions);
        let mut ad_out = agg.meta.clone();
        ad_out["weeks"] = json!(weeks_list);
        ad_out["analysis"] = analysis;
        ads_out.push(ad_out);
    }

    // Sort by fatigue_signal (EXPIRED first), stable sort
    ads_out.sort_by_key(|a| fatigue_rank(a["analysis"]["fatigue_signal"].as_str().unwrap_or("")));

    // Weeks actually present in the output
    let mut all_weeks: BTreeSet<String> = BTreeSet::new();
    for a in &ads_out {
        if let Some(ws) = a["weeks"].as_array() {
            for w in ws {
                if let Some(s) = w["week_start"].as_str() {
                    all_weeks.insert(s.to_string());
                }
            }
        }
    }
    let weeks_present: Vec<String> = all_weeks.into_iter().collect();

    let summary = build_summary(&ads_out);

    Ok(json!({
        "customer_id": customer_id,
        "period": { "start": start_date, "end": end_date },
        "weeks": weeks_present,
        "total_ads_analyzed": ads_out.len(),
        "ads": ads_out,
        "summary": summary,
        "attribution_note": (
            "metrics.conversions uses click-date attribution: the conversion is counted \
             in the week of the click, NOT in the week it happened. \
             Conversions with a long lag (e.g. a form fill days later) appear in weeks \
             earlier than when the customer converted. \
             To check by conversion date: Google Ads interface → \
             Columns → Modify columns → select 'Conversion date'."
        ),
    }))
}

pub fn tools<C: AdsContext>() -> Vec<Tool<C>> {
    vec![Tool {
        name: "gads_get_ad_performance_weekly",
        description: "Ad performance segmented by week (default last 30 days) with fatigue_signal + recommendation. Fatigue signals: NONE (KEEP) · EARLY (CTR drop <15% W1→W4, MONITOR) · MODERATE (15-30%, REFRESH) · SEVERE (>30%, stable conversions, urgent REFRESH) · EXPIRED (CTR drop >30% + conversions -70%, REPLACE) · LOW_VOLUME (<threshold/week) · INSUFFICIENT_DATA (<2 weeks). Ads sorted by fatigue (EXPIRED first), weekly metrics, signal/recommendation summary. Period: date_range Google Ads preset (LAST_7_DAYS | LAST_14_DAYS | LAST_30_DAYS | THIS_MONTH | LAST_MONTH | LAST_90_DAYS | TODAY | YESTERDAY | LAST_BUSINESS_WEEK | THIS_WEEK_SUN_TODAY | THIS_WEEK_MON_TODAY | LAST_WEEK_SUN_SAT | LAST_WEEK_MON_SUN; default LAST_30_DAYS = today-30 days → yesterday) or ISO start_date/end_date (both required, they take precedence over the preset, max 365 days, no future dates). ENABLED only unless include_paused is set.",
        input_schema: || {
            json!({
                "type": "object",
                "properties": {
                    "customer_id": { "type": "string", "description": "Account ID without dashes" },
                    "date_range": { "type": ["string", "null"], "description": "Google Ads preset (default LAST_30_DAYS)" },
                    "start_date": { "type": ["string", "null"], "description": "YYYY-MM-DD (with end_date)" },
                    "end_date": { "type": ["string", "null"], "description": "YYYY-MM-DD (with start_date)" },
                    "campaign_id": { "type": ["string", "null"] },
                    "adgroup_id": { "type": ["string", "null"] },
                    "ad_type": { "type": ["string", "null"], "description": "RESPONSIVE_SEARCH_AD | RESPONSIVE_DISPLAY_AD | VIDEO_AD | ..." },
                    "min_weekly_impressions": { "type": "integer", "default": 100, "description": "Below the threshold → LOW_VOLUME" },
                    "include_paused": { "type": "boolean", "default": false, "description": "True = ENABLED+PAUSED" }
                },
                "required": ["customer_id"]
            })
        },
        handler,
        cap: None,
        row_sink: Some(RowSink::export_only("ads", "ad-weekly", "weekly-ads")),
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

    fn ad_row(ad_id: u64, week: &str, imp: i64, clicks: i64, cost_micros: i64, conv: f64) -> Value {
        json!({
            "adGroupAd": {
                "ad": { "id": ad_id.to_string(), "name": format!("Ad {ad_id}"),
                         "type": "RESPONSIVE_SEARCH_AD" },
                "status": "ENABLED"
            },
            "campaign": { "id": "9", "name": "Camp" },
            "adGroup": { "id": "5", "name": "AG" },
            "segments": { "week": week },
            "metrics": {
                "impressions": imp.to_string(),
                "clicks": clicks.to_string(),
                "costMicros": cost_micros.to_string(),
                "conversions": conv,
                "conversionsValue": 0.0,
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

    #[test]
    fn date_default_and_filters_in_the_gaql() {
        let (c, log) = ctx_with_log(vec![]);
        handler(
            &c,
            &json!({"customer_id": "1", "campaign_id": "1-1", "adgroup_id": "2-2",
                     "ad_type": "responsive_search_ad", "include_paused": true}),
        )
        .unwrap();
        let gaql = log.lock().unwrap()[0].clone();
        // today fixed at 2026-08-18 → start = -30 days, end = yesterday
        assert!(gaql.contains("BETWEEN '2026-07-19' AND '2026-08-17'"));
        assert!(gaql.contains("ad_group_ad.status IN ('ENABLED', 'PAUSED')"));
        assert!(gaql.contains("AND campaign.id = 11"));
        assert!(gaql.contains("AND ad_group.id = 22"));
        assert!(gaql.contains("AND ad_group_ad.ad.type = 'RESPONSIVE_SEARCH_AD'"));
        assert!(gaql.ends_with("ORDER BY ad_group_ad.ad.id, segments.week"));
    }

    #[test]
    fn status_default_only_enabled() {
        let (c, log) = ctx_with_log(vec![]);
        let out = handler(&c, &json!({"customer_id": "1"})).unwrap();
        assert!(log.lock().unwrap()[0].contains("ad_group_ad.status IN ('ENABLED')"));
        assert_eq!(out["total_ads_analyzed"], 0);
        assert_eq!(out["weeks"], json!([]));
        assert_eq!(out["summary"]["by_fatigue"]["EXPIRED"], 0);
        assert_eq!(out["summary"]["top_fatigued"], json!([]));
        assert_eq!(out["period"]["start"], "2026-07-19");
        assert_eq!(out["period"]["end"], "2026-08-17");
    }

    #[test]
    fn start_after_end_error_exact() {
        let c = ctx(vec![]);
        let err = handler(
            &c,
            &json!({"customer_id": "1", "start_date": "2026-08-10",
                     "end_date": "2026-08-01"}),
        )
        .unwrap_err();
        assert_eq!(
            err,
            "start_date (2026-08-10) must be <= end_date (2026-08-01)."
        );
    }

    #[test]
    fn date_range_preset_and_custom_in_the_gaql() {
        // today 2026-08-18 (Tuesday): LAST_BUSINESS_WEEK = Mon 10/08 → Fri 14/08
        let (c, log) = ctx_with_log(vec![]);
        let out = handler(
            &c,
            &json!({"customer_id": "1", "date_range": "LAST_BUSINESS_WEEK"}),
        )
        .unwrap();
        assert!(log.lock().unwrap()[0].contains("BETWEEN '2026-08-10' AND '2026-08-14'"));
        assert_eq!(
            out["period"],
            json!({"start": "2026-08-10", "end": "2026-08-14"})
        );

        let (c, log) = ctx_with_log(vec![]);
        handler(
            &c,
            &json!({"customer_id": "1", "date_range": "LAST_7_DAYS",
                     "start_date": "2026-06-01", "end_date": "2026-06-28"}),
        )
        .unwrap();
        assert!(log.lock().unwrap()[0].contains("BETWEEN '2026-06-01' AND '2026-06-28'"));

        // common limits: a single date, future
        let c = ctx(vec![]);
        assert_eq!(
            handler(&c, &json!({"customer_id": "1", "start_date": "2026-08-01"})).unwrap_err(),
            "start_date and end_date must be given both or neither."
        );
        assert_eq!(
            handler(
                &c,
                &json!({"customer_id": "1", "start_date": "2026-08-01",
                         "end_date": "2026-08-19"})
            )
            .unwrap_err(),
            "start_date/end_date cannot be in the future (today: 2026-08-18)."
        );
    }

    /// Ad 1: 4 weeks (across the Jul→Aug boundary), CTR 10%→5%, conversions
    /// collapsing → EXPIRED/REPLACE. Ad 2: 1 partial week below threshold →
    /// LOW_VOLUME. W1 of Ad 1 arrives on TWO rows (aggregation).
    #[test]
    fn grouping_fatigue_expired_and_low_volume() {
        let rows = vec![
            // Ad 2 inserted FIRST to check the sort by fatigue
            ad_row(2, "2026-07-13", 50, 5, 0, 0.0),
            // Ad 1, W1 on two rows (500+500 imp, 50+50 clicks, 5+5 conv)
            ad_row(1, "2026-07-20", 500, 50, 5_000_000, 5.0),
            ad_row(1, "2026-07-20", 500, 50, 5_000_000, 5.0),
            ad_row(1, "2026-07-27", 1000, 90, 10_000_000, 10.0),
            ad_row(1, "2026-08-03", 1000, 60, 10_000_000, 2.0),
            ad_row(1, "2026-08-10", 1000, 50, 10_000_000, 1.0),
        ];
        let c = ctx(rows);
        let out = handler(&c, &json!({"customer_id": "1"})).unwrap();

        assert_eq!(out["total_ads_analyzed"], 2);
        assert_eq!(
            out["weeks"],
            json!([
                "2026-07-13",
                "2026-07-20",
                "2026-07-27",
                "2026-08-03",
                "2026-08-10"
            ])
        );

        let ads = out["ads"].as_array().unwrap();
        // EXPIRED (rank 0) before LOW_VOLUME (rank 6)
        assert_eq!(ads[0]["ad_id"], "1");
        assert_eq!(ads[1]["ad_id"], "2");

        // Ad 1: W1 aggregated from two rows
        let w1 = &ads[0]["weeks"][0];
        assert_eq!(w1["week_start"], "2026-07-20");
        assert_eq!(w1["impressions"], 1000);
        assert_eq!(w1["clicks"], 100);
        assert_eq!(w1["ctr_pct"], 10.0);
        assert_eq!(w1["avg_cpc"], 0.1);
        assert_eq!(w1["cost"], 10.0);
        assert_eq!(w1["conversions"], 10.0);
        assert_eq!(w1["cpa"], 1.0);
        assert_eq!(w1["roas"], 0.0);
        assert!(w1.get("partial_week").is_none()); // full week in the range

        let a1 = &ads[0]["analysis"];
        assert_eq!(a1["fatigue_signal"], "EXPIRED");
        assert_eq!(a1["recommendation"], "REPLACE");
        assert_eq!(
            a1["fatigue_reason"],
            "CTR -50% W1→W4: 10.0%→5.0%, conversions -90% W1→W4"
        );
        assert_eq!(a1["weeks_with_data"], 4);
        assert_eq!(a1["total_impressions"], 4000);
        assert_eq!(a1["total_cost"], 40.0);
        assert_eq!(a1["total_conversions"], 23.0);
        assert_eq!(a1["ctr_w1_pct"], 10.0);
        assert_eq!(a1["ctr_w4_pct"], 5.0);
        assert_eq!(a1["ctr_delta_pct"], -50.0);
        assert_eq!(a1["conv_delta_pct"], -90.0);

        // Ad 2: LOW_VOLUME + partial week (07-13: only 19/07 in the range)
        let a2 = &ads[1]["analysis"];
        assert_eq!(a2["fatigue_signal"], "LOW_VOLUME");
        assert_eq!(a2["recommendation"], "KEEP");
        assert_eq!(
            a2["fatigue_reason"],
            "Max 50 impressions/week (threshold: 100)"
        );
        assert_eq!(ads[1]["weeks"][0]["partial_week"], true);

        // Summary
        let s = &out["summary"];
        assert_eq!(s["by_fatigue"]["EXPIRED"], 1);
        assert_eq!(s["by_fatigue"]["LOW_VOLUME"], 1);
        assert_eq!(s["by_fatigue"]["NONE"], 0);
        assert_eq!(s["by_recommendation"]["REPLACE"], 1);
        assert_eq!(s["by_recommendation"]["KEEP"], 1);
        assert_eq!(s["ads_needing_attention"], 1);
        let top = s["top_fatigued"].as_array().unwrap();
        assert_eq!(top.len(), 1);
        assert_eq!(top[0]["ad_id"], "1");
        assert_eq!(top[0]["ad_name"], "Ad 1");
        assert_eq!(top[0]["ctr_delta_pct"], -50.0);
        // key order of by_fatigue = fixed emission order
        let keys: Vec<&String> = s["by_fatigue"].as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            [
                "EXPIRED",
                "SEVERE",
                "MODERATE",
                "EARLY",
                "NONE",
                "INSUFFICIENT_DATA",
                "LOW_VOLUME"
            ]
        );
    }

    #[test]
    fn fatigue_none_early_moderate_and_insufficient() {
        let rows = vec![
            // Ad 1: rising CTR → NONE/KEEP
            ad_row(1, "2026-07-20", 1000, 80, 0, 1.0),
            ad_row(1, "2026-07-27", 1000, 100, 0, 1.0),
            // Ad 2: 10% drop → EARLY/MONITOR
            ad_row(2, "2026-07-20", 1000, 100, 0, 1.0),
            ad_row(2, "2026-07-27", 1000, 90, 0, 1.0),
            // Ad 3: 20% drop, stable conversions (8 >= 10*0.7) → MODERATE/REFRESH
            ad_row(3, "2026-07-20", 1000, 100, 0, 10.0),
            ad_row(3, "2026-07-27", 1000, 80, 0, 8.0),
            // Ad 4: 20% drop, conversions -40% (6 < 7) → MODERATE/PAUSE
            ad_row(4, "2026-07-20", 1000, 100, 0, 10.0),
            ad_row(4, "2026-07-27", 1000, 80, 0, 6.0),
            // Ad 5: a single week above threshold → INSUFFICIENT_DATA
            ad_row(5, "2026-07-20", 200, 10, 0, 0.0),
        ];
        let c = ctx(rows);
        let out = handler(&c, &json!({"customer_id": "1"})).unwrap();
        let ads = out["ads"].as_array().unwrap();
        let by_id = |id: &str| {
            ads.iter()
                .find(|a| a["ad_id"] == id)
                .map(|a| &a["analysis"])
                .unwrap()
        };
        assert_eq!(by_id("1")["fatigue_signal"], "NONE");
        assert_eq!(
            by_id("1")["fatigue_reason"],
            "CTR stable/rising W1→W2: 8.0%→10.0%"
        );
        assert_eq!(by_id("2")["fatigue_signal"], "EARLY");
        assert_eq!(by_id("2")["fatigue_reason"], "CTR -10% W1→W2: 10.0%→9.0%");
        assert_eq!(by_id("3")["fatigue_signal"], "MODERATE");
        assert_eq!(by_id("3")["recommendation"], "REFRESH");
        assert_eq!(
            by_id("3")["fatigue_reason"],
            "CTR -20% W1→W2: 10.0%→8.0%, conversions stable"
        );
        assert_eq!(by_id("4")["fatigue_signal"], "MODERATE");
        assert_eq!(by_id("4")["recommendation"], "PAUSE");
        assert_eq!(
            by_id("4")["fatigue_reason"],
            "CTR -20% W1→W2: 10.0%→8.0%, conversions -40% W1→W2"
        );
        assert_eq!(by_id("5")["fatigue_signal"], "INSUFFICIENT_DATA");
        assert_eq!(by_id("5")["fatigue_reason"], "Fewer than 2 weeks with data");
        // order: MODERATE (2) before EARLY, NONE, INSUFFICIENT_DATA
        assert_eq!(ads[0]["analysis"]["fatigue_signal"], "MODERATE");
        assert_eq!(ads[1]["analysis"]["fatigue_signal"], "MODERATE");
        // stable sort: ad 3 (inserted first) precedes ad 4
        assert_eq!(ads[0]["ad_id"], "3");
        assert_eq!(ads[1]["ad_id"], "4");
        assert_eq!(out["summary"]["ads_needing_attention"], 2);
    }

    #[test]
    fn week_straddling_the_range_is_flagged_partial() {
        // Custom range starting on a Thursday: the week of the previous
        // Monday has 4 days in the range → partial
        let rows = vec![
            ad_row(1, "2026-07-27", 1000, 100, 0, 1.0),
            ad_row(1, "2026-08-03", 1000, 100, 0, 1.0),
        ];
        let c = ctx(rows);
        let out = handler(
            &c,
            &json!({"customer_id": "1", "start_date": "2026-07-30",
                     "end_date": "2026-08-17"}),
        )
        .unwrap();
        let weeks = out["ads"][0]["weeks"].as_array().unwrap();
        // 2026-07-27..08-02: in the range 07-30..08-02 = 4 days < 5 → partial
        assert_eq!(weeks[0]["week_start"], "2026-07-27");
        assert_eq!(weeks[0]["partial_week"], true);
        // 2026-08-03..08-09 entirely in the range → full
        assert!(weeks[1].get("partial_week").is_none());
    }
}
