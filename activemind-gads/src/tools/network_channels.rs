//! Network mix of campaigns.
//!
//! One GAQL query on `FROM campaign` segmented by `segments.ad_network_type` +
//! `segments.ad_using_product_data` reads as 8 channels: the SEARCH network splits into Shopping
//! (ads with product data) and Search (text ads), every other network is one channel. ONLY the pure
//! logic lives here (mapping, row adapters, aggregation, shares, full-ISO-week windows, step rule):
//! it is used by the `segment=channel` tool (`segment_performance.rs`) and is public for callers that build
//! their own network-mix checks.

use std::collections::HashMap;

use crate::metrics::{dec_from_json_number, i64_of};
use activemind_utils::pyish::py_round;
use chrono::{Datelike, Days, NaiveDate};
use rust_decimal::Decimal;
use serde_json::{json, Value};

/// The channels in the fixed output order.
pub const CHANNELS: [&str; 9] = [
    "shopping", "search", "display", "youtube", "gmail", "discover", "maps", "partners", "other",
];

/// Channel for (network, ad with product data).
pub(crate) fn channel_of(network: &str, product_data: bool) -> &'static str {
    match network {
        "SEARCH" => {
            if product_data {
                "shopping"
            } else {
                "search"
            }
        }
        "CONTENT" => "display",
        "YOUTUBE" | "YOUTUBE_WATCH" | "YOUTUBE_SEARCH" => "youtube",
        "GMAIL" => "gmail",
        "DISCOVER" => "discover",
        "MAPS" => "maps",
        "SEARCH_PARTNERS" => "partners",
        _ => "other",
    }
}

/// Lenient `ad_using_product_data`: `true`, "true"/"True"; anything else (missing, null, false,
/// other types) is false.
pub(crate) fn product_flag(v: &Value) -> bool {
    match v {
        Value::Bool(b) => *b,
        Value::String(s) => s.trim().eq_ignore_ascii_case("true"),
        _ => false,
    }
}

/// String or number → string; missing/empty → None.
fn opt_str(v: &Value) -> Option<String> {
    match v {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// Network name: the string as is, missing → "".
fn network_name(v: &Value) -> String {
    opt_str(v).unwrap_or_default()
}

/// A query row read in the channel vocabulary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelRow {
    pub channel: String,
    pub network: String,
    pub campaign_id: Option<String>,
    pub campaign_name: Option<String>,
    /// Monday of the week (`segments.week`), if the query carries it.
    pub period: Option<String>,
    pub impressions: i64,
    pub clicks: i64,
    pub cost_micros: i64,
    pub conversions: Decimal,
    pub conversions_value: Decimal,
}

/// Adapter for the tool's camelCase REST rows (`segments.adNetworkType`, `campaign.id`,
/// `metrics.costMicros`, …).
pub fn row_from_rest(row: &Value) -> ChannelRow {
    let seg = &row["segments"];
    let camp = &row["campaign"];
    let m = &row["metrics"];
    let network = network_name(&seg["adNetworkType"]);
    let product = product_flag(&seg["adUsingProductData"]);
    ChannelRow {
        channel: channel_of(&network, product).to_string(),
        network,
        campaign_id: opt_str(&camp["id"]),
        campaign_name: opt_str(&camp["name"]),
        period: opt_str(&seg["week"]),
        impressions: i64_of(&m["impressions"]),
        clicks: i64_of(&m["clicks"]),
        cost_micros: i64_of(&m["costMicros"]),
        conversions: dec_from_json_number(&m["conversions"]),
        conversions_value: dec_from_json_number(&m["conversionsValue"]),
    }
}

/// Adapter for flat rows with dotted snake_case keys (`segments.ad_network_type`,
/// `metrics.cost_micros`, …).
pub fn row_from_flat(row: &Value) -> ChannelRow {
    let network = network_name(&row["segments.ad_network_type"]);
    let product = product_flag(&row["segments.ad_using_product_data"]);
    ChannelRow {
        channel: channel_of(&network, product).to_string(),
        network,
        campaign_id: opt_str(&row["campaign.id"]),
        campaign_name: opt_str(&row["campaign.name"]),
        period: opt_str(&row["segments.week"]),
        impressions: i64_of(&row["metrics.impressions"]),
        clicks: i64_of(&row["metrics.clicks"]),
        cost_micros: i64_of(&row["metrics.cost_micros"]),
        conversions: dec_from_json_number(&row["metrics.conversions"]),
        conversions_value: dec_from_json_number(&row["metrics.conversions_value"]),
    }
}

/// Sum of rows; `campaign_name` = the first non-empty one found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Bucket {
    pub impressions: i64,
    pub clicks: i64,
    pub cost_micros: i64,
    pub conversions: Decimal,
    pub conversions_value: Decimal,
    pub campaign_name: Option<String>,
}

impl Bucket {
    pub(crate) fn add(&mut self, row: &ChannelRow) {
        self.impressions += row.impressions;
        self.clicks += row.clicks;
        self.cost_micros += row.cost_micros;
        self.conversions += row.conversions;
        self.conversions_value += row.conversions_value;
        if self.campaign_name.is_none() {
            if let Some(name) = row.campaign_name.as_deref().filter(|n| !n.is_empty()) {
                self.campaign_name = Some(name.to_string());
            }
        }
    }

    pub fn merge(&mut self, other: &Self) {
        self.impressions += other.impressions;
        self.clicks += other.clicks;
        self.cost_micros += other.cost_micros;
        self.conversions += other.conversions;
        self.conversions_value += other.conversions_value;
        if self.campaign_name.is_none() {
            if let Some(name) = other.campaign_name.as_deref().filter(|n| !n.is_empty()) {
                self.campaign_name = Some(name.to_string());
            }
        }
    }
}

/// (campaign?, period?, channel).
pub(crate) type AggKey = (Option<String>, Option<String>, String);

/// Sum by (campaign?, period?, channel) in first-occurrence order.
pub fn aggregate(rows: &[ChannelRow], by_campaign: bool, by_period: bool) -> Vec<(AggKey, Bucket)> {
    let mut out: Vec<(AggKey, Bucket)> = Vec::new();
    let mut index: HashMap<AggKey, usize> = HashMap::new();
    for row in rows {
        let key: AggKey = (
            if by_campaign {
                row.campaign_id.clone()
            } else {
                None
            },
            if by_period { row.period.clone() } else { None },
            row.channel.clone(),
        );
        let pos = *index.entry(key.clone()).or_insert_with(|| {
            out.push((key, Bucket::default()));
            out.len() - 1
        });
        out[pos].1.add(row);
    }
    out
}

/// Cost share per channel as a percentage with one decimal (half-even, via `pyish::py_round`);
/// total ≤ 0 → all 0.0.
pub fn cost_shares(cost_by_channel: &[(&str, i64)]) -> Vec<(String, f64)> {
    let total: i64 = cost_by_channel.iter().map(|(_, v)| v).sum();
    cost_by_channel
        .iter()
        .map(|(ch, v)| {
            let pct = if total <= 0 {
                0.0
            } else {
                py_round((v * 100) as f64 / total as f64, 1)
            };
            (ch.to_string(), pct)
        })
        .collect()
}

/// Full-ISO-week windows: the recent Mondays and the baseline ones.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Windows {
    pub recent_weeks: Vec<NaiveDate>,
    pub baseline_weeks: Vec<NaiveDate>,
}

impl Windows {
    pub(crate) fn recent_start(&self) -> NaiveDate {
        *self.recent_weeks.first().expect("at least one recent week")
    }

    pub fn recent_end(&self) -> NaiveDate {
        *self.recent_weeks.last().expect("at least one recent week") + Days::new(6)
    }

    pub fn base_start(&self) -> NaiveDate {
        *self
            .baseline_weeks
            .first()
            .expect("at least one baseline week")
    }

    pub(crate) fn base_end(&self) -> NaiveDate {
        *self
            .baseline_weeks
            .last()
            .expect("at least one baseline week")
            + Days::new(6)
    }

    pub fn as_iso(&self) -> Value {
        let iso = |d: &NaiveDate| d.to_string();
        json!({
            "recent_weeks": self.recent_weeks.iter().map(iso).collect::<Vec<_>>(),
            "baseline_weeks": self.baseline_weeks.iter().map(iso).collect::<Vec<_>>(),
            "recent_start": iso(&self.recent_start()),
            "recent_end": iso(&self.recent_end()),
            "base_start": iso(&self.base_start()),
            "base_end": iso(&self.base_end()),
        })
    }
}

/// FULL ISO weeks ending on the last Sunday before `today`: the `recent_weeks` most recent ones and
/// the `baseline_weeks` before them.
pub fn week_windows(today: NaiveDate, recent_weeks: usize, baseline_weeks: usize) -> Windows {
    let last_sunday = today - Days::new(u64::from(today.weekday().num_days_from_monday()) + 1);
    let last_monday = last_sunday - Days::new(6);
    let total = recent_weeks + baseline_weeks;
    let mondays: Vec<NaiveDate> = (0..total)
        .rev()
        .map(|i| last_monday - Days::new(7 * i as u64))
        .collect();
    Windows {
        recent_weeks: mondays[baseline_weeks..].to_vec(),
        baseline_weeks: mondays[..baseline_weeks].to_vec(),
    }
}

/// Step: a rise of at least `delta_points` AND at least `ratio_min` times the baseline (with a zero
/// baseline only the delta counts).
pub fn is_share_shift(recent_pct: f64, base_pct: f64, delta_points: f64, ratio_min: f64) -> bool {
    if recent_pct - base_pct < delta_points {
        return false;
    }
    if base_pct <= 0.0 {
        return true;
    }
    recent_pct >= ratio_min * base_pct
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal::prelude::FromStr;

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    #[test]
    fn channel_of_maps_the_eight_channels() {
        for (network, product, expected) in [
            ("SEARCH", true, "shopping"),
            ("SEARCH", false, "search"),
            ("CONTENT", false, "display"),
            ("CONTENT", true, "display"),
            ("YOUTUBE", true, "youtube"),
            ("YOUTUBE_WATCH", false, "youtube"),
            ("YOUTUBE_SEARCH", false, "youtube"),
            ("GMAIL", true, "gmail"),
            ("DISCOVER", false, "discover"),
            ("MAPS", false, "maps"),
            ("SEARCH_PARTNERS", true, "partners"),
            ("MIXED", false, "other"),
            ("GOOGLE_TV", false, "other"),
            ("UNSPECIFIED", false, "other"),
            ("", false, "other"),
        ] {
            assert_eq!(
                channel_of(network, product),
                expected,
                "{network}/{product}"
            );
        }
    }

    #[test]
    fn channels_order_fixed() {
        assert_eq!(
            CHANNELS,
            [
                "shopping", "search", "display", "youtube", "gmail", "discover", "maps",
                "partners", "other"
            ]
        );
    }

    #[test]
    fn product_flag_bool_strings_and_missing() {
        assert!(product_flag(&json!(true)));
        assert!(product_flag(&json!("true")));
        assert!(product_flag(&json!("True")));
        assert!(product_flag(&json!(" TRUE ")));
        assert!(!product_flag(&json!(false)));
        assert!(!product_flag(&json!("false")));
        assert!(!product_flag(&Value::Null));
        assert!(!product_flag(&json!(1)));
        // field missing from the row: it must not count as "product"
        let row = json!({"segments": {"adNetworkType": "SEARCH"}});
        assert!(!product_flag(&row["segments"]["adUsingProductData"]));
    }

    #[test]
    fn row_from_rest_row_camelcase_of_the_tool() {
        let r = json!({
            "campaign": {"id": "20800000002", "name": "Campaign A"},
            "segments": {"week": "2026-10-05", "adNetworkType": "YOUTUBE",
                         "adUsingProductData": true},
            "metrics": {"impressions": "18197", "clicks": "470",
                        "costMicros": "57728993", "conversions": 8.988422,
                        "conversionsValue": 357.18068524},
        });
        let row = row_from_rest(&r);
        assert_eq!(row.channel, "youtube");
        assert_eq!(row.network, "YOUTUBE");
        assert_eq!(row.campaign_id.as_deref(), Some("20800000002"));
        assert_eq!(row.campaign_name.as_deref(), Some("Campaign A"));
        assert_eq!(row.period.as_deref(), Some("2026-10-05"));
        assert_eq!((row.impressions, row.clicks), (18197, 470));
        assert_eq!(row.cost_micros, 57728993);
        assert_eq!(row.conversions, Decimal::from_str("8.988422").unwrap());
        assert_eq!(
            row.conversions_value,
            Decimal::from_str("357.18068524").unwrap()
        );
    }

    #[test]
    fn row_from_rest_without_campaign_nor_week() {
        let r = json!({
            "segments": {"adNetworkType": "SEARCH", "adUsingProductData": false},
            "metrics": {"impressions": 10, "clicks": 1, "costMicros": 1000,
                        "conversions": 0.5, "conversionsValue": 1.25},
        });
        let row = row_from_rest(&r);
        assert_eq!(row.channel, "search");
        assert_eq!(row.campaign_id, None);
        assert_eq!(row.campaign_name, None);
        assert_eq!(row.period, None);
        assert_eq!(row.impressions, 10);
        assert_eq!(row.conversions, Decimal::from_str("0.5").unwrap());
    }

    #[test]
    fn row_from_flat_reads_dotted_keys() {
        let row = row_from_flat(&json!({
            "campaign.id": "1", "campaign.name": "C", "segments.week": "2026-09-01",
            "segments.ad_network_type": "SEARCH",
            "segments.ad_using_product_data": "true",
            "metrics.cost_micros": "1500000", "metrics.conversions": 2,
        }));
        assert_eq!(row.channel, "shopping");
        assert_eq!(row.cost_micros, 1_500_000);
        assert_eq!((row.clicks, row.impressions), (0, 0));
        assert_eq!(row.conversions, Decimal::from(2));
        assert_eq!(row.conversions_value, Decimal::ZERO);
        assert_eq!(row.period.as_deref(), Some("2026-09-01"));
    }

    fn flat(cid: &str, week: &str, net: &str, product: bool, cost: i64) -> ChannelRow {
        row_from_flat(&json!({
            "campaign.id": cid, "campaign.name": format!("camp {cid}"),
            "segments.week": week, "segments.ad_network_type": net,
            "segments.ad_using_product_data": product,
            "metrics.cost_micros": cost, "metrics.conversions": 1,
        }))
    }

    #[test]
    fn aggregate_by_channel_sum_and_order_of_first_occurrence() {
        let rows = [
            flat("1", "w1", "YOUTUBE", true, 100),
            flat("2", "w1", "SEARCH", true, 300),
            flat("1", "w2", "YOUTUBE", false, 50),
        ];
        let out = aggregate(&rows, false, false);
        let keys: Vec<&AggKey> = out.iter().map(|(k, _)| k).collect();
        assert_eq!(
            keys,
            [
                &(None, None, "youtube".to_string()),
                &(None, None, "shopping".to_string())
            ]
        );
        assert_eq!(out[0].1.cost_micros, 150);
        assert_eq!(out[0].1.conversions, Decimal::from(2));
        // campaign_name = first non-empty
        assert_eq!(out[0].1.campaign_name.as_deref(), Some("camp 1"));
    }

    #[test]
    fn aggregate_by_campaign_and_period() {
        let rows = [
            flat("1", "w1", "YOUTUBE", true, 100),
            flat("1", "w2", "YOUTUBE", true, 70),
            flat("1", "w1", "SEARCH", true, 300),
        ];
        let out = aggregate(&rows, true, true);
        let find = |cid: &str, p: &str, ch: &str| {
            out.iter()
                .find(|(k, _)| *k == (Some(cid.into()), Some(p.into()), ch.into()))
                .map(|(_, b)| b.cost_micros)
        };
        assert_eq!(find("1", "w1", "youtube"), Some(100));
        assert_eq!(find("1", "w2", "youtube"), Some(70));
        assert_eq!(find("1", "w1", "shopping"), Some(300));
        let only_camp = aggregate(&rows, true, false);
        assert_eq!(only_camp[0].0, (Some("1".into()), None, "youtube".into()));
        assert_eq!(only_camp[0].1.cost_micros, 170);
    }

    #[test]
    fn bucket_merge_sum_and_keeps_the_first_name() {
        let mut a = Bucket {
            cost_micros: 10,
            campaign_name: None,
            ..Default::default()
        };
        let b = Bucket {
            cost_micros: 5,
            campaign_name: Some("B".into()),
            ..Default::default()
        };
        a.merge(&b);
        assert_eq!(a.cost_micros, 15);
        assert_eq!(a.campaign_name.as_deref(), Some("B"));
        let c = Bucket {
            campaign_name: Some("C".into()),
            ..Default::default()
        };
        a.merge(&c);
        assert_eq!(a.campaign_name.as_deref(), Some("B"));
    }

    #[test]
    fn cost_shares_in_percent_to_one_decimal() {
        let shares = cost_shares(&[
            ("shopping", 700_000),
            ("youtube", 200_000),
            ("display", 100_000),
        ]);
        assert_eq!(
            shares,
            [
                ("shopping".to_string(), 70.0),
                ("youtube".to_string(), 20.0),
                ("display".to_string(), 10.0)
            ]
        );
    }

    #[test]
    fn cost_shares_total_zero_from_shares_zero() {
        assert_eq!(
            cost_shares(&[("youtube", 0)]),
            [("youtube".to_string(), 0.0)]
        );
        assert_eq!(cost_shares(&[]), Vec::<(String, f64)>::new());
    }

    #[test]
    fn cost_shares_bankers_rounding() {
        // 1/3 → 33.3; the rest 66.7
        assert_eq!(
            cost_shares(&[("a", 1), ("b", 2)]),
            [("a".to_string(), 33.3), ("b".to_string(), 66.7)]
        );
        // 1/8 = exactly 12.5 %: stays 12.5
        assert_eq!(cost_shares(&[("a", 1), ("b", 7)])[0].1, 12.5);
    }

    #[test]
    fn week_windows_full_weeks_closed_on_the_last_sunday() {
        let anchor = d(2026, 10, 21); // a Wednesday
        for offset in 0..7u64 {
            let today = anchor + Days::new(offset);
            let w = week_windows(today, 2, 8);
            assert_eq!(w.recent_end().weekday().num_days_from_monday(), 6);
            assert!(w.recent_end() < today);
            assert!((today - w.recent_end()).num_days() <= 7);
            assert_eq!(w.base_start().weekday().num_days_from_monday(), 0);
            assert_eq!((w.recent_end() - w.base_start()).num_days() + 1, 7 * 10);
            assert_eq!((w.recent_weeks.len(), w.baseline_weeks.len()), (2, 8));
            assert_eq!(
                *w.recent_weeks.last().unwrap() + Days::new(6),
                w.recent_end()
            );
            assert_eq!(
                *w.baseline_weeks.last().unwrap() + Days::new(7),
                w.recent_weeks[0]
            );
            assert_eq!(w.recent_start(), w.recent_weeks[0]);
            assert_eq!(w.base_end() + Days::new(1), w.recent_start());
        }
    }

    #[test]
    fn week_windows_value_concrete_and_iso() {
        let w = week_windows(d(2026, 10, 21), 2, 8);
        assert_eq!(w.recent_end(), d(2026, 10, 18));
        assert_eq!(w.recent_weeks, [d(2026, 10, 5), d(2026, 10, 12)]);
        assert_eq!(w.base_start(), d(2026, 8, 10));
        let iso = w.as_iso();
        assert_eq!(iso["recent_weeks"], json!(["2026-10-05", "2026-10-12"]));
        assert_eq!(iso["baseline_weeks"].as_array().unwrap().len(), 8);
        assert_eq!(iso["recent_start"], "2026-10-05");
        assert_eq!(iso["recent_end"], "2026-10-18");
        assert_eq!(iso["base_start"], "2026-08-10");
        assert_eq!(iso["base_end"], "2026-10-04");
    }

    #[test]
    fn is_share_shift_needs_delta_and_ratio_together() {
        for (recent, base, expected) in [
            (31.0, 2.0, true),   // step up
            (18.0, 1.0, true),   // step up
            (20.0, 20.0, false), // constant level
            (15.0, 25.0, false), // goes down
            (52.0, 36.0, false), // +16 points but not 2×
            (12.0, 0.0, true),   // zero baseline: only the delta counts
            (9.0, 0.0, false),
        ] {
            assert_eq!(
                is_share_shift(recent, base, 10.0, 2.0),
                expected,
                "{recent}/{base}"
            );
        }
    }
}
