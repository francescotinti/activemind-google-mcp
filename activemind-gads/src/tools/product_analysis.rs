//! Bidding configuration and multi-timeframe product analysis:
//! `gads_get_campaign_bidding_info`, `gads_get_product_group_performance_multiframe`,
//! `gads_get_product_performance_multiframe`.
//!
//! Behaviours worth knowing (several are kept for output compatibility):
//! - **Compact only**: timeframe metrics are always the base ones (no roas/cpa per timeframe).
//! - **Conversions accumulate in f64** (not decimals, unlike other modules), then are rounded to 2
//!   decimals half-even on the true binary value (`round2_f64`).
//! - **Numeric enums in labels**: labels embed the NUMERIC value of the proto enum
//!   (`ProductTypeLevel`: UNKNOWN=1, LEVEL1=7 … LEVEL5=11 → "Shoes (L8)" for LEVEL2;
//!   `ProductCustomAttributeIndex`: INDEX0=7 … INDEX4=11 → "(attr7)"). REST returns the name
//!   ("LEVEL2"), mapped here to the number. A missing or UNSPECIFIED (0) enum gives a label with no
//!   suffix.
//! - **Shopping node order**: first occurrence. The same holds for the order of the float sums of
//!   `group_conv_rates`/`total_cost_30d` over Shopping nodes.
//! - **Shopping node metadata is overwritten**: label/cpc come from the LAST timeframe in which the
//!   node appears (first row of that frame). In the product tool `items_meta` is first-seen
//!   instead.
//! - **Key order of `timeframes` per node/item**: order of appearance in the frames, then the
//!   missing ones appended (a node seen only at 365d has "365d" before "7d").
//! - **campaign_type ≠ "SHOPPING"** (after uppercasing) → ALWAYS the PMax branch, with output
//!   `campaign_type: "PERFORMANCE_MAX"` whatever the input.
//! - **`segment_dimension` does not change the PMax GAQL**: the query is the same for every
//!   dimension; CUSTOM_LABEL_0 is not selected → the key is always "(unclassified)".
//! - **MARGINAL swallows zero-cost products**: `cost_share (0) < marginal_cost_pct` →
//!   INVISIBLE/COST_NO_CONV are reachable only with `marginal_cost_pct <= 0` or cost_share ≥
//!   threshold.
//! - **Trend "INVISIBLE" is effectively unreachable** with the 5 default frames (`total_imp >= 50`
//!   ⇒ `max_imp >= 10`): it needs ≥6 timeframes. The branch is kept.
//! - **Dates**: end = YESTERDAY (`ctx.today - 1`), start = yesterday − (n−1). Never the system
//!   clock directly: `ctx.today` is injectable.
//! - **Numeric IDs** (adgroup_id/campaign_id/campaign_ids) are checked with `gaql::numeric_id`
//!   before they go into the GAQL; item_ids/brand/product_type go through `escape_gaql_string`.
//!   Empty strings → filter omitted.
//! - **`adgroup_id` of the product tool**: accepted and IGNORED (never in the query or in the
//!   output), kept for output compatibility.
//! - **limit default 300**.
//! - **campaign_totals**: sums are rounded to 2 decimals, then re-quantized to 2 decimals
//!   (`dec_from_f64(round2_f64(x))`).
//! - **Portfolio GAQL `IN (…)`** (bidding_info): ids in first-occurrence order.
//! - **Errors**: bidding_info propagates (`Err`); the multiframe tools are fault-tolerant per
//!   timeframe → `timeframe_errors[tf] = error_shape(...)` + `partial_results`.

use activemind_utils::Error;
use std::collections::hash_map::Entry;
use std::collections::HashMap;

use crate::gaql;
use crate::metrics::{
    dec_from_json_number, i64_of, micros_to_decimal, quantize2_f64, round4_f64, safe_divide,
};
use crate::transport::results_from_chunks;
use chrono::{Duration, NaiveDate};
use rust_decimal::Decimal;
use serde_json::{json, Map, Value};

use activemind_utils::tool::Tool;

use crate::AdsContext;

// ── Numeric helpers ─────────────────────────────────────────────

use activemind_utils::pyish::round2_f64;

/// Decimal from the shortest decimal representation of an accumulated f64 (ryu).
fn dec_from_f64(x: f64) -> Decimal {
    dec_from_json_number(&Value::from(x))
}

/// Reads a REST field as f64 (JSON double or, defensively, a string).
fn f64_of(v: &Value) -> f64 {
    match v {
        Value::Number(n) => n.as_f64().unwrap_or(0.0),
        Value::String(s) => s.parse().unwrap_or(0.0),
        _ => 0.0,
    }
}

/// Escapes a GAQL string literal (backslashes first, then apostrophes).
fn escape_gaql_string(value: &str) -> String {
    value.replace('\\', "\\\\").replace('\'', "\\'")
}

/// Non-empty string (an empty string counts as missing).
fn nonempty(v: &Value) -> Option<&str> {
    v.as_str().filter(|s| !s.is_empty())
}

// ══════════════════════════════════════════════════════════════════
// gads_get_campaign_bidding_info
// ══════════════════════════════════════════════════════════════════

/// The campaigns query, sent untrimmed (with its leading and trailing newline).
const GAQL_CAMPAIGNS: &str = "
    SELECT
        campaign.id,
        campaign.name,
        campaign.status,
        campaign.advertising_channel_type,
        campaign.bidding_strategy_type,
        campaign.bidding_strategy,
        campaign.manual_cpc.enhanced_cpc_enabled,
        campaign.maximize_conversions.target_cpa_micros,
        campaign.maximize_conversion_value.target_roas,
        campaign.target_cpa.target_cpa_micros,
        campaign.target_cpa.cpc_bid_ceiling_micros,
        campaign.target_cpa.cpc_bid_floor_micros,
        campaign.target_roas.target_roas,
        campaign.target_roas.cpc_bid_ceiling_micros,
        campaign.target_roas.cpc_bid_floor_micros,
        campaign.target_spend.cpc_bid_ceiling_micros
    FROM campaign
    WHERE campaign.advertising_channel_type IN ('SHOPPING', 'PERFORMANCE_MAX')
      AND campaign.status != 'REMOVED'
";

/// The portfolio strategies query for the given ids (sent untrimmed).
fn gaql_portfolio_strategies(ids_list: &str) -> String {
    format!(
        "
    SELECT
        bidding_strategy.id,
        bidding_strategy.name,
        bidding_strategy.type,
        bidding_strategy.maximize_conversions.target_cpa_micros,
        bidding_strategy.maximize_conversions.cpc_bid_ceiling_micros,
        bidding_strategy.maximize_conversions.cpc_bid_floor_micros,
        bidding_strategy.maximize_conversion_value.target_roas,
        bidding_strategy.maximize_conversion_value.cpc_bid_ceiling_micros,
        bidding_strategy.maximize_conversion_value.cpc_bid_floor_micros,
        bidding_strategy.target_cpa.target_cpa_micros,
        bidding_strategy.target_cpa.cpc_bid_ceiling_micros,
        bidding_strategy.target_cpa.cpc_bid_floor_micros,
        bidding_strategy.target_roas.target_roas,
        bidding_strategy.target_roas.cpc_bid_ceiling_micros,
        bidding_strategy.target_roas.cpc_bid_floor_micros,
        bidding_strategy.target_spend.cpc_bid_ceiling_micros
    FROM bidding_strategy
    WHERE bidding_strategy.id IN ({ids_list})
"
    )
}

/// 0/missing → None, otherwise EUR quantized to 2 decimals.
fn micros_or_none(v: &Value) -> Option<f64> {
    let micros = i64_of(v);
    if micros == 0 {
        return None;
    }
    Some(quantize2_f64(micros_to_decimal(micros)))
}

/// 0.0/missing → None, otherwise the ROAS rounded to 4 decimals.
fn roas_or_none(v: &Value) -> Option<f64> {
    let roas = f64_of(v);
    if roas == 0.0 {
        return None;
    }
    Some(round4_f64(roas))
}

/// Last segment of the resource name as an integer; None if empty or not parsable.
fn extract_portfolio_id(resource_name: &str) -> Option<i64> {
    if resource_name.is_empty() {
        return None;
    }
    resource_name
        .rsplit('/')
        .next()
        .and_then(|s| s.trim().parse::<i64>().ok())
}

struct PortfolioInfo {
    name: String,
    strategy_type: String,
    target_cpa: Option<f64>,
    target_roas: Option<f64>,
    cpc_ceiling: Option<f64>,
    cpc_floor: Option<f64>,
}

/// Formats a portfolio strategy (REST `biddingStrategy` row).
fn format_portfolio(row: &Value) -> (i64, PortfolioInfo) {
    let bs = &row["biddingStrategy"];
    let strategy_type = bs["type"].as_str().unwrap_or("UNSPECIFIED").to_string();

    let mut target_cpa = None;
    let mut target_roas = None;
    let mut cpc_ceiling = None;
    let mut cpc_floor = None;

    match strategy_type.as_str() {
        "MAXIMIZE_CONVERSIONS" => {
            target_cpa = micros_or_none(&bs["maximizeConversions"]["targetCpaMicros"]);
            cpc_ceiling = micros_or_none(&bs["maximizeConversions"]["cpcBidCeilingMicros"]);
            cpc_floor = micros_or_none(&bs["maximizeConversions"]["cpcBidFloorMicros"]);
        }
        "MAXIMIZE_CONVERSION_VALUE" => {
            target_roas = roas_or_none(&bs["maximizeConversionValue"]["targetRoas"]);
            cpc_ceiling = micros_or_none(&bs["maximizeConversionValue"]["cpcBidCeilingMicros"]);
            cpc_floor = micros_or_none(&bs["maximizeConversionValue"]["cpcBidFloorMicros"]);
        }
        "TARGET_CPA" => {
            target_cpa = micros_or_none(&bs["targetCpa"]["targetCpaMicros"]);
            cpc_ceiling = micros_or_none(&bs["targetCpa"]["cpcBidCeilingMicros"]);
            cpc_floor = micros_or_none(&bs["targetCpa"]["cpcBidFloorMicros"]);
        }
        "TARGET_ROAS" => {
            target_roas = roas_or_none(&bs["targetRoas"]["targetRoas"]);
            cpc_ceiling = micros_or_none(&bs["targetRoas"]["cpcBidCeilingMicros"]);
            cpc_floor = micros_or_none(&bs["targetRoas"]["cpcBidFloorMicros"]);
        }
        "TARGET_SPEND" => {
            // "Maximize Clicks": the CPC limit is the only configurable lever
            cpc_ceiling = micros_or_none(&bs["targetSpend"]["cpcBidCeilingMicros"]);
        }
        _ => {}
    }

    (
        i64_of(&bs["id"]),
        PortfolioInfo {
            name: bs["name"].as_str().unwrap_or("").to_string(),
            strategy_type,
            target_cpa,
            target_roas,
            cpc_ceiling,
            cpc_floor,
        },
    )
}

/// Formats a campaign (key order kept for output compatibility).
fn format_campaign(row: &Value, portfolio_lookup: &HashMap<i64, PortfolioInfo>) -> Value {
    let c = &row["campaign"];

    let campaign_id = i64_of(&c["id"]).to_string();
    let campaign_name = c["name"].as_str().unwrap_or("");
    let channel_type = c["advertisingChannelType"]
        .as_str()
        .unwrap_or("UNSPECIFIED");
    let bidding_strategy_type = c["biddingStrategyType"].as_str().unwrap_or("UNSPECIFIED");

    let portfolio_resource = c["biddingStrategy"].as_str().unwrap_or("");
    let portfolio_id = extract_portfolio_id(portfolio_resource);
    let is_portfolio = portfolio_id.is_some();
    let portfolio = portfolio_id.and_then(|pid| portfolio_lookup.get(&pid));

    let portfolio_name: Option<&str> = portfolio.map(|p| p.name.as_str());

    let bidding_type = if is_portfolio {
        let base_type = portfolio.map_or(bidding_strategy_type, |p| p.strategy_type.as_str());
        format!("PORTFOLIO_{base_type}")
    } else {
        bidding_strategy_type.to_string()
    };

    let mut enhanced_cpc: Option<bool> = None;
    let mut target_cpa: Option<f64> = None;
    let mut target_roas: Option<f64> = None;
    let mut cpc_ceiling: Option<f64> = None;
    let mut cpc_floor: Option<f64> = None;

    if let Some(p) = portfolio {
        target_cpa = p.target_cpa;
        target_roas = p.target_roas;
        cpc_ceiling = p.cpc_ceiling;
        cpc_floor = p.cpc_floor;
    } else if !is_portfolio {
        // Standard (non-portfolio) strategy
        match bidding_strategy_type {
            "MANUAL_CPC" => {
                enhanced_cpc = Some(
                    c["manualCpc"]["enhancedCpcEnabled"]
                        .as_bool()
                        .unwrap_or(false),
                );
            }
            "MAXIMIZE_CONVERSIONS" => {
                target_cpa = micros_or_none(&c["maximizeConversions"]["targetCpaMicros"]);
            }
            "MAXIMIZE_CONVERSION_VALUE" => {
                target_roas = roas_or_none(&c["maximizeConversionValue"]["targetRoas"]);
            }
            "TARGET_CPA" => {
                target_cpa = micros_or_none(&c["targetCpa"]["targetCpaMicros"]);
                cpc_ceiling = micros_or_none(&c["targetCpa"]["cpcBidCeilingMicros"]);
                cpc_floor = micros_or_none(&c["targetCpa"]["cpcBidFloorMicros"]);
            }
            "TARGET_ROAS" => {
                target_roas = roas_or_none(&c["targetRoas"]["targetRoas"]);
                cpc_ceiling = micros_or_none(&c["targetRoas"]["cpcBidCeilingMicros"]);
                cpc_floor = micros_or_none(&c["targetRoas"]["cpcBidFloorMicros"]);
            }
            "TARGET_SPEND" => {
                // "Maximize Clicks": only cpc_bid_ceiling_micros is relevant
                cpc_ceiling = micros_or_none(&c["targetSpend"]["cpcBidCeilingMicros"]);
            }
            _ => {}
        }
    }
    // is_portfolio but id missing from the lookup: all targets stay None (this case does NOT fall
    // into the standard-strategy branch).

    let mut out = Map::new();
    out.insert("campaign_id".into(), json!(campaign_id));
    out.insert("campaign_name".into(), json!(campaign_name));
    out.insert("campaign_type".into(), json!(channel_type));
    out.insert("bidding_type".into(), json!(bidding_type));
    out.insert("is_portfolio".into(), json!(is_portfolio));
    out.insert("portfolio_name".into(), json!(portfolio_name));
    out.insert("enhanced_cpc".into(), json!(enhanced_cpc));
    out.insert("target_cpa".into(), json!(target_cpa));
    out.insert("target_roas".into(), json!(target_roas));
    out.insert("cpc_ceiling".into(), json!(cpc_ceiling));
    out.insert("cpc_floor".into(), json!(cpc_floor));
    Value::Object(out)
}

/// Lenient coercion of a list of strings (numbers → to_string).
fn string_list(v: &Value) -> Option<Vec<String>> {
    v.as_array().map(|a| {
        a.iter()
            .map(|x| match x {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            })
            .collect()
    })
}

fn handler_bidding_info<C: AdsContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    let customer_id = gaql::clean_customer_id(args["customer_id"].as_str().unwrap_or(""));
    let campaign_ids = string_list(&args["campaign_ids"]).unwrap_or_default();
    let campaign_status = args["campaign_status"].as_str().unwrap_or("ENABLED");

    let mut query = GAQL_CAMPAIGNS.to_string();
    if campaign_status == "ENABLED" {
        query.push_str(&format!("\n      AND {}", ctx.live_campaign_clause()));
    } else {
        query.push_str("\n      AND campaign.status IN ('ENABLED', 'PAUSED')");
    }
    if !campaign_ids.is_empty() {
        let ids_str = campaign_ids
            .iter()
            .map(|id| gaql::numeric_id(id, "campaign_ids"))
            .collect::<Result<Vec<_>, _>>()?
            .join(", ");
        query.push_str(&format!("\n      AND campaign.id IN ({ids_str})"));
    }

    let raw_rows = results_from_chunks(&ctx.ads().search_stream(&customer_id, &query)?)?;

    // Collect portfolio IDs (deduplicated, in first-occurrence order; the order only affects the
    // GAQL text).
    let mut portfolio_ids: Vec<i64> = Vec::new();
    for row in &raw_rows {
        if let Some(pid) =
            extract_portfolio_id(row["campaign"]["biddingStrategy"].as_str().unwrap_or(""))
        {
            if !portfolio_ids.contains(&pid) {
                portfolio_ids.push(pid);
            }
        }
    }

    // Second query for the portfolio strategies (only if there are any)
    let mut portfolio_lookup: HashMap<i64, PortfolioInfo> = HashMap::new();
    if !portfolio_ids.is_empty() {
        let ids_list = portfolio_ids
            .iter()
            .map(std::string::ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        let portfolio_query = gaql_portfolio_strategies(&ids_list);
        let portfolio_rows =
            results_from_chunks(&ctx.ads().search_stream(&customer_id, &portfolio_query)?)?;
        for prow in &portfolio_rows {
            let (pid, pdata) = format_portfolio(prow);
            portfolio_lookup.insert(pid, pdata);
        }
    }

    let campaigns: Vec<Value> = raw_rows
        .iter()
        .map(|row| format_campaign(row, &portfolio_lookup))
        .collect();

    Ok(json!({
        "customer_id": customer_id,
        "campaigns_count": campaigns.len(),
        "campaigns": campaigns,
    }))
}

// ══════════════════════════════════════════════════════════════════
// Shared multiframe infrastructure
// ══════════════════════════════════════════════════════════════════

const DEFAULT_TIMEFRAMES: [i64; 5] = [7, 30, 90, 180, 365];

/// Timeframe dates: end = yesterday, start = yesterday − (n−1).
fn timeframe_dates(n_days: i64, today: NaiveDate) -> (String, String) {
    let yesterday = today - Duration::days(1);
    let start = yesterday - Duration::days(n_days - 1);
    (start.to_string(), yesterday.to_string())
}

fn tf_key(n: i64) -> String {
    format!("{n}d")
}

/// The given timeframes, or the defaults when the list is missing or empty.
fn parse_timeframes(v: &Value) -> Vec<i64> {
    let list: Vec<i64> = v
        .as_array()
        .map(|a| a.iter().map(i64_of).collect())
        .unwrap_or_default();
    if list.is_empty() {
        DEFAULT_TIMEFRAMES.to_vec()
    } else {
        list
    }
}

/// Accumulator per (node|item, timeframe); conversions in f64.
#[derive(Default)]
struct TfAgg {
    impressions: i64,
    clicks: i64,
    cost_micros: i64,
    conversions: f64,
    conv_value: f64,
}

impl TfAgg {
    fn add(&mut self, metrics: &Value) {
        self.impressions += i64_of(&metrics["impressions"]);
        self.clicks += i64_of(&metrics["clicks"]);
        self.cost_micros += i64_of(&metrics["costMicros"]);
        self.conversions += f64_of(&metrics["conversions"]);
        self.conv_value += f64_of(&metrics["conversionsValue"]);
    }
}

/// Compact metrics of a timeframe.
fn build_tf_metrics(agg: &TfAgg) -> Value {
    let mut m = Map::new();
    m.insert("impressions".into(), json!(agg.impressions));
    m.insert("clicks".into(), json!(agg.clicks));
    m.insert(
        "cost".into(),
        json!(quantize2_f64(micros_to_decimal(agg.cost_micros))),
    );
    m.insert("conversions".into(), json!(round2_f64(agg.conversions)));
    m.insert("conv_value".into(), json!(round2_f64(agg.conv_value)));
    Value::Object(m)
}

/// Zeroed compact metrics of a timeframe.
fn empty_tf_metrics() -> Value {
    let mut m = Map::new();
    m.insert("impressions".into(), json!(0));
    m.insert("clicks".into(), json!(0));
    m.insert("cost".into(), json!(0.0));
    m.insert("conversions".into(), json!(0.0));
    m.insert("conv_value".into(), json!(0.0));
    Value::Object(m)
}

fn tf_field_f64(tf_data: &Map<String, Value>, key: &str, field: &str) -> f64 {
    tf_data
        .get(key)
        .and_then(|tf| tf[field].as_f64())
        .unwrap_or(0.0)
}

fn tf_field_i64(tf_data: &Map<String, Value>, key: &str, field: &str) -> i64 {
    tf_data
        .get(key)
        .and_then(|tf| tf[field].as_i64())
        .unwrap_or(0)
}

/// Trend classification (the order of the checks matters).
fn calc_trend(tf_data: &Map<String, Value>, tf_list: &[i64]) -> &'static str {
    let daily_conv = |n: i64| -> Option<f64> {
        let key = tf_key(n);
        let tf = tf_data.get(&key)?;
        if n == 0 {
            return Some(0.0);
        }
        Some(tf["conversions"].as_f64().unwrap_or(0.0) / n as f64)
    };
    let total_of = |n: i64| -> i64 { tf_field_i64(tf_data, &tf_key(n), "impressions") };

    // Total impressions across all timeframes
    let total_imp: i64 = tf_list.iter().map(|&n| total_of(n)).sum();
    if total_imp < 50 {
        return "INSUFFICIENT_DATA";
    }

    // Check INVISIBLE (< 10 impressions in every timeframe)
    let max_imp = tf_list.iter().map(|&n| total_of(n)).max().unwrap_or(0);
    if max_imp < 10 {
        return "INVISIBLE";
    }

    let c7 = daily_conv(7);
    let c30 = daily_conv(30);
    let c90 = daily_conv(90);
    let c180 = daily_conv(180);

    // All zero but with cost → INACTIVE
    let all_conv_zero = tf_list
        .iter()
        .all(|&n| tf_field_f64(tf_data, &tf_key(n), "conversions") == 0.0);
    let any_cost = tf_list
        .iter()
        .any(|&n| tf_field_f64(tf_data, &tf_key(n), "cost") > 0.0);
    if all_conv_zero && any_cost {
        return "INACTIVE";
    }

    // Without the 3 main timeframes, use the ones available
    let available: Vec<f64> = [c7, c30, c90].into_iter().flatten().collect();
    if available.len() < 2 {
        return "INSUFFICIENT_DATA";
    }

    // COOLING: good at 90d/180d but poor at 7d/30d
    if let (Some(c90v), Some(c30v), Some(c7v)) = (c90, c30, c7) {
        let long_term = match c180 {
            None => c90v,
            Some(c180v) => c90v.max(c180v),
        };
        let short_term = if c30v > 0.0 { (c7v + c30v) / 2.0 } else { c7v };
        if long_term > 0.0 && short_term < long_term * 0.5 {
            return "COOLING";
        }
    }

    // Check monotonicity across the 3 available values
    let vals: Vec<f64> = [c7, c30, c90].into_iter().flatten().collect();

    if vals.len() >= 2 {
        let max_v = vals.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let min_v = vals.iter().copied().fold(f64::INFINITY, f64::min);
        // GROWING: c7 > c30 > c90 means a rising trend (more conversions today)
        if vals.windows(2).all(|w| w[0] >= w[1]) && max_v > 0.0 && (max_v - min_v) / max_v > 0.20 {
            return "GROWING";
        }
        // DECLINING: each value < the previous one
        if vals.windows(2).all(|w| w[0] <= w[1]) && max_v > 0.0 && (max_v - min_v) / max_v > 0.20 {
            return "DECLINING";
        }
    }

    // STABLE: variation ≤ 20% across all
    if !vals.is_empty() {
        let max_v = vals.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let min_v = vals.iter().copied().fold(f64::INFINITY, f64::min);
        if max_v == 0.0 || (max_v - min_v) / max_v <= 0.20 {
            return "STABLE";
        }
    }

    "VOLATILE"
}

/// Structure (first-occurrence order + lookup) for multiframe nodes/items.
struct OrderedNodes<M> {
    order: Vec<String>,
    meta: HashMap<String, M>,
    tf: HashMap<String, Map<String, Value>>,
}

impl<M> OrderedNodes<M> {
    fn new() -> Self {
        Self {
            order: Vec::new(),
            meta: HashMap::new(),
            tf: HashMap::new(),
        }
    }

    /// Sum of `tf[key][field]` (f64) in first-occurrence order.
    fn sum_f64(&self, key: &str, field: &str) -> f64 {
        self.order
            .iter()
            .map(|k| tf_field_f64(&self.tf[k], key, field))
            .sum()
    }

    /// conv/imp on the 30d frame for nodes with impressions > 0 (insertion order).
    fn conv_rates_30d(&self) -> Vec<f64> {
        let mut rates = Vec::new();
        for k in &self.order {
            let tf30 = &self.tf[k];
            let imp = tf_field_i64(tf30, "30d", "impressions");
            if imp > 0 {
                rates.push(tf_field_f64(tf30, "30d", "conversions") / imp as f64);
            }
        }
        rates
    }
}

/// 30d conv rate of a single node (0.0 if impressions <= 0).
fn node_conv_rate_30d(tf_data: &Map<String, Value>) -> f64 {
    let imp = tf_field_i64(tf_data, "30d", "impressions");
    if imp > 0 {
        tf_field_f64(tf_data, "30d", "conversions") / imp as f64
    } else {
        0.0
    }
}

/// Appends the missing timeframes (tf_list order) with zeroed metrics.
fn fill_missing_tf(tf_data: &mut Map<String, Value>, tf_list: &[i64]) {
    for &n in tf_list {
        let key = tf_key(n);
        if !tf_data.contains_key(&key) {
            tf_data.insert(key, empty_tf_metrics());
        }
    }
}

// ══════════════════════════════════════════════════════════════════
// gads_get_product_group_performance_multiframe
// ══════════════════════════════════════════════════════════════════

/// Shopping product-group query (trimmed).
fn build_shopping_product_group_query(
    start_date: &str,
    end_date: &str,
    adgroup_id: Option<&str>,
    campaign_id: Option<&str>,
) -> String {
    let where_extra = if let Some(ag) = adgroup_id {
        format!("  AND ad_group.id = {ag}")
    } else if let Some(cid) = campaign_id {
        format!("  AND campaign.id = {cid}")
    } else {
        String::new()
    };

    format!(
        "
    SELECT
        ad_group.id,
        ad_group.name,
        campaign.id,
        campaign.name,
        ad_group_criterion.criterion_id,
        ad_group_criterion.status,
        ad_group_criterion.listing_group.type,
        ad_group_criterion.listing_group.case_value.product_brand.value,
        ad_group_criterion.listing_group.case_value.product_type.value,
        ad_group_criterion.listing_group.case_value.product_type.level,
        ad_group_criterion.listing_group.case_value.product_item_id.value,
        ad_group_criterion.listing_group.case_value.product_channel.channel,
        ad_group_criterion.listing_group.case_value.product_custom_attribute.value,
        ad_group_criterion.listing_group.case_value.product_custom_attribute.index,
        ad_group_criterion.cpc_bid_micros,
        metrics.impressions,
        metrics.clicks,
        metrics.cost_micros,
        metrics.conversions,
        metrics.conversions_value
    FROM product_group_view
    WHERE segments.date BETWEEN '{start_date}' AND '{end_date}'
      AND ad_group_criterion.listing_group.type = 'UNIT'
      AND ad_group_criterion.status != 'REMOVED'
{where_extra}
"
    )
    .trim()
    .to_string()
}

/// PMax product-group query. NOTE: the segment dimension does not affect it (same query for every
/// dimension).
fn build_pmax_product_group_query(start_date: &str, end_date: &str, campaign_id: &str) -> String {
    format!(
        "
    SELECT
        campaign.id,
        campaign.name,
        segments.product_brand,
        segments.product_type_l1,
        segments.product_type_l2,
        metrics.impressions,
        metrics.clicks,
        metrics.cost_micros,
        metrics.conversions,
        metrics.conversions_value
    FROM shopping_performance_view
    WHERE segments.date BETWEEN '{start_date}' AND '{end_date}'
      AND campaign.id = {campaign_id}
      AND metrics.impressions >= 1
"
    )
    .trim()
    .to_string()
}

/// NUMERIC value of the proto enum `ProductTypeLevel` from its REST name.
fn product_type_level_num(name: &str) -> i64 {
    match name {
        "UNKNOWN" => 1,
        "LEVEL1" => 7,
        "LEVEL2" => 8,
        "LEVEL3" => 9,
        "LEVEL4" => 10,
        "LEVEL5" => 11,
        _ => 0, // UNSPECIFIED / missing
    }
}

/// NUMERIC value of the proto enum `ProductCustomAttributeIndex`.
fn product_custom_attribute_index_num(name: &str) -> i64 {
    match name {
        "UNKNOWN" => 1,
        "INDEX0" => 7,
        "INDEX1" => 8,
        "INDEX2" => 9,
        "INDEX3" => 10,
        "INDEX4" => 11,
        _ => 0,
    }
}

struct ShoppingNodeMeta {
    label: String,
    node_type: &'static str,
    cpc_bid_micros: Option<i64>,
}

/// Shopping node info (precedence: item → brand → type → custom → "Everything else").
fn extract_shopping_node_info(row: &Value) -> (String, ShoppingNodeMeta) {
    let criterion = &row["adGroupCriterion"];
    let cv = &criterion["listingGroup"]["caseValue"];
    let crit_id = i64_of(&criterion["criterionId"]).to_string();
    let cpc = i64_of(&criterion["cpcBidMicros"]);
    let cpc_bid_micros = if cpc != 0 { Some(cpc) } else { None };

    let (label, node_type): (String, &'static str) =
        if let Some(item_val) = nonempty(&cv["productItemId"]["value"]) {
            (item_val.to_string(), "ITEM_ID")
        } else if let Some(brand_val) = nonempty(&cv["productBrand"]["value"]) {
            (brand_val.to_string(), "BRAND")
        } else if let Some(type_val) = nonempty(&cv["productType"]["value"]) {
            let level = product_type_level_num(cv["productType"]["level"].as_str().unwrap_or(""));
            let label = if level != 0 {
                format!("{type_val} (L{level})")
            } else {
                type_val.to_string()
            };
            (label, "PRODUCT_TYPE")
        } else if let Some(custom_val) = nonempty(&cv["productCustomAttribute"]["value"]) {
            let idx = product_custom_attribute_index_num(
                cv["productCustomAttribute"]["index"].as_str().unwrap_or(""),
            );
            let label = if idx != 0 {
                format!("{custom_val} (attr{idx})")
            } else {
                custom_val.to_string()
            };
            (label, "OTHER")
        } else {
            // Catch-all ("Everything else") node or root
            ("Everything else".to_string(), "ALL_PRODUCTS")
        };

    (
        crit_id,
        ShoppingNodeMeta {
            label,
            node_type,
            cpc_bid_micros,
        },
    )
}

/// PMax node key. CUSTOM_LABEL_0: the field is never selected in the query → always
/// "(unclassified)" (quirk kept for output compatibility).
fn extract_pmax_node_key(row: &Value, segment_dimension: &str) -> String {
    let seg = &row["segments"];
    let raw = match segment_dimension {
        "PRODUCT_TYPE_L1" => nonempty(&seg["productTypeL1"]),
        "PRODUCT_TYPE_L2" => nonempty(&seg["productTypeL2"]),
        "CUSTOM_LABEL_0" => nonempty(&seg["productCustomAttribute0"]),
        _ => nonempty(&seg["productBrand"]), // Default: BRAND
    };
    raw.unwrap_or("(unclassified)").to_string()
}

/// Fault-tolerant fetch of all timeframes (tf_list order; per-frame errors go to
/// `timeframe_errors`, formatted with `error_shape`).
#[allow(clippy::type_complexity)]
fn fetch_timeframes<C: AdsContext>(
    ctx: &C,
    customer_id: &str,
    tf_list: &[i64],
    build_query: impl Fn(&str, &str) -> String,
) -> (Vec<(i64, Vec<Value>)>, Map<String, Value>) {
    let today = ctx.today();
    let mut results = Vec::new();
    let mut timeframe_errors = Map::new();
    for &n in tf_list {
        let (start, end) = timeframe_dates(n, today);
        let query = build_query(&start, &end);
        match ctx
            .ads()
            .search_stream(customer_id, &query)
            .and_then(|body| results_from_chunks(&body))
        {
            Ok(rows) => results.push((n, rows)),
            Err(e) => {
                timeframe_errors.insert(tf_key(n), crate::error::error_shape(&e));
            }
        }
    }
    (results, timeframe_errors)
}

/// Shared needs_drill_down + reason (Shopping adds the ALL_PRODUCTS branch).
fn drill_down_flags(
    tf_data: &Map<String, Value>,
    trend: &str,
    total_cost_30d: f64,
    avg_rate: Option<f64>,
    is_all_products: bool,
) -> (bool, Option<String>) {
    let mut conditions_met = 0;
    let cost_30d = tf_field_f64(tf_data, "30d", "cost");
    let high_cost = total_cost_30d > 0.0 && cost_30d / total_cost_30d > 0.15;
    if high_cost {
        conditions_met += 1;
    }

    if let Some(avg) = avg_rate {
        let node_rate = node_conv_rate_30d(tf_data);
        if avg > 0.0 && node_rate < avg * 0.50 {
            conditions_met += 1;
        }
    }

    let bad_trend = matches!(trend, "DECLINING" | "COOLING" | "INACTIVE");
    if bad_trend {
        conditions_met += 1;
    }

    if is_all_products {
        conditions_met += 2; // always drill down
    }

    let needs_drill_down = conditions_met >= 2;
    let drill_down_reason = if needs_drill_down {
        let mut reasons: Vec<String> = Vec::new();
        if bad_trend {
            reasons.push(format!("trend={trend}"));
        }
        if high_cost {
            reasons.push("high_relative_cost".to_string());
        }
        if is_all_products {
            reasons.push("all_products_node".to_string());
        }
        if reasons.is_empty() {
            None
        } else {
            Some(reasons.join("; "))
        }
    } else {
        None
    };
    (needs_drill_down, drill_down_reason)
}

fn handler_group_multiframe<C: AdsContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    let customer_id = gaql::clean_customer_id(args["customer_id"].as_str().unwrap_or(""));
    let adgroup_id = args["adgroup_id"].as_str();
    let campaign_id = args["campaign_id"].as_str();
    let campaign_type = args["campaign_type"]
        .as_str()
        .unwrap_or("SHOPPING")
        .to_uppercase();
    let segment_dimension = args["segment_dimension"].as_str();
    let tf_list = parse_timeframes(&args["timeframes"]);

    if campaign_type == "SHOPPING" {
        // Filters: an empty string means no filter
        let ag = adgroup_id.filter(|s| !s.is_empty());
        let cid = campaign_id.filter(|s| !s.is_empty());
        let ag = ag.map(|s| gaql::numeric_id(s, "adgroup_id")).transpose()?;
        let cid = cid
            .map(|s| gaql::numeric_id(s, "campaign_id"))
            .transpose()?;
        let (ag, cid) = (ag.as_deref(), cid.as_deref());
        let (results, timeframe_errors) = fetch_timeframes(ctx, &customer_id, &tf_list, |s, e| {
            build_shopping_product_group_query(s, e, ag, cid)
        });

        let mut nodes: OrderedNodes<ShoppingNodeMeta> = OrderedNodes::new();
        for (n_days, rows) in &results {
            let key = tf_key(*n_days);
            let mut agg_order: Vec<String> = Vec::new();
            let mut agg: HashMap<String, TfAgg> = HashMap::new();
            for row in rows {
                let (crit_id, meta) = extract_shopping_node_info(row);
                let bucket = match agg.entry(crit_id.clone()) {
                    Entry::Occupied(e) => e.into_mut(),
                    Entry::Vacant(e) => {
                        agg_order.push(crit_id.clone());
                        if !nodes.meta.contains_key(&crit_id) {
                            nodes.order.push(crit_id.clone());
                        }
                        // Node metadata is overwritten at EVERY timeframe (no guard): the first row
                        // of the LAST frame containing the node wins.
                        nodes.meta.insert(crit_id.clone(), meta);
                        e.insert(TfAgg::default())
                    }
                };
                bucket.add(&row["metrics"]);
            }
            for crit_id in &agg_order {
                nodes
                    .tf
                    .entry(crit_id.clone())
                    .or_default()
                    .insert(key.clone(), build_tf_metrics(&agg[crit_id]));
            }
        }

        let total_cost_30d = nodes.sum_f64("30d", "cost");
        let group_conv_rates = nodes.conv_rates_30d();
        let avg_rate = if group_conv_rates.is_empty() {
            None
        } else {
            Some(group_conv_rates.iter().sum::<f64>() / group_conv_rates.len() as f64)
        };

        let mut nodes_output: Vec<Value> = Vec::new();
        for crit_id in &nodes.order {
            let meta = &nodes.meta[crit_id];
            let mut tf_data = nodes.tf.get(crit_id).cloned().unwrap_or_default();
            fill_missing_tf(&mut tf_data, &tf_list);

            let trend = calc_trend(&tf_data, &tf_list);

            let cpc_bid: Option<f64> = meta
                .cpc_bid_micros
                .map(|m| quantize2_f64(micros_to_decimal(m)));

            let (needs_drill_down, drill_down_reason) = drill_down_flags(
                &tf_data,
                trend,
                total_cost_30d,
                avg_rate,
                meta.node_type == "ALL_PRODUCTS",
            );

            let mut node = Map::new();
            node.insert("node_key".into(), json!(crit_id));
            node.insert("node_label".into(), json!(meta.label));
            node.insert("node_type".into(), json!(meta.node_type));
            node.insert("cpc_bid".into(), json!(cpc_bid));
            node.insert("timeframes".into(), Value::Object(tf_data));
            node.insert("trend".into(), json!(trend));
            node.insert("needs_drill_down".into(), json!(needs_drill_down));
            node.insert("drill_down_reason".into(), json!(drill_down_reason));
            nodes_output.push(Value::Object(node));
        }

        let partial = !timeframe_errors.is_empty();
        Ok(json!({
            "customer_id": customer_id,
            "adgroup_id": adgroup_id,
            "campaign_id": campaign_id,
            "campaign_type": "SHOPPING",
            "timeframes_days": tf_list,
            "nodes_count": nodes_output.len(),
            "nodes": nodes_output,
            "timeframe_errors": timeframe_errors,
            "partial_results": partial,
        }))
    } else {
        // PERFORMANCE_MAX (any campaign_type != "SHOPPING"; kept for output compatibility)
        let dim = segment_dimension.unwrap_or("BRAND").to_uppercase();

        let cid = campaign_id.filter(|s| !s.is_empty());
        let Some(cid) = cid else {
            return Err(Error::invalid(
                "campaign_id is required for campaign_type=PERFORMANCE_MAX",
            ));
        };
        let cid = gaql::numeric_id(cid, "campaign_id")?;

        let (results, timeframe_errors) = fetch_timeframes(ctx, &customer_id, &tf_list, |s, e| {
            build_pmax_product_group_query(s, e, &cid)
        });

        let mut nodes: OrderedNodes<()> = OrderedNodes::new();
        for (n_days, rows) in &results {
            let key = tf_key(*n_days);
            let mut agg_order: Vec<String> = Vec::new();
            let mut agg: HashMap<String, TfAgg> = HashMap::new();
            for row in rows {
                let node_key = extract_pmax_node_key(row, &dim);
                let bucket = match agg.entry(node_key.clone()) {
                    Entry::Occupied(e) => e.into_mut(),
                    Entry::Vacant(e) => {
                        agg_order.push(node_key.clone());
                        e.insert(TfAgg::default())
                    }
                };
                bucket.add(&row["metrics"]);
            }
            for node_key in &agg_order {
                match nodes.tf.entry(node_key.clone()) {
                    Entry::Vacant(e) => {
                        nodes.order.push(node_key.clone());
                        e.insert(Map::new())
                            .insert(key.clone(), build_tf_metrics(&agg[node_key]));
                    }
                    Entry::Occupied(mut e) => {
                        e.get_mut()
                            .insert(key.clone(), build_tf_metrics(&agg[node_key]));
                    }
                }
            }
        }

        let total_cost_30d = nodes.sum_f64("30d", "cost");
        let group_conv_rates = nodes.conv_rates_30d();
        let avg_rate = if group_conv_rates.is_empty() {
            None
        } else {
            Some(group_conv_rates.iter().sum::<f64>() / group_conv_rates.len() as f64)
        };

        let node_type = match dim.as_str() {
            "BRAND" => "BRAND",
            "PRODUCT_TYPE_L1" | "PRODUCT_TYPE_L2" => "PRODUCT_TYPE",
            _ => "OTHER", // CUSTOM_LABEL_0 and any unknown dimension
        };

        let mut nodes_output: Vec<Value> = Vec::new();
        for node_key in &nodes.order {
            let mut tf_data = nodes.tf.get(node_key).cloned().unwrap_or_default();
            fill_missing_tf(&mut tf_data, &tf_list);

            let trend = calc_trend(&tf_data, &tf_list);
            let (needs_drill_down, drill_down_reason) =
                drill_down_flags(&tf_data, trend, total_cost_30d, avg_rate, false);

            let mut node = Map::new();
            node.insert("node_key".into(), json!(node_key));
            node.insert("node_label".into(), json!(node_key));
            node.insert("node_type".into(), json!(node_type));
            node.insert("cpc_bid".into(), Value::Null); // PMax has no per-node CPC bid
            node.insert("timeframes".into(), Value::Object(tf_data));
            node.insert("trend".into(), json!(trend));
            node.insert("needs_drill_down".into(), json!(needs_drill_down));
            node.insert("drill_down_reason".into(), json!(drill_down_reason));
            nodes_output.push(Value::Object(node));
        }

        let partial = !timeframe_errors.is_empty();
        Ok(json!({
            "customer_id": customer_id,
            "campaign_id": campaign_id,
            "campaign_type": "PERFORMANCE_MAX",
            "segment_dimension": dim,
            "timeframes_days": tf_list,
            "nodes_count": nodes_output.len(),
            "nodes": nodes_output,
            "timeframe_errors": timeframe_errors,
            "partial_results": partial,
        }))
    }
}

// ══════════════════════════════════════════════════════════════════
// gads_get_product_performance_multiframe
// ══════════════════════════════════════════════════════════════════

/// Product query (trimmed; item_ids are quoted and escaped).
#[allow(clippy::too_many_arguments)]
fn build_product_query(
    start_date: &str,
    end_date: &str,
    campaign_id: Option<&str>,
    brand: Option<&str>,
    product_type_l1: Option<&str>,
    product_type_l2: Option<&str>,
    item_ids: &[String],
    limit: i64,
) -> String {
    let mut filters = vec![
        format!("segments.date BETWEEN '{start_date}' AND '{end_date}'"),
        "metrics.impressions >= 1".to_string(),
    ];
    if let Some(cid) = campaign_id {
        filters.push(format!("campaign.id = {cid}"));
    }
    if let Some(b) = brand {
        filters.push(format!(
            "segments.product_brand = '{}'",
            escape_gaql_string(b)
        ));
    }
    if let Some(l1) = product_type_l1 {
        filters.push(format!(
            "segments.product_type_l1 = '{}'",
            escape_gaql_string(l1)
        ));
    }
    if let Some(l2) = product_type_l2 {
        filters.push(format!(
            "segments.product_type_l2 = '{}'",
            escape_gaql_string(l2)
        ));
    }
    if !item_ids.is_empty() {
        let ids_str = item_ids
            .iter()
            .map(|iid| format!("'{}'", escape_gaql_string(iid)))
            .collect::<Vec<_>>()
            .join(", ");
        filters.push(format!("segments.product_item_id IN ({ids_str})"));
    }

    let where_clause = filters.join("\n  AND ");

    format!(
        "
    SELECT
        campaign.id,
        campaign.name,
        segments.product_item_id,
        segments.product_title,
        segments.product_brand,
        segments.product_type_l1,
        segments.product_type_l2,
        metrics.impressions,
        metrics.clicks,
        metrics.cost_micros,
        metrics.conversions,
        metrics.conversions_value
    FROM shopping_performance_view
    WHERE {where_clause}
    LIMIT {limit}
"
    )
    .trim()
    .to_string()
}

struct ItemMeta {
    title: String,
    brand: String,
    product_type_l1: String,
}

/// Product classification (pure f64 arithmetic; ROAS recomputed as val/cost).
fn classify_product(
    item_30d: &Map<String, Value>,
    roas_excellent: f64,
    roas_acceptable: f64,
    sporadic_conv_max: i64,
    marginal_cost_pct: f64,
    campaign_total_cost_30d: f64,
) -> &'static str {
    let conv = item_30d["conversions"].as_f64().unwrap_or(0.0);
    let cost = item_30d["cost"].as_f64().unwrap_or(0.0);
    let val = item_30d
        .get("conv_value")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    // compact: no "roas" key → fallback val/cost (0.0 if cost <= 0)
    let roas = item_30d
        .get("roas")
        .and_then(Value::as_f64)
        .unwrap_or(if cost > 0.0 { val / cost } else { 0.0 });
    let cost_share = if campaign_total_cost_30d > 0.0 {
        cost / campaign_total_cost_30d
    } else {
        0.0
    };

    if cost_share < marginal_cost_pct {
        return "MARGINAL";
    }
    if conv > sporadic_conv_max as f64 {
        if roas >= roas_excellent {
            "EXCELLENT_ROAS"
        } else if roas >= roas_acceptable {
            "ACCEPTABLE_ROAS"
        } else {
            "POOR_ROAS"
        }
    } else if conv >= 1.0 {
        "SPORADIC"
    } else if cost > 0.0 {
        "COST_NO_CONV"
    } else {
        "INVISIBLE"
    }
}

fn handler_product_multiframe<C: AdsContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    let customer_id = gaql::clean_customer_id(args["customer_id"].as_str().unwrap_or(""));
    let campaign_id = args["campaign_id"].as_str();
    // adgroup_id: accepted and IGNORED (kept for output compatibility)
    let _adgroup_id = args["adgroup_id"].as_str();
    let brand = args["brand"].as_str().filter(|s| !s.is_empty());
    let product_type_l1 = args["product_type_l1"].as_str().filter(|s| !s.is_empty());
    let product_type_l2 = args["product_type_l2"].as_str().filter(|s| !s.is_empty());
    let item_ids = string_list(&args["item_ids"]).unwrap_or_default();
    let tf_list = parse_timeframes(&args["timeframes"]);
    let roas_excellent = args["roas_excellent"].as_f64().unwrap_or(10.0);
    let roas_acceptable = args["roas_acceptable"].as_f64().unwrap_or(3.0);
    let sporadic_conv_max = args["sporadic_conv_max"].as_i64().unwrap_or(3);
    let marginal_cost_pct = args["marginal_cost_pct"].as_f64().unwrap_or(0.01);
    let limit = args["limit"].as_i64().unwrap_or(300); // tool default

    let cid = campaign_id.filter(|s| !s.is_empty());
    let cid = cid
        .map(|s| gaql::numeric_id(s, "campaign_id"))
        .transpose()?;
    let cid = cid.as_deref();
    let (results, timeframe_errors) = fetch_timeframes(ctx, &customer_id, &tf_list, |s, e| {
        build_product_query(
            s,
            e,
            cid,
            brand,
            product_type_l1,
            product_type_l2,
            &item_ids,
            limit,
        )
    });

    let mut items: OrderedNodes<ItemMeta> = OrderedNodes::new();
    for (n_days, rows) in &results {
        let key = tf_key(*n_days);
        let mut agg_order: Vec<String> = Vec::new();
        let mut agg: HashMap<String, TfAgg> = HashMap::new();
        for row in rows {
            let item_id = nonempty(&row["segments"]["productItemId"])
                .unwrap_or("(no_id)")
                .to_string();
            let bucket = match agg.entry(item_id.clone()) {
                Entry::Occupied(e) => e.into_mut(),
                Entry::Vacant(e) => {
                    agg_order.push(item_id.clone());
                    // items_meta is first-seen (unlike nodes_meta in the group tool).
                    if !items.meta.contains_key(&item_id) {
                        items.order.push(item_id.clone());
                        items.meta.insert(
                            item_id.clone(),
                            ItemMeta {
                                title: row["segments"]["productTitle"]
                                    .as_str()
                                    .unwrap_or("")
                                    .to_string(),
                                brand: row["segments"]["productBrand"]
                                    .as_str()
                                    .unwrap_or("")
                                    .to_string(),
                                product_type_l1: row["segments"]["productTypeL1"]
                                    .as_str()
                                    .unwrap_or("")
                                    .to_string(),
                            },
                        );
                    }
                    e.insert(TfAgg::default())
                }
            };
            bucket.add(&row["metrics"]);
        }
        for item_id in &agg_order {
            items
                .tf
                .entry(item_id.clone())
                .or_default()
                .insert(key.clone(), build_tf_metrics(&agg[item_id]));
        }
    }

    let campaign_total_cost_30d = items.sum_f64("30d", "cost");

    // campaign_totals per tf (sums over ALREADY rounded values, then rounded to 2 decimals and
    // re-quantized)
    let mut campaign_totals = Map::new();
    for &n in &tf_list {
        let key = tf_key(n);
        let tot_imp: i64 = items
            .order
            .iter()
            .map(|iid| tf_field_i64(&items.tf[iid], &key, "impressions"))
            .sum();
        let tot_clk: i64 = items
            .order
            .iter()
            .map(|iid| tf_field_i64(&items.tf[iid], &key, "clicks"))
            .sum();
        let tot_cost = items.sum_f64(&key, "cost");
        let tot_conv = items.sum_f64(&key, "conversions");
        let tot_val = items.sum_f64(&key, "conv_value");

        let cost_d = dec_from_f64(round2_f64(tot_cost));
        let conv_d = dec_from_f64(round2_f64(tot_conv));
        let val_d = dec_from_f64(round2_f64(tot_val));

        let mut tot = Map::new();
        tot.insert("impressions".into(), json!(tot_imp));
        tot.insert("clicks".into(), json!(tot_clk));
        tot.insert("cost".into(), json!(quantize2_f64(cost_d)));
        tot.insert("conversions".into(), json!(quantize2_f64(conv_d)));
        tot.insert("conv_value".into(), json!(quantize2_f64(val_d)));
        tot.insert(
            "roas".into(),
            json!(quantize2_f64(safe_divide(val_d, cost_d))),
        );
        tot.insert(
            "cpa".into(),
            json!(quantize2_f64(safe_divide(cost_d, conv_d))),
        );
        campaign_totals.insert(key, Value::Object(tot));
    }

    let mut items_output: Vec<Value> = Vec::new();
    for item_id in &items.order {
        let meta = &items.meta[item_id];
        let mut tf_data = items.tf.get(item_id).cloned().unwrap_or_default();
        fill_missing_tf(&mut tf_data, &tf_list);

        // Classification based on 30d
        let empty = empty_tf_metrics();
        let item_30d = tf_data
            .get("30d")
            .and_then(Value::as_object)
            .unwrap_or_else(|| empty.as_object().unwrap());
        let category = classify_product(
            item_30d,
            roas_excellent,
            roas_acceptable,
            sporadic_conv_max,
            marginal_cost_pct,
            campaign_total_cost_30d,
        );

        let trend = calc_trend(&tf_data, &tf_list);

        let mut item = Map::new();
        item.insert("item_id".into(), json!(item_id));
        item.insert("title".into(), json!(meta.title));
        item.insert("brand".into(), json!(meta.brand));
        item.insert("product_type_l1".into(), json!(meta.product_type_l1));
        item.insert("category".into(), json!(category));
        item.insert("trend".into(), json!(trend));
        item.insert("timeframes".into(), Value::Object(tf_data));
        items_output.push(Value::Object(item));
    }

    let partial = !timeframe_errors.is_empty();
    Ok(json!({
        "customer_id": customer_id,
        "campaign_id": campaign_id,
        "timeframes_days": tf_list,
        "items_count": items_output.len(),
        "campaign_totals": campaign_totals,
        "items": items_output,
        "timeframe_errors": timeframe_errors,
        "partial_results": partial,
    }))
}

// ── Registry ────────────────────────────────────────────────────

pub fn tools<C: AdsContext>() -> Vec<Tool<C>> {
    vec![
        Tool {
            name: "gads_get_campaign_bidding_info",
            description: "Reads the bidding strategy of Shopping and Performance Max campaigns. Returns for each campaign: strategy type, target CPA/ROAS, min/max CPC limits (for portfolio strategies), enhanced_cpc flag (for manual CPC). Prerequisite for gads_get_product_group_performance_multiframe and for product analysis: it puts product group performance in the context of the active bidding strategy. campaign_ids: list of campaign IDs (optional, default all Shopping+PMax). campaign_status: ENABLED (default) | ENABLED_AND_PAUSED. Returns JSON with the list of campaigns and the bidding strategy details.",
            input_schema: || {
                json!({
                    "type": "object",
                    "properties": {
                        "customer_id": { "type": "string", "description": "Account ID without dashes" },
                        "campaign_ids": { "type": ["array", "null"], "items": { "type": "string" }, "description": "List of campaign IDs (optional). Default: all Shopping+PMax." },
                        "campaign_status": { "type": "string", "default": "ENABLED", "description": "ENABLED (default) | ENABLED_AND_PAUSED" }
                    },
                    "required": ["customer_id"]
                })
            },
            handler: handler_bidding_info,
            cap: None,
            row_sink: None,
        },
        Tool {
            name: "gads_get_product_group_performance_multiframe",
            description: "Multi-timeframe performance by product group (leaf nodes of the partition tree). Metrics aggregated per leaf node of the partition tree, NOT per single item. Light and fast. Use AFTER gads_get_shopping_product_groups / gads_get_pmax_product_groups to get the tree structure. For Shopping: uses product_group_view (metrics per criterion_id), adgroup_id required. For PMax: uses shopping_performance_view segmented by dimension, campaign_id required; segment_dimension: BRAND | PRODUCT_TYPE_L1 | PRODUCT_TYPE_L2 | CUSTOM_LABEL_0 (default BRAND). timeframes: list of days [7, 30, 90, 180, 365], default all 5. Returns JSON with leaf nodes, metrics per timeframe, trend, drill_down flag.",
            input_schema: || {
                json!({
                    "type": "object",
                    "properties": {
                        "customer_id": { "type": "string", "description": "Account ID without dashes" },
                        "adgroup_id": { "type": ["string", "null"], "description": "Ad group ID (Shopping). Required if campaign_type=SHOPPING." },
                        "campaign_id": { "type": ["string", "null"], "description": "Campaign ID. Required if campaign_type=PERFORMANCE_MAX." },
                        "campaign_type": { "type": "string", "default": "SHOPPING", "description": "SHOPPING (default) | PERFORMANCE_MAX" },
                        "segment_dimension": { "type": ["string", "null"], "description": "PMax only: BRAND | PRODUCT_TYPE_L1 | PRODUCT_TYPE_L2 | CUSTOM_LABEL_0 (default BRAND)" },
                        "timeframes": { "type": ["array", "null"], "items": { "type": "integer" }, "description": "List of days [7, 30, 90, 180, 365]. Default: all 5." }
                    },
                    "required": ["customer_id"]
                })
            },
            handler: handler_group_multiframe,
            cap: None,
            row_sink: None,
        },
        Tool {
            name: "gads_get_product_performance_multiframe",
            description: "Multi-timeframe performance by individual item_id. Categories: EXCELLENT_ROAS | ACCEPTABLE_ROAS | POOR_ROAS | SPORADIC | COST_NO_CONV | MARGINAL | INVISIBLE. Trend: GROWING | STABLE | DECLINING | COOLING | VOLATILE | INACTIVE | INVISIBLE. Intended for nodes flagged needs_drill_down=true by gads_get_product_group_performance_multiframe or on groups of <=50 products. Not for whole catalogs — narrow with brand/product_type/item_ids. campaign_id/adgroup_id: scope restrictor (recommended). brand: case-sensitive (e.g. \"Acme\"). timeframes: subset of [7,30,90,180,365], default all. roas_excellent/roas_acceptable: ROAS thresholds (default 10.0/3.0). sporadic_conv_max: max conversions for \"sporadic\" (default 3). marginal_cost_pct: % of campaign cost for \"marginal\" (default 0.01). limit: max products (default 300). Returns JSON with products classified by category + trend, metrics per timeframe.",
            input_schema: || {
                json!({
                    "type": "object",
                    "properties": {
                        "customer_id": { "type": "string", "description": "Account ID without dashes" },
                        "campaign_id": { "type": ["string", "null"], "description": "Campaign ID (recommended to narrow the scope)" },
                        "adgroup_id": { "type": ["string", "null"], "description": "Optional ad group ID" },
                        "brand": { "type": ["string", "null"], "description": "Filter by brand. Case-sensitive (e.g. \"Acme\")." },
                        "product_type_l1": { "type": ["string", "null"], "description": "Product type level 1 filter" },
                        "product_type_l2": { "type": ["string", "null"], "description": "Product type level 2 filter" },
                        "item_ids": { "type": ["array", "null"], "items": { "type": "string" }, "description": "List of specific item_id values" },
                        "timeframes": { "type": ["array", "null"], "items": { "type": "integer" }, "description": "Subset of [7,30,90,180,365]. Default all." },
                        "roas_excellent": { "type": "number", "default": 10.0, "description": "Excellent ROAS threshold" },
                        "roas_acceptable": { "type": "number", "default": 3.0, "description": "Acceptable ROAS threshold" },
                        "sporadic_conv_max": { "type": "integer", "default": 3, "description": "Max conversions for 'sporadic'" },
                        "marginal_cost_pct": { "type": "number", "default": 0.01, "description": "% of campaign cost below which a product is 'marginal'" },
                        "limit": { "type": "integer", "default": 300, "description": "Max products. Default 300." }
                    },
                    "required": ["customer_id"]
                })
            },
            handler: handler_product_multiframe,
            cap: None,
            row_sink: None,
        },
    ]
}

// ══════════════════════════════════════════════════════════════════
// Tests
// ══════════════════════════════════════════════════════════════════

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::AdsTransport;
    use crate::Context;
    use std::sync::{Arc, Mutex};

    /// Queue stub: one response (or error) per search_stream, in order.
    struct Stub {
        responses: Mutex<Vec<Result<Value, Error>>>,
        log: Arc<Mutex<Vec<String>>>,
    }
    impl AdsTransport for Stub {
        fn search_stream(&self, _c: &str, g: &str) -> Result<Value, Error> {
            self.log.lock().unwrap().push(g.to_string());
            let mut q = self.responses.lock().unwrap();
            if q.is_empty() {
                Ok(json!([{ "results": [] }]))
            } else {
                q.remove(0)
            }
        }
        fn post(&self, _p: &str, _b: &Value) -> Result<Value, Error> {
            unimplemented!()
        }
        fn get(&self, _p: &str) -> Result<Value, Error> {
            unimplemented!()
        }
    }

    fn ctx_queue(responses: Vec<Result<Vec<Value>, Error>>) -> (Context, Arc<Mutex<Vec<String>>>) {
        let log = Arc::new(Mutex::new(vec![]));
        let queue = responses
            .into_iter()
            .map(|r| r.map(|rows| json!([{ "results": rows }])))
            .collect();
        let mut c = Context::new(Arc::new(Stub {
            responses: Mutex::new(queue),
            log: log.clone(),
        }));
        c.today = Arc::new(|| chrono::NaiveDate::from_ymd_opt(2026, 8, 18).unwrap());
        // A context that tightens the active-campaign clause: the tests check that it reaches the
        // query unchanged.
        c.live_campaign_clause =
            "campaign.status = 'ENABLED' AND campaign.name LIKE 'Brand%'".into();
        (c, log)
    }

    fn keys_of(v: &Value) -> Vec<&str> {
        v.as_object().unwrap().keys().map(String::as_str).collect()
    }

    // ── gads_get_campaign_bidding_info ──────────────────────────

    fn campaign_row(id: &str, extra: Value) -> Value {
        let mut c = json!({
            "id": id,
            "name": format!("Camp {id}"),
            "status": "ENABLED",
            "advertisingChannelType": "SHOPPING",
            "biddingStrategyType": "MANUAL_CPC",
        });
        for (k, v) in extra.as_object().unwrap() {
            c[k] = v.clone();
        }
        json!({ "campaign": c })
    }

    #[test]
    fn bidding_shape_order_keys_and_manual_cpc() {
        let (c, log) = ctx_queue(vec![Ok(vec![campaign_row(
            "11",
            json!({ "manualCpc": { "enhancedCpcEnabled": true } }),
        )])]);
        let out = handler_bidding_info(&c, &json!({"customer_id": "123-456"})).unwrap();
        assert_eq!(out["customer_id"], "123456");
        assert_eq!(out["campaigns_count"], 1);
        let camp = &out["campaigns"][0];
        assert_eq!(
            keys_of(camp),
            [
                "campaign_id",
                "campaign_name",
                "campaign_type",
                "bidding_type",
                "is_portfolio",
                "portfolio_name",
                "enhanced_cpc",
                "target_cpa",
                "target_roas",
                "cpc_ceiling",
                "cpc_floor"
            ]
        );
        assert_eq!(camp["campaign_id"], "11");
        assert_eq!(camp["bidding_type"], "MANUAL_CPC");
        assert_eq!(camp["is_portfolio"], false);
        assert_eq!(camp["portfolio_name"], Value::Null);
        assert_eq!(camp["enhanced_cpc"], true);
        assert_eq!(camp["target_cpa"], Value::Null);
        // GAQL: status ENABLED by default, no id filter, query NOT trimmed
        let g = log.lock().unwrap()[0].clone();
        assert!(g.starts_with("\n    SELECT\n        campaign.id,"));
        assert!(g.ends_with("AND campaign.status = 'ENABLED' AND campaign.name LIKE 'Brand%'"));
        assert!(g.contains(
            "!= 'REMOVED'\n\n      AND campaign.status = 'ENABLED' \
             AND campaign.name LIKE 'Brand%'"
        ));
        assert!(!g.contains("campaign.id IN"));
    }

    #[test]
    fn bidding_target_roas_quantizations_and_zero_null() {
        let (c, _log) = ctx_queue(vec![Ok(vec![
            campaign_row(
                "1",
                json!({ "biddingStrategyType": "TARGET_ROAS",
                        "targetRoas": { "targetRoas": 4.55554, "cpcBidCeilingMicros": "1250000",
                                        "cpcBidFloorMicros": "0" } }),
            ),
            campaign_row(
                "2",
                json!({ "biddingStrategyType": "MAXIMIZE_CONVERSION_VALUE",
                        "maximizeConversionValue": { "targetRoas": 0.0 } }),
            ),
            campaign_row(
                "3",
                json!({ "biddingStrategyType": "TARGET_CPA",
                        "targetCpa": { "targetCpaMicros": "12345678" } }),
            ),
            campaign_row(
                "4",
                json!({ "biddingStrategyType": "TARGET_SPEND",
                        "targetSpend": { "cpcBidCeilingMicros": "900000" } }),
            ),
        ])]);
        let out = handler_bidding_info(&c, &json!({"customer_id": "1"})).unwrap();
        let camps = out["campaigns"].as_array().unwrap();
        // round(4.55554, 4) = 4.5555 (half-even on the true binary value)
        assert_eq!(camps[0]["target_roas"], 4.5555);
        assert_eq!(camps[0]["cpc_ceiling"], 1.25);
        assert_eq!(camps[0]["cpc_floor"], Value::Null); // 0 micros → None
        assert_eq!(camps[1]["target_roas"], Value::Null); // 0.0 → None
        assert_eq!(camps[2]["target_cpa"], 12.35); // quantize 2dp HALF_EVEN
        assert_eq!(camps[2]["enhanced_cpc"], Value::Null); // not MANUAL_CPC
        assert_eq!(camps[3]["cpc_ceiling"], 0.9);
    }

    #[test]
    fn bidding_portfolio_merge_and_second_query() {
        let (c, log) = ctx_queue(vec![
            Ok(vec![
                campaign_row(
                    "1",
                    json!({ "biddingStrategyType": "TARGET_ROAS",
                            "biddingStrategy": "customers/123/biddingStrategies/456" }),
                ),
                // portfolio with an id NOT resolved by the second query
                campaign_row(
                    "2",
                    json!({ "biddingStrategyType": "TARGET_CPA",
                            "biddingStrategy": "customers/123/biddingStrategies/999" }),
                ),
            ]),
            Ok(vec![json!({ "biddingStrategy": {
                "id": "456", "name": "Port TROAS", "type": "TARGET_ROAS",
                "targetRoas": { "targetRoas": 5.0, "cpcBidCeilingMicros": "2000000" } } })]),
        ]);
        let out = handler_bidding_info(&c, &json!({"customer_id": "1"})).unwrap();
        let camps = out["campaigns"].as_array().unwrap();
        assert_eq!(camps[0]["bidding_type"], "PORTFOLIO_TARGET_ROAS");
        assert_eq!(camps[0]["is_portfolio"], true);
        assert_eq!(camps[0]["portfolio_name"], "Port TROAS");
        assert_eq!(camps[0]["target_roas"], 5.0);
        assert_eq!(camps[0]["cpc_ceiling"], 2.0);
        assert_eq!(camps[0]["cpc_floor"], Value::Null);
        // unresolved portfolio: prefix from the campaign type, all values None
        assert_eq!(camps[1]["bidding_type"], "PORTFOLIO_TARGET_CPA");
        assert_eq!(camps[1]["portfolio_name"], Value::Null);
        assert_eq!(camps[1]["target_cpa"], Value::Null);
        // second query with IN (456, 999) in first-occurrence order
        let g = log.lock().unwrap()[1].clone();
        assert!(g.contains("WHERE bidding_strategy.id IN (456, 999)"));
        assert!(g.contains("FROM bidding_strategy"));
    }

    #[test]
    fn bidding_filters_status_and_campaign_ids() {
        let (c, log) = ctx_queue(vec![Ok(vec![])]);
        let out = handler_bidding_info(
            &c,
            &json!({"customer_id": "1", "campaign_ids": ["11", "22"],
                    "campaign_status": "ENABLED_AND_PAUSED"}),
        )
        .unwrap();
        assert_eq!(out["campaigns_count"], 0);
        assert_eq!(out["campaigns"], json!([]));
        let g = log.lock().unwrap()[0].clone();
        assert!(g.contains("AND campaign.status IN ('ENABLED', 'PAUSED')"));
        assert!(g.ends_with("AND campaign.id IN (11, 22)"));
    }

    #[test]
    fn bidding_error_api_propagates() {
        let (c, _log) = ctx_queue(vec![Err("Google Ads API HTTP 400: boom".into())]);
        let err = handler_bidding_info(&c, &json!({"customer_id": "1"})).unwrap_err();
        assert_eq!(err, "Google Ads API HTTP 400: boom");
    }

    // ── multiframe infrastructure ───────────────────────────────

    #[test]
    fn timeframe_dates_end_yesterday() {
        let today = chrono::NaiveDate::from_ymd_opt(2026, 8, 18).unwrap();
        assert_eq!(
            timeframe_dates(7, today),
            ("2026-08-11".to_string(), "2026-08-17".to_string())
        );
        assert_eq!(
            timeframe_dates(365, today),
            ("2025-08-18".to_string(), "2026-08-17".to_string())
        );
    }

    /// Synthetic tf_data from (n_days, imp, conv, cost).
    fn tf_map(entries: &[(i64, i64, f64, f64)]) -> Map<String, Value> {
        let mut m = Map::new();
        for &(n, imp, conv, cost) in entries {
            m.insert(
                tf_key(n),
                json!({ "impressions": imp, "clicks": 0, "cost": cost,
                        "conversions": conv, "conv_value": 0.0 }),
            );
        }
        m
    }

    #[test]
    fn trend_classifications_and_edges() {
        let tf5 = &DEFAULT_TIMEFRAMES;
        // GROWING: c7=1.0 > c30=0.5 > c90=0.2, range 80% > 20%
        let d = tf_map(&[
            (7, 100, 7.0, 1.0),
            (30, 100, 15.0, 1.0),
            (90, 100, 18.0, 1.0),
            (180, 100, 18.0, 1.0),
            (365, 100, 18.0, 1.0),
        ]);
        assert_eq!(calc_trend(&d, tf5), "GROWING");

        // DECLINING without COOLING: short=0.7 >= long*0.5
        let d = tf_map(&[
            (7, 100, 4.2, 1.0),
            (30, 100, 24.0, 1.0),
            (90, 100, 90.0, 1.0),
            (180, 100, 180.0, 1.0),
            (365, 100, 365.0, 1.0),
        ]);
        assert_eq!(calc_trend(&d, tf5), "DECLINING");

        // STABLE: all c equal → range 0
        let d = tf_map(&[
            (7, 100, 7.0, 1.0),
            (30, 100, 30.0, 1.0),
            (90, 100, 90.0, 1.0),
            (180, 100, 180.0, 1.0),
            (365, 100, 365.0, 1.0),
        ]);
        assert_eq!(calc_trend(&d, tf5), "STABLE");

        // GROWING edge: a range of exactly 20% is NOT enough (strict >) → STABLE
        // c7=1.0, c30=0.9, c90=0.8: (1.0-0.8)/1.0 = 0.2 → not GROWING; 0.2 <= 0.2 → STABLE
        let d = tf_map(&[
            (7, 100, 7.0, 1.0),
            (30, 100, 27.0, 1.0),
            (90, 100, 72.0, 1.0),
            (180, 100, 144.0, 1.0),
            (365, 100, 292.0, 1.0),
        ]);
        assert_eq!(calc_trend(&d, tf5), "STABLE");

        // COOLING: c90/c180 good, short < long*0.5
        let d = tf_map(&[
            (7, 100, 0.7, 1.0),
            (30, 100, 3.0, 1.0),
            (90, 100, 90.0, 1.0),
            (180, 100, 180.0, 1.0),
            (365, 100, 365.0, 1.0),
        ]);
        assert_eq!(calc_trend(&d, tf5), "COOLING");

        // VOLATILE: not monotonic, range > 20%, no cooling
        let d = tf_map(&[
            (7, 100, 7.0, 1.0),
            (30, 100, 12.0, 1.0),
            (90, 100, 72.0, 1.0),
            (180, 100, 144.0, 1.0),
            (365, 100, 292.0, 1.0),
        ]);
        assert_eq!(calc_trend(&d, tf5), "VOLATILE");

        // INACTIVE: zero conversions everywhere but cost present
        let d = tf_map(&[
            (7, 100, 0.0, 5.0),
            (30, 100, 0.0, 5.0),
            (90, 100, 0.0, 5.0),
            (180, 100, 0.0, 5.0),
            (365, 100, 0.0, 5.0),
        ]);
        assert_eq!(calc_trend(&d, tf5), "INACTIVE");

        // INSUFFICIENT_DATA: total impressions < 50
        let d = tf_map(&[
            (7, 9, 1.0, 1.0),
            (30, 9, 1.0, 1.0),
            (90, 9, 1.0, 1.0),
            (180, 9, 1.0, 1.0),
            (365, 9, 1.0, 1.0),
        ]);
        assert_eq!(calc_trend(&d, tf5), "INSUFFICIENT_DATA");

        // INVISIBLE: reachable only with ≥6 frames (total>=50, max<10)
        let six = [1, 2, 3, 4, 5, 6];
        let d = tf_map(&[
            (1, 9, 1.0, 0.0),
            (2, 9, 1.0, 0.0),
            (3, 9, 1.0, 0.0),
            (4, 9, 1.0, 0.0),
            (5, 9, 1.0, 0.0),
            (6, 9, 1.0, 0.0),
        ]);
        assert_eq!(calc_trend(&d, &six), "INVISIBLE");

        // INSUFFICIENT_DATA: reduced tf list missing 2 of the 3 main frames
        let d = tf_map(&[(7, 200, 7.0, 1.0), (180, 200, 30.0, 1.0)]);
        assert_eq!(calc_trend(&d, &[7, 180]), "INSUFFICIENT_DATA");
    }

    // ── group multiframe (SHOPPING) ─────────────────────────────

    fn shopping_row(
        crit_id: &str,
        case_value: Value,
        cpc: &str,
        m: (i64, i64, i64, f64, f64),
    ) -> Value {
        json!({
            "adGroup": { "id": "77", "name": "AG" },
            "campaign": { "id": "88", "name": "C" },
            "adGroupCriterion": {
                "criterionId": crit_id,
                "status": "ENABLED",
                "listingGroup": { "type": "UNIT", "caseValue": case_value },
                "cpcBidMicros": cpc,
            },
            "metrics": {
                "impressions": m.0.to_string(), "clicks": m.1.to_string(),
                "costMicros": m.2.to_string(), "conversions": m.3, "conversionsValue": m.4,
            }
        })
    }

    #[test]
    fn group_shopping_shape_gaql_and_frame() {
        let brand_cv = json!({ "productBrand": { "value": "ACME" } });
        // same node in all 5 frames
        let mk = |imp: i64, conv: f64| {
            Ok(vec![shopping_row(
                "42",
                brand_cv.clone(),
                "500000",
                (imp, 10, 2_000_000, conv, 50.0),
            )])
        };
        let (c, log) = ctx_queue(vec![
            mk(100, 7.0),
            mk(100, 30.0),
            mk(100, 90.0),
            mk(100, 180.0),
            mk(100, 365.0),
        ]);
        let out = handler_group_multiframe(&c, &json!({"customer_id": "12-3", "adgroup_id": "77"}))
            .unwrap();
        assert_eq!(
            keys_of(&out),
            [
                "customer_id",
                "adgroup_id",
                "campaign_id",
                "campaign_type",
                "timeframes_days",
                "nodes_count",
                "nodes",
                "timeframe_errors",
                "partial_results"
            ]
        );
        assert_eq!(out["customer_id"], "123");
        assert_eq!(out["adgroup_id"], "77");
        assert_eq!(out["campaign_id"], Value::Null);
        assert_eq!(out["campaign_type"], "SHOPPING");
        assert_eq!(out["timeframes_days"], json!([7, 30, 90, 180, 365]));
        assert_eq!(out["nodes_count"], 1);
        assert_eq!(out["timeframe_errors"], json!({}));
        assert_eq!(out["partial_results"], false);

        let node = &out["nodes"][0];
        assert_eq!(
            keys_of(node),
            [
                "node_key",
                "node_label",
                "node_type",
                "cpc_bid",
                "timeframes",
                "trend",
                "needs_drill_down",
                "drill_down_reason"
            ]
        );
        assert_eq!(node["node_key"], "42");
        assert_eq!(node["node_label"], "ACME");
        assert_eq!(node["node_type"], "BRAND");
        assert_eq!(node["cpc_bid"], 0.5);
        assert_eq!(node["trend"], "STABLE");
        // 5 frames in tf_list order, compact shape
        assert_eq!(
            keys_of(&node["timeframes"]),
            ["7d", "30d", "90d", "180d", "365d"]
        );
        let tf7 = &node["timeframes"]["7d"];
        assert_eq!(
            keys_of(tf7),
            ["impressions", "clicks", "cost", "conversions", "conv_value"]
        );
        assert_eq!(tf7["impressions"], 100);
        assert_eq!(tf7["cost"], 2.0);
        assert_eq!(tf7["conversions"], 7.0);

        // 5 GAQL queries in timeframe order, exact text for the 7d one
        let queries = log.lock().unwrap().clone();
        assert_eq!(queries.len(), 5);
        assert!(queries[0].starts_with("SELECT\n        ad_group.id,"));
        assert!(queries[0].contains("WHERE segments.date BETWEEN '2026-08-11' AND '2026-08-17'"));
        assert!(queries[0].ends_with("  AND ad_group.id = 77"));
        assert!(queries[4].contains("BETWEEN '2025-08-18' AND '2026-08-17'"));
    }

    #[test]
    fn group_shopping_label_wart_enum_numeric() {
        let type_cv = json!({ "productType": { "value": "Shoes", "level": "LEVEL2" } });
        let custom_cv =
            json!({ "productCustomAttribute": { "value": "promo", "index": "INDEX0" } });
        let all_cv = json!({});
        let rows = vec![
            shopping_row("1", type_cv, "0", (60, 1, 1_000_000, 1.0, 5.0)),
            shopping_row("2", custom_cv, "0", (60, 1, 1_000_000, 1.0, 5.0)),
            shopping_row("3", all_cv, "0", (60, 1, 1_000_000, 1.0, 5.0)),
        ];
        let (c, _log) = ctx_queue(vec![Ok(rows)]);
        let out = handler_group_multiframe(
            &c,
            &json!({"customer_id": "1", "adgroup_id": "77", "timeframes": [30]}),
        )
        .unwrap();
        let nodes = out["nodes"].as_array().unwrap();
        // ProductTypeLevel.LEVEL2 = 8 in the proto → "(L8)" (kept for output compatibility)
        assert_eq!(nodes[0]["node_label"], "Shoes (L8)");
        assert_eq!(nodes[0]["node_type"], "PRODUCT_TYPE");
        assert_eq!(nodes[0]["cpc_bid"], Value::Null); // cpc 0 → None
                                                      // ProductCustomAttributeIndex.INDEX0 = 7 → "(attr7)"
        assert_eq!(nodes[1]["node_label"], "promo (attr7)");
        assert_eq!(nodes[1]["node_type"], "OTHER");
        // empty case_value → "Everything else" ALL_PRODUCTS, always drill-down
        // (share 1/3 > 0.15 → high_relative_cost too, in the same order)
        assert_eq!(nodes[2]["node_label"], "Everything else");
        assert_eq!(nodes[2]["node_type"], "ALL_PRODUCTS");
        assert_eq!(nodes[2]["needs_drill_down"], true);
        assert_eq!(
            nodes[2]["drill_down_reason"],
            "high_relative_cost; all_products_node"
        );
    }

    #[test]
    fn group_shopping_fill_order_keys_node_late() {
        // node A only in the 7d frame, node B only in the 365d one → for B the timeframes keys
        // start from "365d" (insertion + fill order)
        let brand = |b: &str| json!({ "productBrand": { "value": b } });
        let (c, _log) = ctx_queue(vec![
            Ok(vec![shopping_row(
                "1",
                brand("A"),
                "0",
                (100, 1, 1_000_000, 2.0, 5.0),
            )]),
            Ok(vec![]),
            Ok(vec![]),
            Ok(vec![]),
            Ok(vec![shopping_row(
                "2",
                brand("B"),
                "0",
                (100, 1, 1_000_000, 2.0, 5.0),
            )]),
        ]);
        let out =
            handler_group_multiframe(&c, &json!({"customer_id": "1", "adgroup_id": "7"})).unwrap();
        let nodes = out["nodes"].as_array().unwrap();
        assert_eq!(nodes[0]["node_key"], "1");
        assert_eq!(
            keys_of(&nodes[0]["timeframes"]),
            ["7d", "30d", "90d", "180d", "365d"]
        );
        assert_eq!(nodes[1]["node_key"], "2");
        assert_eq!(
            keys_of(&nodes[1]["timeframes"]),
            ["365d", "7d", "30d", "90d", "180d"]
        );
        // empty frame filled with zeros (int for imp/click, float for the rest)
        let empty = &nodes[1]["timeframes"]["7d"];
        assert_eq!(empty["impressions"], 0);
        assert_eq!(empty["cost"], 0.0);
        assert_eq!(empty["conversions"], 0.0);
    }

    #[test]
    fn group_shopping_drill_down_high_cost_and_edge() {
        // Two nodes in the 30d frame: X cost 8.5 (share ~0.85 > 0.15), trend INACTIVE (zero conv,
        // cost>0) → 2 conditions; Y share exactly 0.15 does NOT count.
        let brand = |b: &str| json!({ "productBrand": { "value": b } });
        let rows = vec![
            shopping_row("1", brand("X"), "0", (100, 1, 8_500_000, 0.0, 0.0)),
            shopping_row("2", brand("Y"), "0", (100, 1, 1_500_000, 3.0, 30.0)),
        ];
        let (c, _log) = ctx_queue(vec![Ok(rows)]);
        let out = handler_group_multiframe(
            &c,
            &json!({"customer_id": "1", "adgroup_id": "7", "timeframes": [30]}),
        )
        .unwrap();
        let nodes = out["nodes"].as_array().unwrap();
        assert_eq!(nodes[0]["trend"], "INACTIVE");
        assert_eq!(nodes[0]["needs_drill_down"], true);
        assert_eq!(
            nodes[0]["drill_down_reason"],
            "trend=INACTIVE; high_relative_cost"
        );
        // Y: share = 1.5/10 = 0.15, not > 0.15; conv rate above average; trend ok
        assert_eq!(nodes[1]["needs_drill_down"], false);
        assert_eq!(nodes[1]["drill_down_reason"], Value::Null);
    }

    #[test]
    fn group_shopping_meta_overwritten_by_the_last_frame() {
        // Same criterion with a different label in the two frames: the LAST one wins (node metadata
        // is reassigned with no guard).
        let brand = |b: &str| json!({ "productBrand": { "value": b } });
        let (c, _log) = ctx_queue(vec![
            Ok(vec![shopping_row(
                "9",
                brand("Old"),
                "100000",
                (100, 1, 1_000_000, 2.0, 5.0),
            )]),
            Ok(vec![shopping_row(
                "9",
                brand("New"),
                "700000",
                (100, 1, 1_000_000, 2.0, 5.0),
            )]),
        ]);
        let out = handler_group_multiframe(
            &c,
            &json!({"customer_id": "1", "adgroup_id": "7", "timeframes": [7, 30]}),
        )
        .unwrap();
        let node = &out["nodes"][0];
        assert_eq!(node["node_label"], "New");
        assert_eq!(node["cpc_bid"], 0.7);
    }

    #[test]
    fn group_shopping_error_timeframe_fault_tolerant() {
        let brand = json!({ "productBrand": { "value": "A" } });
        let api_err = r#"Google Ads API HTTP 400 Bad Request: [{"error":{"code":400,"details":[{"@type":"type.googleapis.com/google.ads.googleads.v24.errors.GoogleAdsFailure","requestId":"r9","errors":[{"errorCode":{"queryError":"UNRECOGNIZED_FIELD"},"message":"bad"}]}]}}]"#;
        let (c, _log) = ctx_queue(vec![
            Ok(vec![shopping_row(
                "1",
                brand,
                "0",
                (100, 1, 1_000_000, 2.0, 5.0),
            )]),
            Err(api_err.to_string().into()),
        ]);
        let out = handler_group_multiframe(
            &c,
            &json!({"customer_id": "1", "adgroup_id": "7", "timeframes": [7, 30]}),
        )
        .unwrap();
        assert_eq!(out["partial_results"], true);
        let e = &out["timeframe_errors"]["30d"];
        assert_eq!(e["error"], true);
        assert_eq!(e["source"], "google_ads_api");
        assert_eq!(e["request_id"], "r9");
        assert_eq!(e["errors"][0]["error_code"], "UNRECOGNIZED_FIELD");
        // the 7d frame survives
        assert_eq!(out["nodes_count"], 1);
    }

    #[test]
    fn group_shopping_empty() {
        let (c, _log) = ctx_queue(vec![Ok(vec![]); 5]);
        let out = handler_group_multiframe(&c, &json!({"customer_id": "1"})).unwrap();
        assert_eq!(out["nodes_count"], 0);
        assert_eq!(out["nodes"], json!([]));
        assert_eq!(out["partial_results"], false);
    }

    // ── group multiframe (PMax) ─────────────────────────────────

    fn pmax_row(brand: Option<&str>, m: (i64, i64, i64, f64, f64)) -> Value {
        let mut seg = json!({ "productTypeL1": "cat" });
        if let Some(b) = brand {
            seg["productBrand"] = json!(b);
        }
        json!({
            "campaign": { "id": "5", "name": "PM" },
            "segments": seg,
            "metrics": {
                "impressions": m.0.to_string(), "clicks": m.1.to_string(),
                "costMicros": m.2.to_string(), "conversions": m.3, "conversionsValue": m.4,
            }
        })
    }

    #[test]
    fn group_pmax_envelope_dim_default_and_not_classified() {
        let (c, log) = ctx_queue(vec![Ok(vec![
            pmax_row(Some("ACME"), (100, 10, 2_000_000, 3.0, 30.0)),
            pmax_row(None, (50, 5, 1_000_000, 1.0, 10.0)),
        ])]);
        let out = handler_group_multiframe(
            &c,
            &json!({"customer_id": "1", "campaign_id": "5",
                    "campaign_type": "PERFORMANCE_MAX", "timeframes": [30]}),
        )
        .unwrap();
        // PMax envelope: no adgroup_id, with segment_dimension
        assert_eq!(
            keys_of(&out),
            [
                "customer_id",
                "campaign_id",
                "campaign_type",
                "segment_dimension",
                "timeframes_days",
                "nodes_count",
                "nodes",
                "timeframe_errors",
                "partial_results"
            ]
        );
        assert_eq!(out["campaign_type"], "PERFORMANCE_MAX");
        assert_eq!(out["segment_dimension"], "BRAND");
        assert_eq!(out["nodes_count"], 2);
        let nodes = out["nodes"].as_array().unwrap();
        assert_eq!(nodes[0]["node_key"], "ACME");
        assert_eq!(nodes[0]["node_label"], "ACME");
        assert_eq!(nodes[0]["node_type"], "BRAND");
        assert_eq!(nodes[0]["cpc_bid"], Value::Null);
        assert_eq!(nodes[1]["node_key"], "(unclassified)");
        // GAQL: campaign.id + impressions >= 1
        let g = log.lock().unwrap()[0].clone();
        assert!(g.starts_with("SELECT\n        campaign.id,"));
        assert!(g.contains("AND campaign.id = 5"));
        assert!(g.ends_with("AND metrics.impressions >= 1"));
    }

    #[test]
    fn group_pmax_campaign_id_required_and_type_wart() {
        // any campaign_type ≠ SHOPPING routes to PMax (kept for output compatibility)
        let (c, _log) = ctx_queue(vec![]);
        let err =
            handler_group_multiframe(&c, &json!({"customer_id": "1", "campaign_type": "pmax"}))
                .unwrap_err();
        assert_eq!(
            err,
            "campaign_id is required for campaign_type=PERFORMANCE_MAX"
        );

        // and with campaign_id the output still declares PERFORMANCE_MAX
        let (c2, _log2) = ctx_queue(vec![Ok(vec![]); 5]);
        let out = handler_group_multiframe(
            &c2,
            &json!({"customer_id": "1", "campaign_type": "garbage", "campaign_id": "5",
                    "segment_dimension": "product_type_l1"}),
        )
        .unwrap();
        assert_eq!(out["campaign_type"], "PERFORMANCE_MAX");
        assert_eq!(out["segment_dimension"], "PRODUCT_TYPE_L1");
        assert_eq!(out["nodes"], json!([]));
    }

    #[test]
    fn group_pmax_custom_label_always_not_classified() {
        let (c, _log) = ctx_queue(vec![Ok(vec![pmax_row(
            Some("ACME"),
            (100, 10, 2_000_000, 3.0, 30.0),
        )])]);
        let out = handler_group_multiframe(
            &c,
            &json!({"customer_id": "1", "campaign_id": "5", "campaign_type": "PERFORMANCE_MAX",
                    "segment_dimension": "CUSTOM_LABEL_0", "timeframes": [30]}),
        )
        .unwrap();
        // the field is not selected in the query → the key is always the placeholder
        assert_eq!(out["nodes"][0]["node_key"], "(unclassified)");
        assert_eq!(out["nodes"][0]["node_type"], "OTHER");
    }

    // ── product multiframe ──────────────────────────────────────

    fn product_row(pid: &str, m: (i64, i64, i64, f64, f64)) -> Value {
        json!({
            "campaign": { "id": "5", "name": "C" },
            "segments": {
                "productItemId": pid,
                "productTitle": format!("T-{pid}"),
                "productBrand": "ACME",
                "productTypeL1": "cat",
                "productTypeL2": "sub",
            },
            "metrics": {
                "impressions": m.0.to_string(), "clicks": m.1.to_string(),
                "costMicros": m.2.to_string(), "conversions": m.3, "conversionsValue": m.4,
            }
        })
    }

    #[test]
    fn product_shape_totals_and_gaql() {
        let rows = vec![
            product_row("sku1", (100, 10, 8_000_000, 5.0, 100.0)),
            product_row("sku2", (100, 10, 2_000_000, 0.0, 0.0)),
        ];
        let (c, log) = ctx_queue(vec![Ok(rows); 5]);
        let out = handler_product_multiframe(
            &c,
            &json!({"customer_id": "12-3", "campaign_id": "5", "brand": "O'Brien"}),
        )
        .unwrap();
        assert_eq!(
            keys_of(&out),
            [
                "customer_id",
                "campaign_id",
                "timeframes_days",
                "items_count",
                "campaign_totals",
                "items",
                "timeframe_errors",
                "partial_results"
            ]
        );
        assert_eq!(out["customer_id"], "123");
        assert_eq!(out["campaign_id"], "5");
        assert_eq!(out["items_count"], 2);

        // campaign_totals: keys in the 5 frames, shape with derived metrics
        assert_eq!(
            keys_of(&out["campaign_totals"]),
            ["7d", "30d", "90d", "180d", "365d"]
        );
        let t30 = &out["campaign_totals"]["30d"];
        assert_eq!(
            keys_of(t30),
            [
                "impressions",
                "clicks",
                "cost",
                "conversions",
                "conv_value",
                "roas",
                "cpa"
            ]
        );
        assert_eq!(t30["impressions"], 200);
        assert_eq!(t30["cost"], 10.0);
        assert_eq!(t30["conversions"], 5.0);
        assert_eq!(t30["conv_value"], 100.0);
        assert_eq!(t30["roas"], 10.0); // 100/10
        assert_eq!(t30["cpa"], 2.0); // 10/5

        let item = &out["items"][0];
        assert_eq!(
            keys_of(item),
            [
                "item_id",
                "title",
                "brand",
                "product_type_l1",
                "category",
                "trend",
                "timeframes"
            ]
        );
        assert_eq!(item["item_id"], "sku1");
        assert_eq!(item["title"], "T-sku1");
        assert_eq!(item["brand"], "ACME");
        assert_eq!(item["product_type_l1"], "cat");

        // GAQL: filters, apostrophe escaping, default LIMIT 300
        let g = log.lock().unwrap()[0].clone();
        assert!(g.starts_with("SELECT\n        campaign.id,"));
        assert!(g.contains("WHERE segments.date BETWEEN '2026-08-11' AND '2026-08-17'"));
        assert!(g.contains("\n  AND metrics.impressions >= 1"));
        assert!(g.contains("\n  AND campaign.id = 5"));
        assert!(g.contains("\n  AND segments.product_brand = 'O\\'Brien'"));
        assert!(g.ends_with("LIMIT 300"));
    }

    #[test]
    fn product_classification_thresholds_and_edges() {
        // 30d total = 100; with marginal_cost_pct=0.01 every product is >= 1% except the zero-cost
        // one.
        let rows = vec![
            product_row("ex", (1000, 10, 40_000_000, 4.0, 400.0)), // roas 10.0 → EXCELLENT (>=)
            product_row("acc", (1000, 10, 30_000_000, 4.0, 90.0)), // roas 3.0 → ACCEPTABLE (>=)
            product_row("poor", (1000, 10, 20_000_000, 4.0, 59.8)), // roas 2.99 → POOR
            product_row("spor", (1000, 10, 8_000_000, 3.0, 90.0)), // conv 3 NOT > 3 → SPORADIC
            product_row("cnc", (1000, 10, 2_000_000, 0.0, 0.0)), // 2% share, 0 conv → COST_NO_CONV
            product_row("zero", (1000, 10, 0, 0.0, 0.0)),        // cost 0 → MARGINAL (quirk)
        ];
        let (c, _log) = ctx_queue(vec![Ok(rows)]);
        let out = handler_product_multiframe(&c, &json!({"customer_id": "1", "timeframes": [30]}))
            .unwrap();
        let items = out["items"].as_array().unwrap();
        let cat: Vec<&str> = items
            .iter()
            .map(|i| i["category"].as_str().unwrap())
            .collect();
        assert_eq!(
            cat,
            [
                "EXCELLENT_ROAS",
                "ACCEPTABLE_ROAS",
                "POOR_ROAS",
                "SPORADIC",
                "COST_NO_CONV",
                "MARGINAL"
            ]
        );
    }

    #[test]
    fn product_invisible_only_with_pct_zero() {
        // With marginal_cost_pct=0.0 the MARGINAL branch does not swallow zero-cost products
        let rows = vec![
            product_row("pay", (1000, 10, 10_000_000, 0.0, 0.0)),
            product_row("ghost", (1000, 0, 0, 0.0, 0.0)),
        ];
        let (c, _log) = ctx_queue(vec![Ok(rows)]);
        let out = handler_product_multiframe(
            &c,
            &json!({"customer_id": "1", "timeframes": [30], "marginal_cost_pct": 0.0}),
        )
        .unwrap();
        assert_eq!(out["items"][0]["category"], "COST_NO_CONV");
        assert_eq!(out["items"][1]["category"], "INVISIBLE");
        // trend of the invisible product: total imp >= 50 on a single frame, no cost → not
        // INACTIVE; only one c available → INSUFFICIENT_DATA
        assert_eq!(out["items"][1]["trend"], "INSUFFICIENT_DATA");
    }

    #[test]
    fn product_thresholds_custom_and_item_ids_gaql() {
        let rows = vec![product_row("a", (1000, 10, 50_000_000, 6.0, 250.0))];
        let (c, log) = ctx_queue(vec![Ok(rows)]);
        let out = handler_product_multiframe(
            &c,
            &json!({"customer_id": "1", "timeframes": [30], "item_ids": ["a", "b"],
                    "roas_excellent": 5.0, "sporadic_conv_max": 6, "limit": 40}),
        )
        .unwrap();
        // conv 6 NOT > 6 → SPORADIC even with roas 5.0
        assert_eq!(out["items"][0]["category"], "SPORADIC");
        let g = log.lock().unwrap()[0].clone();
        assert!(g.contains("segments.product_item_id IN ('a', 'b')"));
        assert!(g.ends_with("LIMIT 40"));
    }

    #[test]
    fn product_no_id_placeholder_and_sums_float() {
        // missing productItemId → "(no_id)"; conversions summed as floats:
        // 0.1 + 0.2 → 0.30000000000000004 → round2 → 0.3
        let mut r1 = product_row("", (30, 1, 1_000_000, 0.1, 1.0));
        r1["segments"]
            .as_object_mut()
            .unwrap()
            .remove("productItemId");
        let mut r2 = product_row("", (30, 1, 1_000_000, 0.2, 1.0));
        r2["segments"]
            .as_object_mut()
            .unwrap()
            .remove("productItemId");
        let (c, _log) = ctx_queue(vec![Ok(vec![r1, r2])]);
        let out = handler_product_multiframe(&c, &json!({"customer_id": "1", "timeframes": [30]}))
            .unwrap();
        let item = &out["items"][0];
        assert_eq!(item["item_id"], "(no_id)");
        assert_eq!(item["timeframes"]["30d"]["conversions"], 0.3);
        assert_eq!(item["timeframes"]["30d"]["impressions"], 60);
    }

    #[test]
    fn product_error_timeframe_and_empty() {
        let (c, _log) = ctx_queue(vec![
            Err("connection refused".to_string().into()),
            Ok(vec![]),
        ]);
        let out =
            handler_product_multiframe(&c, &json!({"customer_id": "1", "timeframes": [7, 30]}))
                .unwrap();
        assert_eq!(out["items_count"], 0);
        assert_eq!(out["partial_results"], true);
        let e = &out["timeframe_errors"]["7d"];
        assert_eq!(e["source"], "internal");
        assert_eq!(e["errors"][0]["message"], "connection refused");
        assert_eq!(e["errors"][0]["type"], "TransportError");
        // campaign_totals present even with no items (all zero)
        assert_eq!(out["campaign_totals"]["30d"]["cost"], 0.0);
        assert_eq!(out["campaign_totals"]["30d"]["roas"], 0.0);
    }

    #[test]
    fn registry_three_tool_without_cap() {
        let ts = tools::<Context>();
        assert_eq!(
            ts.iter().map(|t| t.name).collect::<Vec<_>>(),
            [
                "gads_get_campaign_bidding_info",
                "gads_get_product_group_performance_multiframe",
                "gads_get_product_performance_multiframe"
            ]
        );
        assert!(ts.iter().all(|t| t.cap.is_none() && t.row_sink.is_none()));
    }
}
