//! `gads_get_pmax_placements` + `gads_get_pmax_asset_group_performance` (no cap/row-sink on
//! either).
//!
//! Quirks kept on purpose for output compatibility:
//! - `compact` is NOT exposed for asset groups → the output is ALWAYS compact (keys
//!   `ag_id`/`imp`/... and NO `primary_status`);
//! - `gads_get_pmax_placements` with an empty list: `totals.cost/conversions/
//!   conversions_value` are the integer `0`, not `0.0`;
//! - `by_type.cost` is re-rounded to 2 decimals at EVERY accumulation;
//! - `segment_by_week=true` switches to the weekly asset group breakdown
//!   (min_weekly_impressions=100), implemented here as private helpers; its period is the same
//!   `DateWindow` as the aggregated branch (both bounds or neither, no future dates, max 365
//!   days), validated before the `customer_id`.

use activemind_utils::Error;
use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::dates::{DateDefaults, DateWindow};
use crate::gaql;
use crate::metrics::{dec_from_json_number, i64_of, micros_to_decimal, quantize2_f64, safe_divide};
use crate::transport::results_from_chunks;
use chrono::{Days, NaiveDate};
use rust_decimal::Decimal;
use serde_json::{json, Map, Value};

use activemind_utils::tool::{RowSink, Tool};

use crate::AdsContext;

/// Already in sorted order — used as is in the error message.
const VALID_PLACEMENT_TYPES: [&str; 5] = [
    "MOBILE_APPLICATION",
    "MOBILE_APP_CATEGORY",
    "WEBSITE",
    "YOUTUBE_CHANNEL",
    "YOUTUBE_VIDEO",
];

const PMAX_VISIBILITY_NOTE: &str =
    "PMax placement visibility limited by Google Ads API — only the \
    Display/YouTube subset is exposed via detail_placement_view; \
    Shopping/Search components are not visible at placement level. \
    Use the PMax 'Insights' section in the Google Ads UI for richer data.";

/// Validates the placement type (uppercased and trimmed).
fn validate_placement_type(raw: Option<&str>) -> Result<Option<String>, Error> {
    let Some(pt) = raw else {
        return Ok(None);
    };
    let pt = pt.to_uppercase().trim().to_string();
    if !VALID_PLACEMENT_TYPES.contains(&pt.as_str()) {
        return Err(Error::invalid(format!(
            "invalid placement_type: '{pt}'. Allowed values: {}",
            VALID_PLACEMENT_TYPES.join(", ")
        )));
    }
    Ok(Some(pt))
}

/// Enum name, or null when the enum is UNSPECIFIED or missing.
fn enum_or_null(v: &Value) -> Value {
    match v.as_str() {
        Some("UNSPECIFIED") | None => Value::Null,
        Some(name) => json!(name),
    }
}

use activemind_utils::pyish::py_round;

/// Optional `campaign_id` filter: missing → (null, no clause); empty string → echoed as ""
/// with no clause; otherwise dashes removed and trimmed (digits only) + GAQL clause.
fn campaign_filter(args: &Value) -> Result<(Value, Option<String>), Error> {
    Ok(match args["campaign_id"].as_str() {
        None => (Value::Null, None),
        Some("") => (json!(""), None),
        Some(s) => {
            let cleaned = gaql::numeric_id(s, "campaign_id")?;
            (json!(cleaned), Some(cleaned))
        }
    })
}

// ══════════════════════════════════════════════════════════════════
// gads_get_pmax_placements
// ══════════════════════════════════════════════════════════════════

/// Formats one placement row (key order is part of the output contract).
fn format_placement(row: &Value) -> Value {
    let dp = &row["detailPlacementView"];
    let metrics = &row["metrics"];
    let cost = micros_to_decimal(i64_of(&metrics["costMicros"]));
    let mut m = Map::new();
    m.insert(
        "campaign_id".into(),
        json!(i64_of(&row["campaign"]["id"]).to_string()),
    );
    m.insert(
        "campaign_name".into(),
        json!(row["campaign"]["name"].as_str().unwrap_or("")),
    );
    m.insert(
        "placement".into(),
        json!(dp["placement"].as_str().unwrap_or("")),
    );
    m.insert(
        "display_name".into(),
        json!(dp["displayName"].as_str().unwrap_or("")),
    );
    m.insert(
        "target_url".into(),
        json!(dp["targetUrl"].as_str().unwrap_or("")),
    );
    m.insert("placement_type".into(), enum_or_null(&dp["placementType"]));
    m.insert("impressions".into(), json!(i64_of(&metrics["impressions"])));
    m.insert("clicks".into(), json!(i64_of(&metrics["clicks"])));
    m.insert("cost".into(), json!(quantize2_f64(cost)));
    m.insert(
        "conversions".into(),
        json!(quantize2_f64(dec_from_json_number(&metrics["conversions"]))),
    );
    m.insert(
        "conversions_value".into(),
        json!(quantize2_f64(dec_from_json_number(
            &metrics["conversionsValue"]
        ))),
    );
    Value::Object(m)
}

fn placements_handler<C: AdsContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    let customer_id = gaql::clean_customer_id(args["customer_id"].as_str().unwrap_or(""));
    if customer_id.is_empty() {
        return Err(Error::invalid("missing customer_id"));
    }
    let placement_type = validate_placement_type(args["placement_type"].as_str())?;
    let window = DateWindow::from_args(args, &DateDefaults::Preset("LAST_30_DAYS"), ctx.today())?;
    let date_clause = window.gaql_clause();
    let date_label = window.label;
    let (campaign_id_out, campaign_clause) = campaign_filter(args)?;
    // Integer `limit`: floats are truncated toward zero.
    let limit = match &args["limit"] {
        Value::Number(n) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(100),
        _ => 100,
    };

    let mut gaql_query = format!(
        "SELECT campaign.id, campaign.name, campaign.advertising_channel_type, \
         detail_placement_view.placement, detail_placement_view.display_name, \
         detail_placement_view.target_url, detail_placement_view.placement_type, \
         metrics.impressions, metrics.clicks, metrics.cost_micros, \
         metrics.conversions, metrics.conversions_value \
         FROM detail_placement_view WHERE segments.date {date_clause} \
         AND campaign.advertising_channel_type = 'PERFORMANCE_MAX' \
         AND campaign.status != 'REMOVED'"
    );
    if let Some(cid) = &campaign_clause {
        gaql_query.push_str(&format!(" AND campaign.id = {cid}"));
    }
    if let Some(pt) = &placement_type {
        gaql_query.push_str(&format!(
            " AND detail_placement_view.placement_type = '{pt}'"
        ));
    }
    gaql_query.push_str(&format!(" ORDER BY metrics.impressions DESC LIMIT {limit}"));

    let rows = results_from_chunks(&ctx.ads().search_stream(&customer_id, &gaql_query)?)?;
    let placements: Vec<Value> = rows.iter().map(format_placement).collect();

    // Aggregates: sums over the already quantized rows.
    let mut total_imp = 0i64;
    let mut total_clicks = 0i64;
    let (mut sum_cost, mut sum_conv, mut sum_val) = (0.0f64, 0.0f64, 0.0f64);
    for p in &placements {
        total_imp += p["impressions"].as_i64().unwrap_or(0);
        total_clicks += p["clicks"].as_i64().unwrap_or(0);
        sum_cost += p["cost"].as_f64().unwrap_or(0.0);
        sum_conv += p["conversions"].as_f64().unwrap_or(0.0);
        sum_val += p["conversions_value"].as_f64().unwrap_or(0.0);
    }
    // Quirk: the rounded sum of an empty list is the integer 0, not 0.0.
    let empty = placements.is_empty();
    let money = move |x: f64| -> Value {
        if empty {
            json!(0)
        } else {
            json!(py_round(x, 2))
        }
    };
    let (total_cost, total_conv, total_val) = (money(sum_cost), money(sum_conv), money(sum_val));

    // Breakdown by placement_type: order of first occurrence, cost
    // re-rounded at every accumulation.
    let mut by_type = Map::new();
    for p in &placements {
        let t = match p["placement_type"].as_str() {
            Some(s) if !s.is_empty() => s,
            _ => "UNKNOWN",
        };
        let entry = by_type
            .entry(t)
            .or_insert_with(|| json!({"count": 0, "impressions": 0, "clicks": 0, "cost": 0.0}));
        entry["count"] = json!(entry["count"].as_i64().unwrap_or(0) + 1);
        entry["impressions"] = json!(
            entry["impressions"].as_i64().unwrap_or(0) + p["impressions"].as_i64().unwrap_or(0)
        );
        entry["clicks"] =
            json!(entry["clicks"].as_i64().unwrap_or(0) + p["clicks"].as_i64().unwrap_or(0));
        entry["cost"] = json!(py_round(
            entry["cost"].as_f64().unwrap_or(0.0) + p["cost"].as_f64().unwrap_or(0.0),
            2
        ));
    }

    Ok(json!({
        "customer_id": customer_id,
        "campaign_id": campaign_id_out,
        "date_range": date_label,
        "placement_type_filter": placement_type,
        "placement_count": placements.len(),
        "totals": {
            "impressions": total_imp,
            "clicks": total_clicks,
            "cost": total_cost,
            "conversions": total_conv,
            "conversions_value": total_val,
        },
        "by_type": Value::Object(by_type),
        "placements": placements,
        "visibility_note": PMAX_VISIBILITY_NOTE,
    }))
}

// ══════════════════════════════════════════════════════════════════
// gads_get_pmax_asset_group_performance — aggregated path (default)
// ══════════════════════════════════════════════════════════════════

struct AgAgg {
    campaign_id: String,
    campaign_name: String,
    ag_name: String,
    status: Value,
    ad_strength: Value,
    impressions: i64,
    clicks: i64,
    cost_micros: i64,
    conversions: Decimal,
    conversions_value: Decimal,
}

fn asset_groups_handler<C: AdsContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    if args["segment_by_week"].as_bool().unwrap_or(false) {
        return asset_groups_weekly(ctx, args);
    }
    let customer_id = gaql::clean_customer_id(args["customer_id"].as_str().unwrap_or(""));
    if customer_id.is_empty() {
        return Err(Error::invalid("missing customer_id"));
    }
    let window = DateWindow::from_args(args, &DateDefaults::Preset("LAST_30_DAYS"), ctx.today())?;
    let date_clause = window.gaql_clause();
    let date_label = window.label;
    let (campaign_id_out, campaign_clause) = campaign_filter(args)?;

    let mut gaql_query = format!(
        "SELECT campaign.id, campaign.name, asset_group.id, asset_group.name, \
         asset_group.status, asset_group.primary_status, asset_group.ad_strength, \
         metrics.impressions, metrics.clicks, metrics.cost_micros, \
         metrics.conversions, metrics.conversions_value \
         FROM asset_group WHERE segments.date {date_clause} \
         AND campaign.advertising_channel_type = 'PERFORMANCE_MAX' \
         AND campaign.status != 'REMOVED' \
         AND asset_group.status != 'REMOVED'"
    );
    if let Some(cid) = &campaign_clause {
        gaql_query.push_str(&format!(" AND campaign.id = {cid}"));
    }
    gaql_query.push_str(" ORDER BY metrics.impressions DESC");

    let rows = results_from_chunks(&ctx.ads().search_stream(&customer_id, &gaql_query)?)?;

    // Aggregation by asset_group_id in order of first occurrence.
    let mut order: Vec<String> = Vec::new();
    let mut by_id: HashMap<String, AgAgg> = HashMap::new();
    for row in &rows {
        let ag = &row["assetGroup"];
        let ag_id = i64_of(&ag["id"]).to_string();
        let agg = by_id.entry(ag_id.clone()).or_insert_with(|| {
            order.push(ag_id.clone());
            AgAgg {
                campaign_id: i64_of(&row["campaign"]["id"]).to_string(),
                campaign_name: row["campaign"]["name"].as_str().unwrap_or("").to_string(),
                ag_name: ag["name"].as_str().unwrap_or("").to_string(),
                status: enum_or_null(&ag["status"]),
                ad_strength: enum_or_null(&ag["adStrength"]),
                impressions: 0,
                clicks: 0,
                cost_micros: 0,
                conversions: Decimal::ZERO,
                conversions_value: Decimal::ZERO,
            }
        });
        let metrics = &row["metrics"];
        agg.impressions += i64_of(&metrics["impressions"]);
        agg.clicks += i64_of(&metrics["clicks"]);
        agg.cost_micros += i64_of(&metrics["costMicros"]);
        agg.conversions += dec_from_json_number(&metrics["conversions"]);
        agg.conversions_value += dec_from_json_number(&metrics["conversionsValue"]);
    }

    // `compact` is not exposed → ALWAYS the compact shape
    // (the collected `primary_status` is never emitted).
    let mut asset_groups: Vec<Value> = order
        .into_iter()
        .map(|ag_id| {
            let a = by_id.remove(&ag_id).expect("id present");
            let cost = micros_to_decimal(a.cost_micros);
            let mut m = Map::new();
            m.insert("ag_id".into(), json!(ag_id));
            m.insert("ag_name".into(), json!(a.ag_name));
            m.insert("campaign_id".into(), json!(a.campaign_id));
            m.insert("campaign_name".into(), json!(a.campaign_name));
            m.insert("status".into(), a.status);
            m.insert("ad_strength".into(), a.ad_strength);
            m.insert("imp".into(), json!(a.impressions));
            m.insert("clk".into(), json!(a.clicks));
            m.insert("cost".into(), json!(quantize2_f64(cost)));
            m.insert("conv".into(), json!(quantize2_f64(a.conversions)));
            m.insert("val".into(), json!(quantize2_f64(a.conversions_value)));
            Value::Object(m)
        })
        .collect();
    // stable sort, descending by imp.
    asset_groups.sort_by(|a, b| {
        b["imp"]
            .as_i64()
            .unwrap_or(0)
            .cmp(&a["imp"].as_i64().unwrap_or(0))
    });

    Ok(json!({
        "customer_id": customer_id,
        "campaign_id": campaign_id_out,
        "date_range": date_label,
        "asset_group_count": asset_groups.len(),
        "asset_groups": asset_groups,
    }))
}

// ══════════════════════════════════════════════════════════════════
// segment_by_week=true — weekly asset group performance
// ══════════════════════════════════════════════════════════════════

/// Parses an ISO date (`YYYY-MM-DD`).
fn py_fromisoformat(s: &str) -> Result<NaiveDate, Error> {
    NaiveDate::parse_from_str(s, "%Y-%m-%d")
        .map_err(|_| Error::upstream(format!("Invalid isoformat string: '{s}'")))
}

#[derive(Default)]
struct WeekRaw {
    impressions: i64,
    clicks: i64,
    cost_micros: i64,
    conversions: Decimal,
    conversions_value: Decimal,
}

struct AgWeekly {
    ag_name: String,
    campaign_id: String,
    campaign_name: String,
    status: Value,
    primary_status: Value,
    ad_strength: Value,
    weeks: BTreeMap<String, WeekRaw>,
}

/// A week is partial when fewer than 5 of its days fall in the range.
fn is_partial_week(week_start: &str, start_date: &str, end_date: &str) -> Result<bool, Error> {
    let wk = py_fromisoformat(week_start)?;
    let wk_end = wk + Days::new(6);
    let sd = py_fromisoformat(start_date)?;
    let ed = py_fromisoformat(end_date)?;
    let effective_start = wk.max(sd);
    let effective_end = wk_end.min(ed);
    let days_in_range = (effective_end - effective_start).num_days() + 1;
    Ok(days_in_range < 5)
}

/// Builds one week entry (key order is part of the output contract).
fn build_week_entry(
    raw: &WeekRaw,
    week_start: &str,
    start_date: &str,
    end_date: &str,
) -> Result<Value, Error> {
    let cost = micros_to_decimal(raw.cost_micros);
    let ctr_pct = quantize2_f64(
        safe_divide(Decimal::from(raw.clicks), Decimal::from(raw.impressions)) * Decimal::from(100),
    );
    let mut e = Map::new();
    e.insert("week_start".into(), json!(week_start));
    e.insert("impressions".into(), json!(raw.impressions));
    e.insert("clicks".into(), json!(raw.clicks));
    e.insert("ctr_pct".into(), json!(ctr_pct));
    e.insert(
        "avg_cpc".into(),
        json!(quantize2_f64(safe_divide(cost, Decimal::from(raw.clicks)))),
    );
    e.insert("cost".into(), json!(quantize2_f64(cost)));
    e.insert("conversions".into(), json!(quantize2_f64(raw.conversions)));
    e.insert(
        "conv_value".into(),
        json!(quantize2_f64(raw.conversions_value)),
    );
    e.insert(
        "cpa".into(),
        json!(quantize2_f64(safe_divide(cost, raw.conversions))),
    );
    e.insert(
        "roas".into(),
        json!(quantize2_f64(safe_divide(raw.conversions_value, cost))),
    );
    if is_partial_week(week_start, start_date, end_date)? {
        e.insert("partial_week".into(), json!(true));
    }
    Ok(Value::Object(e))
}

use super::ad_performance_weekly::build_analysis;

/// Sort rank of a fatigue signal; unknown signals rank 99.
fn fatigue_rank(sig: &str) -> i32 {
    match sig {
        "EXPIRED" => 0,
        "SEVERE" => 1,
        "MODERATE" => 2,
        "EARLY" => 3,
        "NONE" => 4,
        "INSUFFICIENT_DATA" => 5,
        "LOW_VOLUME" => 6,
        _ => 99,
    }
}

/// Builds the summary over the projected rows (`ad_id`=asset_group_id,
/// `adgroup_name` always "").
fn build_summary(asset_groups: &[Value]) -> Value {
    const FATIGUE_KEYS: [&str; 7] = [
        "EXPIRED",
        "SEVERE",
        "MODERATE",
        "EARLY",
        "NONE",
        "INSUFFICIENT_DATA",
        "LOW_VOLUME",
    ];
    const REC_KEYS: [&str; 5] = ["KEEP", "MONITOR", "REFRESH", "PAUSE", "REPLACE"];

    let mut by_fatigue = Map::new();
    for k in FATIGUE_KEYS {
        by_fatigue.insert(k.into(), json!(0));
    }
    let mut by_recommendation = Map::new();
    for k in REC_KEYS {
        by_recommendation.insert(k.into(), json!(0));
    }
    let bump = |m: &mut Map<String, Value>, key: &str| {
        let entry = m.entry(key).or_insert(json!(0));
        *entry = json!(entry.as_i64().unwrap_or(0) + 1);
    };
    for a in asset_groups {
        bump(
            &mut by_fatigue,
            a["analysis"]["fatigue_signal"].as_str().unwrap_or(""),
        );
        bump(
            &mut by_recommendation,
            a["analysis"]["recommendation"].as_str().unwrap_or(""),
        );
    }

    let count = |sig: &str| by_fatigue[sig].as_i64().unwrap_or(0);
    let ads_needing_attention = count("MODERATE") + count("SEVERE") + count("EXPIRED");

    // Top 5 by ctr_delta_pct (most negative = most fatigued), stable sort.
    let mut attention_ads: Vec<&Value> = asset_groups
        .iter()
        .filter(|a| {
            matches!(
                a["analysis"]["fatigue_signal"].as_str().unwrap_or(""),
                "MODERATE" | "SEVERE" | "EXPIRED"
            )
        })
        .collect();
    attention_ads.sort_by(|a, b| {
        let fa = a["analysis"]["ctr_delta_pct"].as_f64().unwrap_or(0.0);
        let fb = b["analysis"]["ctr_delta_pct"].as_f64().unwrap_or(0.0);
        fa.partial_cmp(&fb).unwrap_or(std::cmp::Ordering::Equal)
    });
    let top_fatigued: Vec<Value> = attention_ads
        .iter()
        .take(5)
        .map(|a| {
            json!({
                "ad_id": a["asset_group_id"],
                "ad_name": a["asset_group_name"],
                "campaign_name": a["campaign_name"],
                "adgroup_name": "",
                "fatigue_signal": a["analysis"]["fatigue_signal"],
                "recommendation": a["analysis"]["recommendation"],
                "ctr_delta_pct": a["analysis"]["ctr_delta_pct"],
            })
        })
        .collect();

    json!({
        "by_fatigue": Value::Object(by_fatigue),
        "by_recommendation": Value::Object(by_recommendation),
        "ads_needing_attention": ads_needing_attention,
        "top_fatigued": top_fatigued,
    })
}

fn asset_groups_weekly<C: AdsContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    // Same period as the aggregated branch; the weekly logic works on the bounds.
    let window = DateWindow::from_args(args, &DateDefaults::Preset("LAST_30_DAYS"), ctx.today())?;
    let start_date = window.start.to_string();
    let end_date = window.end.to_string();
    let date_clause = window.between_clause();

    let customer_id = gaql::clean_customer_id(args["customer_id"].as_str().unwrap_or(""));
    if customer_id.is_empty() {
        return Err(Error::invalid("missing customer_id"));
    }

    let mut gaql_query = format!(
        "SELECT campaign.id, campaign.name, asset_group.id, asset_group.name, \
         asset_group.status, asset_group.primary_status, asset_group.ad_strength, \
         segments.week, metrics.impressions, metrics.clicks, metrics.cost_micros, \
         metrics.conversions, metrics.conversions_value \
         FROM asset_group WHERE segments.date {date_clause} \
         AND campaign.advertising_channel_type = 'PERFORMANCE_MAX' \
         AND campaign.status != 'REMOVED' \
         AND asset_group.status != 'REMOVED'"
    );
    let (_, campaign_clause) = campaign_filter(args)?;
    if let Some(cid) = &campaign_clause {
        gaql_query.push_str(&format!(" AND campaign.id = {cid}"));
    }
    gaql_query.push_str(" ORDER BY asset_group.id, segments.week");

    let rows = results_from_chunks(&ctx.ads().search_stream(&customer_id, &gaql_query)?)?;

    let mut order: Vec<String> = Vec::new();
    let mut ag_data: HashMap<String, AgWeekly> = HashMap::new();
    for row in &rows {
        let ag = &row["assetGroup"];
        let ag_id = i64_of(&ag["id"]).to_string();
        let week_start = row["segments"]["week"].as_str().unwrap_or("").to_string();
        let entry = ag_data.entry(ag_id.clone()).or_insert_with(|| {
            order.push(ag_id.clone());
            AgWeekly {
                ag_name: ag["name"].as_str().unwrap_or("").to_string(),
                campaign_id: i64_of(&row["campaign"]["id"]).to_string(),
                campaign_name: row["campaign"]["name"].as_str().unwrap_or("").to_string(),
                status: enum_or_null(&ag["status"]),
                primary_status: enum_or_null(&ag["primaryStatus"]),
                ad_strength: enum_or_null(&ag["adStrength"]),
                weeks: BTreeMap::new(),
            }
        });
        let wk = entry.weeks.entry(week_start).or_default();
        let metrics = &row["metrics"];
        wk.impressions += i64_of(&metrics["impressions"]);
        wk.clicks += i64_of(&metrics["clicks"]);
        wk.cost_micros += i64_of(&metrics["costMicros"]);
        wk.conversions += dec_from_json_number(&metrics["conversions"]);
        wk.conversions_value += dec_from_json_number(&metrics["conversionsValue"]);
    }

    let mut asset_groups_out: Vec<Value> = Vec::new();
    for ag_id in &order {
        let data = ag_data.remove(ag_id).expect("id present");
        let weeks_list: Vec<Value> = data
            .weeks
            .iter()
            .map(|(wk, raw)| build_week_entry(raw, wk, &start_date, &end_date))
            .collect::<Result<_, _>>()?;
        let analysis = build_analysis(&weeks_list, 100);
        let mut obj = Map::new();
        obj.insert("asset_group_id".into(), json!(ag_id));
        obj.insert("asset_group_name".into(), json!(data.ag_name));
        obj.insert("campaign_id".into(), json!(data.campaign_id));
        obj.insert("campaign_name".into(), json!(data.campaign_name));
        obj.insert("status".into(), data.status);
        obj.insert("primary_status".into(), data.primary_status);
        obj.insert("ad_strength".into(), data.ad_strength);
        obj.insert("weeks".into(), json!(weeks_list));
        obj.insert("analysis".into(), analysis);
        asset_groups_out.push(Value::Object(obj));
    }
    // stable sort by fatigue priority (EXPIRED first).
    asset_groups_out
        .sort_by_key(|a| fatigue_rank(a["analysis"]["fatigue_signal"].as_str().unwrap_or("")));

    let mut all_weeks: BTreeSet<String> = BTreeSet::new();
    for ag in &asset_groups_out {
        if let Some(weeks) = ag["weeks"].as_array() {
            for w in weeks {
                all_weeks.insert(w["week_start"].as_str().unwrap_or("").to_string());
            }
        }
    }
    let weeks_present: Vec<String> = all_weeks.into_iter().collect();

    let summary = build_summary(&asset_groups_out);

    Ok(json!({
        "customer_id": customer_id,
        "period": {"start": start_date, "end": end_date},
        "weeks": weeks_present,
        "total_asset_groups_analyzed": asset_groups_out.len(),
        "asset_groups": asset_groups_out,
        "summary": summary,
    }))
}

pub fn tools<C: AdsContext>() -> Vec<Tool<C>> {
    vec![
        Tool {
            name: "gads_get_pmax_placements",
            description: "PMax placements (Display/YouTube): sites, apps, videos/channels with served impressions. GOOGLE LIMITATION: the API exposes only the Display/YouTube subset via detail_placement_view; Shopping/Search placements are NOT visible (visibility_note in the result). date_range: Google Ads preset LAST_7_DAYS | LAST_14_DAYS | LAST_30_DAYS | THIS_MONTH | LAST_MONTH | LAST_90_DAYS | TODAY | YESTERDAY | LAST_BUSINESS_WEEK | THIS_WEEK_SUN_TODAY | THIS_WEEK_MON_TODAY | LAST_WEEK_SUN_SAT | LAST_WEEK_MON_SUN (default LAST_30_DAYS); ISO start_date/end_date override it (max 365 days). placement_type optional: WEBSITE | MOBILE_APPLICATION | MOBILE_APP_CATEGORY | YOUTUBE_VIDEO | YOUTUBE_CHANNEL. limit: max placements, sorted by impressions desc (default 100). Returns JSON with placements, totals, breakdown by placement_type and visibility_note.",
            input_schema: || {
                json!({
                    "type": "object",
                    "properties": {
                        "customer_id": { "type": "string", "description": "Account ID without dashes, e.g. 1234567890" },
                        "campaign_id": { "type": ["string", "null"], "description": "A single PMax campaign; omitted = all" },
                        "date_range": { "type": "string", "default": "LAST_30_DAYS" },
                        "placement_type": { "type": ["string", "null"] },
                        "limit": { "type": "integer", "default": 100 },
                        "start_date": { "type": ["string", "null"], "description": "YYYY-MM-DD" },
                        "end_date": { "type": ["string", "null"], "description": "YYYY-MM-DD" }
                    },
                    "required": ["customer_id"]
                })
            },
            handler: placements_handler,
            cap: None,
            row_sink: None,
        },
        Tool {
            name: "gads_get_pmax_asset_group_performance",
            description: "Performance of the asset groups of Performance Max campaigns: impressions, conversions, ad strength, to see which asset group is doing well or badly. campaign_id: a single PMax campaign, omitted = all. date_range: Google Ads preset LAST_7_DAYS | LAST_14_DAYS | LAST_30_DAYS | THIS_MONTH | LAST_MONTH | LAST_90_DAYS | TODAY | YESTERDAY | LAST_BUSINESS_WEEK | THIS_WEEK_SUN_TODAY | THIS_WEEK_MON_TODAY | LAST_WEEK_SUN_SAT | LAST_WEEK_MON_SUN (default LAST_30_DAYS), ignored if start_date/end_date are given (ISO, max 365 days). segment_by_week=true: weekly performance with fatigue signal (NONE/EARLY/MODERATE/SEVERE/EXPIRED/LOW_VOLUME/INSUFFICIENT_DATA) over the same period (default last 30 days). Returns JSON with the list of asset groups and aggregate metrics.",
            input_schema: || {
                json!({
                    "type": "object",
                    "properties": {
                        "customer_id": { "type": "string", "description": "Account ID without dashes, e.g. 1234567890" },
                        "campaign_id": { "type": ["string", "null"], "description": "A single PMax campaign; omitted = all" },
                        "date_range": { "type": "string", "default": "LAST_30_DAYS" },
                        "start_date": { "type": ["string", "null"], "description": "YYYY-MM-DD" },
                        "end_date": { "type": ["string", "null"], "description": "YYYY-MM-DD" },
                        "segment_by_week": { "type": "boolean", "default": false }
                    },
                    "required": ["customer_id"]
                })
            },
            handler: asset_groups_handler,
            cap: None,
            row_sink: Some(RowSink::export_only("asset_groups", "pmax-asset-groups", "pmax-asset-groups")),
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::AdsTransport;
    use crate::Context;
    use std::sync::{Arc, Mutex};

    /// Fixed-body stub that records the GAQL texts sent.
    struct Stub(Value, Mutex<Vec<String>>);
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

    fn ctx(body: Value) -> (Context, Arc<Stub>) {
        let stub = Arc::new(Stub(body, Mutex::new(vec![])));
        let mut c = Context::new(stub.clone());
        c.today = Arc::new(|| chrono::NaiveDate::from_ymd_opt(2026, 8, 18).unwrap());
        (c, stub)
    }

    fn chunks(rows: Vec<Value>) -> Value {
        json!([{ "results": rows }])
    }

    fn placement_row(ptype: Option<&str>, imp: &str, clk: &str, cost: &str, conv: f64) -> Value {
        let mut dp = json!({
            "placement": "site.com",
            "displayName": "Site",
            "targetUrl": "http://site.com",
        });
        if let Some(t) = ptype {
            dp["placementType"] = json!(t);
        }
        json!({
            "campaign": { "id": "111", "name": "PMax IT",
                          "advertisingChannelType": "PERFORMANCE_MAX" },
            "detailPlacementView": dp,
            "metrics": { "impressions": imp, "clicks": clk, "costMicros": cost,
                          "conversions": conv, "conversionsValue": 100.005 }
        })
    }

    #[test]
    fn placements_shape_totals_and_by_type() {
        let (c, _) = ctx(chunks(vec![
            placement_row(Some("WEBSITE"), "100", "10", "1234567", 2.345),
            placement_row(None, "50", "5", "1000000", 0.0),
        ]));
        let out = placements_handler(&c, &json!({"customer_id": "123-456-7890"})).unwrap();
        assert_eq!(out["customer_id"], "1234567890");
        assert_eq!(out["campaign_id"], Value::Null);
        assert_eq!(out["date_range"], "LAST_30_DAYS");
        assert_eq!(out["placement_type_filter"], Value::Null);
        assert_eq!(out["placement_count"], 2);
        assert_eq!(
            out["visibility_note"].as_str().unwrap(),
            PMAX_VISIBILITY_NOTE
        );
        // outer key order is part of the output contract
        let keys: Vec<&String> = out.as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            [
                "customer_id",
                "campaign_id",
                "date_range",
                "placement_type_filter",
                "placement_count",
                "totals",
                "by_type",
                "placements",
                "visibility_note"
            ]
        );
        // placement row: keys + quantizations
        let p = &out["placements"][0];
        let pkeys: Vec<&String> = p.as_object().unwrap().keys().collect();
        assert_eq!(
            pkeys,
            [
                "campaign_id",
                "campaign_name",
                "placement",
                "display_name",
                "target_url",
                "placement_type",
                "impressions",
                "clicks",
                "cost",
                "conversions",
                "conversions_value"
            ]
        );
        assert_eq!(p["campaign_id"], "111");
        assert_eq!(p["placement_type"], "WEBSITE");
        assert_eq!(p["cost"], 1.23); // 1.234567 → HALF_EVEN 2dp
        assert_eq!(p["conversions"], 2.34); // 2.345 → half-even → 2.34
        assert_eq!(p["conversions_value"], 100.0); // 100.005 → 100.00
                                                   // missing enum → null
        assert_eq!(out["placements"][1]["placement_type"], Value::Null);
        // totals
        assert_eq!(out["totals"]["impressions"], 150);
        assert_eq!(out["totals"]["clicks"], 15);
        assert_eq!(out["totals"]["cost"], 2.23);
        assert_eq!(out["totals"]["conversions"], 2.34);
        assert_eq!(out["totals"]["conversions_value"], 200.0);
        // by_type in order of first occurrence, null → UNKNOWN
        let bt_keys: Vec<&String> = out["by_type"].as_object().unwrap().keys().collect();
        assert_eq!(bt_keys, ["WEBSITE", "UNKNOWN"]);
        assert_eq!(
            out["by_type"]["WEBSITE"],
            json!({"count": 1, "impressions": 100, "clicks": 10, "cost": 1.23})
        );
        assert_eq!(
            out["by_type"]["UNKNOWN"],
            json!({"count": 1, "impressions": 50, "clicks": 5, "cost": 1.0})
        );
    }

    #[test]
    fn placements_empty_totals_integer() {
        // quirk: the rounded sum of an empty list is the integer 0 → JSON "0", not "0.0"
        let (c, _) = ctx(chunks(vec![]));
        let out = placements_handler(&c, &json!({"customer_id": "1"})).unwrap();
        assert_eq!(out["placement_count"], 0);
        assert!(out["totals"]["cost"].is_i64());
        assert!(out["totals"]["conversions"].is_i64());
        assert!(out["totals"]["conversions_value"].is_i64());
        assert_eq!(out["by_type"], json!({}));
    }

    #[test]
    fn placements_filters_in_gaql_and_normalization() {
        let (c, stub) = ctx(chunks(vec![]));
        let out = placements_handler(
            &c,
            &json!({"customer_id": "1", "campaign_id": "12-34",
                     "placement_type": " website ", "limit": 40}),
        )
        .unwrap();
        assert_eq!(out["campaign_id"], "1234");
        assert_eq!(out["placement_type_filter"], "WEBSITE");
        let gaql_sent = stub.1.lock().unwrap()[0].clone();
        assert!(gaql_sent.contains("AND campaign.id = 1234"));
        assert!(gaql_sent.contains("AND detail_placement_view.placement_type = 'WEBSITE'"));
        assert!(gaql_sent.ends_with("ORDER BY metrics.impressions DESC LIMIT 40"));
        assert!(gaql_sent.contains("segments.date DURING LAST_30_DAYS"));
    }

    #[test]
    fn placements_placement_type_invalid() {
        let (c, _) = ctx(chunks(vec![]));
        let err = placements_handler(&c, &json!({"customer_id": "1", "placement_type": "BANNER"}))
            .unwrap_err();
        assert_eq!(
            err,
            "invalid placement_type: 'BANNER'. Allowed values: MOBILE_APPLICATION, \
             MOBILE_APP_CATEGORY, WEBSITE, YOUTUBE_CHANNEL, YOUTUBE_VIDEO"
        );
    }

    fn ag_row(ag_id: &str, imp: &str, cost: &str, conv: f64, val: f64, with_enums: bool) -> Value {
        let mut ag = json!({ "id": ag_id, "name": format!("AG{ag_id}") });
        if with_enums {
            ag["status"] = json!("ENABLED");
            ag["primaryStatus"] = json!("ELIGIBLE");
            ag["adStrength"] = json!("GOOD");
        }
        json!({
            "campaign": { "id": "111", "name": "PMax IT" },
            "assetGroup": ag,
            "metrics": { "impressions": imp, "clicks": "10", "costMicros": cost,
                          "conversions": conv, "conversionsValue": val }
        })
    }

    #[test]
    fn asset_group_aggregation_sort_and_shape_compact() {
        let (c, stub) = ctx(chunks(vec![
            ag_row("10", "100", "1000000", 1.2, 10.5, true),
            ag_row("10", "50", "500000", 0.3, 4.5, true),
            ag_row("20", "500", "2000000", 0.0, 0.0, false),
        ]));
        let out = asset_groups_handler(&c, &json!({"customer_id": "1"})).unwrap();
        assert_eq!(out["campaign_id"], Value::Null);
        assert_eq!(out["date_range"], "LAST_30_DAYS");
        assert_eq!(out["asset_group_count"], 2);
        // sorted by imp desc: ag20 (500) before ag10 (150)
        let first = &out["asset_groups"][0];
        let second = &out["asset_groups"][1];
        assert_eq!(first["ag_id"], "20");
        assert_eq!(first["status"], Value::Null); // missing enum → null
        assert_eq!(first["ad_strength"], Value::Null);
        assert_eq!(second["ag_id"], "10");
        assert_eq!(second["imp"], 150);
        assert_eq!(second["clk"], 20);
        assert_eq!(second["cost"], 1.5);
        assert_eq!(second["conv"], 1.5);
        assert_eq!(second["val"], 15.0);
        assert_eq!(second["status"], "ENABLED");
        assert_eq!(second["ad_strength"], "GOOD");
        // compact shape: short keys, NO primary_status
        let keys: Vec<&String> = second.as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            [
                "ag_id",
                "ag_name",
                "campaign_id",
                "campaign_name",
                "status",
                "ad_strength",
                "imp",
                "clk",
                "cost",
                "conv",
                "val"
            ]
        );
        let gaql_sent = stub.1.lock().unwrap()[0].clone();
        assert!(gaql_sent.ends_with("ORDER BY metrics.impressions DESC"));
        assert!(!gaql_sent.contains("LIMIT"));
    }

    #[test]
    fn asset_group_campaign_filter() {
        let (c, stub) = ctx(chunks(vec![]));
        let out =
            asset_groups_handler(&c, &json!({"customer_id": "1", "campaign_id": "11-1"})).unwrap();
        assert_eq!(out["campaign_id"], "111");
        assert!(stub.1.lock().unwrap()[0].contains("AND campaign.id = 111"));
    }

    fn weekly_row(ag_id: &str, week: &str, imp: &str, clk: &str, cost: &str, conv: f64) -> Value {
        json!({
            "campaign": { "id": "111", "name": "PMax IT" },
            "assetGroup": { "id": ag_id, "name": format!("AG{ag_id}"),
                             "status": "ENABLED", "adStrength": "GOOD" },
            "segments": { "week": week },
            "metrics": { "impressions": imp, "clicks": clk, "costMicros": cost,
                          "conversions": conv, "conversionsValue": conv * 10.0 }
        })
    }

    #[test]
    fn weekly_fatigue_severe_low_volume_and_summary() {
        // today 2026-08-18 → LAST_30_DAYS = 2026-07-19..2026-08-17
        let (c, stub) = ctx(chunks(vec![
            weekly_row("10", "2026-07-20", "1000", "100", "10000000", 10.0),
            weekly_row("10", "2026-07-27", "1000", "50", "10000000", 10.0),
            weekly_row("20", "2026-07-20", "50", "5", "1000000", 0.0),
            weekly_row("20", "2026-08-17", "30", "3", "0", 0.0),
        ]));
        let out = asset_groups_handler(&c, &json!({"customer_id": "1", "segment_by_week": true}))
            .unwrap();
        // outer shape of the weekly output (no top-level campaign_id)
        let keys: Vec<&String> = out.as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            [
                "customer_id",
                "period",
                "weeks",
                "total_asset_groups_analyzed",
                "asset_groups",
                "summary"
            ]
        );
        assert_eq!(
            out["period"],
            json!({"start": "2026-07-19", "end": "2026-08-17"})
        );
        assert_eq!(
            out["weeks"],
            json!(["2026-07-20", "2026-07-27", "2026-08-17"])
        );
        assert_eq!(out["total_asset_groups_analyzed"], 2);
        let gaql_sent = stub.1.lock().unwrap()[0].clone();
        assert!(gaql_sent.contains("BETWEEN '2026-07-19' AND '2026-08-17'"));
        assert!(gaql_sent.ends_with("ORDER BY asset_group.id, segments.week"));

        // sorted by fatigue: SEVERE (ag10) before LOW_VOLUME (ag20)
        let ag10 = &out["asset_groups"][0];
        assert_eq!(ag10["asset_group_id"], "10");
        assert_eq!(ag10["primary_status"], Value::Null);
        let w1 = &ag10["weeks"][0];
        assert_eq!(w1["week_start"], "2026-07-20");
        assert_eq!(w1["ctr_pct"], 10.0);
        assert_eq!(w1["avg_cpc"], 0.1);
        assert_eq!(w1["cost"], 10.0);
        assert_eq!(w1["cpa"], 1.0);
        assert_eq!(w1["roas"], 10.0);
        assert!(w1.get("partial_week").is_none());
        let an = &ag10["analysis"];
        assert_eq!(an["weeks_with_data"], 2);
        assert_eq!(an["total_impressions"], 2000);
        assert_eq!(an["total_cost"], 20.0);
        assert_eq!(an["total_conversions"], 20.0);
        assert_eq!(an["ctr_w1_pct"], 10.0);
        assert_eq!(an["ctr_w4_pct"], 5.0);
        assert_eq!(an["ctr_delta_pct"], -50.0);
        assert_eq!(an["conv_delta_pct"], 0.0);
        assert_eq!(an["fatigue_signal"], "SEVERE");
        assert_eq!(an["recommendation"], "REFRESH");
        assert_eq!(
            an["fatigue_reason"],
            "CTR -50% W1→W2: 10.0%→5.0%, conversions stable"
        );

        let ag20 = &out["asset_groups"][1];
        assert_eq!(ag20["analysis"]["fatigue_signal"], "LOW_VOLUME");
        assert_eq!(ag20["analysis"]["recommendation"], "KEEP");
        assert_eq!(
            ag20["analysis"]["fatigue_reason"],
            "Max 50 impressions/week (threshold: 100)"
        );
        // week 2026-08-17: only 1 day in the range → partial
        assert_eq!(ag20["weeks"][1]["partial_week"], true);

        let summary = &out["summary"];
        let bf_keys: Vec<&String> = summary["by_fatigue"].as_object().unwrap().keys().collect();
        assert_eq!(
            bf_keys,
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
        assert_eq!(summary["by_fatigue"]["SEVERE"], 1);
        assert_eq!(summary["by_fatigue"]["LOW_VOLUME"], 1);
        assert_eq!(summary["by_recommendation"]["REFRESH"], 1);
        assert_eq!(summary["by_recommendation"]["KEEP"], 1);
        assert_eq!(summary["ads_needing_attention"], 1);
        assert_eq!(summary["top_fatigued"].as_array().unwrap().len(), 1);
        let top = &summary["top_fatigued"][0];
        assert_eq!(top["ad_id"], "10");
        assert_eq!(top["ad_name"], "AG10");
        assert_eq!(top["adgroup_name"], "");
        assert_eq!(top["ctr_delta_pct"], -50.0);
    }

    #[test]
    fn weekly_start_after_end() {
        let (c, _) = ctx(chunks(vec![]));
        let err = asset_groups_handler(
            &c,
            &json!({"customer_id": "1", "segment_by_week": true,
                     "start_date": "2026-08-10", "end_date": "2026-08-01"}),
        )
        .unwrap_err();
        assert_eq!(
            err,
            "start_date (2026-08-10) must be <= end_date (2026-08-01)."
        );
    }

    #[test]
    fn weekly_date_not_iso() {
        let (c, _) = ctx(chunks(vec![]));
        let err = asset_groups_handler(
            &c,
            &json!({"customer_id": "1", "segment_by_week": true,
                     "start_date": "01/08/2026", "end_date": "2026-08-10"}),
        )
        .unwrap_err();
        assert_eq!(
            err,
            "invalid start_date: '01/08/2026'. Expected format 'YYYY-MM-DD'."
        );
    }

    #[test]
    fn weekly_a_single_bound_is_an_error() {
        // the weekly branch uses the shared validation: both bounds or neither
        let (c, _) = ctx(chunks(vec![]));
        let err = asset_groups_handler(
            &c,
            &json!({"customer_id": "1", "segment_by_week": true,
                     "end_date": "2026-08-10"}),
        )
        .unwrap_err();
        assert_eq!(
            err,
            "start_date and end_date must be given both or neither."
        );
    }

    #[test]
    fn weekly_preset_new_and_range_custom() {
        // today 2026-08-18 (Tuesday): LAST_WEEK_MON_SUN = 10/08..16/08
        let (c, stub) = ctx(chunks(vec![]));
        let out = asset_groups_handler(
            &c,
            &json!({"customer_id": "1", "segment_by_week": true,
                     "date_range": "LAST_WEEK_MON_SUN"}),
        )
        .unwrap();
        assert_eq!(
            out["period"],
            json!({"start": "2026-08-10", "end": "2026-08-16"})
        );
        assert!(stub.1.lock().unwrap()[0].contains("BETWEEN '2026-08-10' AND '2026-08-16'"));

        let (c, stub) = ctx(chunks(vec![]));
        asset_groups_handler(
            &c,
            &json!({"customer_id": "1", "segment_by_week": true,
                     "start_date": "2026-06-01", "end_date": "2026-06-30"}),
        )
        .unwrap();
        assert!(stub.1.lock().unwrap()[0].contains("BETWEEN '2026-06-01' AND '2026-06-30'"));
    }

    #[test]
    fn aggregate_preset_new_and_range_custom() {
        let (c, stub) = ctx(chunks(vec![]));
        let out = asset_groups_handler(&c, &json!({"customer_id": "1", "date_range": "yesterday"}))
            .unwrap();
        assert_eq!(out["date_range"], "YESTERDAY");
        assert!(stub.1.lock().unwrap()[0].contains("segments.date DURING YESTERDAY"));

        let (c, stub) = ctx(chunks(vec![]));
        let out = placements_handler(
            &c,
            &json!({"customer_id": "1", "start_date": "2026-08-01", "end_date": "2026-08-10"}),
        )
        .unwrap();
        assert_eq!(out["date_range"], "2026-08-01_to_2026-08-10");
        assert!(stub.1.lock().unwrap()[0]
            .contains("segments.date BETWEEN '2026-08-01' AND '2026-08-10'"));
    }
}
