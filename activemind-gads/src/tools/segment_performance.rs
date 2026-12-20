//! `gads_get_segment_performance`: breakdown by device | network | audience | age | gender |
//! parental | income. A host row cap (sorted by `cost`) is a no-op
//! on the audience path, which emits `audiences`, not `rows`.
//!
//! Period: a `DateWindow` resolved once in the handler (free dates > `date_range` preset > legacy
//! `lookback_days`, default lookback 30). The `lookback_days` branch keeps its own logic: native
//! literals ONLY for {7, 14, 30} (LAST_90_DAYS does not exist in GAQL), otherwise `BETWEEN` with
//! **today included** (start = today - (n-1), end = today), while presets end yesterday. With a
//! preset or free dates the envelope carries `lookback_days: null` + `date_range: <label>`.
//!
//! The `segment == "audience"` path delegates to `audiences::audience_performance`.
//!
//! Output rows are compact: base metrics only, no derived ones.

use activemind_utils::Error;
use std::collections::{BTreeMap, HashMap};

use crate::dates::{DateDefaults, DateWindow};
use crate::gaql;
use crate::metrics::{dec_from_json_number, i64_of, micros_to_decimal, quantize2_f64};
use crate::transport::results_from_chunks;
use chrono::{Datelike, Days};
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;
use serde_json::{json, Map, Value};

use super::network_channels::{
    aggregate as aggregate_channels, cost_shares, row_from_rest, Bucket, ChannelRow, CHANNELS,
};
use activemind_utils::tool::{CapSpec, RowSink, Tool};

use crate::AdsContext;

const METRIC_FIELDS: &str = "metrics.impressions, metrics.clicks, metrics.cost_micros, \
    metrics.conversions, metrics.conversions_value";

/// Period keys in the envelope: `lookback_days` (null outside the legacy branch) and, only with a
/// preset or free dates, `date_range`.
pub(crate) fn insert_period(out: &mut Map<String, Value>, window: &DateWindow) {
    out.insert("lookback_days".into(), json!(window.lookback_days));
    if window.lookback_days.is_none() {
        out.insert("date_range".into(), json!(window.label));
    }
}

/// Campaign filter: dashes removed, empty = no filter. Appended inline (GAQL is not
/// whitespace-sensitive).
fn campaign_filter(campaign_id: Option<&str>) -> Result<String, Error> {
    let Some(cid) = campaign_id else {
        return Ok(String::new());
    };
    let cid = cid.replace('-', "");
    let cid = cid.trim();
    if cid.is_empty() {
        return Ok(String::new());
    }
    let cid = gaql::numeric_id(cid, "campaign_id")?;
    Ok(format!(" AND campaign.id = {cid}"))
}

struct SegAgg {
    label: String,
    impressions: i64,
    clicks: i64,
    cost_micros: i64,
    conversions: Decimal,
    conversions_value: Decimal,
}

/// Aggregates metrics per label (first-occurrence order, exact decimal accumulation).
fn aggregate(rows: &[Value], key_of: impl Fn(&Value) -> String) -> Vec<SegAgg> {
    let mut order: Vec<String> = Vec::new();
    let mut by_key: HashMap<String, SegAgg> = HashMap::new();
    for row in rows {
        let label = key_of(row);
        let bucket = by_key.entry(label.clone()).or_insert_with(|| {
            order.push(label.clone());
            SegAgg {
                label,
                impressions: 0,
                clicks: 0,
                cost_micros: 0,
                conversions: Decimal::ZERO,
                conversions_value: Decimal::ZERO,
            }
        });
        bucket.impressions += i64_of(&row["metrics"]["impressions"]);
        bucket.clicks += i64_of(&row["metrics"]["clicks"]);
        bucket.cost_micros += i64_of(&row["metrics"]["costMicros"]);
        bucket.conversions += dec_from_json_number(&row["metrics"]["conversions"]);
        bucket.conversions_value += dec_from_json_number(&row["metrics"]["conversionsValue"]);
    }
    order
        .into_iter()
        .map(|label| by_key.remove(&label).expect("label present"))
        .collect()
}

/// Decimal sum → f64 → decimal → quantized to 2 decimals: the bucket goes through a float before
/// the base metrics are built; the round trip is kept for output compatibility.
fn quantize2_via_f64(d: Decimal) -> f64 {
    quantize2_f64(dec_from_json_number(&Value::from(
        d.to_f64().unwrap_or(0.0),
    )))
}

/// Segment row: dimension_value and base metrics, no derived ones (compact output).
fn segment_row(agg: &SegAgg) -> Value {
    let mut row = Map::new();
    row.insert("dimension_value".into(), json!(agg.label));
    row.insert("impressions".into(), json!(agg.impressions));
    row.insert("clicks".into(), json!(agg.clicks));
    row.insert(
        "cost".into(),
        json!(quantize2_f64(micros_to_decimal(agg.cost_micros))),
    );
    row.insert(
        "conversions".into(),
        json!(quantize2_via_f64(agg.conversions)),
    );
    row.insert(
        "conversions_value".into(),
        json!(quantize2_via_f64(agg.conversions_value)),
    );
    Value::Object(row)
}

/// Body shared by the device/network/demographic breakdowns: query, aggregation by label (missing
/// enum → "UNSPECIFIED", the proto default), stable sort by impressions desc, envelope {dimension,
/// lookback_days, campaign_id, rows}.
#[allow(clippy::too_many_arguments)]
fn breakdown<C: AdsContext>(
    ctx: &C,
    customer_id_raw: &str,
    campaign_id: Option<&str>,
    window: &DateWindow,
    select_field: &str,
    from_view: &str,
    dimension: &str,
    key_of: impl Fn(&Value) -> String,
) -> Result<Value, Error> {
    let customer_id = gaql::clean_customer_id(customer_id_raw);
    if customer_id.is_empty() {
        return Err(Error::invalid("missing customer_id"));
    }
    let clause = window.gaql_clause();
    let filter = campaign_filter(campaign_id)?;
    let gaql_query = format!(
        "SELECT {select_field}, {METRIC_FIELDS} FROM {from_view} \
         WHERE segments.date {clause}{filter}"
    );
    let rows = results_from_chunks(&ctx.ads().search_stream(&customer_id, &gaql_query)?)?;

    let mut aggregated = aggregate(&rows, key_of);
    // stable sort by impressions desc
    aggregated.sort_by_key(|a| std::cmp::Reverse(a.impressions));
    let out_rows: Vec<Value> = aggregated.iter().map(segment_row).collect();

    let mut out = Map::new();
    out.insert("dimension".into(), json!(dimension));
    insert_period(&mut out, window);
    out.insert("campaign_id".into(), json!(campaign_id));
    out.insert("rows".into(), Value::Array(out_rows));
    Ok(Value::Object(out))
}

/// The 5 base metrics of a network-mix `Bucket`, with the same float→decimal round trip as
/// `segment_row`.
fn bucket_metrics(b: &Bucket) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("impressions".into(), json!(b.impressions));
    m.insert("clicks".into(), json!(b.clicks));
    m.insert(
        "cost".into(),
        json!(quantize2_f64(micros_to_decimal(b.cost_micros))),
    );
    m.insert(
        "conversions".into(),
        json!(quantize2_via_f64(b.conversions)),
    );
    m.insert(
        "conversions_value".into(),
        json!(quantize2_via_f64(b.conversions_value)),
    );
    m
}

/// `{channel: metrics + cost_share_pct}` and the shares, in the fixed order of `CHANNELS` (only the
/// channels present).
fn channels_block(by_channel: &[(String, Bucket)]) -> (Map<String, Value>, Map<String, Value>) {
    let lookup = |ch: &str| by_channel.iter().find(|(c, _)| c == ch).map(|(_, b)| b);
    let costs: Vec<(&str, i64)> = CHANNELS
        .iter()
        .filter_map(|ch| lookup(ch).map(|b| (*ch, b.cost_micros)))
        .collect();
    let mut block = Map::new();
    let mut shares = Map::new();
    for (ch, pct) in cost_shares(&costs) {
        let mut m = bucket_metrics(lookup(&ch).expect("channel present"));
        m.insert("cost_share_pct".into(), json!(pct));
        block.insert(ch.clone(), Value::Object(m));
        shares.insert(ch, json!(pct));
    }
    (block, shares)
}

/// Groups the buckets of `aggregate_channels` by a derived key, in first-occurrence order; within
/// each group the channels keep the order in which they appeared.
fn group_buckets<K: Clone + Eq + std::hash::Hash>(
    agg: Vec<(super::network_channels::AggKey, Bucket)>,
    key_of: impl Fn(&super::network_channels::AggKey) -> K,
) -> Vec<(K, Vec<(String, Bucket)>)> {
    let mut out: Vec<(K, Vec<(String, Bucket)>)> = Vec::new();
    let mut index: HashMap<K, usize> = HashMap::new();
    for (key, bucket) in agg {
        let group = key_of(&key);
        let pos = *index.entry(group.clone()).or_insert_with(|| {
            out.push((group, Vec::new()));
            out.len() - 1
        });
        out[pos].1.push((key.2, bucket));
    }
    out
}

/// Network mix in 8 channels: `rows` = totals per channel (≤ 9
/// rows), `by_campaign` the per-campaign detail sorted by cost, `weekly` the series per ISO week
/// (`partial` on the current week).
#[allow(clippy::too_many_arguments)]
fn channel_breakdown<C: AdsContext>(
    ctx: &C,
    customer_id_raw: &str,
    campaign_id: Option<&str>,
    window: &DateWindow,
    group_by_campaign: bool,
    granularity: &str,
    pmax_only: bool,
) -> Result<Value, Error> {
    let customer_id = gaql::clean_customer_id(customer_id_raw);
    if customer_id.is_empty() {
        return Err(Error::invalid("missing customer_id"));
    }
    if !matches!(granularity, "total" | "week") {
        return Err(Error::invalid(format!(
            "invalid granularity: '{granularity}'. Use total | week."
        )));
    }
    let today = ctx.today();

    let mut select = vec![
        "segments.ad_network_type",
        "segments.ad_using_product_data",
        "campaign.advertising_channel_type",
    ];
    if group_by_campaign {
        select.extend(["campaign.id", "campaign.name"]);
    }
    if granularity == "week" {
        select.push("segments.week");
    }
    let clause = window.gaql_clause();
    let pmax = if pmax_only {
        " AND campaign.advertising_channel_type = 'PERFORMANCE_MAX'"
    } else {
        ""
    };
    let filter = campaign_filter(campaign_id)?;
    let gaql_query = format!(
        "SELECT {}, {METRIC_FIELDS} FROM campaign WHERE segments.date {clause}{pmax}{filter}",
        select.join(", ")
    );
    let rows = results_from_chunks(&ctx.ads().search_stream(&customer_id, &gaql_query)?)?;
    let crows: Vec<ChannelRow> = rows.iter().map(row_from_rest).collect();

    let totals: Vec<(String, Bucket)> = aggregate_channels(&crows, false, false)
        .into_iter()
        .map(|(k, b)| (k.2, b))
        .collect();
    let (block, shares) = channels_block(&totals);
    let out_rows: Vec<Value> = block
        .into_iter()
        .map(|(ch, m)| {
            let mut row = Map::new();
            row.insert("dimension_value".into(), json!(ch));
            row.extend(m.as_object().expect("channel block").clone());
            Value::Object(row)
        })
        .collect();
    let mut unmapped: Vec<&str> = crows
        .iter()
        .filter(|r| r.channel == "other" && !r.network.is_empty())
        .map(|r| r.network.as_str())
        .collect();
    unmapped.sort_unstable();
    unmapped.dedup();

    let mut out = Map::new();
    out.insert("dimension".into(), json!("channel"));
    insert_period(&mut out, window);
    out.insert("campaign_id".into(), json!(campaign_id));
    out.insert("pmax_only".into(), json!(pmax_only));
    out.insert("granularity".into(), json!(granularity));
    out.insert("rows".into(), Value::Array(out_rows));
    out.insert("shares".into(), Value::Object(shares));
    out.insert("unmapped_networks".into(), json!(unmapped));

    if group_by_campaign {
        let mut by_campaign: Vec<(i64, Value)> =
            group_buckets(aggregate_channels(&crows, true, false), |k| {
                k.0.clone().unwrap_or_default()
            })
            .into_iter()
            .map(|(cid, chans)| {
                let mut total = Bucket::default();
                for (_, b) in &chans {
                    total.merge(b);
                }
                let (cblock, _) = channels_block(&chans);
                let mut entry = Map::new();
                entry.insert("campaign_id".into(), json!(cid));
                entry.insert("campaign_name".into(), json!(total.campaign_name));
                entry.extend(bucket_metrics(&total));
                entry.insert("channels".into(), Value::Object(cblock));
                (total.cost_micros, Value::Object(entry))
            })
            .collect();
        // stable sort by cost desc
        by_campaign.sort_by_key(|(cost, _)| std::cmp::Reverse(*cost));
        out.insert(
            "by_campaign".into(),
            Value::Array(by_campaign.into_iter().map(|(_, e)| e).collect()),
        );
    }

    if granularity == "week" {
        let this_monday =
            (today - Days::new(u64::from(today.weekday().num_days_from_monday()))).to_string();
        let groups: BTreeMap<(String, String), Vec<(String, Bucket)>> =
            group_buckets(aggregate_channels(&crows, group_by_campaign, true), |k| {
                (
                    k.1.clone().unwrap_or_default(),
                    k.0.clone().unwrap_or_default(),
                )
            })
            .into_iter()
            .collect();
        let mut weekly = Vec::new();
        for ((period, cid), chans) in groups {
            let (cblock, _) = channels_block(&chans);
            let name = chans.iter().find_map(|(_, b)| b.campaign_name.clone());
            for ch in CHANNELS {
                let Some(metrics) = cblock.get(ch) else {
                    continue;
                };
                let mut entry = Map::new();
                entry.insert("week".into(), json!(period));
                entry.insert("partial".into(), json!(period == this_monday));
                if group_by_campaign {
                    entry.insert("campaign_id".into(), json!(cid));
                    entry.insert("campaign_name".into(), json!(name));
                }
                entry.insert("channel".into(), json!(ch));
                entry.extend(metrics.as_object().expect("channel block").clone());
                weekly.push(Value::Object(entry));
            }
        }
        out.insert("weekly".into(), Value::Array(weekly));
    }

    Ok(Value::Object(out))
}

/// (GAQL view, GAQL field, REST path under adGroupCriterion) per demographic dimension.
fn demo_cfg(dimension: &str) -> Option<(&'static str, &'static str, [&'static str; 2])> {
    match dimension {
        "age" => Some((
            "age_range_view",
            "ad_group_criterion.age_range.type",
            ["ageRange", "type"],
        )),
        "gender" => Some((
            "gender_view",
            "ad_group_criterion.gender.type",
            ["gender", "type"],
        )),
        "parental" => Some((
            "parental_status_view",
            "ad_group_criterion.parental_status.type",
            ["parentalStatus", "type"],
        )),
        "income" => Some((
            "income_range_view",
            "ad_group_criterion.income_range.type",
            ["incomeRange", "type"],
        )),
        _ => None,
    }
}

/// The segments routed by `handler` (the match below must cover them all).
const SEGMENTS: [&str; 8] = [
    "device", "network", "channel", "audience", "age", "gender", "parental", "income",
];

fn invalid_segment(segment: &str) -> String {
    format!(
        "invalid segment: '{segment}'. Use device | network | channel | \
         audience | age | gender | parental | income."
    )
}

fn handler<C: AdsContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    let segment = args["segment"].as_str().unwrap_or("");
    let customer_id_raw = args["customer_id"].as_str().unwrap_or("");
    let campaign_id = args["campaign_id"].as_str();
    if !SEGMENTS.contains(&segment) {
        return Err(Error::invalid(invalid_segment(segment)));
    }
    // Error order: customer_id first, then the period.
    if gaql::clean_customer_id(customer_id_raw).is_empty() {
        return Err(Error::invalid("missing customer_id"));
    }
    let dated = ["start_date", "end_date", "date_range"]
        .iter()
        .any(|k| args[*k].is_string());
    if segment == "audience" && !dated {
        super::audiences::audience_lookback(args["lookback_days"].as_i64().unwrap_or(30))?;
    }
    let window = DateWindow::from_args(args, &DateDefaults::Lookback(30), ctx.today())?;

    match segment {
        "device" => breakdown(
            ctx,
            customer_id_raw,
            campaign_id,
            &window,
            "segments.device",
            "campaign",
            "device",
            |row| {
                row["segments"]["device"]
                    .as_str()
                    .unwrap_or("UNSPECIFIED")
                    .to_string()
            },
        ),
        "network" => breakdown(
            ctx,
            customer_id_raw,
            campaign_id,
            &window,
            "segments.ad_network_type",
            "campaign",
            "ad_network_type",
            |row| {
                row["segments"]["adNetworkType"]
                    .as_str()
                    .unwrap_or("UNSPECIFIED")
                    .to_string()
            },
        ),
        "channel" => channel_breakdown(
            ctx,
            customer_id_raw,
            campaign_id,
            &window,
            args["group_by_campaign"].as_bool().unwrap_or(false),
            args["granularity"].as_str().unwrap_or("total"),
            args["pmax_only"].as_bool().unwrap_or(true),
        ),
        "audience" => {
            super::audiences::audience_performance(ctx, customer_id_raw, campaign_id, &window)
        }
        "age" | "gender" | "parental" | "income" => {
            let (view, field, rest_path) = demo_cfg(segment).expect("known demographic dimension");
            breakdown(
                ctx,
                customer_id_raw,
                campaign_id,
                &window,
                field,
                view,
                segment,
                move |row| {
                    row["adGroupCriterion"][rest_path[0]][rest_path[1]]
                        .as_str()
                        .unwrap_or("UNSPECIFIED")
                        .to_string()
                },
            )
        }
        other => Err(Error::invalid(invalid_segment(other))),
    }
}

pub fn tools<C: AdsContext>() -> Vec<Tool<C>> {
    vec![Tool {
        name: "gads_get_segment_performance",
        description: "Performance breakdown by segment. segment: device | network | channel | audience | age | gender | parental | income. channel = network mix in 8 channels: SEARCH with product data = shopping, without = search, CONTENT = display, then youtube, gmail, discover, maps, partners; options group_by_campaign, granularity total|week, pmax_only (default true). campaign_id optional filter; Period: lookback_days 1-365 (default 30, today included; for audience only 7|14|30|90) or date_range Google Ads preset (LAST_7_DAYS | LAST_14_DAYS | LAST_30_DAYS | THIS_MONTH | LAST_MONTH | LAST_90_DAYS | TODAY | YESTERDAY | LAST_BUSINESS_WEEK | THIS_WEEK_SUN_TODAY | THIS_WEEK_MON_TODAY | LAST_WEEK_SUN_SAT | LAST_WEEK_MON_SUN) or ISO start_date/end_date (max 365 days, no future dates): explicit dates > date_range > lookback_days; with a preset or explicit dates the envelope carries lookback_days null and date_range. Returns JSON with a rows array {dimension_value, impressions, clicks, cost, conversions, conversions_value}; for channel also cost_share_pct, shares, unmapped_networks (+ by_campaign, weekly); for audience: audiences aggregated by (kind, id), top 50 by cost.",
        input_schema: || {
            json!({
                "type": "object",
                "properties": {
                    "customer_id": { "type": "string", "description": "Account ID without dashes" },
                    "segment": { "type": "string", "description": "device | network | channel | audience | age | gender | parental | income" },
                    "campaign_id": { "type": ["string", "null"], "description": "Optional campaign ID to filter by" },
                    "lookback_days": { "type": "integer", "default": 30, "description": "Window of 1-365 days (default 30, today included)" },
                    "date_range": { "type": ["string", "null"], "description": "Google Ads preset; takes precedence over lookback_days" },
                    "start_date": { "type": ["string", "null"], "description": "YYYY-MM-DD (with end_date; takes precedence over everything)" },
                    "end_date": { "type": ["string", "null"], "description": "YYYY-MM-DD (with start_date)" },
                    "group_by_campaign": { "type": "boolean", "default": false, "description": "segment=channel only: adds by_campaign (mix per campaign, sorted by cost)" },
                    "granularity": { "type": "string", "enum": ["total", "week"], "default": "total", "description": "segment=channel only: week adds the weekly series per ISO week (partial on the current week)" },
                    "pmax_only": { "type": "boolean", "default": true, "description": "segment=channel only: restricts to Performance Max campaigns (false = all)" }
                },
                "required": ["customer_id", "segment"]
            })
        },
        handler,
        cap: Some(CapSpec {
            row_key: "rows",
            sort_field: Some("cost"),
        }),
        row_sink: Some(RowSink::export_only("rows", "segment-perf", "segments").with_alt("audiences")),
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

    fn ctx_with_log(rows: Vec<Value>) -> (Context, Arc<std::sync::Mutex<Vec<String>>>) {
        let log = Arc::new(std::sync::Mutex::new(vec![]));
        let mut c = Context::new(Arc::new(Stub(json!([{ "results": rows }]), log.clone())));
        c.today = Arc::new(|| chrono::NaiveDate::from_ymd_opt(2026, 8, 18).unwrap());
        (c, log)
    }

    fn ctx(rows: Vec<Value>) -> Context {
        ctx_with_log(rows).0
    }

    fn device_row(device: &str, imp: &str, cost_micros: &str, conv: f64) -> Value {
        json!({ "segments": { "device": device },
                "metrics": { "impressions": imp, "clicks": "10",
                              "costMicros": cost_micros,
                              "conversions": conv, "conversionsValue": 0.0 } })
    }

    #[test]
    fn device_aggregates_and_sorts_by_impressions_stable() {
        // MOBILE 100+100=200, DESKTOP 200: tie → first-occurrence order
        let c = ctx(vec![
            device_row("MOBILE", "100", "1000000", 0.1),
            device_row("DESKTOP", "200", "3000000", 0.0),
            device_row("MOBILE", "100", "500000", 0.2),
        ]);
        let out = handler(&c, &json!({"customer_id": "123-456", "segment": "device"})).unwrap();
        assert_eq!(out["dimension"], "device");
        assert_eq!(out["lookback_days"], 30);
        assert_eq!(out["campaign_id"], Value::Null);
        let rows = out["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["dimension_value"], "MOBILE"); // stable on ties
        assert_eq!(rows[0]["impressions"], 200);
        assert_eq!(rows[0]["cost"], 1.5);
        // Decimal accumulation: 0.1 + 0.2 = exactly 0.3 (not 0.30000000000000004)
        assert_eq!(rows[0]["conversions"], 0.3);
        assert_eq!(rows[1]["dimension_value"], "DESKTOP");
        // compact shape: no derived metrics
        let keys: Vec<&String> = rows[0].as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            [
                "dimension_value",
                "impressions",
                "clicks",
                "cost",
                "conversions",
                "conversions_value"
            ]
        );
    }

    #[test]
    fn network_dimension_label_and_gaql() {
        let (c, log) = ctx_with_log(vec![json!({
            "segments": { "adNetworkType": "SEARCH" },
            "metrics": { "impressions": "5", "clicks": "1", "costMicros": "100000",
                          "conversions": 0.0, "conversionsValue": 0.0 } })]);
        let out = handler(&c, &json!({"customer_id": "1", "segment": "network"})).unwrap();
        assert_eq!(out["dimension"], "ad_network_type");
        assert_eq!(out["rows"][0]["dimension_value"], "SEARCH");
        let gaql_sent = log.lock().unwrap()[0].clone();
        assert!(gaql_sent.contains("SELECT segments.ad_network_type,"));
        assert!(gaql_sent.contains("FROM campaign"));
        assert!(gaql_sent.contains("segments.date DURING LAST_30_DAYS"));
    }

    #[test]
    fn demographic_age_view_and_label() {
        let (c, log) = ctx_with_log(vec![json!({
            "adGroupCriterion": { "ageRange": { "type": "AGE_RANGE_18_24" } },
            "metrics": { "impressions": "50", "clicks": "5", "costMicros": "2500000",
                          "conversions": 1.0, "conversionsValue": 10.0 } })]);
        let out = handler(&c, &json!({"customer_id": "1", "segment": "age"})).unwrap();
        assert_eq!(out["dimension"], "age");
        let row = &out["rows"][0];
        assert_eq!(row["dimension_value"], "AGE_RANGE_18_24");
        assert_eq!(row["cost"], 2.5);
        let gaql_sent = log.lock().unwrap()[0].clone();
        assert!(gaql_sent.contains("SELECT ad_group_criterion.age_range.type,"));
        assert!(gaql_sent.contains("FROM age_range_view"));
    }

    #[test]
    fn demographic_other_dimensions_routed() {
        for (segment, view) in [
            ("gender", "FROM gender_view"),
            ("parental", "FROM parental_status_view"),
            ("income", "FROM income_range_view"),
        ] {
            let (c, log) = ctx_with_log(vec![]);
            let out = handler(&c, &json!({"customer_id": "1", "segment": segment})).unwrap();
            assert_eq!(out["dimension"], segment);
            assert_eq!(out["rows"], json!([]));
            assert!(log.lock().unwrap()[0].contains(view), "view of {segment}");
        }
    }

    #[test]
    fn audience_dispatch_to_audiences_core() {
        let c = ctx(vec![json!({
            "adGroupCriterion": { "criterionId": "1", "type": "USER_LIST",
                "userList": { "userList": "customers/1/userLists/42" },
                "displayName": "List" },
            "adGroup": { "id": "10" }, "campaign": { "id": "20" },
            "metrics": { "impressions": "100", "clicks": "10", "costMicros": "2000000",
                          "conversions": 1.0, "conversionsValue": 20.0 } })]);
        let out = handler(&c, &json!({"customer_id": "1", "segment": "audience"})).unwrap();
        // envelope of the audience path: audiences, not rows (the cap is a no-op)
        assert!(out.get("rows").is_none());
        assert_eq!(out["total"], 1);
        assert_eq!(out["audiences"][0]["audience_id"], "42");
    }

    #[test]
    fn segment_invalid_message_exact() {
        let c = ctx(vec![]);
        let err = handler(&c, &json!({"customer_id": "1", "segment": "keyword"})).unwrap_err();
        assert_eq!(
            err,
            "invalid segment: 'keyword'. Use device | network | channel | \
             audience | age | gender | parental | income."
        );
    }

    /// REST row of the network mix; `campaign` and `week` are optional.
    fn channel_row(
        net: &str,
        product: bool,
        cost_micros: i64,
        campaign: Option<(&str, &str)>,
        week: Option<&str>,
        conversions: f64,
    ) -> Value {
        let mut row = json!({
            "segments": { "adNetworkType": net, "adUsingProductData": product },
            "metrics": { "impressions": "1", "clicks": "1",
                          "costMicros": cost_micros.to_string(),
                          "conversions": conversions, "conversionsValue": 0.0 } });
        if let Some(w) = week {
            row["segments"]["week"] = json!(w);
        }
        if let Some((id, name)) = campaign {
            row["campaign"] = json!({ "id": id, "name": name });
        }
        row
    }

    #[test]
    fn channel_gaql_segments_by_network_and_flag_product_only_pmax() {
        let (c, log) = ctx_with_log(vec![]);
        let out = handler(
            &c,
            &json!({"customer_id": "1", "segment": "channel", "lookback_days": 14}),
        )
        .unwrap();
        let gaql_sent = log.lock().unwrap()[0].clone();
        let (select, where_) = gaql_sent.split_once("WHERE").unwrap();
        assert!(select.contains("segments.ad_network_type"));
        assert!(select.contains("segments.ad_using_product_data"));
        assert!(select.contains("campaign.advertising_channel_type"));
        assert!(!select.contains("campaign.id") && !select.contains("segments.week"));
        assert!(where_.contains("AND campaign.advertising_channel_type = 'PERFORMANCE_MAX'"));
        assert!(where_.contains("DURING LAST_14_DAYS"));
        assert_eq!(out["pmax_only"], true);
        assert_eq!(out["lookback_days"], 14);
        assert_eq!(out["rows"], json!([]));
        assert_eq!(out["shares"], json!({}));
        assert_eq!(out["unmapped_networks"], json!([]));
    }

    #[test]
    fn channel_pmax_only_false_does_not_filter_the_type() {
        let (c, log) = ctx_with_log(vec![]);
        let out = handler(
            &c,
            &json!({"customer_id": "1", "segment": "channel", "pmax_only": false}),
        )
        .unwrap();
        let gaql_sent = log.lock().unwrap()[0].clone();
        assert!(!gaql_sent
            .split_once("WHERE")
            .unwrap()
            .1
            .contains("PERFORMANCE_MAX"));
        assert_eq!(out["pmax_only"], false);
    }

    #[test]
    fn channel_rows_in_order_fixed_with_shares() {
        let c = ctx(vec![
            channel_row("YOUTUBE", true, 200_000_000, None, None, 2.0),
            channel_row("SEARCH", true, 700_000_000, None, None, 10.0),
            channel_row("SEARCH", false, 100_000_000, None, None, 1.0),
            channel_row("GOOGLE_TV", false, 0, None, None, 0.0),
        ]);
        let out = handler(&c, &json!({"customer_id": "1", "segment": "channel"})).unwrap();
        assert_eq!(out["dimension"], "channel");
        assert_eq!(out["granularity"], "total");
        assert_eq!(out["campaign_id"], Value::Null);
        let rows = out["rows"].as_array().unwrap();
        let labels: Vec<&str> = rows
            .iter()
            .map(|r| r["dimension_value"].as_str().unwrap())
            .collect();
        assert_eq!(labels, ["shopping", "search", "youtube", "other"]);
        assert_eq!(rows[0]["cost"], 700.0);
        assert_eq!(rows[0]["conversions"], 10.0);
        assert_eq!(rows[0]["cost_share_pct"], 70.0);
        let keys: Vec<&String> = rows[0].as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            [
                "dimension_value",
                "impressions",
                "clicks",
                "cost",
                "conversions",
                "conversions_value",
                "cost_share_pct"
            ]
        );
        assert_eq!(
            out["shares"],
            json!({"shopping": 70.0, "search": 10.0, "youtube": 20.0, "other": 0.0})
        );
        assert_eq!(out["unmapped_networks"], json!(["GOOGLE_TV"]));
        assert!(out.get("by_campaign").is_none() && out.get("weekly").is_none());
        // key order of the envelope
        let top: Vec<&String> = out.as_object().unwrap().keys().collect();
        assert_eq!(
            top,
            [
                "dimension",
                "lookback_days",
                "campaign_id",
                "pmax_only",
                "granularity",
                "rows",
                "shares",
                "unmapped_networks"
            ]
        );
    }

    #[test]
    fn channel_by_campaign_sorted_by_cost() {
        let (c, log) = ctx_with_log(vec![
            channel_row("SEARCH", true, 100_000_000, Some(("1", "Small")), None, 0.0),
            channel_row(
                "YOUTUBE",
                true,
                300_000_000,
                Some(("2", "Large")),
                None,
                0.0,
            ),
            channel_row("SEARCH", true, 700_000_000, Some(("2", "Large")), None, 0.0),
        ]);
        let out = handler(
            &c,
            &json!({"customer_id": "1", "segment": "channel", "group_by_campaign": true}),
        )
        .unwrap();
        let gaql_sent = log.lock().unwrap()[0].clone();
        let select = gaql_sent.split_once("WHERE").unwrap().0;
        assert!(select.contains("campaign.id") && select.contains("campaign.name"));
        let by_campaign = out["by_campaign"].as_array().unwrap();
        let names: Vec<&str> = by_campaign
            .iter()
            .map(|e| e["campaign_name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["Large", "Small"]);
        let grande = &by_campaign[0];
        assert_eq!(grande["campaign_id"], "2");
        assert_eq!(grande["cost"], 1000.0);
        assert_eq!(grande["channels"]["youtube"]["cost_share_pct"], 30.0);
        assert_eq!(grande["channels"]["shopping"]["cost"], 700.0);
        let keys: Vec<&String> = grande.as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            [
                "campaign_id",
                "campaign_name",
                "impressions",
                "clicks",
                "cost",
                "conversions",
                "conversions_value",
                "channels"
            ]
        );
        // the per-channel total stays in rows
        assert_eq!(out["shares"]["shopping"], 72.7);
    }

    #[test]
    fn channel_weekly_with_week_partial() {
        let (mut c, log) = ctx_with_log(vec![
            channel_row("SEARCH", true, 300_000_000, None, Some("2026-10-12"), 0.0),
            channel_row("YOUTUBE", true, 100_000_000, None, Some("2026-10-12"), 0.0),
            channel_row("YOUTUBE", true, 50_000_000, None, Some("2026-10-19"), 0.0),
        ]);
        c.today = Arc::new(|| chrono::NaiveDate::from_ymd_opt(2026, 10, 21).unwrap());
        let out = handler(
            &c,
            &json!({"customer_id": "1", "segment": "channel", "granularity": "week"}),
        )
        .unwrap();
        let gaql_sent = log.lock().unwrap()[0].clone();
        assert!(gaql_sent
            .split_once("WHERE")
            .unwrap()
            .0
            .contains("segments.week"));
        assert_eq!(out["granularity"], "week");
        let weekly = out["weekly"].as_array().unwrap();
        let triple: Vec<(&str, &str, bool)> = weekly
            .iter()
            .map(|w| {
                (
                    w["week"].as_str().unwrap(),
                    w["channel"].as_str().unwrap(),
                    w["partial"].as_bool().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            triple,
            [
                ("2026-10-12", "shopping", false),
                ("2026-10-12", "youtube", false),
                ("2026-10-19", "youtube", true),
            ]
        );
        // share relative to the week, not to the total
        assert_eq!(weekly[1]["cost_share_pct"], 25.0);
        assert_eq!(weekly[2]["cost_share_pct"], 100.0);
        assert!(weekly[0].get("campaign_id").is_none());
        let keys: Vec<&String> = weekly[0].as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            [
                "week",
                "partial",
                "channel",
                "impressions",
                "clicks",
                "cost",
                "conversions",
                "conversions_value",
                "cost_share_pct"
            ]
        );
    }

    #[test]
    fn channel_weekly_by_campaign_carries_id_and_name() {
        let (mut c, _log) = ctx_with_log(vec![
            channel_row(
                "SEARCH",
                true,
                300_000_000,
                Some(("2", "Large")),
                Some("2026-10-12"),
                0.0,
            ),
            channel_row(
                "SEARCH",
                true,
                100_000_000,
                Some(("1", "Small")),
                Some("2026-10-12"),
                0.0,
            ),
        ]);
        c.today = Arc::new(|| chrono::NaiveDate::from_ymd_opt(2026, 10, 21).unwrap());
        let out = handler(
            &c,
            &json!({"customer_id": "1", "segment": "channel", "granularity": "week",
                    "group_by_campaign": true}),
        )
        .unwrap();
        let weekly = out["weekly"].as_array().unwrap();
        // sorted by (week, campaign): "1" before "2"
        assert_eq!(weekly[0]["campaign_id"], "1");
        assert_eq!(weekly[0]["campaign_name"], "Small");
        assert_eq!(weekly[0]["cost_share_pct"], 100.0);
        assert_eq!(weekly[1]["campaign_id"], "2");
        assert_eq!(weekly[1]["campaign_name"], "Large");
        let keys: Vec<&String> = weekly[0].as_object().unwrap().keys().collect();
        assert_eq!(
            &keys[..5],
            ["week", "partial", "campaign_id", "campaign_name", "channel"]
        );
    }

    #[test]
    fn channel_granularity_not_valid() {
        let c = ctx(vec![]);
        let err = handler(
            &c,
            &json!({"customer_id": "1", "segment": "channel", "granularity": "day"}),
        )
        .unwrap_err();
        assert_eq!(err, "invalid granularity: 'day'. Use total | week.");
    }

    #[test]
    fn channel_schema_and_description_of_the_tool() {
        let tool = tools::<Context>().remove(0);
        assert!(tool.description.contains("channel"));
        let schema = (tool.input_schema)();
        assert_eq!(schema["properties"]["group_by_campaign"]["default"], false);
        assert_eq!(
            schema["properties"]["granularity"]["enum"],
            json!(["total", "week"])
        );
        assert_eq!(schema["properties"]["pmax_only"]["default"], true);
    }

    #[test]
    fn lookback_custom_between_today_included() {
        let (c, log) = ctx_with_log(vec![]);
        handler(
            &c,
            &json!({"customer_id": "1", "segment": "device", "lookback_days": 60}),
        )
        .unwrap();
        // legacy lookback: end = TODAY (not yesterday), start = today - 59
        assert!(log.lock().unwrap()[0].contains("BETWEEN '2026-06-20' AND '2026-08-18'"));
    }

    #[test]
    fn date_range_preset_and_custom_envelope_with_date_range() {
        let (c, log) = ctx_with_log(vec![]);
        let out = handler(
            &c,
            &json!({"customer_id": "1", "segment": "device", "lookback_days": 60,
                    "date_range": "this_week_mon_today"}),
        )
        .unwrap();
        assert!(log.lock().unwrap()[0].contains("segments.date DURING THIS_WEEK_MON_TODAY"));
        let keys: Vec<&String> = out.as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            [
                "dimension",
                "lookback_days",
                "date_range",
                "campaign_id",
                "rows"
            ]
        );
        assert_eq!(out["lookback_days"], Value::Null);
        assert_eq!(out["date_range"], "THIS_WEEK_MON_TODAY");

        let (c, log) = ctx_with_log(vec![]);
        let out = handler(
            &c,
            &json!({"customer_id": "1", "segment": "channel",
                    "start_date": "2026-07-01", "end_date": "2026-07-31"}),
        )
        .unwrap();
        assert!(
            log.lock().unwrap()[0].contains("segments.date BETWEEN '2026-07-01' AND '2026-07-31'")
        );
        assert_eq!(out["date_range"], "2026-07-01_to_2026-07-31");

        let (c, log) = ctx_with_log(vec![]);
        handler(
            &c,
            &json!({"customer_id": "1", "segment": "audience", "date_range": "LAST_90_DAYS"}),
        )
        .unwrap();
        assert!(log.lock().unwrap()[0].contains("BETWEEN '2026-05-20' AND '2026-08-17'"));
    }

    #[test]
    fn default_without_date_range_in_the_envelope() {
        let c = ctx(vec![]);
        let out = handler(&c, &json!({"customer_id": "1", "segment": "device"})).unwrap();
        assert!(out.get("date_range").is_none());
        assert_eq!(out["lookback_days"], 30);
    }

    #[test]
    fn order_errors_segment_customer_period() {
        let c = ctx(vec![]);
        assert!(handler(
            &c,
            &json!({"customer_id": "", "segment": "nope", "lookback_days": 0})
        )
        .unwrap_err()
        .message
        .starts_with("invalid segment"));
        assert_eq!(
            handler(
                &c,
                &json!({"customer_id": "", "segment": "device", "lookback_days": 0})
            )
            .unwrap_err(),
            "missing customer_id"
        );
        assert_eq!(
            handler(
                &c,
                &json!({"customer_id": "1", "segment": "device", "end_date": "2026-08-01"})
            )
            .unwrap_err(),
            "start_date and end_date must be given both or neither."
        );
    }

    #[test]
    fn audience_lookback_outside_the_set_has_its_own_message() {
        let c = ctx(vec![]);
        for bad in [21i64, 400] {
            assert_eq!(
                handler(
                    &c,
                    &json!({"customer_id": "1", "segment": "audience", "lookback_days": bad})
                )
                .unwrap_err(),
                format!("invalid lookback_days: {bad}. Allowed values: [7, 14, 30, 90]")
            );
        }
    }

    #[test]
    fn lookback_outside_range_error() {
        let c = ctx(vec![]);
        for bad in [0i64, 366] {
            let err = handler(
                &c,
                &json!({"customer_id": "1", "segment": "device", "lookback_days": bad}),
            )
            .unwrap_err();
            assert_eq!(
                err,
                format!("invalid lookback_days: {bad}. Expected an integer in [1, 365].")
            );
        }
    }

    #[test]
    fn campaign_filter_dashes_and_empty() {
        let (c, log) = ctx_with_log(vec![]);
        let out = handler(
            &c,
            &json!({"customer_id": "1", "segment": "device", "campaign_id": "12-34"}),
        )
        .unwrap();
        assert!(log.lock().unwrap()[0].contains("AND campaign.id = 1234"));
        // campaign_id in the output = original parameter, not cleaned
        assert_eq!(out["campaign_id"], "12-34");

        let (c2, log2) = ctx_with_log(vec![]);
        handler(
            &c2,
            &json!({"customer_id": "1", "segment": "device", "campaign_id": ""}),
        )
        .unwrap();
        assert!(!log2.lock().unwrap()[0].contains("campaign.id"));
    }
}
