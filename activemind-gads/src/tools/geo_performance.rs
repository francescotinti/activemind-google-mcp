//! `gads_get_geo_performance` + `gads_resolve_geo_targets`.
//!
//! Defaults: `compact` true, `campaign_status` "ENABLED" (not nullable),
//! `country_filter` from the host's market (nullable; none = all countries); the
//! granularity fallback is always on.
//! The host may cap the rows, sorted by `cost`.
//!
//! Behaviours kept on purpose for output compatibility:
//! - the country filter goes in WHERE through
//!   `geographic_view.country_criterion_id` (never `segments.geo_target_country`,
//!   which is prohibited on geographic_view);
//! - the `__UNKNOWN__` bucket (criterion_id cannot be extracted) is included,
//!   named "Unknown", ONLY when `country_filter` is null; with a
//!   country_filter set (even an empty string) it is left out of rows and
//!   totals but still counts in `unresolved_count`;
//! - granularity=province: multi-hop climb (max 5) towards `target_type`
//!   "Province"; with no Province ancestor the entry stays at the most
//!   granular level, with a fixed textual note;
//! - rows are sorted by (cost, imp/impressions) DESC, stable; `total_rows` is
//!   the count BEFORE the cap (a row cap, if any, comes from the host);
//! - non-compact `ctr` = `ctr_percent/100` in floating point (0.0 when
//!   falsy), NOT re-quantized;
//! - ISO-2→criterion_id resolver: hardcoded IT/US/GB/DE/FR/ES, otherwise a
//!   GAQL lookup (no local cache: at most one extra API call for the ISO
//!   codes that are not hardcoded);
//! - resolve: dedup + lexicographic sort of the criterion_ids, IN chunks of 5000.

use activemind_utils::Error;
use std::collections::{BTreeSet, HashMap, HashSet};

use crate::dates::{DateDefaults, DateWindow};
use crate::gaql;
use crate::metrics::{
    compute_derived_metrics, dec_from_json_number, i64_of, micros_to_decimal, quantize2_f64,
};
use crate::transport::results_from_chunks;
use rust_decimal::Decimal;
use serde_json::{json, Map, Value};

use activemind_utils::tool::{CapSpec, RowSink, Tool};

use crate::AdsContext;

// ── Constants ──────────────────────────

const VALID_GRANULARITIES: [&str; 4] = ["country", "region", "province", "city"];
const VALID_LOCATION_TYPES: [&str; 3] = ["both", "interest", "physical"];

/// Max items per GAQL IN clause (chunking in resolve_geo_targets).
const GEO_RESOLVE_BATCH_SIZE: usize = 5000;

/// Safety limit for the hierarchy climb (Country→Region→Province→Metro→City).
const MAX_HIERARCHY_HOPS: usize = 5;

/// Hardcoded fallback for the most frequent countries: avoids the extra API call.
const COUNTRY_CRITERION_HARDCODED: [(&str, &str); 6] = [
    ("IT", "2380"),
    ("US", "2840"),
    ("GB", "2826"),
    ("DE", "2276"),
    ("FR", "2250"),
    ("ES", "2724"),
];

const GEO_SELECT: &str = "SELECT segments.geo_target_region, segments.geo_target_city, \
    segments.geo_target_most_specific_location, metrics.impressions, metrics.clicks, \
    metrics.cost_micros, metrics.conversions, metrics.conversions_value, \
    geographic_view.country_criterion_id, geographic_view.location_type, \
    geographic_view.resource_name, campaign.id, campaign.status, campaign.serving_status FROM geographic_view";

const GT_SELECT: &str = "SELECT geo_target_constant.id, geo_target_constant.name, \
    geo_target_constant.canonical_name, geo_target_constant.target_type, \
    geo_target_constant.status, geo_target_constant.parent_geo_target, \
    geo_target_constant.country_code FROM geo_target_constant";

const MERGED_NOTE: &str = "merged LOCATION_OF_PRESENCE + AREA_OF_INTEREST";

// ── Validation ────────────────────

fn validate_granularity(raw: &str) -> Result<String, Error> {
    let g = raw.to_lowercase().trim().to_string();
    if !VALID_GRANULARITIES.contains(&g.as_str()) {
        // listed in sorted order: city, country, province, region
        return Err(Error::invalid(format!(
            "invalid granularity: '{raw}'. Allowed values: city, country, province, region"
        )));
    }
    Ok(g)
}

fn validate_location_type(raw: &str) -> Result<String, Error> {
    let lt = raw.to_lowercase().trim().to_string();
    if !VALID_LOCATION_TYPES.contains(&lt.as_str()) {
        return Err(Error::invalid(format!(
            "invalid location_type: '{raw}'. Allowed values: both, interest, physical"
        )));
    }
    Ok(lt)
}

/// Integer parsing for the WHERE filters; the error message is kept for output
/// compatibility.
fn python_int(s: &str) -> Result<i64, Error> {
    s.trim()
        .parse::<i64>()
        .map_err(|_| Error::invalid(format!("invalid literal for int() with base 10: '{s}'")))
}

// ── Geo id extraction from REST rows ────────────────────

/// Numeric id from `geoTargetConstants/NNN`.
fn extract_geo_id(v: &Value) -> Option<String> {
    let s = match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => return None,
    };
    if s.is_empty() {
        return None;
    }
    if let Some(idx) = s.rfind('/') {
        return Some(s[idx + 1..].to_string());
    }
    if s.chars().all(|c| c.is_ascii_digit()) {
        return Some(s);
    }
    None
}

/// For country uses the native attribute `geographic_view.country_criterion_id`,
/// for the other granularities the segments.
fn segment_value(row: &Value, granularity: &str) -> Option<String> {
    if granularity == "country" {
        return match &row["geographicView"]["countryCriterionId"] {
            Value::Null => None,
            Value::String(s) if s.is_empty() => None,
            Value::Number(n) if n.as_i64() == Some(0) => None,
            Value::Number(n) => Some(n.to_string()),
            v => extract_geo_id(v),
        };
    }
    let seg = &row["segments"];
    match granularity {
        "region" => extract_geo_id(&seg["geoTargetRegion"]),
        "city" => extract_geo_id(&seg["geoTargetCity"]),
        // province: most_specific_location, then the multi-hop climb
        _ => extract_geo_id(&seg["geoTargetMostSpecificLocation"]),
    }
}

/// The id as a string (an unset id is "0").
fn id_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => "0".to_string(),
    }
}

// ── Aggregation buckets ──

#[derive(Clone)]
struct Bucket {
    impressions: i64,
    clicks: i64,
    cost_micros: i64,
    conversions: Decimal,
    conversions_value: Decimal,
}

impl Bucket {
    const fn new() -> Self {
        Self {
            impressions: 0,
            clicks: 0,
            cost_micros: 0,
            conversions: Decimal::ZERO,
            conversions_value: Decimal::ZERO,
        }
    }

    fn accumulate(&mut self, row: &Value) {
        let m = &row["metrics"];
        self.impressions += i64_of(&m["impressions"]);
        self.clicks += i64_of(&m["clicks"]);
        self.cost_micros += i64_of(&m["costMicros"]);
        self.conversions += dec_from_json_number(&m["conversions"]);
        self.conversions_value += dec_from_json_number(&m["conversionsValue"]);
    }

    fn merge(&mut self, src: &Self) {
        self.impressions += src.impressions;
        self.clicks += src.clicks;
        self.cost_micros += src.cost_micros;
        self.conversions += src.conversions;
        self.conversions_value += src.conversions_value;
    }
}

/// Map that preserves first-insertion order.
struct OrderedBuckets {
    order: Vec<String>,
    map: HashMap<String, Bucket>,
}

impl OrderedBuckets {
    fn new() -> Self {
        Self {
            order: Vec::new(),
            map: HashMap::new(),
        }
    }

    fn bucket_mut(&mut self, gid: &str) -> &mut Bucket {
        if !self.map.contains_key(gid) {
            self.order.push(gid.to_string());
            self.map.insert(gid.to_string(), Bucket::new());
        }
        self.map.get_mut(gid).expect("just inserted")
    }

    fn keys(&self) -> &[String] {
        &self.order
    }

    fn iter(&self) -> impl Iterator<Item = (&String, &Bucket)> + '_ {
        self.order.iter().map(|k| (k, &self.map[k]))
    }
}

// ── resolve_geo_targets (shared core) ─────────────────────────

/// Dedup + sort, IN chunks of 5000; returns a map keyed by id with {id, name,
/// canonical_name, target_type, country_code, parent_id, status}. Ids that
/// are not found are absent. Public so that other callers can reuse it.
pub fn resolve_geo_targets_core<C: AdsContext>(
    ctx: &C,
    customer_id: &str,
    criterion_ids: &[String],
) -> Result<Map<String, Value>, Error> {
    let unique: Vec<&String> = criterion_ids
        .iter()
        .filter(|c| !c.is_empty())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let mut out = Map::new();
    for chunk in unique.chunks(GEO_RESOLVE_BATCH_SIZE) {
        let in_clause = chunk
            .iter()
            .map(|i| format!("'geoTargetConstants/{i}'"))
            .collect::<Vec<_>>()
            .join(", ");
        let gaql_q =
            format!("{GT_SELECT} WHERE geo_target_constant.resource_name IN ({in_clause})");
        let body = ctx.ads().search_stream(customer_id, &gaql_q).map_err(|e| {
            e.map_message(|m| {
                format!(
                    "resolve_geo_targets error (batch of {} ids): {m}",
                    chunk.len()
                )
            })
        })?;
        for row in results_from_chunks(&body)? {
            let gt = &row["geoTargetConstant"];
            let gid = id_string(&gt["id"]);
            let str_or_null = |key: &str| match gt[key].as_str() {
                Some(s) if !s.is_empty() => json!(s),
                _ => Value::Null,
            };
            let mut info = Map::new();
            info.insert("id".into(), json!(gid));
            info.insert("name".into(), json!(gt["name"].as_str().unwrap_or("")));
            info.insert(
                "canonical_name".into(),
                json!(gt["canonicalName"].as_str().unwrap_or("")),
            );
            info.insert("target_type".into(), str_or_null("targetType"));
            info.insert("country_code".into(), str_or_null("countryCode"));
            info.insert(
                "parent_id".into(),
                extract_geo_id(&gt["parentGeoTarget"]).map_or(Value::Null, |p| json!(p)),
            );
            // the enum always has a name: defaults to "UNSPECIFIED"
            info.insert(
                "status".into(),
                json!(gt["status"].as_str().unwrap_or("UNSPECIFIED")),
            );
            out.insert(gid, Value::Object(info));
        }
    }
    Ok(out)
}

// ── ISO-2 country → criterion_id resolver ────────────────────────

/// Hardcoded table first, then a GAQL lookup (no local cache).
fn resolve_country_criterion_id<C: AdsContext>(
    ctx: &C,
    customer_id: &str,
    iso_code: Option<&str>,
) -> Result<Option<String>, Error> {
    let Some(iso) = iso_code else {
        return Ok(None);
    };
    let key = iso.to_uppercase().trim().to_string();
    if key.is_empty() {
        return Ok(None);
    }
    if let Some((_, cid)) = COUNTRY_CRITERION_HARDCODED.iter().find(|(k, _)| *k == key) {
        return Ok(Some((*cid).to_string()));
    }
    let key = gaql::enum_name(iso, "country_filter")?;
    let gaql_q = format!(
        "SELECT geo_target_constant.id, geo_target_constant.country_code, \
         geo_target_constant.target_type FROM geo_target_constant \
         WHERE geo_target_constant.country_code = '{key}' \
         AND geo_target_constant.target_type = 'Country' LIMIT 1"
    );
    let body = ctx.ads().search_stream(customer_id, &gaql_q).map_err(|e| {
        e.map_message(|m| format!("country_criterion_id lookup error for ISO '{key}': {m}"))
    })?;
    let rows = results_from_chunks(&body)?;
    let Some(first) = rows.first() else {
        // the error quotes the ORIGINAL iso_code (before normalization)
        return Err(Error::invalid(format!(
            "country_filter='{iso}' is not a valid ISO-2 country code: \
             no geo_target_constant of type Country found."
        )));
    };
    Ok(Some(id_string(&first["geoTargetConstant"]["id"])))
}

// ── Multi-hop drill-down (granularity=province) ──────────────────

/// Batch-resolves the seeds, then climbs to the missing parents, with at most
/// `MAX_HIERARCHY_HOPS` GAQL calls.
fn build_hierarchy_cache<C: AdsContext>(
    ctx: &C,
    customer_id: &str,
    seed_ids: &[String],
) -> Result<Map<String, Value>, Error> {
    let mut cache = Map::new();
    if seed_ids.is_empty() {
        return Ok(cache);
    }
    let mut current: Vec<String> = seed_ids
        .iter()
        .filter(|g| !g.is_empty())
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    for _ in 0..MAX_HIERARCHY_HOPS {
        if current.is_empty() {
            break;
        }
        let resolved = resolve_geo_targets_core(ctx, customer_id, &current)?;
        let parent_ids: Vec<String> = resolved
            .values()
            .filter_map(|info| info["parent_id"].as_str().map(str::to_string))
            .filter(|p| !p.is_empty())
            .collect();
        for (k, v) in resolved {
            cache.insert(k, v);
        }
        let mut next: BTreeSet<String> = BTreeSet::new();
        for pid in parent_ids {
            if !cache.contains_key(&pid) {
                next.insert(pid);
            }
        }
        current = next.into_iter().collect();
    }
    Ok(cache)
}

/// Climbs the hierarchy looking for a node with `target_type == desired_type`
/// (case-insensitive); None when Country is reached without a match, on a
/// cycle, on an unresolved node or at max hops.
fn find_ancestor_of_type(
    criterion_id: &str,
    desired_type: &str,
    cache: &Map<String, Value>,
) -> Option<String> {
    let desired_norm = desired_type.to_lowercase();
    let mut seen: HashSet<String> = HashSet::new();
    let mut current = criterion_id.to_string();
    for _ in 0..MAX_HIERARCHY_HOPS {
        if seen.contains(&current) {
            return None; // cycle detected (safety)
        }
        seen.insert(current.clone());
        let info = cache.get(&current)?;
        let tt = info["target_type"].as_str().unwrap_or("").to_lowercase();
        if tt == desired_norm {
            return Some(current);
        }
        if tt == "country" {
            return None;
        }
        let pid = info["parent_id"].as_str().unwrap_or("");
        if pid.is_empty() {
            return None;
        }
        current = pid.to_string();
    }
    None
}

fn unresolved_info() -> Value {
    json!({
        "id": "__UNRESOLVED__",
        "name": "N/A - Missing ancestor",
        "canonical_name": null,
        "target_type": null,
        "country_code": null,
    })
}

/// `(final_agg, info_map, notes)`.
type MultihopOutcome = (OrderedBuckets, Map<String, Value>, Vec<String>);

/// Multi-hop resolution of the geo level; the note texts are kept for output
/// compatibility.
fn resolve_geo_level_multihop<C: AdsContext>(
    ctx: &C,
    customer_id: &str,
    raw_agg: &OrderedBuckets,
    desired_type: &str,
    allow_fallback: bool,
) -> Result<MultihopOutcome, Error> {
    let mut notes: Vec<String> = Vec::new();
    let seed_ids: Vec<String> = raw_agg
        .keys()
        .iter()
        .filter(|g| *g != "__UNKNOWN__")
        .cloned()
        .collect();
    let hierarchy_cache = build_hierarchy_cache(ctx, customer_id, &seed_ids)?;

    let mut final_agg = OrderedBuckets::new();
    let mut info_map = Map::new();
    let mut resolved_exact = 0usize;
    let mut resolved_fallback = 0usize;
    let mut unresolved = 0usize;

    for (gid, bucket) in raw_agg.iter() {
        if gid == "__UNKNOWN__" {
            final_agg.bucket_mut("__UNKNOWN__").merge(bucket);
            continue;
        }
        let Some(info) = hierarchy_cache.get(gid) else {
            // Starting criterion cannot be resolved through the API: hard unresolved.
            final_agg.bucket_mut("__UNRESOLVED__").merge(bucket);
            info_map
                .entry("__UNRESOLVED__".to_string())
                .or_insert_with(unresolved_info);
            unresolved += 1;
            continue;
        };
        if let Some(ancestor_id) = find_ancestor_of_type(gid, desired_type, &hierarchy_cache) {
            let ancestor_info = hierarchy_cache.get(&ancestor_id).unwrap_or(info).clone();
            final_agg.bucket_mut(&ancestor_id).merge(bucket);
            info_map.entry(ancestor_id).or_insert(ancestor_info);
            resolved_exact += 1;
            continue;
        }
        if allow_fallback {
            // Keep the entry at the most granular level.
            final_agg.bucket_mut(gid).merge(bucket);
            info_map.entry(gid.clone()).or_insert_with(|| info.clone());
            resolved_fallback += 1;
        } else {
            final_agg.bucket_mut("__UNRESOLVED__").merge(bucket);
            info_map
                .entry("__UNRESOLVED__".to_string())
                .or_insert_with(unresolved_info);
            unresolved += 1;
        }
    }

    if resolved_fallback > 0 && resolved_exact > 0 {
        notes.push(format!(
            "{resolved_exact} resolved to {desired_type}, {resolved_fallback} fell back \
             to a more granular level (no {desired_type} ancestor available)."
        ));
    } else if resolved_fallback > 0 {
        notes.push(format!(
            "{resolved_fallback} entries all in fallback: no {desired_type} ancestor \
             available in the criterion_id hierarchy."
        ));
    }
    if unresolved > 0 {
        notes.push(format!(
            "{unresolved} criterion_id could not be resolved; aggregated under 'N/A - Missing ancestor'."
        ));
    }
    Ok((final_agg, info_map, notes))
}

// ── Output finalization ──

fn format_row(gid: &str, bucket: &Bucket, info: Option<&Value>, compact: bool) -> Value {
    let cost = micros_to_decimal(bucket.cost_micros);
    let empty = json!({});
    let info = info.unwrap_or(&empty);
    let meta = |key: &str| info.get(key).cloned().unwrap_or(Value::Null);

    let mut out = Map::new();
    out.insert("geo_id".into(), json!(gid));
    out.insert("geo_name".into(), meta("name"));
    out.insert("canonical_name".into(), meta("canonical_name"));
    out.insert("geo_type".into(), meta("target_type"));
    out.insert("country_code".into(), meta("country_code"));

    if compact {
        out.insert("imp".into(), json!(bucket.impressions));
        out.insert("clk".into(), json!(bucket.clicks));
        out.insert("cost".into(), json!(quantize2_f64(cost)));
        out.insert("conv".into(), json!(quantize2_f64(bucket.conversions)));
        out.insert("val".into(), json!(quantize2_f64(bucket.conversions_value)));
    } else {
        out.insert("impressions".into(), json!(bucket.impressions));
        out.insert("clicks".into(), json!(bucket.clicks));
        out.insert("cost".into(), json!(quantize2_f64(cost)));
        out.insert(
            "conversions".into(),
            json!(quantize2_f64(bucket.conversions)),
        );
        out.insert(
            "conversions_value".into(),
            json!(quantize2_f64(bucket.conversions_value)),
        );
        let derived = compute_derived_metrics(
            bucket.impressions,
            bucket.clicks,
            cost,
            bucket.conversions,
            bucket.conversions_value,
        );
        // output keys: ctr, cpc, cpa, roas; `ctr` is
        // `ctr_percent / 100`, or 0.0 when falsy: a plain float division.
        let ctr_percent = derived[0].1;
        let ctr = if ctr_percent == 0.0 {
            0.0
        } else {
            ctr_percent / 100.0
        };
        out.insert("ctr".into(), json!(ctr));
        out.insert("cpc".into(), json!(derived[1].1));
        out.insert("cpa".into(), json!(derived[2].1));
        out.insert("roas".into(), json!(derived[3].1));
    }
    Value::Object(out)
}

fn compute_totals<'a>(buckets: impl Iterator<Item = &'a Bucket>) -> Value {
    let mut tot = Bucket::new();
    for b in buckets {
        tot.merge(b);
    }
    let cost = micros_to_decimal(tot.cost_micros);
    json!({
        "imp": tot.impressions,
        "clk": tot.clicks,
        "cost": quantize2_f64(cost),
        "conv": quantize2_f64(tot.conversions),
        "val": quantize2_f64(tot.conversions_value),
    })
}

// ── Handler: gads_get_geo_performance ────────────────────────────

fn geo_handler<C: AdsContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    let granularity = validate_granularity(args["granularity"].as_str().unwrap_or("region"))?;
    let location_type =
        validate_location_type(args["location_type"].as_str().unwrap_or("physical"))?;
    // Common periods and limits (13 presets, max 365 days); the query stays BETWEEN.
    let window = DateWindow::from_args(args, &DateDefaults::Preset("LAST_30_DAYS"), ctx.today())?;
    let date_clause = window.between_clause();
    let customer_id = gaql::clean_customer_id(args["customer_id"].as_str().unwrap_or(""));
    if customer_id.is_empty() {
        return Err(Error::invalid("missing customer_id"));
    }
    let min_impressions = args["min_impressions"].as_i64().unwrap_or(1).max(0);
    let compact = args["compact"].as_bool().unwrap_or(true); // default: true
    let campaign_id: Option<String> = args["campaign_id"].as_str().map(str::to_string);
    // country_filter: absent → the host's default country; explicit null → no filter.
    let country_filter: Option<String> = match args.get("country_filter") {
        None => ctx.market().country,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => None,
    };

    // The country is resolved BEFORE the status validation (error order).
    let country_criterion_id =
        resolve_country_criterion_id(ctx, &customer_id, country_filter.as_deref())?;

    // campaign_status is always a string here (default "ENABLED"), so the
    // status clause is always present.
    let status = gaql::validate_campaign_status_filter(Some(
        args["campaign_status"].as_str().unwrap_or("ENABLED"),
    ))?;
    let mut extra_parts: Vec<String> = vec![format!(
        "AND {}",
        ctx.campaign_status_clause(status.as_deref())
    )];
    if let Some(cid) = &campaign_id {
        if !cid.is_empty() {
            extra_parts.push(format!("AND campaign.id = {}", python_int(cid)?));
        }
    }
    if let Some(ccid) = &country_criterion_id {
        if !ccid.is_empty() {
            extra_parts.push(format!(
                "AND geographic_view.country_criterion_id = {}",
                python_int(ccid)?
            ));
        }
    }
    let extra_where = extra_parts.join(" ");

    // location_type='both' → two queries (one per enum), merged by summing.
    let lts: &[&str] = if location_type == "both" {
        &["physical", "interest"]
    } else if location_type == "physical" {
        &["physical"]
    } else {
        &["interest"]
    };
    let mut combined_rows: Vec<Value> = Vec::new();
    for lt in lts {
        let location_enum = if *lt == "physical" {
            "LOCATION_OF_PRESENCE"
        } else {
            "AREA_OF_INTEREST"
        };
        let gaql_q = format!(
            "{GEO_SELECT} WHERE segments.date {date_clause} \
             AND geographic_view.location_type = '{location_enum}' {extra_where} \
             AND metrics.impressions >= {min_impressions}"
        );
        let body = ctx
            .ads()
            .search_stream(&customer_id, &gaql_q)
            .map_err(|e| {
                e.map_message(|m| {
                    format!("geographic_view query error ({lt}): {m}\nGAQL:\n{gaql_q}")
                })
            })?;
        combined_rows.extend(results_from_chunks(&body)?);
    }

    // Base aggregation by criterion_id ("__UNKNOWN__" bucket when absent).
    let mut raw_agg = OrderedBuckets::new();
    for row in &combined_rows {
        let gid = segment_value(row, &granularity).unwrap_or_else(|| "__UNKNOWN__".to_string());
        raw_agg.bucket_mut(&gid).accumulate(row);
    }

    let mut notes: Vec<String> = Vec::new();
    if location_type == "both" {
        notes.push(MERGED_NOTE.to_string());
    }

    // Name / hierarchy resolution.
    let (final_agg, info_map) = if granularity == "province" {
        let (fa, im, prov_notes) =
            resolve_geo_level_multihop(ctx, &customer_id, &raw_agg, "Province", true)?;
        notes.extend(prov_notes);
        (fa, im)
    } else {
        let ids: Vec<String> = raw_agg
            .keys()
            .iter()
            .filter(|g| *g != "__UNKNOWN__")
            .cloned()
            .collect();
        let im = resolve_geo_targets_core(ctx, &customer_id, &ids)?;
        (raw_agg, im)
    };

    // Row assembly: with a country_filter set, __UNKNOWN__ is left out
    // (not attributable) but still counts in unresolved_count.
    let mut unresolved_count = 0usize;
    let mut filtered: Vec<(String, Bucket, Option<Value>)> = Vec::new();
    for (gid, bucket) in final_agg.iter() {
        if gid == "__UNKNOWN__" {
            unresolved_count += 1;
            if country_filter.is_some() {
                continue;
            }
            filtered.push((
                gid.clone(),
                bucket.clone(),
                Some(json!({
                    "id": gid,
                    "name": "Unknown",
                    "canonical_name": null,
                    "target_type": null,
                    "country_code": null,
                })),
            ));
            continue;
        }
        filtered.push((gid.clone(), bucket.clone(), info_map.get(gid).cloned()));
    }

    // Format and sort by (cost, imp) DESC, with a stable sort.
    let mut formatted: Vec<Value> = filtered
        .iter()
        .map(|(gid, bucket, info)| format_row(gid, bucket, info.as_ref(), compact))
        .collect();
    let imp_key = if compact { "imp" } else { "impressions" };
    formatted.sort_by(|a, b| {
        let key = |r: &Value| {
            (
                r.get("cost").and_then(Value::as_f64).unwrap_or(0.0),
                r.get(imp_key).and_then(Value::as_f64).unwrap_or(0.0),
            )
        };
        key(b)
            .partial_cmp(&key(a))
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    let totals = compute_totals(filtered.iter().map(|(_, b, _)| b));

    let mut result = json!({
        "customer_id": customer_id,
        "granularity": granularity,
        "location_type": location_type,
        "date_range": {
            "start": window.start.to_string(),
            "end": window.end.to_string(),
            "label": window.label,
        },
        "campaign_id": campaign_id,
        "country_filter": country_filter,
        "total_rows": formatted.len(),
        "geo_performance": formatted,
        "totals": totals,
        "unresolved_count": unresolved_count,
        "notes": notes,
    });
    if location_type == "both" {
        result["location_type_note"] = json!(MERGED_NOTE);
    }
    Ok(result)
}

// ── Handler: gads_resolve_geo_targets ────────────────────────────

fn resolve_handler<C: AdsContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    let customer_id = gaql::clean_customer_id(args["customer_id"].as_str().unwrap_or(""));
    if customer_id.is_empty() {
        return Err(Error::invalid("missing customer_id"));
    }
    let Some(arr) = args["criterion_ids"].as_array() else {
        return Err(Error::invalid("missing criterion_ids"));
    };
    // Falsy values (null, "", 0) are dropped before the dedup.
    let ids: Vec<String> = arr
        .iter()
        .filter_map(|v| match v {
            Value::String(s) if !s.is_empty() => Some(gaql::numeric_id(s, "criterion_ids")),
            Value::Number(n) if n.as_i64() != Some(0) => Some(Ok(n.to_string())),
            _ => None,
        })
        .collect::<Result<_, _>>()?;
    let out = resolve_geo_targets_core(ctx, &customer_id, &ids)?;
    Ok(Value::Object(out))
}

// ── Registry ─────────────────────────────────────────────────────

pub fn tools<C: AdsContext>() -> Vec<Tool<C>> {
    vec![
        Tool {
            name: "gads_get_geo_performance",
            description: "Geographic analysis of Google Ads performance from geographic_view. granularity: country | region | province | city (default region; province = multi-hop walk up the hierarchy, falling back to the most granular level). location_type: physical (LOCATION_OF_PRESENCE) | interest (AREA_OF_INTEREST) | both (two queries + merge). Dates: date_range Google Ads preset (LAST_7_DAYS | LAST_14_DAYS | LAST_30_DAYS | THIS_MONTH | LAST_MONTH | LAST_90_DAYS | TODAY | YESTERDAY | LAST_BUSINESS_WEEK | THIS_WEEK_SUN_TODAY | THIS_WEEK_MON_TODAY | LAST_WEEK_SUN_SAT | LAST_WEEK_MON_SUN; default LAST_30_DAYS) OR ISO start_date/end_date YYYY-MM-DD (they take precedence over the preset, max 365 days, no future dates). country_filter: ISO-2 country code, null for all countries (default: the host's market, otherwise all countries). campaign_status: ENABLED | ENABLED_AND_PAUSED. compact=true (default): abbreviated keys imp/clk/cost/conv/val without derived metrics. Rows sorted by cost descending + totals.",
            input_schema: || {
                json!({
                    "type": "object",
                    "properties": {
                        "customer_id": { "type": "string", "description": "Account ID without dashes, e.g. 1234567890" },
                        "granularity": { "type": "string", "default": "region", "description": "country | region | province | city" },
                        "location_type": { "type": "string", "default": "physical", "description": "physical | interest | both" },
                        "date_range": { "type": "string", "default": "LAST_30_DAYS" },
                        "start_date": { "type": ["string", "null"], "description": "YYYY-MM-DD" },
                        "end_date": { "type": ["string", "null"], "description": "YYYY-MM-DD" },
                        "campaign_id": { "type": ["string", "null"] },
                        "campaign_status": { "type": "string", "default": "ENABLED" },
                        "country_filter": { "type": ["string", "null"], "description": "ISO-2 country code; null = all countries (default: the host's market, otherwise all countries)" },
                        "compact": { "type": "boolean", "default": true },
                        "min_impressions": { "type": "integer", "default": 1 }
                    },
                    "required": ["customer_id"]
                })
            },
            handler: geo_handler,
            cap: Some(CapSpec {
                row_key: "geo_performance",
                sort_field: Some("cost"),
            }),
            row_sink: Some(RowSink::export_only("geo_performance", "geo-perf", "geo")),
        },
        Tool {
            name: "gads_resolve_geo_targets",
            description: "Batch lookup on geo_target_constant to get names and geographic hierarchy from numeric criterion_id values (e.g. taken from segments.geo_target_* or from geographic_view.country_criterion_id). Useful for debugging or to enrich other reports. Returns a dict keyed by criterion_id: {id, name, canonical_name, target_type, country_code, parent_id, status}; ids not found are omitted.",
            input_schema: || {
                json!({
                    "type": "object",
                    "properties": {
                        "customer_id": { "type": "string", "description": "Account ID without dashes (auth scope only: the table is global)" },
                        "criterion_ids": { "type": "array", "items": { "type": "string" }, "description": "List of numeric criterion_id values (strings)" }
                    },
                    "required": ["customer_id", "criterion_ids"]
                })
            },
            handler: resolve_handler,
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
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    /// Sequential stub: one response per call, records the GAQL queries.
    struct SeqStub {
        responses: Vec<Value>,
        idx: AtomicUsize,
        gaqls: Arc<Mutex<Vec<String>>>,
    }
    impl AdsTransport for SeqStub {
        fn search_stream(&self, _cid: &str, gaql: &str) -> Result<Value, Error> {
            self.gaqls.lock().unwrap().push(gaql.to_string());
            let i = self.idx.fetch_add(1, Ordering::SeqCst);
            self.responses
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

    fn ctx(responses: Vec<Value>) -> (Context, Arc<Mutex<Vec<String>>>) {
        let gaqls = Arc::new(Mutex::new(vec![]));
        let mut c = Context::new(Arc::new(SeqStub {
            responses,
            idx: AtomicUsize::new(0),
            gaqls: Arc::clone(&gaqls),
        }));
        c.today = Arc::new(|| chrono::NaiveDate::from_ymd_opt(2026, 8, 18).unwrap());
        // A context that tightens the active-campaign clause: the tests
        // check that it reaches the query unchanged.
        c.live_campaign_clause =
            "campaign.status = 'ENABLED' AND campaign.name LIKE 'Brand%'".into();
        // A host that declares its country: the default of `country_filter`.
        c.market.country = Some("IT".to_string());
        (c, gaqls)
    }

    #[test]
    fn without_a_market_no_country_is_filtered_by_default() {
        let (mut c, _) = ctx(vec![chunks(vec![])]);
        c.market = crate::Market::default();
        let out = geo_handler(&c, &json!({"customer_id": "1"})).unwrap();
        assert_eq!(out["country_filter"], Value::Null);
    }

    fn chunks(rows: Vec<Value>) -> Value {
        json!([{ "results": rows }])
    }

    /// geographic_view row with segments.geo_target_region.
    fn geo_row(region: Option<&str>, imp: &str, clk: &str, cost_micros: &str) -> Value {
        let mut segments = json!({});
        if let Some(r) = region {
            segments["geoTargetRegion"] = json!(format!("geoTargetConstants/{r}"));
        }
        json!({
            "segments": segments,
            "metrics": { "impressions": imp, "clicks": clk, "costMicros": cost_micros,
                         "conversions": 2.5, "conversionsValue": 125.0 },
            "geographicView": { "countryCriterionId": "2380",
                                "locationType": "LOCATION_OF_PRESENCE",
                                "resourceName": "customers/1/geographicViews/2380~LOCATION_OF_PRESENCE" },
            "campaign": { "id": "1", "status": "ENABLED" },
        })
    }

    /// geo_target_constant REST row.
    fn gt_row(id: &str, name: &str, target_type: &str, parent: Option<&str>, cc: &str) -> Value {
        let mut gt = json!({
            "id": id, "name": name, "canonicalName": format!("{name},Canon"),
            "targetType": target_type, "status": "ENABLED", "countryCode": cc,
        });
        if let Some(p) = parent {
            gt["parentGeoTarget"] = json!(format!("geoTargetConstants/{p}"));
        }
        json!({ "geoTargetConstant": gt })
    }

    const GEO_WHERE_DEFAULT: &str = "WHERE segments.date BETWEEN '2026-07-19' AND '2026-08-17' \
        AND geographic_view.location_type = 'LOCATION_OF_PRESENCE' \
        AND campaign.status = 'ENABLED' AND campaign.name LIKE 'Brand%' \
        AND geographic_view.country_criterion_id = 2380 \
        AND metrics.impressions >= 1";

    #[test]
    fn geo_select_also_carries_the_serving_status() {
        // On geographic_view the fields filtered in WHERE must appear in
        // SELECT: a context may filter on serving_status, so it is there.
        assert!(GEO_SELECT.ends_with(
            "campaign.id, campaign.status, campaign.serving_status FROM geographic_view"
        ));
    }

    #[test]
    fn region_compact_default_aggregates_and_sorts() {
        // two rows of the same region (summed) + a smaller region
        let (c, gaqls) = ctx(vec![
            chunks(vec![
                geo_row(Some("20567"), "50", "5", "1000000"),
                geo_row(Some("20544"), "100", "10", "3000000"),
                geo_row(Some("20544"), "100", "10", "2000000"),
            ]),
            chunks(vec![
                gt_row("20544", "Lombardy", "Region", Some("2380"), "IT"),
                gt_row("20567", "Tuscany", "Region", Some("2380"), "IT"),
            ]),
        ]);
        let out = geo_handler(&c, &json!({"customer_id": "123-456-7890"})).unwrap();

        // recorded GAQL: geo query (IT hardcoded → no lookup) + resolve
        let recorded = gaqls.lock().unwrap();
        assert_eq!(recorded.len(), 2);
        assert_eq!(recorded[0], format!("{GEO_SELECT} {GEO_WHERE_DEFAULT}"));
        assert_eq!(
            recorded[1],
            format!(
                "{GT_SELECT} WHERE geo_target_constant.resource_name IN \
                 ('geoTargetConstants/20544', 'geoTargetConstants/20567')"
            )
        );

        assert_eq!(out["customer_id"], "1234567890");
        assert_eq!(out["granularity"], "region");
        assert_eq!(out["location_type"], "physical");
        assert_eq!(
            out["date_range"],
            json!({"start": "2026-07-19", "end": "2026-08-17", "label": "LAST_30_DAYS"})
        );
        assert_eq!(out["campaign_id"], Value::Null);
        assert_eq!(out["country_filter"], "IT");
        assert_eq!(out["total_rows"], 2);
        assert_eq!(out["unresolved_count"], 0);
        assert_eq!(out["notes"], json!([]));
        assert!(out.get("location_type_note").is_none());

        // sorted by cost DESC: Lombardy (5.0) before Tuscany (1.0)
        let rows = out["geo_performance"].as_array().unwrap();
        assert_eq!(rows[0]["geo_id"], "20544");
        assert_eq!(rows[0]["geo_name"], "Lombardy");
        assert_eq!(rows[0]["canonical_name"], "Lombardy,Canon");
        assert_eq!(rows[0]["geo_type"], "Region");
        assert_eq!(rows[0]["country_code"], "IT");
        assert_eq!(rows[0]["imp"], 200);
        assert_eq!(rows[0]["clk"], 20);
        assert_eq!(rows[0]["cost"], 5.0);
        assert_eq!(rows[0]["conv"], 5.0);
        assert_eq!(rows[0]["val"], 250.0);
        assert!(
            rows[0].get("ctr").is_none(),
            "compact omits the derived metrics"
        );
        assert_eq!(rows[1]["geo_id"], "20567");

        assert_eq!(
            out["totals"],
            json!({"imp": 250, "clk": 25, "cost": 6.0, "conv": 7.5, "val": 375.0})
        );

        // row key order
        let keys: Vec<&String> = rows[0].as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            [
                "geo_id",
                "geo_name",
                "canonical_name",
                "geo_type",
                "country_code",
                "imp",
                "clk",
                "cost",
                "conv",
                "val"
            ]
        );
    }

    #[test]
    fn not_compact_derived_and_ctr_divided_100() {
        let (c, _) = ctx(vec![
            chunks(vec![geo_row(Some("20544"), "100", "10", "5000000")]),
            chunks(vec![gt_row(
                "20544",
                "Lombardy",
                "Region",
                Some("2380"),
                "IT",
            )]),
        ]);
        let out = geo_handler(&c, &json!({"customer_id": "1", "compact": false})).unwrap();
        let row = &out["geo_performance"][0];
        assert_eq!(row["impressions"], 100);
        assert_eq!(row["clicks"], 10);
        assert_eq!(row["cost"], 5.0);
        assert_eq!(row["conversions"], 2.5);
        assert_eq!(row["conversions_value"], 125.0);
        // ctr_percent 10.0 → ctr 0.1 (float division, not re-quantized)
        assert_eq!(row["ctr"], 0.1);
        assert_eq!(row["cpc"], 0.5);
        assert_eq!(row["cpa"], 2.0);
        assert_eq!(row["roas"], 25.0);
        let keys: Vec<&String> = row.as_object().unwrap().keys().collect();
        assert_eq!(keys[5], "impressions");
        assert_eq!(*keys.last().unwrap(), "roas");
    }

    #[test]
    fn both_runs_two_query_and_merge() {
        let (c, gaqls) = ctx(vec![
            chunks(vec![geo_row(Some("20544"), "100", "10", "3000000")]),
            chunks(vec![geo_row(Some("20544"), "50", "5", "1000000")]),
            chunks(vec![gt_row(
                "20544",
                "Lombardy",
                "Region",
                Some("2380"),
                "IT",
            )]),
        ]);
        let out = geo_handler(&c, &json!({"customer_id": "1", "location_type": "both"})).unwrap();
        let recorded = gaqls.lock().unwrap();
        assert_eq!(recorded.len(), 3);
        assert!(recorded[0].contains("geographic_view.location_type = 'LOCATION_OF_PRESENCE'"));
        assert!(recorded[1].contains("geographic_view.location_type = 'AREA_OF_INTEREST'"));

        assert_eq!(out["location_type"], "both");
        assert_eq!(out["notes"], json!([MERGED_NOTE]));
        assert_eq!(out["location_type_note"], MERGED_NOTE);
        let row = &out["geo_performance"][0];
        assert_eq!(row["imp"], 150);
        assert_eq!(row["cost"], 4.0);
        assert_eq!(row["conv"], 5.0); // 2.5 + 2.5 summed over the two enums
    }

    #[test]
    fn country_granularity_uses_attribute_native() {
        let (c, _) = ctx(vec![
            chunks(vec![geo_row(None, "100", "10", "5000000")]), // no region
            chunks(vec![gt_row("2380", "Italy", "Country", None, "IT")]),
        ]);
        let out = geo_handler(&c, &json!({"customer_id": "1", "granularity": "country"})).unwrap();
        let row = &out["geo_performance"][0];
        assert_eq!(row["geo_id"], "2380");
        assert_eq!(row["geo_name"], "Italy");
        assert_eq!(row["geo_type"], "Country");
        assert_eq!(out["unresolved_count"], 0);
    }

    #[test]
    fn province_multihop_exact_plus_fallback() {
        // two cities: 11001 → parent Province 20529; 11002 → direct parent
        // Country (no Province ancestor → falls back to the city itself).
        let mut row1 = geo_row(None, "100", "10", "3000000");
        row1["segments"]["geoTargetMostSpecificLocation"] = json!("geoTargetConstants/11001");
        let mut row2 = geo_row(None, "50", "5", "1000000");
        row2["segments"]["geoTargetMostSpecificLocation"] = json!("geoTargetConstants/11002");
        let (c, gaqls) = ctx(vec![
            chunks(vec![row1, row2]),
            // hop 1: resolve of the seeds (sorted: 11001, 11002)
            chunks(vec![
                gt_row("11001", "Sesto", "Municipality", Some("20529"), "IT"),
                gt_row("11002", "Isolated", "Municipality", Some("2380"), "IT"),
            ]),
            // hop 2: missing parents (lexicographic order: 20529 < 2380)
            chunks(vec![
                gt_row("20529", "Milano", "Province", Some("2380"), "IT"),
                gt_row("2380", "Italy", "Country", None, "IT"),
            ]),
        ]);
        let out = geo_handler(&c, &json!({"customer_id": "1", "granularity": "province"})).unwrap();
        let recorded = gaqls.lock().unwrap();
        assert_eq!(recorded.len(), 3, "1 geo + 2 hop resolve");
        assert!(
            recorded[1].ends_with("IN ('geoTargetConstants/11001', 'geoTargetConstants/11002')")
        );
        assert!(recorded[2].ends_with("IN ('geoTargetConstants/20529', 'geoTargetConstants/2380')"));

        let rows = out["geo_performance"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        // 11001 re-aggregated under Province 20529
        assert_eq!(rows[0]["geo_id"], "20529");
        assert_eq!(rows[0]["geo_name"], "Milano");
        assert_eq!(rows[0]["geo_type"], "Province");
        assert_eq!(rows[0]["cost"], 3.0);
        // 11002 falls back to the most granular level
        assert_eq!(rows[1]["geo_id"], "11002");
        assert_eq!(rows[1]["geo_type"], "Municipality");
        assert_eq!(
            out["notes"],
            json!([
                "1 resolved to Province, 1 fell back to a more granular level \
                 (no Province ancestor available)."
            ])
        );
    }

    #[test]
    fn unknown_included_only_without_country_filter() {
        // explicit null country_filter: __UNKNOWN__ included as "Unknown"
        let (c, gaqls) = ctx(vec![chunks(vec![geo_row(None, "100", "10", "5000000")])]);
        let out = geo_handler(&c, &json!({"customer_id": "1", "country_filter": null})).unwrap();
        // no country filter in WHERE, and resolve is not called (0 ids)
        let recorded = gaqls.lock().unwrap();
        assert_eq!(recorded.len(), 1);
        assert!(!recorded[0].contains("country_criterion_id ="));
        assert_eq!(out["country_filter"], Value::Null);
        assert_eq!(out["unresolved_count"], 1);
        assert_eq!(out["total_rows"], 1);
        let row = &out["geo_performance"][0];
        assert_eq!(row["geo_id"], "__UNKNOWN__");
        assert_eq!(row["geo_name"], "Unknown");
        assert_eq!(row["geo_type"], Value::Null);
        assert_eq!(out["totals"]["cost"], 5.0);
    }

    #[test]
    fn unknown_omitted_with_country_filter_but_counted() {
        let (c, _) = ctx(vec![chunks(vec![geo_row(None, "100", "10", "5000000")])]);
        let out = geo_handler(&c, &json!({"customer_id": "1"})).unwrap();
        assert_eq!(out["unresolved_count"], 1);
        assert_eq!(out["total_rows"], 0);
        assert_eq!(out["geo_performance"], json!([]));
        // left out of the totals too
        assert_eq!(
            out["totals"],
            json!({"imp": 0, "clk": 0, "cost": 0.0, "conv": 0.0, "val": 0.0})
        );
    }

    #[test]
    fn zero_rows_output_empty() {
        let (c, gaqls) = ctx(vec![chunks(vec![])]);
        let out = geo_handler(&c, &json!({"customer_id": "1"})).unwrap();
        assert_eq!(
            gaqls.lock().unwrap().len(),
            1,
            "resolve skipped without ids"
        );
        assert_eq!(out["total_rows"], 0);
        assert_eq!(out["geo_performance"], json!([]));
        assert_eq!(out["unresolved_count"], 0);
        assert_eq!(out["notes"], json!([]));
    }

    #[test]
    fn country_filter_not_hardcoded_does_a_lookup() {
        let (c, gaqls) = ctx(vec![
            chunks(vec![gt_row("2528", "Netherlands", "Country", None, "NL")]),
            chunks(vec![]),
        ]);
        let out = geo_handler(&c, &json!({"customer_id": "1", "country_filter": "nl"})).unwrap();
        let recorded = gaqls.lock().unwrap();
        assert_eq!(recorded.len(), 2);
        assert_eq!(
            recorded[0],
            "SELECT geo_target_constant.id, geo_target_constant.country_code, \
             geo_target_constant.target_type FROM geo_target_constant \
             WHERE geo_target_constant.country_code = 'NL' \
             AND geo_target_constant.target_type = 'Country' LIMIT 1"
        );
        assert!(recorded[1].contains("geographic_view.country_criterion_id = 2528"));
        assert_eq!(out["country_filter"], "nl"); // echo of the original value
    }

    #[test]
    fn country_filter_invalid_error_python() {
        let (c, _) = ctx(vec![chunks(vec![])]); // empty lookup
        let err =
            geo_handler(&c, &json!({"customer_id": "1", "country_filter": "xx"})).unwrap_err();
        assert_eq!(
            err,
            "country_filter='xx' is not a valid ISO-2 country code: \
             no geo_target_constant of type Country found."
        );
    }

    #[test]
    fn filters_campaign_id_status_and_min_impressions() {
        let (c, gaqls) = ctx(vec![chunks(vec![])]);
        geo_handler(
            &c,
            &json!({"customer_id": "1", "campaign_id": "123",
                     "campaign_status": "enabled_and_paused", "min_impressions": 0,
                     "date_range": "YESTERDAY"}),
        )
        .unwrap();
        let recorded = gaqls.lock().unwrap();
        assert!(recorded[0].contains("segments.date BETWEEN '2026-08-17' AND '2026-08-17'"));
        assert!(recorded[0].contains("AND campaign.status != 'REMOVED'"));
        assert!(recorded[0].contains("AND campaign.id = 123"));
        assert!(recorded[0].contains("AND metrics.impressions >= 0"));
    }

    #[test]
    fn date_label_custom_and_preset() {
        let (c, _) = ctx(vec![chunks(vec![])]);
        let out = geo_handler(
            &c,
            &json!({"customer_id": "1", "start_date": "2026-08-01",
                     "end_date": "2026-08-10"}),
        )
        .unwrap();
        assert_eq!(
            out["date_range"],
            json!({"start": "2026-08-01", "end": "2026-08-10",
                   "label": "2026-08-01_to_2026-08-10"})
        );
        let (c2, _) = ctx(vec![chunks(vec![])]);
        let out2 = geo_handler(&c2, &json!({"customer_id": "1", "date_range": "today"})).unwrap();
        assert_eq!(out2["date_range"]["label"], "TODAY");
        assert_eq!(out2["date_range"]["start"], "2026-08-18");
        // new preset: today 2026-08-18 is a Tuesday, the week starts on Sunday the 16th
        let (c3, gaqls3) = ctx(vec![chunks(vec![])]);
        let out3 = geo_handler(
            &c3,
            &json!({"customer_id": "1", "date_range": "THIS_WEEK_SUN_TODAY"}),
        )
        .unwrap();
        assert_eq!(
            out3["date_range"],
            json!({"start": "2026-08-16", "end": "2026-08-18", "label": "THIS_WEEK_SUN_TODAY"})
        );
        assert!(gaqls3.lock().unwrap()[0]
            .contains("segments.date BETWEEN '2026-08-16' AND '2026-08-18'"));
    }

    #[test]
    fn validations_messages_identical() {
        let (c, _) = ctx(vec![]);
        assert_eq!(
            geo_handler(&c, &json!({"customer_id": "1", "granularity": "zone"})).unwrap_err(),
            "invalid granularity: 'zone'. Allowed values: city, country, province, region"
        );
        assert_eq!(
            geo_handler(&c, &json!({"customer_id": "1", "location_type": "far"})).unwrap_err(),
            "invalid location_type: 'far'. Allowed values: both, interest, physical"
        );
        assert_eq!(
            geo_handler(&c, &json!({"customer_id": "1", "date_range": "LAST_YEAR"})).unwrap_err(),
            "invalid date_range: 'LAST_YEAR'. Allowed values: LAST_7_DAYS, \
             LAST_14_DAYS, LAST_30_DAYS, THIS_MONTH, LAST_MONTH, LAST_90_DAYS, TODAY, \
             YESTERDAY, LAST_BUSINESS_WEEK, THIS_WEEK_SUN_TODAY, THIS_WEEK_MON_TODAY, \
             LAST_WEEK_SUN_SAT, LAST_WEEK_MON_SUN"
        );
        // the geo tool also has the common 365-day ceiling
        assert_eq!(
            geo_handler(
                &c,
                &json!({"customer_id": "1", "start_date": "2025-01-01",
                         "end_date": "2026-08-01"})
            )
            .unwrap_err(),
            "Range too wide: 578 days (max 365)."
        );
        assert_eq!(
            geo_handler(&c, &json!({"customer_id": "1", "start_date": "2026-08-01"})).unwrap_err(),
            "start_date and end_date must be given both or neither."
        );
        assert_eq!(
            geo_handler(
                &c,
                &json!({"customer_id": "1", "start_date": "2026-08-10",
                         "end_date": "2026-08-01"})
            )
            .unwrap_err(),
            "start_date (2026-08-10) must be <= end_date (2026-08-01)."
        );
        assert_eq!(
            geo_handler(
                &c,
                &json!({"customer_id": "1", "start_date": "2026-08-01",
                         "end_date": "2026-08-19"})
            )
            .unwrap_err(),
            "start_date/end_date cannot be in the future (today: 2026-08-18)."
        );
    }

    #[test]
    fn resolve_tool_shape_and_order_keys() {
        let (c, gaqls) = ctx(vec![chunks(vec![gt_row(
            "20544",
            "Lombardy",
            "Region",
            Some("2380"),
            "IT",
        )])]);
        let out = resolve_handler(
            &c,
            &json!({"customer_id": "1", "criterion_ids": ["20544", "20544", ""]}),
        )
        .unwrap();
        assert_eq!(
            gaqls.lock().unwrap()[0],
            format!(
                "{GT_SELECT} WHERE geo_target_constant.resource_name IN \
                 ('geoTargetConstants/20544')"
            )
        );
        let entry = &out["20544"];
        assert_eq!(
            *entry,
            json!({
                "id": "20544",
                "name": "Lombardy",
                "canonical_name": "Lombardy,Canon",
                "target_type": "Region",
                "country_code": "IT",
                "parent_id": "2380",
                "status": "ENABLED",
            })
        );
        let keys: Vec<&String> = entry.as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            [
                "id",
                "name",
                "canonical_name",
                "target_type",
                "country_code",
                "parent_id",
                "status"
            ]
        );
    }

    #[test]
    fn resolve_chunking_over_5000() {
        // 5001 unique ids (+1 duplicate) → 2 chunks: 5000 + 1
        let mut ids: Vec<String> = (1..=5001).map(|i| i.to_string()).collect();
        ids.push("42".to_string()); // duplicate: absorbed by the dedup
        let (c, gaqls) = ctx(vec![
            chunks(vec![gt_row("42", "Ans", "City", Some("2380"), "IT")]),
            chunks(vec![gt_row("999", "Last", "City", Some("2380"), "IT")]),
        ]);
        let out = resolve_handler(&c, &json!({"customer_id": "1", "criterion_ids": ids})).unwrap();
        let recorded = gaqls.lock().unwrap();
        assert_eq!(recorded.len(), 2);
        assert_eq!(recorded[0].matches("geoTargetConstants/").count(), 5000);
        assert_eq!(recorded[1].matches("geoTargetConstants/").count(), 1);
        // the two chunks are merged in the map; ids that are not found are absent
        assert_eq!(out["42"]["name"], "Ans");
        assert_eq!(out["999"]["name"], "Last");
        assert_eq!(out.as_object().unwrap().len(), 2);
    }

    #[test]
    fn resolve_list_empty_no_call() {
        let (c, gaqls) = ctx(vec![]); // the stub would fail if called
        let out = resolve_handler(&c, &json!({"customer_id": "1", "criterion_ids": []})).unwrap();
        assert_eq!(out, json!({}));
        assert!(gaqls.lock().unwrap().is_empty());
    }

    #[test]
    fn sort_secondary_by_impressions() {
        // same cost → the one with more impressions wins
        let mut low = geo_row(Some("20567"), "50", "5", "2000000");
        low["metrics"]["conversions"] = json!(0.0);
        low["metrics"]["conversionsValue"] = json!(0.0);
        let mut high = geo_row(Some("20544"), "100", "10", "2000000");
        high["metrics"]["conversions"] = json!(0.0);
        high["metrics"]["conversionsValue"] = json!(0.0);
        let (c, _) = ctx(vec![
            chunks(vec![low, high]),
            chunks(vec![
                gt_row("20544", "Lombardy", "Region", Some("2380"), "IT"),
                gt_row("20567", "Tuscany", "Region", Some("2380"), "IT"),
            ]),
        ]);
        let out = geo_handler(&c, &json!({"customer_id": "1"})).unwrap();
        let rows = out["geo_performance"].as_array().unwrap();
        assert_eq!(rows[0]["geo_id"], "20544");
        assert_eq!(rows[1]["geo_id"], "20567");
    }

    #[test]
    fn registry_two_tool_with_cap_geo() {
        let ts = tools::<Context>();
        assert_eq!(ts.len(), 2);
        assert_eq!(ts[0].name, "gads_get_geo_performance");
        let cap = ts[0].cap.as_ref().unwrap();
        assert_eq!(cap.row_key, "geo_performance");
        assert_eq!(cap.sort_field, Some("cost"));
        assert_eq!(ts[1].name, "gads_resolve_geo_targets");
        assert!(ts[1].cap.is_none());
    }
}
