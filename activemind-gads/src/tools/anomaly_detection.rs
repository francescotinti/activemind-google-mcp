//! `gads_detect_anomalies`: z-score anomaly detection on daily campaign metrics
//! (single metric via `metric`, batch via `metrics`). Data source: live GAQL ONLY
//! (no stored history: the "history" is the rolling `lookback_days` window of the
//! same query).
//!
//! Statistics:
//! - series split into weekday/weekend (weekend = Sat/Sun);
//! - target = LAST day of the series, history = everything else;
//! - z = (value - mean) / stdev; sample stdev (n-1);
//! - classes: NORMAL (|z| < s) · MILD_OUTLIER (s <= |z| < s*1.5) ·
//!   STRONG_OUTLIER (|z| >= s*1.5); stdev=0 or <2 samples → z=0 NORMAL.
//!
//! Numerics: sums use Neumaier compensated summation (≤1 ulp from the
//! correctly-rounded result) with an exact short-circuit for the constant series,
//! the pathological case where a naive float sum would yield stdev ~1e-17 and a
//! huge spurious z. Outputs are round(.,4)/round(.,3) half-even.

use activemind_utils::Error;
use std::collections::HashMap;

use crate::gaql::clean_customer_id;
use crate::metrics::{dec_from_json_number, i64_of, micros_to_decimal, round4_f64};
use crate::transport::results_from_chunks;
use chrono::{Datelike, NaiveDate};
use rust_decimal::prelude::*;
use serde_json::{json, Map, Value};

use activemind_utils::tool::Tool;

use crate::AdsContext;

/// (metric name, GAQL field) in the order of the valid metrics (the batch
/// default uses this order too).
const VALID_METRICS: [(&str, &str); 4] = [
    ("impressions", "metrics.impressions"),
    ("clicks", "metrics.clicks"),
    ("cost", "metrics.cost_micros"),
    ("conversions", "metrics.conversions"),
];

use activemind_utils::pyish::round3_f64;

// ── Validation ───────────────────────────────────────────────────

fn validate_scope(scope: &str) -> Result<(), Error> {
    if scope != "campaign" {
        return Err(Error::invalid(format!(
            "invalid scope: '{scope}'. Allowed values: campaign"
        )));
    }
    Ok(())
}

fn metric_field(metric: &str) -> Result<&'static str, Error> {
    VALID_METRICS
        .iter()
        .find(|(name, _)| *name == metric)
        .map(|(_, field)| *field)
        .ok_or_else(|| {
            // metric names sorted → alphabetical order
            format!(
                "invalid metric: '{metric}'. \
                 Allowed values: clicks, conversions, cost, impressions"
            )
        })
        .map_err(Error::invalid)
}

fn validate_lookback(raw: &Value) -> Result<i64, Error> {
    let err =
        |repr: &str| format!("invalid lookback_days: {repr}. Expected an integer in [7, 90].");
    let n = match raw {
        Value::Null => 28,
        Value::Number(num) => {
            if let Some(i) = num.as_i64() {
                i
            } else {
                match num.as_f64() {
                    // integral floats are coerced to int
                    Some(f) if f.fract() == 0.0 && f.abs() < 9.0e15 => f as i64,
                    _ => return Err(Error::invalid(err(&num.to_string()))),
                }
            }
        }
        // numeric strings are coerced
        Value::String(s) => s
            .trim()
            .parse::<i64>()
            .map_err(|_| Error::invalid(err(&format!("'{s}'"))))?,
        other => return Err(Error::invalid(err(&other.to_string()))),
    };
    if !(7..=90).contains(&n) {
        return Err(Error::invalid(err(&n.to_string())));
    }
    Ok(n)
}

fn validate_sensitivity(raw: &Value) -> Result<f64, Error> {
    let s = match raw {
        Value::Null => 2.0,
        Value::Number(num) => num.as_f64().unwrap_or(f64::NAN),
        Value::String(txt) => txt
            .trim()
            .parse::<f64>()
            .map_err(|_| Error::invalid(format!("invalid sensitivity: '{txt}'")))?,
        other => return Err(Error::invalid(format!("invalid sensitivity: {other}"))),
    };
    if s <= 0.0 || s > 10.0 {
        // `{s}` is the shortest float repr: ryu (json!) produces it
        return Err(Error::invalid(format!(
            "sensitivity must be in (0, 10], got {}",
            json!(s)
        )));
    }
    Ok(s)
}

// ── Statistics (mean / sample stdev) ─────────────────────────────

/// Neumaier compensated summation: accurate to ≤1 ulp from the exact sum.
fn neumaier_sum(values: &[f64]) -> f64 {
    let mut sum = 0.0f64;
    let mut comp = 0.0f64;
    for &x in values {
        let t = sum + x;
        if sum.abs() >= x.abs() {
            comp += (sum - t) + x;
        } else {
            comp += (x - t) + sum;
        }
        sum = t;
    }
    sum + comp
}

/// Mean. The constant series is returned EXACTLY (the mean of n copies of x
/// is x), whereas a float sum/n can be off by 1 ulp (e.g. [0.1]*3) → spurious
/// stdev.
fn py_mean(samples: &[f64]) -> f64 {
    let first = samples[0];
    if samples.iter().all(|&x| x == first) {
        return first;
    }
    neumaier_sum(samples) / samples.len() as f64
}

/// Sample stdev: ss = Σ(x-c)² - (Σ(x-c))²/n,
/// clamped to ≥0 against cancellation noise, then sqrt(ss/(n-1)).
fn py_stdev(samples: &[f64]) -> f64 {
    let n = samples.len() as f64;
    let c = py_mean(samples);
    let devs: Vec<f64> = samples.iter().map(|&x| x - c).collect();
    let squares: Vec<f64> = devs.iter().map(|&d| d * d).collect();
    let correction = neumaier_sum(&devs).powi(2) / n;
    let ss = (neumaier_sum(&squares) - correction).max(0.0);
    (ss / (n - 1.0)).sqrt()
}

/// Returns (mean, stdev, z). With stdev=0 or <2 samples
/// → (mean, 0.0, 0.0); with no samples → (0.0, 0.0, 0.0).
fn compute_zscore(value: f64, samples: &[f64]) -> (f64, f64, f64) {
    if samples.is_empty() {
        return (0.0, 0.0, 0.0);
    }
    let mean_v = py_mean(samples);
    if samples.len() < 2 {
        return (mean_v, 0.0, 0.0);
    }
    let stdev_v = py_stdev(samples);
    if stdev_v == 0.0 {
        return (mean_v, 0.0, 0.0);
    }
    (mean_v, stdev_v, (value - mean_v) / stdev_v)
}

/// Classifies a z-score (strict thresholds, see the module header).
fn classify_zscore(z: f64, sensitivity: f64) -> &'static str {
    let az = z.abs();
    if az < sensitivity {
        "NORMAL"
    } else if az < sensitivity * 1.5 {
        "MILD_OUTLIER"
    } else {
        "STRONG_OUTLIER"
    }
}

// ── GAQL ─────────────────────────────────────────────────────────

/// Date clause for the lookback: native DURING only for 7/14/30 (LAST_90_DAYS
/// does NOT exist with DURING), otherwise BETWEEN
/// (today - lookback) and today.
fn date_clause_for_lookback(lookback_days: i64, today: NaiveDate) -> String {
    if matches!(lookback_days, 7 | 14 | 30) {
        return format!("DURING LAST_{lookback_days}_DAYS");
    }
    let start = today - chrono::Duration::days(lookback_days);
    format!(
        "BETWEEN '{}' AND '{}'",
        start.format("%Y-%m-%d"),
        today.format("%Y-%m-%d")
    )
}

fn build_gaql(metric_field: &str, clause: &str, live: &str) -> String {
    format!(
        "SELECT\n\
         \x20 campaign.id,\n\
         \x20 campaign.name,\n\
         \x20 segments.date,\n\
         \x20 {metric_field}\n\
         FROM campaign\n\
         WHERE segments.date {clause}\n\
         \x20 AND {live}\n\
         ORDER BY campaign.id, segments.date"
    )
}

/// Reads the metric value from a camelCase REST row.
fn metric_value(row: &Value, metric: &str) -> f64 {
    let m = &row["metrics"];
    match metric {
        // micros → Decimal → f64: Decimal's to_f64 is correctly rounded
        "cost" => micros_to_decimal(i64_of(&m["costMicros"]))
            .to_f64()
            .unwrap_or(0.0),
        "impressions" => i64_of(&m["impressions"]) as f64,
        "clicks" => i64_of(&m["clicks"]) as f64,
        // Decimal from the shortest repr and back to f64: a round trip, same as x
        "conversions" => dec_from_json_number(&m["conversions"])
            .to_f64()
            .unwrap_or(0.0),
        _ => unreachable!("metric already validated"),
    }
}

// ── Core ─────────────────────────────────────────────────────────

struct CampSeries {
    name: String,
    series: Vec<(NaiveDate, f64)>,
}

/// Validation order: scope → metric → lookback →
/// sensitivity (it matters when several parameters are invalid at once).
fn detect_metric_anomalies<C: AdsContext>(
    ctx: &C,
    customer_id: &str,
    scope: &str,
    metric: &str,
    raw_lookback: &Value,
    raw_sensitivity: &Value,
) -> Result<Value, Error> {
    validate_scope(scope)?;
    let field = metric_field(metric)?;
    let lookback_days = validate_lookback(raw_lookback)?;
    let sensitivity = validate_sensitivity(raw_sensitivity)?;

    let today = ctx.today();
    let gaql = build_gaql(
        field,
        &date_clause_for_lookback(lookback_days, today),
        ctx.live_campaign_clause(),
    );
    let rows = results_from_chunks(&ctx.ads().search_stream(customer_id, &gaql)?)?;

    // Group the daily rows by campaign_id, in first-occurrence order,
    // name from the first row.
    let mut order: Vec<String> = Vec::new();
    let mut grouped: HashMap<String, CampSeries> = HashMap::new();
    for row in &rows {
        let cid = match &row["campaign"]["id"] {
            Value::String(s) => s.clone(),
            Value::Number(n) => n.to_string(),
            _ => continue,
        };
        let entry = grouped.entry(cid.clone()).or_insert_with(|| {
            order.push(cid.clone());
            CampSeries {
                name: row["campaign"]["name"].as_str().unwrap_or("").to_string(),
                series: Vec::new(),
            }
        });
        let date_str = row["segments"]["date"].as_str().unwrap_or("");
        let d = NaiveDate::parse_from_str(date_str, "%Y-%m-%d")
            .map_err(|_| Error::upstream(format!("Invalid isoformat string: '{date_str}'")))?;
        entry.series.push((d, metric_value(row, metric)));
    }

    // (class order, rounded |z|, entry) for the final sort
    let mut entries: Vec<(u8, f64, Value)> = Vec::new();
    for cid in &order {
        let camp = grouped.remove(cid).expect("id present");
        let mut series = camp.series;
        series.sort_by_key(|(d, _)| *d); // stable sort by date
        if series.is_empty() {
            continue;
        }

        // "Today" = last day of the series (time zones / data lag)
        let (target_date, today_value) = *series.last().expect("non-empty series");
        let history = &series[..series.len() - 1];

        // weekend = Saturday/Sunday
        let is_target_weekend = target_date.weekday().num_days_from_monday() >= 5;
        let samples: Vec<f64> = history
            .iter()
            .filter(|(d, _)| (d.weekday().num_days_from_monday() >= 5) == is_target_weekend)
            .map(|(_, v)| *v)
            .collect();
        let segment = if is_target_weekend {
            "weekend"
        } else {
            "weekday"
        };

        let (mean_v, stdev_v, z) = compute_zscore(today_value, &samples);
        // classification on the UNROUNDED z; sort on the rounded z
        let classification = classify_zscore(z, sensitivity);
        let z_rounded = round3_f64(z);

        let mut entry = Map::new();
        entry.insert("entity_id".into(), json!(cid));
        entry.insert("name".into(), json!(camp.name));
        entry.insert("today_value".into(), json!(round4_f64(today_value)));
        entry.insert("expected_mean".into(), json!(round4_f64(mean_v)));
        entry.insert("expected_stdev".into(), json!(round4_f64(stdev_v)));
        entry.insert("z_score".into(), json!(z_rounded));
        entry.insert("classification".into(), json!(classification));
        entry.insert("segment".into(), json!(segment));
        entry.insert("sample_size".into(), json!(samples.len()));
        entry.insert(
            "target_date".into(),
            json!(target_date.format("%Y-%m-%d").to_string()),
        );

        let class_order = match classification {
            "STRONG_OUTLIER" => 0u8,
            "MILD_OUTLIER" => 1,
            _ => 2,
        };
        entries.push((class_order, z_rounded.abs(), Value::Object(entry)));
    }

    // stable sort: (class order asc, |z_score| desc)
    entries.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then(b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal))
    });
    let anomalies: Vec<Value> = entries.into_iter().map(|(_, _, e)| e).collect();

    Ok(json!({
        "scope": scope,
        "metric": metric,
        "lookback_days": lookback_days,
        "sensitivity": sensitivity,
        "anomalies": anomalies,
    }))
}

fn handler<C: AdsContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    // checked before any other validation
    let metric_arg = args.get("metric").filter(|v| !v.is_null());
    let metrics_arg = args.get("metrics").filter(|v| !v.is_null());
    if metric_arg.is_some() && metrics_arg.is_some() {
        return Err(Error::invalid(
            "Specify only one of 'metric' and 'metrics'.",
        ));
    }

    let customer_id = clean_customer_id(args["customer_id"].as_str().unwrap_or(""));
    if customer_id.is_empty() {
        return Err(Error::invalid("missing customer_id"));
    }
    let scope = args["scope"].as_str().unwrap_or("campaign");
    let raw_lookback = args.get("lookback_days").cloned().unwrap_or(Value::Null);
    let raw_sensitivity = args.get("sensitivity").cloned().unwrap_or(Value::Null);

    if let Some(metric_v) = metric_arg {
        // single-metric: top-level `anomalies` array
        let metric = metric_v
            .as_str()
            .map_or_else(|| metric_v.to_string(), str::to_string);
        return detect_metric_anomalies(
            ctx,
            &customer_id,
            scope,
            &metric,
            &raw_lookback,
            &raw_sensitivity,
        );
    }

    // batch: defaults to the 4 metrics, results keyed in `by_metric`
    let metrics: Vec<String> = match metrics_arg {
        None => VALID_METRICS.iter().map(|(m, _)| m.to_string()).collect(),
        Some(Value::Array(items)) => {
            if items.is_empty() {
                return Err(Error::invalid("metrics must be a non-empty list"));
            }
            items
                .iter()
                .map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_string))
                .collect()
        }
        Some(_) => return Err(Error::invalid("metrics must be a non-empty list")),
    };

    let mut by_metric = Map::new();
    for metric in &metrics {
        by_metric.insert(
            metric.clone(),
            detect_metric_anomalies(
                ctx,
                &customer_id,
                scope,
                metric,
                &raw_lookback,
                &raw_sensitivity,
            )?,
        );
    }
    // here they are necessarily valid (every call above already validated them)
    let lookback_days = validate_lookback(&raw_lookback)?;
    let sensitivity = validate_sensitivity(&raw_sensitivity)?;

    Ok(json!({
        "scope": scope,
        "lookback_days": lookback_days,
        "sensitivity": sensitivity,
        "metrics": metrics,
        "by_metric": by_metric,
    }))
}

pub fn tools<C: AdsContext>() -> Vec<Tool<C>> {
    vec![Tool {
        name: "gads_detect_anomalies",
        description: "Z-score anomaly detection on daily metrics, rolling window segmented by weekday/weekend. Modes: single → pass `metric` (single `anomalies` array) · multi → pass a `metrics` list (default `[impressions, clicks, cost, conversions]`, returns `by_metric` keyed by metric). Classes: NORMAL (|z|<sens) · MILD_OUTLIER (sens≤|z|<sens*1.5) · STRONG_OUTLIER (|z|≥sens*1.5). scope: currently only \"campaign\". metric/metrics are mutually exclusive (error if both are given). lookback_days: 7-90, default 28. sensitivity: |z| threshold, default 2.0. Returns JSON with the classified anomalies sorted (STRONG_OUTLIER first).",
        input_schema: || {
            json!({
                "type": "object",
                "properties": {
                    "customer_id": { "type": "string", "description": "Account ID without dashes, e.g. 1234567890" },
                    "scope": { "type": "string", "default": "campaign" },
                    "metric": { "type": ["string", "null"], "description": "impressions | clicks | cost | conversions" },
                    "metrics": { "type": ["array", "null"], "items": { "type": "string" } },
                    "lookback_days": { "type": "integer", "default": 28 },
                    "sensitivity": { "type": "number", "default": 2.0 }
                },
                "required": ["customer_id"]
            })
        },
        handler,
        cap: None,      // no result cap here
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

    /// ctx.today is fixed: Tuesday 2026-08-18 (18 - 28 days = 2026-07-21).
    fn ctx_with(responses: Vec<Value>) -> (Context, Arc<SeqStub>) {
        let stub = Arc::new(SeqStub(
            responses,
            AtomicUsize::new(0),
            std::sync::Mutex::new(vec![]),
        ));
        let mut c = Context::new(stub.clone());
        c.today = Arc::new(|| NaiveDate::from_ymd_opt(2026, 8, 18).unwrap());
        // A context that narrows the live-campaign clause: the tests
        // check that it reaches the query as is.
        c.live_campaign_clause =
            "campaign.status = 'ENABLED' AND campaign.name LIKE 'Brand%'".into();
        (c, stub)
    }

    fn row(cid: &str, name: &str, date: &str, metrics: Value) -> Value {
        json!({
            "campaign": { "id": cid, "name": name },
            "segments": { "date": date },
            "metrics": metrics,
        })
    }

    fn chunks(rows: Vec<Value>) -> Value {
        json!([{ "results": rows }])
    }

    /// Weekday series [0,1,2] + target: mean=1, exact stdev=1 → z = target-1.
    fn simple_series(cid: &str, target_value: f64) -> Vec<Value> {
        vec![
            row(
                cid,
                &format!("C{cid}"),
                "2026-08-11",
                json!({"conversions": 0.0}),
            ),
            row(
                cid,
                &format!("C{cid}"),
                "2026-08-12",
                json!({"conversions": 1.0}),
            ),
            row(
                cid,
                &format!("C{cid}"),
                "2026-08-13",
                json!({"conversions": 2.0}),
            ),
            row(
                cid,
                &format!("C{cid}"),
                "2026-08-17",
                json!({"conversions": target_value}),
            ),
        ]
    }

    // ── GAQL ──────────────────────────────────────────────────────

    #[test]
    fn gaql_default_lookback_28_uses_between_with_today() {
        let (c, stub) = ctx_with(vec![chunks(vec![])]);
        handler(&c, &json!({"customer_id": "1", "metric": "impressions"})).unwrap();
        let gaql = stub.2.lock().unwrap()[0].clone();
        assert_eq!(
            gaql,
            "SELECT\n  campaign.id,\n  campaign.name,\n  segments.date,\n  \
             metrics.impressions\nFROM campaign\n\
             WHERE segments.date BETWEEN '2026-07-21' AND '2026-08-18'\n  \
             AND campaign.status = 'ENABLED' AND campaign.name LIKE 'Brand%'\n\
             ORDER BY campaign.id, segments.date"
        );
    }

    #[test]
    fn gaql_lookback_native_uses_during() {
        for lb in [7, 14, 30] {
            let (c, stub) = ctx_with(vec![chunks(vec![])]);
            handler(
                &c,
                &json!({"customer_id": "1", "metric": "cost", "lookback_days": lb}),
            )
            .unwrap();
            let gaql = stub.2.lock().unwrap()[0].clone();
            assert!(gaql.contains(&format!("DURING LAST_{lb}_DAYS")), "{gaql}");
            assert!(gaql.contains("metrics.cost_micros"));
        }
    }

    // ── Validation: error messages ───────────────────────────────

    #[test]
    fn validations_messages_python() {
        let (c, _) = ctx_with(vec![]);
        let err = |args: Value| handler(&c, &args).unwrap_err();
        assert_eq!(
            err(json!({"customer_id": "1", "metric": "roas"})),
            "invalid metric: 'roas'. Allowed values: clicks, conversions, cost, impressions"
        );
        assert_eq!(
            err(json!({"customer_id": "1", "metric": "cost", "scope": "adgroup"})),
            "invalid scope: 'adgroup'. Allowed values: campaign"
        );
        assert_eq!(
            err(json!({"customer_id": "1", "metric": "cost", "lookback_days": 6})),
            "invalid lookback_days: 6. Expected an integer in [7, 90]."
        );
        assert_eq!(
            err(json!({"customer_id": "1", "metric": "cost", "lookback_days": 91})),
            "invalid lookback_days: 91. Expected an integer in [7, 90]."
        );
        assert_eq!(
            err(json!({"customer_id": "1", "metric": "cost", "sensitivity": 0})),
            "sensitivity must be in (0, 10], got 0.0"
        );
        assert_eq!(
            err(json!({"customer_id": "1", "metric": "cost", "sensitivity": 10.5})),
            "sensitivity must be in (0, 10], got 10.5"
        );
        assert_eq!(
            err(json!({"customer_id": "1", "metric": "cost", "metrics": ["cost"]})),
            "Specify only one of 'metric' and 'metrics'."
        );
        assert_eq!(
            err(json!({"customer_id": "1", "metrics": []})),
            "metrics must be a non-empty list"
        );
        // validation order: scope BEFORE metric
        assert_eq!(
            err(json!({"customer_id": "1", "metric": "roas", "scope": "adgroup"})),
            "invalid scope: 'adgroup'. Allowed values: campaign"
        );
        // invalid metric inside the batch list → same error as single-metric,
        // BUT only after the query of the valid metric that precedes it (the batch
        // loop is sequential)
        let (c2, stub2) = ctx_with(vec![chunks(vec![])]);
        assert_eq!(
            handler(
                &c2,
                &json!({"customer_id": "1", "metrics": ["cost", "roas"]})
            )
            .unwrap_err(),
            "invalid metric: 'roas'. Allowed values: clicks, conversions, cost, impressions"
        );
        assert_eq!(stub2.2.lock().unwrap().len(), 1); // the "cost" query was sent
    }

    // ── Statistics: reference values ─────────────────────────────

    #[test]
    fn zscore_reference_values_python() {
        // (value, samples, mean, stdev, z) reference tuples
        let cases: [(f64, Vec<f64>, f64, f64, f64); 6] = [
            (
                120.0,
                vec![100.0, 110.0, 90.0, 105.0, 95.0],
                100.0,
                7.905694150420948,
                2.5298221281347035,
            ),
            (
                130.0,
                vec![100.0, 110.0, 90.0, 105.0, 95.0],
                100.0,
                7.905694150420948,
                3.794733192202055,
            ),
            (
                70.0,
                vec![100.0, 110.0, 90.0, 105.0, 95.0],
                100.0,
                7.905694150420948,
                -3.794733192202055,
            ),
            (3.0, vec![0.0, 1.0, 2.0], 1.0, 1.0, 2.0),
            (5.0, vec![5.0, 5.0, 5.0], 5.0, 0.0, 0.0),
            (7.5, vec![5.0], 5.0, 0.0, 0.0),
        ];
        for (value, samples, mean, stdev, z) in cases {
            assert_eq!(compute_zscore(value, &samples), (mean, stdev, z));
        }
        assert_eq!(compute_zscore(1.0, &[]), (0.0, 0.0, 0.0));
        // non-integer constant series: EXACT mean (in naive float 0.1*3/3 != 0.1)
        assert_eq!(compute_zscore(0.3, &[0.1, 0.1, 0.1]), (0.1, 0.0, 0.0));
    }

    #[test]
    fn classification_thresholds_tight() {
        assert_eq!(classify_zscore(1.9, 2.0), "NORMAL");
        assert_eq!(classify_zscore(2.0, 2.0), "MILD_OUTLIER"); // |z| == sens
        assert_eq!(classify_zscore(-2.0, 2.0), "MILD_OUTLIER");
        assert_eq!(classify_zscore(2.999, 2.0), "MILD_OUTLIER");
        assert_eq!(classify_zscore(3.0, 2.0), "STRONG_OUTLIER"); // == sens*1.5
        assert_eq!(classify_zscore(-3.795, 2.0), "STRONG_OUTLIER");
    }

    #[test]
    fn round3_half_even() {
        assert_eq!(round3_f64(2.5298221281347035), 2.53);
        assert_eq!(round3_f64(-3.794733192202055), -3.795);
        assert_eq!(round3_f64(0.0), 0.0);
    }

    // ── Handler end-to-end ────────────────────────────────────────

    #[test]
    fn target_weekday_ignores_the_weekend_in_the_history() {
        // weekday 100,110,90,105,95 + weekend 1000 (ignored); target Mon 120
        let rows = vec![
            row("1", "Brand", "2026-08-10", json!({"impressions": "100"})),
            row("1", "Brand", "2026-08-11", json!({"impressions": "110"})),
            row("1", "Brand", "2026-08-12", json!({"impressions": "90"})),
            row("1", "Brand", "2026-08-13", json!({"impressions": "105"})),
            row("1", "Brand", "2026-08-14", json!({"impressions": "95"})),
            row("1", "Brand", "2026-08-15", json!({"impressions": "1000"})), // Saturday
            row("1", "Brand", "2026-08-17", json!({"impressions": "120"})),  // Monday
        ];
        let (c, _) = ctx_with(vec![chunks(rows)]);
        let out = handler(&c, &json!({"customer_id": "1", "metric": "impressions"})).unwrap();
        assert_eq!(out["scope"], "campaign");
        assert_eq!(out["metric"], "impressions");
        assert_eq!(out["lookback_days"], 28);
        assert_eq!(out["sensitivity"], 2.0);
        let a = &out["anomalies"][0];
        assert_eq!(a["entity_id"], "1");
        assert_eq!(a["name"], "Brand");
        assert_eq!(a["today_value"], 120.0);
        assert_eq!(a["expected_mean"], 100.0);
        assert_eq!(a["expected_stdev"], 7.9057); // round(sqrt(62.5), 4)
        assert_eq!(a["z_score"], 2.53);
        assert_eq!(a["classification"], "MILD_OUTLIER");
        assert_eq!(a["segment"], "weekday");
        assert_eq!(a["sample_size"], 5);
        assert_eq!(a["target_date"], "2026-08-17");
        // key order of the output
        let keys: Vec<&String> = a.as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            [
                "entity_id",
                "name",
                "today_value",
                "expected_mean",
                "expected_stdev",
                "z_score",
                "classification",
                "segment",
                "sample_size",
                "target_date"
            ]
        );
    }

    #[test]
    fn target_weekend_uses_only_samples_weekend() {
        // weekend history: Sat 08-08=0, Sun 08-09=1, Sat 08-15=2 → mean 1 stdev 1
        // weekday noise; target Sun 08-16 = 4 → z=3.0 STRONG
        let rows = vec![
            row("7", "PMax", "2026-08-08", json!({"clicks": "0"})),
            row("7", "PMax", "2026-08-09", json!({"clicks": "1"})),
            row("7", "PMax", "2026-08-10", json!({"clicks": "500"})), // Monday: ignored
            row("7", "PMax", "2026-08-15", json!({"clicks": "2"})),
            row("7", "PMax", "2026-08-16", json!({"clicks": "4"})),
        ];
        let (c, _) = ctx_with(vec![chunks(rows)]);
        let out = handler(&c, &json!({"customer_id": "1", "metric": "clicks"})).unwrap();
        let a = &out["anomalies"][0];
        assert_eq!(a["segment"], "weekend");
        assert_eq!(a["sample_size"], 3);
        assert_eq!(a["today_value"], 4.0);
        assert_eq!(a["expected_mean"], 1.0);
        assert_eq!(a["expected_stdev"], 1.0);
        assert_eq!(a["z_score"], 3.0);
        assert_eq!(a["classification"], "STRONG_OUTLIER");
        assert_eq!(a["target_date"], "2026-08-16");
    }

    #[test]
    fn sorting_strong_first_then_z_desc() {
        let mut rows = simple_series("1", 2.9); // NORMAL  z=1.9
        rows.extend(simple_series("2", 3.0)); // MILD    z=2.0
        rows.extend(vec![
            // STRONG z=-3.795
            row("3", "C3", "2026-08-10", json!({"conversions": 100.0})),
            row("3", "C3", "2026-08-11", json!({"conversions": 110.0})),
            row("3", "C3", "2026-08-12", json!({"conversions": 90.0})),
            row("3", "C3", "2026-08-13", json!({"conversions": 105.0})),
            row("3", "C3", "2026-08-14", json!({"conversions": 95.0})),
            row("3", "C3", "2026-08-17", json!({"conversions": 70.0})),
        ]);
        rows.extend(simple_series("4", 4.0)); // STRONG  z=3.0
        let (c, _) = ctx_with(vec![chunks(rows)]);
        let out = handler(&c, &json!({"customer_id": "1", "metric": "conversions"})).unwrap();
        let ids: Vec<&str> = out["anomalies"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["entity_id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["3", "4", "2", "1"]); // |z|: 3.795, 3.0, 2.0, 1.9
        let classes: Vec<&str> = out["anomalies"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["classification"].as_str().unwrap())
            .collect();
        assert_eq!(
            classes,
            ["STRONG_OUTLIER", "STRONG_OUTLIER", "MILD_OUTLIER", "NORMAL"]
        );
    }

    #[test]
    fn rows_out_of_order_the_target_is_the_max_date() {
        let rows = vec![
            row("1", "C1", "2026-08-17", json!({"clicks": "50"})), // target (Mon)
            row("1", "C1", "2026-08-11", json!({"clicks": "10"})),
            row("1", "C1", "2026-08-13", json!({"clicks": "30"})),
            row("1", "C1", "2026-08-12", json!({"clicks": "20"})),
        ];
        let (c, _) = ctx_with(vec![chunks(rows)]);
        let out = handler(&c, &json!({"customer_id": "1", "metric": "clicks"})).unwrap();
        let a = &out["anomalies"][0];
        assert_eq!(a["target_date"], "2026-08-17");
        assert_eq!(a["today_value"], 50.0);
        assert_eq!(a["expected_mean"], 20.0);
        assert_eq!(a["expected_stdev"], 10.0);
        assert_eq!(a["z_score"], 3.0);
    }

    #[test]
    fn cost_from_micros_and_history_constant() {
        let rows = vec![
            // constant history → stdev=0 → z=0 NORMAL
            row("1", "C1", "2026-08-11", json!({"costMicros": "5000000"})),
            row("1", "C1", "2026-08-12", json!({"costMicros": "5000000"})),
            row("1", "C1", "2026-08-13", json!({"costMicros": "5000000"})),
            row("1", "C1", "2026-08-17", json!({"costMicros": "99000000"})),
            // target only, no history → mean 0, sample_size 0
            row("2", "C2", "2026-08-17", json!({"costMicros": "1234567"})),
        ];
        let (c, _) = ctx_with(vec![chunks(rows)]);
        let out = handler(&c, &json!({"customer_id": "1", "metric": "cost"})).unwrap();
        let by_id = |id: &str| -> Value {
            out["anomalies"]
                .as_array()
                .unwrap()
                .iter()
                .find(|a| a["entity_id"] == id)
                .unwrap()
                .clone()
        };
        let a1 = by_id("1");
        assert_eq!(a1["today_value"], 99.0);
        assert_eq!(a1["expected_mean"], 5.0);
        assert_eq!(a1["expected_stdev"], 0.0);
        assert_eq!(a1["z_score"], 0.0);
        assert_eq!(a1["classification"], "NORMAL");
        let a2 = by_id("2");
        assert_eq!(a2["today_value"], 1.2346); // round(1.234567, 4) half-even
        assert_eq!(a2["expected_mean"], 0.0);
        assert_eq!(a2["sample_size"], 0);
        assert_eq!(a2["classification"], "NORMAL");
    }

    #[test]
    fn sensitivity_custom_moves_the_thresholds() {
        // z=2.0 with sensitivity 4.0 → NORMAL
        let (c, _) = ctx_with(vec![chunks(simple_series("1", 3.0))]);
        let out = handler(
            &c,
            &json!({"customer_id": "1", "metric": "conversions", "sensitivity": 4.0}),
        )
        .unwrap();
        assert_eq!(out["sensitivity"], 4.0);
        assert_eq!(out["anomalies"][0]["classification"], "NORMAL");
    }

    // ── Batch ─────────────────────────────────────────────────────

    #[test]
    fn batch_default_four_metrics_four_query() {
        let (c, stub) = ctx_with(vec![
            chunks(vec![]),
            chunks(vec![]),
            chunks(vec![]),
            chunks(vec![]),
        ]);
        let out = handler(&c, &json!({"customer_id": "1"})).unwrap();
        // top-level key order of the output
        let keys: Vec<&String> = out.as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            [
                "scope",
                "lookback_days",
                "sensitivity",
                "metrics",
                "by_metric"
            ]
        );
        assert_eq!(
            out["metrics"],
            json!(["impressions", "clicks", "cost", "conversions"])
        );
        let bm_keys: Vec<&String> = out["by_metric"].as_object().unwrap().keys().collect();
        assert_eq!(bm_keys, ["impressions", "clicks", "cost", "conversions"]);
        let gaqls = stub.2.lock().unwrap().clone();
        assert_eq!(gaqls.len(), 4);
        assert!(gaqls[0].contains("metrics.impressions"));
        assert!(gaqls[2].contains("metrics.cost_micros"));
    }

    #[test]
    fn batch_list_explicit_results_nested_complete() {
        let (c, stub) = ctx_with(vec![
            chunks(simple_series("1", 4.0)), // cost? no: first metric of the list
            chunks(vec![]),
        ]);
        let out = handler(
            &c,
            &json!({"customer_id": "1", "metrics": ["conversions", "clicks"],
                     "lookback_days": 14, "sensitivity": 2.5}),
        )
        .unwrap();
        assert_eq!(out["lookback_days"], 14);
        assert_eq!(out["sensitivity"], 2.5);
        assert_eq!(out["metrics"], json!(["conversions", "clicks"]));
        // each nested entry is the full single-metric result
        let inner = &out["by_metric"]["conversions"];
        assert_eq!(inner["scope"], "campaign");
        assert_eq!(inner["metric"], "conversions");
        assert_eq!(inner["lookback_days"], 14);
        assert_eq!(inner["sensitivity"], 2.5);
        assert_eq!(inner["anomalies"][0]["z_score"], 3.0);
        assert_eq!(inner["anomalies"][0]["classification"], "MILD_OUTLIER"); // 3.0 < 3.75
        assert_eq!(out["by_metric"]["clicks"]["anomalies"], json!([]));
        let gaqls = stub.2.lock().unwrap().clone();
        assert!(gaqls[0].contains("metrics.conversions"));
        assert!(gaqls[0].contains("DURING LAST_14_DAYS"));
        assert!(gaqls[1].contains("metrics.clicks"));
    }
}
