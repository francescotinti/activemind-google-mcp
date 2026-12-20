//! `gads_get_shopping_product_performance`, `gads_get_shopping_low_performers`
//! and `gads_get_shopping_product_cannibalization`.
//!
//! Defaults: `compact` false, no row cap, no row sink.
//!
//! Behaviours kept on purpose for output compatibility:
//! - `sort_by` is echoed RAW in the non-compact output (not lowercased);
//! - `campaign_id` is echoed cleaned (dashes removed, trimmed) only when
//!   truthy, otherwise the original value/null;
//! - low performers: the summary counts are AFTER truncation to 100, while
//!   `zero_conversion_total_cost` is BEFORE truncation (sum over all);
//! - cannibalization: per-product title/brand = LAST row seen (overwrite);
//!   `recommendation` formats floats with a trailing ".0" (3.0 → "3.0");
//!   with `include_derived=false` the recommendation uses the "val" branch
//!   even when the ROAS would be > 0;
//! - conversions are accumulated as decimals built from the shortest repr of
//!   the double.

use crate::dates::{DateDefaults, DateWindow};
use crate::gaql;
use crate::metrics::{
    compute_derived_metrics, dec_from_json_number, i64_of, micros_to_decimal, quantize2_f64,
};
use crate::transport::results_from_chunks;
use activemind_utils::Error;
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;
use serde_json::{json, Map, Value};

use activemind_utils::tool::{RowSink, Tool};

use crate::AdsContext;

/// Valid `sort_by` fields; the validation messages are kept for output
/// compatibility.
const VALID_SHOPPING_SORT_FIELDS: [(&str, &str); 5] = [
    ("impressions", "metrics.impressions"),
    ("clicks", "metrics.clicks"),
    ("cost", "metrics.cost_micros"),
    ("conversions", "metrics.conversions"),
    ("conversions_value", "metrics.conversions_value"),
];

fn validate_shopping_sort_by(sort_by: &str) -> Result<&'static str, Error> {
    let key = sort_by.trim().to_lowercase();
    VALID_SHOPPING_SORT_FIELDS
        .iter()
        .find(|(k, _)| *k == key)
        .map(|(_, field)| *field)
        .ok_or_else(|| {
            format!(
                "invalid sort_by: '{key}'. Allowed values: {}",
                VALID_SHOPPING_SORT_FIELDS.map(|(k, _)| k).join(", ")
            )
        })
        .map_err(Error::invalid)
}

use activemind_utils::pyish::id_str;

/// Float formatting for the recommendation text: integers carry ".0"
/// (3.0 → "3.0"), the others use the shortest repr (Rust `Display`, for
/// non-exponential values). Values above 1e16 would need scientific
/// notation: out of range for ROAS/values quantized to 2 decimals.
fn py_float_str(x: f64) -> String {
    if x.is_finite() && x == x.trunc() && x.abs() < 1e16 {
        format!("{x:.1}")
    } else {
        format!("{x}")
    }
}

/// Formats one product row (fixed key order).
fn format_product(row: &Value) -> Value {
    let metrics = &row["metrics"];
    let impressions = i64_of(&metrics["impressions"]);
    let clicks = i64_of(&metrics["clicks"]);
    let cost = micros_to_decimal(i64_of(&metrics["costMicros"]));
    let conversions = dec_from_json_number(&metrics["conversions"]);
    let conversions_value = dec_from_json_number(&metrics["conversionsValue"]);
    let seg = &row["segments"];

    let mut result = Map::new();
    result.insert(
        "product_item_id".into(),
        json!(seg["productItemId"].as_str().unwrap_or("")),
    );
    result.insert(
        "product_title".into(),
        json!(seg["productTitle"].as_str().unwrap_or("")),
    );
    result.insert(
        "product_brand".into(),
        json!(seg["productBrand"].as_str().unwrap_or("")),
    );
    result.insert(
        "product_type_l1".into(),
        json!(seg["productTypeL1"].as_str().unwrap_or("")),
    );
    result.insert(
        "product_type_l2".into(),
        json!(seg["productTypeL2"].as_str().unwrap_or("")),
    );
    result.insert("campaign_id".into(), json!(id_str(&row["campaign"]["id"])));
    result.insert(
        "campaign_name".into(),
        json!(row["campaign"]["name"].as_str().unwrap_or("")),
    );
    result.insert("impressions".into(), json!(impressions));
    result.insert("clicks".into(), json!(clicks));
    result.insert("cost".into(), json!(quantize2_f64(cost)));
    result.insert("conversions".into(), json!(quantize2_f64(conversions)));
    result.insert(
        "conversions_value".into(),
        json!(quantize2_f64(conversions_value)),
    );
    for (key, val) in
        compute_derived_metrics(impressions, clicks, cost, conversions, conversions_value)
    {
        result.insert(key.into(), json!(val));
    }
    Value::Object(result)
}

/// Stable DESC sort on an f64 key of the Value: ties keep their original
/// order.
fn sort_desc_by_f64(items: &mut [Value], key: &str) {
    items.sort_by(|a, b| {
        b[key]
            .as_f64()
            .unwrap_or(0.0)
            .partial_cmp(&a[key].as_f64().unwrap_or(0.0))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
}

// On shopping_performance_view the campaign fields filtered in WHERE must
// also appear in SELECT: the host status clause may reference both.
const PERF_SELECT: &str = "SELECT campaign.id, campaign.name, campaign.status, \
    campaign.serving_status, \
    segments.product_item_id, segments.product_title, segments.product_brand, \
    segments.product_type_l1, segments.product_type_l2, metrics.impressions, \
    metrics.clicks, metrics.cost_micros, metrics.conversions, \
    metrics.conversions_value FROM shopping_performance_view";

const CANNIB_SELECT: &str = "SELECT campaign.id, campaign.name, campaign.status, \
    campaign.serving_status, \
    segments.product_item_id, segments.product_title, segments.product_brand, \
    metrics.impressions, metrics.clicks, metrics.cost_micros, \
    metrics.conversions, metrics.conversions_value FROM shopping_performance_view";

/// Common prologue: (date_clause, date_label, status_clause, customer_id).
/// Validation order: date → status → customer_id.
fn common_prologue<'a, C: AdsContext>(
    ctx: &'a C,
    args: &Value,
) -> Result<(String, String, &'a str, String), Error> {
    let window = DateWindow::from_args(args, &DateDefaults::Preset("LAST_30_DAYS"), ctx.today())?;
    let date_clause = window.gaql_clause();
    let date_label = window.label;
    let status = gaql::validate_campaign_status_filter(args["campaign_status"].as_str())?;
    let customer_id = gaql::clean_customer_id(args["customer_id"].as_str().unwrap_or(""));
    if customer_id.is_empty() {
        return Err(Error::invalid("missing customer_id"));
    }
    let status_clause = ctx.campaign_status_clause(status.as_deref());
    Ok((date_clause, date_label, status_clause, customer_id))
}

/// Campaign filter: a truthy `campaign_id` is cleaned and appended to the
/// GAQL; otherwise the original value/null is echoed untouched.
fn campaign_filter(args: &Value, gaql_query: &mut String) -> Result<Value, Error> {
    Ok(match args["campaign_id"].as_str() {
        None => Value::Null,
        Some(raw) if raw.is_empty() => json!(raw),
        Some(raw) => {
            let cleaned = gaql::numeric_id(raw, "campaign_id")?;
            gaql_query.push_str(&format!(" AND campaign.id = {cleaned}"));
            json!(cleaned)
        }
    })
}

// ── gads_get_shopping_product_performance ───────────────────────

fn handler_performance<C: AdsContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    let (date_clause, date_label, status_clause, customer_id) = common_prologue(ctx, args)?;
    let sort_by_raw = args["sort_by"].as_str().unwrap_or("cost");
    let gaql_sort_field = validate_shopping_sort_by(sort_by_raw)?;
    let min_impressions = args["min_impressions"].as_i64().unwrap_or(1);
    let limit = args["limit"].as_u64().unwrap_or(200);
    let compact = args["compact"].as_bool().unwrap_or(false); // default: false

    let mut gaql_query =
        format!("{PERF_SELECT} WHERE segments.date {date_clause} AND {status_clause}");
    let campaign_id_echo = campaign_filter(args, &mut gaql_query)?;
    if min_impressions > 0 {
        gaql_query.push_str(&format!(" AND metrics.impressions >= {min_impressions}"));
    }
    gaql_query.push_str(&format!(" ORDER BY {gaql_sort_field} DESC LIMIT {limit}"));

    let rows = results_from_chunks(&ctx.ads().search_stream(&customer_id, &gaql_query)?)?;

    if compact {
        let mut campaigns_lookup = Map::new();
        for row in &rows {
            campaigns_lookup
                .entry(id_str(&row["campaign"]["id"]))
                .or_insert_with(|| json!(row["campaign"]["name"].as_str().unwrap_or("")));
        }
        let products: Vec<Value> = rows
            .iter()
            .map(|row| {
                let metrics = &row["metrics"];
                let cost = micros_to_decimal(i64_of(&metrics["costMicros"]));
                json!({
                    "pid": row["segments"]["productItemId"].as_str().unwrap_or(""),
                    "title": row["segments"]["productTitle"].as_str().unwrap_or(""),
                    "cid": id_str(&row["campaign"]["id"]),
                    "imp": i64_of(&metrics["impressions"]),
                    "clk": i64_of(&metrics["clicks"]),
                    "cost": quantize2_f64(cost),
                    "conv": quantize2_f64(dec_from_json_number(&metrics["conversions"])),
                    "val": quantize2_f64(dec_from_json_number(&metrics["conversionsValue"])),
                })
            })
            .collect();
        return Ok(json!({
            "customer_id": customer_id,
            "date_range": date_label,
            "product_count": rows.len(),
            "lookup": { "campaigns": campaigns_lookup },
            "products": products,
        }));
    }

    Ok(json!({
        "customer_id": customer_id,
        "date_range": date_label,
        "campaign_id": campaign_id_echo,
        "sort_by": sort_by_raw,
        "product_count": rows.len(),
        "products": rows.iter().map(format_product).collect::<Vec<_>>(),
    }))
}

// ── gads_get_shopping_product_cannibalization ───────────────────

struct CampAgg {
    campaign_id: String,
    campaign_name: String,
    impressions: i64,
    clicks: i64,
    cost_micros: i64,
    conversions: Decimal,
    conversions_value: Decimal,
}

struct ProdAgg {
    title: String,
    brand: String,
    campaigns: Vec<CampAgg>,
}

/// Builds the cannibalization report.
fn build_cannibalization_report(
    rows: &[Value],
    min_impressions: i64,
    include_derived: bool,
) -> Vec<Value> {
    // Group by product (insertion order = first sighting of the pid).
    let mut order: Vec<String> = Vec::new();
    let mut index: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut products: Vec<ProdAgg> = Vec::new();

    for row in rows {
        let pid = row["segments"]["productItemId"].as_str().unwrap_or("");
        if pid.is_empty() {
            continue;
        }
        let idx = if let Some(i) = index.get(pid) {
            *i
        } else {
            index.insert(pid.to_string(), products.len());
            order.push(pid.to_string());
            products.push(ProdAgg {
                title: String::new(),
                brand: String::new(),
                campaigns: Vec::new(),
            });
            products.len() - 1
        };
        let entry = &mut products[idx];
        // kept for output compatibility: title/brand overwritten at every row (last wins)
        entry.title = row["segments"]["productTitle"]
            .as_str()
            .unwrap_or("")
            .to_string();
        entry.brand = row["segments"]["productBrand"]
            .as_str()
            .unwrap_or("")
            .to_string();

        let cid = id_str(&row["campaign"]["id"]);
        let pos = if let Some(p) = entry.campaigns.iter().position(|c| c.campaign_id == cid) {
            p
        } else {
            entry.campaigns.push(CampAgg {
                campaign_id: cid,
                campaign_name: row["campaign"]["name"].as_str().unwrap_or("").to_string(),
                impressions: 0,
                clicks: 0,
                cost_micros: 0,
                conversions: Decimal::ZERO,
                conversions_value: Decimal::ZERO,
            });
            entry.campaigns.len() - 1
        };
        let c = &mut entry.campaigns[pos];
        c.impressions += i64_of(&row["metrics"]["impressions"]);
        c.clicks += i64_of(&row["metrics"]["clicks"]);
        c.cost_micros += i64_of(&row["metrics"]["costMicros"]);
        c.conversions += dec_from_json_number(&row["metrics"]["conversions"]);
        c.conversions_value += dec_from_json_number(&row["metrics"]["conversionsValue"]);
    }

    // Filter: only products in 2+ campaigns with significant volume.
    let mut cannibalized: Vec<Value> = Vec::new();
    for (pid, data) in order.iter().zip(products.iter()) {
        if data.campaigns.len() < 2 {
            continue;
        }
        if !data
            .campaigns
            .iter()
            .any(|c| c.impressions >= min_impressions)
        {
            continue;
        }

        let mut total_imp: i64 = 0;
        let mut total_clicks: i64 = 0;
        let mut total_cost_micros: i64 = 0;
        let mut total_conv = Decimal::ZERO;
        let mut total_conv_value = Decimal::ZERO;
        let mut by_campaign: Vec<Value> = Vec::new();

        for c in &data.campaigns {
            total_imp += c.impressions;
            total_clicks += c.clicks;
            total_cost_micros += c.cost_micros;
            total_conv += c.conversions;
            total_conv_value += c.conversions_value;

            let cost = micros_to_decimal(c.cost_micros);
            let mut entry = Map::new();
            entry.insert("campaign_id".into(), json!(c.campaign_id));
            entry.insert("campaign_name".into(), json!(c.campaign_name));
            entry.insert("impressions".into(), json!(c.impressions));
            entry.insert("clicks".into(), json!(c.clicks));
            entry.insert("cost".into(), json!(quantize2_f64(cost)));
            entry.insert("conversions".into(), json!(quantize2_f64(c.conversions)));
            entry.insert(
                "conversions_value".into(),
                json!(quantize2_f64(c.conversions_value)),
            );
            if include_derived {
                for (key, val) in compute_derived_metrics(
                    c.impressions,
                    c.clicks,
                    cost,
                    c.conversions,
                    c.conversions_value,
                ) {
                    entry.insert(key.into(), json!(val));
                }
            }
            by_campaign.push(Value::Object(entry));
        }

        // Sort campaigns by descending cost (stable).
        sort_desc_by_f64(&mut by_campaign, "cost");

        // Recommendation: the FIRST maximum wins (strict >).
        let mut best = &by_campaign[0];
        for c in &by_campaign[1..] {
            if c["conversions_value"].as_f64().unwrap_or(0.0)
                > best["conversions_value"].as_f64().unwrap_or(0.0)
            {
                best = c;
            }
        }
        let recommendation = if include_derived && best["roas"].as_f64().unwrap_or(0.0) > 0.0 {
            json!(format!(
                "Consolidate into '{}' (ROAS {})",
                best["campaign_name"].as_str().unwrap_or(""),
                py_float_str(best["roas"].as_f64().unwrap_or(0.0))
            ))
        } else if best["conversions_value"].as_f64().unwrap_or(0.0) > 0.0 {
            json!(format!(
                "Consolidate into '{}' (val {})",
                best["campaign_name"].as_str().unwrap_or(""),
                py_float_str(best["conversions_value"].as_f64().unwrap_or(0.0))
            ))
        } else {
            Value::Null
        };

        let total_cost = micros_to_decimal(total_cost_micros);
        let mut entry = Map::new();
        entry.insert("product_item_id".into(), json!(pid));
        entry.insert("product_title".into(), json!(data.title));
        entry.insert("product_brand".into(), json!(data.brand));
        entry.insert("campaigns_count".into(), json!(data.campaigns.len()));
        entry.insert("total_impressions".into(), json!(total_imp));
        entry.insert("total_clicks".into(), json!(total_clicks));
        entry.insert("total_cost".into(), json!(quantize2_f64(total_cost)));
        entry.insert("total_conversions".into(), json!(quantize2_f64(total_conv)));
        entry.insert(
            "total_conversions_value".into(),
            json!(quantize2_f64(total_conv_value)),
        );
        entry.insert("by_campaign".into(), Value::Array(by_campaign));
        entry.insert("recommendation".into(), recommendation);
        cannibalized.push(Value::Object(entry));
    }

    // Sort by descending total cost (stable).
    sort_desc_by_f64(&mut cannibalized, "total_cost");
    cannibalized
}

fn handler_cannibalization<C: AdsContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    let (date_clause, date_label, status_clause, customer_id) = common_prologue(ctx, args)?;
    let min_impressions = args["min_impressions"].as_i64().unwrap_or(10);
    let include_derived = args["include_derived"].as_bool().unwrap_or(true);

    let gaql_query = format!(
        "{CANNIB_SELECT} WHERE segments.date {date_clause} AND {status_clause} \
         AND metrics.impressions > 0"
    );
    let rows = results_from_chunks(&ctx.ads().search_stream(&customer_id, &gaql_query)?)?;
    let cannibalized = build_cannibalization_report(&rows, min_impressions, include_derived);

    Ok(json!({
        "customer_id": customer_id,
        "date_range": date_label,
        "min_impressions": min_impressions,
        "cannibalized_count": cannibalized.len(),
        "cannibalized_products": cannibalized,
    }))
}

// ── gads_get_shopping_low_performers ────────────────────────────

fn handler_low_performers<C: AdsContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    let (date_clause, date_label, status_clause, customer_id) = common_prologue(ctx, args)?;
    let impression_threshold = args["impression_threshold"].as_i64().unwrap_or(10);
    let min_cost = args["min_cost"].as_f64().unwrap_or(5.0);

    let mut gaql_query = format!(
        "{PERF_SELECT} WHERE segments.date {date_clause} AND {status_clause} \
         AND metrics.impressions > 0"
    );
    let campaign_id_echo = campaign_filter(args, &mut gaql_query)?;

    let rows = results_from_chunks(&ctx.ads().search_stream(&customer_id, &gaql_query)?)?;

    let mut low_visibility: Vec<Value> = Vec::new();
    let mut zero_conversion: Vec<Value> = Vec::new();
    let mut total_zero_conv_cost = Decimal::ZERO;

    for row in &rows {
        let product = format_product(row);
        let imp = i64_of(&row["metrics"]["impressions"]);
        let clicks = i64_of(&row["metrics"]["clicks"]);
        let conv = row["metrics"]["conversions"].as_f64().unwrap_or(0.0);
        let cost = micros_to_decimal(i64_of(&row["metrics"]["costMicros"]));

        // Invisible products: few impressions.
        if 0 < imp && imp < impression_threshold {
            low_visibility.push(product.clone());
        }
        // Wasteful products: clicks but zero conversions and cost above the threshold.
        if clicks > 0 && conv == 0.0 && cost.to_f64().unwrap_or(0.0) >= min_cost {
            zero_conversion.push(product);
            total_zero_conv_cost += cost;
        }
    }

    // Sort (stable: impressions ASC / cost DESC).
    low_visibility.sort_by_key(|p| p["impressions"].as_i64().unwrap_or(0));
    sort_desc_by_f64(&mut zero_conversion, "cost");

    // Limit to 100 per category (the summary counts are AFTER truncation).
    low_visibility.truncate(100);
    zero_conversion.truncate(100);

    let summary = json!({
        "low_visibility_count": low_visibility.len(),
        "zero_conversion_count": zero_conversion.len(),
        "zero_conversion_total_cost": quantize2_f64(total_zero_conv_cost),
    });

    Ok(json!({
        "customer_id": customer_id,
        "date_range": date_label,
        "campaign_id": campaign_id_echo,
        "impression_threshold": impression_threshold,
        "min_cost": min_cost,
        "low_visibility_products": low_visibility,
        "zero_conversion_products": zero_conversion,
        "summary": summary,
    }))
}

// ── Registry ────────────────────────────────────────────────────

/// `export: true` → `compact: false`: the CSV carries product names and
/// details, not the campaign lookup.
fn export_args(args: &mut Value) {
    args["compact"] = Value::Bool(false);
}

pub fn tools<C: AdsContext>() -> Vec<Tool<C>> {
    vec![
        Tool {
            name: "gads_get_shopping_product_performance",
            description: "Shopping/PMax product performance with visibility and conversion metrics. date_range: Google Ads preset LAST_7_DAYS | LAST_14_DAYS | LAST_30_DAYS | THIS_MONTH | LAST_MONTH | LAST_90_DAYS | TODAY | YESTERDAY | LAST_BUSINESS_WEEK | THIS_WEEK_SUN_TODAY | THIS_WEEK_MON_TODAY | LAST_WEEK_SUN_SAT | LAST_WEEK_MON_SUN (default LAST_30_DAYS), ignored when start_date/end_date are given (ISO, max 365 days). campaign_id is optional. sort_by: impressions | clicks | cost | conversions | conversions_value (default cost). min_impressions default 1, limit default 200. campaign_status: ENABLED | ENABLED_AND_PAUSED (default). compact=true: campaign lookup table and abbreviated metrics (pid/imp/clk), ~25% savings. Returns JSON with the product list, metrics (impressions, clicks, CTR, cost, conversions, CPA, ROAS) and campaign/brand/type detail.",
            input_schema: || {
                json!({
                    "type": "object",
                    "properties": {
                        "customer_id": { "type": "string", "description": "Account ID without dashes" },
                        "date_range": { "type": "string", "default": "LAST_30_DAYS" },
                        "campaign_id": { "type": ["string", "null"] },
                        "sort_by": { "type": "string", "default": "cost" },
                        "min_impressions": { "type": "integer", "default": 1 },
                        "limit": { "type": "integer", "default": 200 },
                        "campaign_status": { "type": ["string", "null"] },
                        "compact": { "type": "boolean", "default": false },
                        "start_date": { "type": ["string", "null"], "description": "YYYY-MM-DD" },
                        "end_date": { "type": ["string", "null"], "description": "YYYY-MM-DD" }
                    },
                    "required": ["customer_id"]
                })
            },
            handler: handler_performance,
            cap: None,
            row_sink: Some(RowSink::export_only("products", "shopping-products", "products").with_on_export(export_args)),
        },
        Tool {
            name: "gads_get_shopping_product_cannibalization",
            description: "Products present in 2+ Shopping/PMax campaigns (cannibalization) with a consolidation recommendation. date_range: LAST_7/14/30/90_DAYS | THIS_MONTH | LAST_MONTH (default LAST_30_DAYS). min_impressions: activity threshold per campaign (default 10). campaign_status: ENABLED | ENABLED_AND_PAUSED (default). include_derived=false omits ctr/cpc/cpa/roas (-20% tokens). ISO start_date/end_date override date_range (max range 365 days). Returns JSON with cannibalized products, per-campaign breakdown, totals, recommendation.",
            input_schema: || {
                json!({
                    "type": "object",
                    "properties": {
                        "customer_id": { "type": "string", "description": "Account ID without dashes" },
                        "date_range": { "type": "string", "default": "LAST_30_DAYS" },
                        "min_impressions": { "type": "integer", "default": 10 },
                        "campaign_status": { "type": ["string", "null"] },
                        "include_derived": { "type": "boolean", "default": true },
                        "start_date": { "type": ["string", "null"], "description": "YYYY-MM-DD" },
                        "end_date": { "type": ["string", "null"], "description": "YYYY-MM-DD" }
                    },
                    "required": ["customer_id"]
                })
            },
            handler: handler_cannibalization,
            cap: None,
            row_sink: None,
        },
        Tool {
            name: "gads_get_shopping_low_performers",
            description: "Finds underperforming Shopping products: invisible (impressions > 0 but below impression_threshold, default 10 — almost never shown) and wasteful (clicks > 0, zero conversions, cost >= min_cost, default 5.0). date_range: Google Ads preset LAST_7_DAYS | LAST_14_DAYS | LAST_30_DAYS | THIS_MONTH | LAST_MONTH | LAST_90_DAYS | TODAY | YESTERDAY | LAST_BUSINESS_WEEK | THIS_WEEK_SUN_TODAY | THIS_WEEK_MON_TODAY | LAST_WEEK_SUN_SAT | LAST_WEEK_MON_SUN (default LAST_30_DAYS), ignored when start_date/end_date are given (ISO, max 365 days). campaign_id is optional. campaign_status: ENABLED | ENABLED_AND_PAUSED (default). Returns JSON with invisible products, wasteful products and a summary with counts and total wasted cost.",
            input_schema: || {
                json!({
                    "type": "object",
                    "properties": {
                        "customer_id": { "type": "string", "description": "Account ID without dashes" },
                        "date_range": { "type": "string", "default": "LAST_30_DAYS" },
                        "campaign_id": { "type": ["string", "null"] },
                        "impression_threshold": { "type": "integer", "default": 10 },
                        "min_cost": { "type": "number", "default": 5.0 },
                        "campaign_status": { "type": ["string", "null"] },
                        "start_date": { "type": ["string", "null"], "description": "YYYY-MM-DD" },
                        "end_date": { "type": ["string", "null"], "description": "YYYY-MM-DD" }
                    },
                    "required": ["customer_id"]
                })
            },
            handler: handler_low_performers,
            cap: None,
            row_sink: None,
        },
    ]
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

    /// shopping_performance_view REST row (camelCase, int64-as-string).
    fn prow(
        pid: &str,
        cid: &str,
        imp: i64,
        clicks: i64,
        cost_micros: i64,
        conv: f64,
        val: f64,
    ) -> Value {
        json!({
            "campaign": { "id": cid, "name": format!("C{cid}"), "status": "ENABLED" },
            "segments": {
                "productItemId": pid,
                "productTitle": format!("T-{pid}"),
                "productBrand": "ACME",
                "productTypeL1": "cat",
                "productTypeL2": "sub",
            },
            "metrics": {
                "impressions": imp.to_string(),
                "clicks": clicks.to_string(),
                "costMicros": cost_micros.to_string(),
                "conversions": conv,
                "conversionsValue": val,
            }
        })
    }

    // ── product_performance ─────────────────────────────────────

    #[test]
    fn performance_not_compact_shape_and_order_keys() {
        let c = ctx(vec![prow("sku1", "10", 100, 10, 5_000_000, 2.5, 125.0)]);
        let out = handler_performance(&c, &json!({"customer_id": "123-456-7890"})).unwrap();
        assert_eq!(out["customer_id"], "1234567890");
        assert_eq!(out["date_range"], "LAST_30_DAYS");
        assert_eq!(out["campaign_id"], Value::Null);
        assert_eq!(out["sort_by"], "cost");
        assert_eq!(out["product_count"], 1);
        let p = &out["products"][0];
        assert_eq!(p["product_item_id"], "sku1");
        assert_eq!(p["product_title"], "T-sku1");
        assert_eq!(p["product_brand"], "ACME");
        assert_eq!(p["product_type_l1"], "cat");
        assert_eq!(p["product_type_l2"], "sub");
        assert_eq!(p["campaign_id"], "10");
        assert_eq!(p["campaign_name"], "C10");
        assert_eq!(p["cost"], 5.0);
        assert_eq!(p["conversions"], 2.5);
        assert_eq!(p["conversions_value"], 125.0);
        assert_eq!(p["ctr_percent"], 10.0);
        assert_eq!(p["avg_cpc"], 0.5);
        assert_eq!(p["cpa"], 2.0);
        assert_eq!(p["roas"], 25.0);
        // key order of the product row
        let keys: Vec<&String> = p.as_object().unwrap().keys().collect();
        assert_eq!(keys[0], "product_item_id");
        assert_eq!(keys[5], "campaign_id");
        assert_eq!(keys[12], "ctr_percent");
        assert_eq!(*keys.last().unwrap(), "roas");
        assert_eq!(keys.len(), 16);
    }

    #[test]
    fn performance_compact_lookup_and_metrics_abbreviated() {
        let c = ctx(vec![
            prow("sku1", "10", 100, 10, 5_000_000, 2.5, 125.0),
            prow("sku2", "10", 50, 5, 1_000_000, 0.0, 0.0),
            prow("sku3", "20", 30, 3, 500_000, 1.0, 10.0),
        ]);
        let out = handler_performance(&c, &json!({"customer_id": "1", "compact": true})).unwrap();
        assert_eq!(out["product_count"], 3);
        assert_eq!(out["lookup"]["campaigns"]["10"], "C10");
        assert_eq!(out["lookup"]["campaigns"]["20"], "C20");
        assert_eq!(out["lookup"]["campaigns"].as_object().unwrap().len(), 2);
        let p = &out["products"][0];
        assert_eq!(p["pid"], "sku1");
        assert_eq!(p["title"], "T-sku1");
        assert_eq!(p["cid"], "10");
        assert_eq!(p["imp"], 100);
        assert_eq!(p["clk"], 10);
        assert_eq!(p["cost"], 5.0);
        assert_eq!(p["conv"], 2.5);
        assert_eq!(p["val"], 125.0);
        assert!(p.get("ctr_percent").is_none());
        assert!(p.get("campaign_name").is_none());
        // no campaign_id/sort_by in the compact envelope
        assert!(out.get("sort_by").is_none());
        assert!(out.get("campaign_id").is_none());
    }

    #[test]
    fn performance_filters_and_order_by_in_the_gaql() {
        let (c, log) = ctx_with_log(vec![]);
        let out = handler_performance(
            &c,
            &json!({"customer_id": "1", "campaign_id": "9-9", "sort_by": "CONVERSIONS_VALUE",
                     "min_impressions": 5, "limit": 33}),
        )
        .unwrap();
        assert_eq!(out["campaign_id"], "99"); // cleaned echo
        assert_eq!(out["sort_by"], "CONVERSIONS_VALUE"); // RAW echo
        let gaql = log.lock().unwrap()[0].clone();
        assert!(gaql.contains("FROM shopping_performance_view"));
        assert!(gaql.contains("segments.date DURING LAST_30_DAYS"));
        assert!(gaql.contains("campaign.status != 'REMOVED'"));
        assert!(gaql.contains("AND campaign.id = 99"));
        assert!(gaql.contains("AND metrics.impressions >= 5"));
        assert!(gaql.ends_with("ORDER BY metrics.conversions_value DESC LIMIT 33"));
    }

    #[test]
    fn performance_min_impressions_zero_no_filter() {
        let (c, log) = ctx_with_log(vec![]);
        handler_performance(
            &c,
            &json!({"customer_id": "1", "min_impressions": 0, "campaign_status": "enabled"}),
        )
        .unwrap();
        let gaql = log.lock().unwrap()[0].clone();
        assert!(!gaql.contains("metrics.impressions >="));
        assert!(gaql.contains("campaign.status = 'ENABLED'"));
        assert!(gaql.ends_with("ORDER BY metrics.cost_micros DESC LIMIT 200"));
    }

    #[test]
    fn performance_sort_by_invalid_message_identical() {
        let c = ctx(vec![]);
        let err =
            handler_performance(&c, &json!({"customer_id": "1", "sort_by": "roas"})).unwrap_err();
        assert_eq!(
            err,
            "invalid sort_by: 'roas'. Allowed values: impressions, clicks, cost, conversions, conversions_value"
        );
    }

    #[test]
    fn performance_custom_range_label() {
        let c = ctx(vec![]);
        let out = handler_performance(
            &c,
            &json!({"customer_id": "1", "start_date": "2026-08-01", "end_date": "2026-08-10"}),
        )
        .unwrap();
        assert_eq!(out["date_range"], "2026-08-01_to_2026-08-10");
    }

    // ── cannibalization ─────────────────────────────────────────

    #[test]
    fn cannibalization_product_on_two_campaigns() {
        let c = ctx(vec![
            // sku1 on 2 campaigns: C10 spends more, C20 converts better
            prow("sku1", "10", 100, 10, 5_000_000, 1.0, 10.0),
            prow("sku1", "20", 80, 8, 2_000_000, 2.0, 40.0),
            // second row for the same (sku1, C10): aggregated
            prow("sku1", "10", 50, 5, 1_000_000, 0.5, 5.0),
            // sku2 on a single campaign: excluded
            prow("sku2", "10", 500, 50, 9_000_000, 3.0, 90.0),
        ]);
        let out = handler_cannibalization(&c, &json!({"customer_id": "1"})).unwrap();
        assert_eq!(out["min_impressions"], 10);
        assert_eq!(out["cannibalized_count"], 1);
        let p = &out["cannibalized_products"][0];
        assert_eq!(p["product_item_id"], "sku1");
        assert_eq!(p["product_title"], "T-sku1");
        assert_eq!(p["campaigns_count"], 2);
        assert_eq!(p["total_impressions"], 230);
        assert_eq!(p["total_clicks"], 23);
        assert_eq!(p["total_cost"], 8.0);
        assert_eq!(p["total_conversions"], 3.5);
        assert_eq!(p["total_conversions_value"], 55.0);
        // by_campaign sorted by cost desc: C10 (6.0) before C20 (2.0)
        let bc = p["by_campaign"].as_array().unwrap();
        assert_eq!(bc[0]["campaign_id"], "10");
        assert_eq!(bc[0]["impressions"], 150);
        assert_eq!(bc[0]["cost"], 6.0);
        assert_eq!(bc[0]["conversions"], 1.5);
        assert_eq!(bc[0]["roas"], 2.5);
        assert_eq!(bc[1]["campaign_id"], "20");
        assert_eq!(bc[1]["cost"], 2.0);
        assert_eq!(bc[1]["roas"], 20.0);
        // best by conversions_value = C20 (40.0) → ROAS 20.0 formatted "20.0"
        assert_eq!(p["recommendation"], "Consolidate into 'C20' (ROAS 20.0)");
        // entry key order
        let keys: Vec<&String> = p.as_object().unwrap().keys().collect();
        assert_eq!(keys[0], "product_item_id");
        assert_eq!(keys[3], "campaigns_count");
        assert_eq!(keys[9], "by_campaign");
        assert_eq!(*keys.last().unwrap(), "recommendation");
        assert_eq!(keys.len(), 11);
    }

    #[test]
    fn cannibalization_below_threshold_min_impressions_excluded() {
        let c = ctx(vec![
            prow("sku1", "10", 5, 1, 100_000, 0.0, 0.0),
            prow("sku1", "20", 8, 1, 100_000, 0.0, 0.0),
        ]);
        // no campaign with imp >= 10 → excluded
        let out = handler_cannibalization(&c, &json!({"customer_id": "1"})).unwrap();
        assert_eq!(out["cannibalized_count"], 0);
        // threshold at the edge: 8 >= 8 on ONE campaign is enough
        let c2 = ctx(vec![
            prow("sku1", "10", 5, 1, 100_000, 0.0, 0.0),
            prow("sku1", "20", 8, 1, 100_000, 0.0, 0.0),
        ]);
        let out2 = handler_cannibalization(&c2, &json!({"customer_id": "1", "min_impressions": 8}))
            .unwrap();
        assert_eq!(out2["cannibalized_count"], 1);
        // zero conversions_value everywhere → null recommendation
        assert_eq!(
            out2["cannibalized_products"][0]["recommendation"],
            Value::Null
        );
    }

    #[test]
    fn cannibalization_include_derived_false_branch_val() {
        let c = ctx(vec![
            prow("sku1", "10", 100, 10, 5_000_000, 1.0, 10.0),
            prow("sku1", "20", 80, 8, 2_000_000, 2.0, 40.5),
        ]);
        let out =
            handler_cannibalization(&c, &json!({"customer_id": "1", "include_derived": false}))
                .unwrap();
        let p = &out["cannibalized_products"][0];
        let bc = p["by_campaign"].as_array().unwrap();
        assert!(bc[0].get("roas").is_none());
        assert!(bc[0].get("ctr_percent").is_none());
        assert_eq!(bc[0].as_object().unwrap().keys().count(), 7);
        // without derived metrics the "val" branch is used (float repr: 40.5)
        assert_eq!(p["recommendation"], "Consolidate into 'C20' (val 40.5)");
    }

    #[test]
    fn cannibalization_pid_empty_skipped_and_sort_total() {
        let mut no_pid = prow("", "10", 100, 10, 9_000_000, 0.0, 0.0);
        no_pid["segments"]["productItemId"] = json!("");
        let c = ctx(vec![
            no_pid,
            // sku1: total 3.0
            prow("sku1", "10", 100, 10, 2_000_000, 0.0, 0.0),
            prow("sku1", "20", 90, 9, 1_000_000, 0.0, 0.0),
            // sku2: total 10.0 → first after the sort
            prow("sku2", "10", 100, 10, 6_000_000, 0.0, 0.0),
            prow("sku2", "20", 90, 9, 4_000_000, 0.0, 0.0),
        ]);
        let out = handler_cannibalization(&c, &json!({"customer_id": "1"})).unwrap();
        assert_eq!(out["cannibalized_count"], 2);
        assert_eq!(out["cannibalized_products"][0]["product_item_id"], "sku2");
        assert_eq!(out["cannibalized_products"][0]["total_cost"], 10.0);
        assert_eq!(out["cannibalized_products"][1]["product_item_id"], "sku1");
    }

    #[test]
    fn cannibalization_gaql_filters_impressions_positive() {
        let (c, log) = ctx_with_log(vec![]);
        handler_cannibalization(&c, &json!({"customer_id": "1"})).unwrap();
        let gaql = log.lock().unwrap()[0].clone();
        assert!(gaql.contains("AND metrics.impressions > 0"));
        assert!(!gaql.contains("product_type_l1")); // select without product types
        assert!(!gaql.contains("ORDER BY"));
    }

    // ── low performers ──────────────────────────────────────────

    #[test]
    fn low_performers_thresholds_at_the_edges() {
        let c = ctx(vec![
            // imp = threshold → NOT invisible
            prow("at-threshold", "10", 10, 0, 0, 0.0, 0.0),
            // imp = threshold-1 → invisible
            prow("below", "10", 9, 0, 0, 0.0, 0.0),
            // imp = 0 → excluded (0 < imp)
            prow("zero-imp", "10", 0, 0, 0, 0.0, 0.0),
            // clicks, conv 0, cost exactly min_cost → wasteful (>=)
            prow("waste-eq", "10", 100, 5, 5_000_000, 0.0, 0.0),
            // cost just below the threshold → excluded
            prow("waste-under", "10", 100, 5, 4_990_000, 0.0, 0.0),
            // conversions > 0 → not wasteful
            prow("converts", "10", 100, 5, 9_000_000, 1.0, 20.0),
            // zero clicks → not wasteful
            prow("no-clicks", "10", 100, 0, 6_000_000, 0.0, 0.0),
            // invisible AND wasteful at once (both lists)
            prow("both", "10", 3, 2, 7_000_000, 0.0, 0.0),
        ]);
        let out = handler_low_performers(&c, &json!({"customer_id": "1"})).unwrap();
        assert_eq!(out["impression_threshold"], 10);
        assert_eq!(out["min_cost"], 5.0);
        let low: Vec<&str> = out["low_visibility_products"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["product_item_id"].as_str().unwrap())
            .collect();
        // sorted by impressions ASC: both (3) before below (9)
        assert_eq!(low, ["both", "below"]);
        let waste: Vec<&str> = out["zero_conversion_products"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["product_item_id"].as_str().unwrap())
            .collect();
        // sorted by cost DESC: both (7.0) before waste-eq (5.0)
        assert_eq!(waste, ["both", "waste-eq"]);
        assert_eq!(out["summary"]["low_visibility_count"], 2);
        assert_eq!(out["summary"]["zero_conversion_count"], 2);
        assert_eq!(out["summary"]["zero_conversion_total_cost"], 12.0);
        // wasteful products carry the FULL product format (with derived metrics)
        assert_eq!(out["zero_conversion_products"][0]["roas"], 0.0);
        assert_eq!(out["zero_conversion_products"][0]["campaign_name"], "C10");
    }

    #[test]
    fn low_performers_truncation_100_but_total_full() {
        let rows: Vec<Value> = (0..105)
            .map(|i| prow(&format!("sku{i}"), "10", 50, 5, 6_000_000, 0.0, 0.0))
            .collect();
        let c = ctx(rows);
        let out = handler_low_performers(&c, &json!({"customer_id": "1"})).unwrap();
        assert_eq!(
            out["zero_conversion_products"].as_array().unwrap().len(),
            100
        );
        assert_eq!(out["summary"]["zero_conversion_count"], 100); // AFTER truncation
        assert_eq!(out["summary"]["zero_conversion_total_cost"], 630.0); // 105 × 6
        assert_eq!(out["summary"]["low_visibility_count"], 0);
    }

    #[test]
    fn low_performers_campaign_filter_and_gaql() {
        let (c, log) = ctx_with_log(vec![]);
        let out = handler_low_performers(
            &c,
            &json!({"customer_id": "1", "campaign_id": "7-7", "impression_threshold": 20,
                     "min_cost": 2.5}),
        )
        .unwrap();
        assert_eq!(out["campaign_id"], "77");
        assert_eq!(out["impression_threshold"], 20);
        assert_eq!(out["min_cost"], 2.5);
        let gaql = log.lock().unwrap()[0].clone();
        assert!(gaql.contains("AND metrics.impressions > 0"));
        assert!(gaql.contains("AND campaign.id = 77"));
        assert!(gaql.contains("segments.product_type_l1"));
        assert!(!gaql.contains("ORDER BY"));
    }

    // ── helper ──────────────────────────────────────────────────

    #[test]
    fn py_float_str_repr_python() {
        assert_eq!(py_float_str(3.0), "3.0");
        assert_eq!(py_float_str(20.0), "20.0");
        assert_eq!(py_float_str(2.5), "2.5");
        assert_eq!(py_float_str(0.35), "0.35");
        assert_eq!(py_float_str(-1.0), "-1.0");
    }

    /// `export: true` → `compact: false` on product performance.
    #[test]
    fn on_export_forces_not_compact() {
        let tool = tools::<Context>()
            .into_iter()
            .find(|t| t.name == "gads_get_shopping_product_performance")
            .unwrap();
        let on_export = tool.row_sink.as_ref().unwrap().on_export.unwrap();
        let mut args = serde_json::json!({"customer_id": "1", "compact": true});
        on_export(&mut args);
        assert_eq!(args["compact"], false);
    }
}
