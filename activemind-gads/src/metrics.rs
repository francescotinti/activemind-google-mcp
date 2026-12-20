//! Metrics, with an exact numeric contract.
//!
//! Values are accumulated as decimals built from the shortest string
//! representation of the double and quantized HALF_EVEN to 2 decimal places
//! before being emitted as floats. Implemented with `rust_decimal` fed with the
//! shortest-repr string (serde_json uses ryu) and `MidpointNearestEven` →
//! `to_f64`.

use rust_decimal::prelude::*;
use rust_decimal::{Decimal, RoundingStrategy};
use serde_json::Value;

/// Decimal from the shortest string form of a JSON Number (scientific notation as fallback).
pub fn dec_from_json_number(v: &Value) -> Decimal {
    match v {
        Value::Number(n) => {
            let s = n.to_string();
            Decimal::from_str(&s)
                .or_else(|_| Decimal::from_scientific(&s))
                .unwrap_or_default()
        }
        Value::String(s) => Decimal::from_str(s)
            .or_else(|_| Decimal::from_scientific(s))
            .unwrap_or_default(),
        _ => Decimal::ZERO,
    }
}

pub fn micros_to_decimal(micros: i64) -> Decimal {
    Decimal::from(micros) / Decimal::from(1_000_000)
}

pub fn safe_divide(numerator: Decimal, denominator: Decimal) -> Decimal {
    if denominator.is_zero() {
        Decimal::ZERO
    } else {
        numerator / denominator
    }
}

/// Quantizes to 2 decimal places (HALF_EVEN) and converts to `f64`.
pub fn quantize2_f64(d: Decimal) -> f64 {
    d.round_dp_with_strategy(2, RoundingStrategy::MidpointNearestEven)
        .to_f64()
        .unwrap_or(0.0)
}

/// Rounds to 4 decimal places (half-even on the true value of the double).
pub(crate) fn round4_f64(x: f64) -> f64 {
    activemind_utils::pyish::py_round(x, 4)
}

/// `safe_pct_change`: None if previous is zero, otherwise quantized to 2dp.
pub fn safe_pct_change(current: Decimal, previous: Decimal) -> Option<f64> {
    if previous.is_zero() {
        return None;
    }
    Some(quantize2_f64(
        (current - previous) / previous * Decimal::from(100),
    ))
}

/// CTR/CPC/CPA/ROAS, in output order.
pub fn compute_derived_metrics(
    impressions: i64,
    clicks: i64,
    cost: Decimal,
    conversions: Decimal,
    conversions_value: Decimal,
) -> [(&'static str, f64); 4] {
    let ctr = safe_divide(Decimal::from(clicks), Decimal::from(impressions)) * Decimal::from(100);
    let cpc = safe_divide(cost, Decimal::from(clicks));
    let cpa = safe_divide(cost, conversions);
    let roas = safe_divide(conversions_value, cost);
    [
        ("ctr_percent", quantize2_f64(ctr)),
        ("avg_cpc", quantize2_f64(cpc)),
        ("cpa", quantize2_f64(cpa)),
        ("roas", quantize2_f64(roas)),
    ]
}

/// Channel types that get awareness KPIs.
pub(crate) const AWARENESS_CHANNEL_TYPES: [&str; 2] = ["VIDEO", "DEMAND_GEN"];

/// `awareness` object ONLY for VIDEO/DEMAND_GEN, otherwise `None`. Derived from the sums as Google defines
/// them: view rate = views/impressions, CPV = cost/views,
/// CPM = cost/impressions×1000; `null` on a zero denominator.
pub fn awareness_metrics(
    channel_type: &str,
    impressions: i64,
    video_views: i64,
    cost: Decimal,
) -> Option<Value> {
    if !AWARENESS_CHANNEL_TYPES.contains(&channel_type) {
        return None;
    }
    let imp = Decimal::from(impressions);
    let views = Decimal::from(video_views);
    let q = |d: Decimal| Value::from(quantize2_f64(d));
    let view_rate = if imp.is_zero() {
        Value::Null
    } else {
        q(views / imp * Decimal::from(100))
    };
    let cpv = if views.is_zero() {
        Value::Null
    } else {
        q(cost / views)
    };
    let cpm = if imp.is_zero() {
        Value::Null
    } else {
        q(cost / imp * Decimal::from(1000))
    };
    let mut m = serde_json::Map::new();
    m.insert("video_views".into(), Value::from(video_views));
    m.insert("view_rate_pct".into(), view_rate);
    m.insert("cpv".into(), cpv);
    m.insert("cpm".into(), cpm);
    m.insert("impressions".into(), Value::from(impressions));
    Some(Value::Object(m))
}

/// i64 from a REST field (int64-as-string or number).
pub fn i64_of(v: &Value) -> i64 {
    match v {
        Value::String(s) => s.parse().unwrap_or(0),
        Value::Number(n) => n.as_i64().unwrap_or(0),
        _ => 0,
    }
}

/// Base metrics (FULL names even in compact mode: `compact` only drops the
/// derived ones) in output order. Input: the camelCase REST `metrics` object.
pub(crate) fn base_metrics_from_rest(metrics: &Value, compact: bool) -> Vec<(&'static str, Value)> {
    let impressions = i64_of(&metrics["impressions"]);
    let clicks = i64_of(&metrics["clicks"]);
    let cost = micros_to_decimal(i64_of(&metrics["costMicros"]));
    let conversions = dec_from_json_number(&metrics["conversions"]);
    let conversions_value = dec_from_json_number(&metrics["conversionsValue"]);

    let mut out: Vec<(&'static str, Value)> = vec![
        ("impressions", Value::from(impressions)),
        ("clicks", Value::from(clicks)),
        ("cost", Value::from(quantize2_f64(cost))),
        ("conversions", Value::from(quantize2_f64(conversions))),
        (
            "conversions_value",
            Value::from(quantize2_f64(conversions_value)),
        ),
    ];
    if !compact {
        for (key, val) in
            compute_derived_metrics(impressions, clicks, cost, conversions, conversions_value)
        {
            out.push((key, Value::from(val)));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn dec_from_number_shortest_repr() {
        assert_eq!(dec_from_json_number(&json!(2.5)).to_string(), "2.5");
        assert_eq!(dec_from_json_number(&json!(0)).to_string(), "0");
        // REST int64-as-string
        assert_eq!(dec_from_json_number(&json!("12345")).to_string(), "12345");
    }

    #[test]
    fn micros_and_quantize() {
        let cost = micros_to_decimal(12_345_678);
        assert_eq!(cost.to_string(), "12.345678");
        assert_eq!(quantize2_f64(cost), 12.35);
        // HALF_EVEN: 0.125 → 0.12
        assert_eq!(quantize2_f64(Decimal::from_str("0.125").unwrap()), 0.12);
        assert_eq!(quantize2_f64(Decimal::from_str("0.135").unwrap()), 0.14);
    }

    #[test]
    fn pct_change_none_on_zero() {
        assert_eq!(safe_pct_change(Decimal::from(10), Decimal::ZERO), None);
        assert_eq!(
            safe_pct_change(Decimal::from(120), Decimal::from(100)),
            Some(20.0)
        );
        assert_eq!(
            safe_pct_change(Decimal::from(50), Decimal::from(100)),
            Some(-50.0)
        );
    }

    #[test]
    fn derived_order_and_values() {
        let out = compute_derived_metrics(
            1000,
            10,
            Decimal::from(100),
            Decimal::from(4),
            Decimal::from(800),
        );
        assert_eq!(out[0], ("ctr_percent", 1.0));
        assert_eq!(out[1], ("avg_cpc", 10.0));
        assert_eq!(out[2], ("cpa", 25.0));
        assert_eq!(out[3], ("roas", 8.0));
    }

    #[test]
    fn derived_zero_denominators() {
        let out = compute_derived_metrics(0, 0, Decimal::ZERO, Decimal::ZERO, Decimal::ZERO);
        assert!(out.iter().all(|(_, v)| *v == 0.0));
    }

    #[test]
    fn round4() {
        assert_eq!(round4_f64(0.123456), 0.1235);
        assert_eq!(round4_f64(0.5), 0.5);
    }

    #[test]
    fn base_metrics_compact_strips_only_the_derived() {
        let m = json!({"impressions": "100", "clicks": "10", "costMicros": "5000000",
                        "conversions": 2.5, "conversionsValue": 125.0});
        let full = base_metrics_from_rest(&m, false);
        assert_eq!(full.len(), 9);
        assert_eq!(full[0], ("impressions", json!(100)));
        assert_eq!(full[2], ("cost", json!(5.0)));
        assert_eq!(full[5].0, "ctr_percent");
        let compact = base_metrics_from_rest(&m, true);
        assert_eq!(compact.len(), 5);
        assert_eq!(compact[3], ("conversions", json!(2.5)));
    }
}
