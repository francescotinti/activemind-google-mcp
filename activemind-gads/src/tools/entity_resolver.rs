//! `gads_resolve_entity_ids` + `gads_cache_refresh`: name ↔ ID resolution over the entity cache.
//! The resolver refreshes a scope internally when needed; the forced refresh returns
//! `{count, removed}` for each scope, with errors captured in the scope entry: API errors →
//! `{"error": <formatted Google Ads error>}`, other errors → `{"error": {"message", "error_code"}}`.
//!
//! ## Cache
//!
//! The cache is the `EntityCache` port of `activemind_utils::cache`, handed in by the caller:
//! this module never opens a database nor resolves a path. When the cache for
//! (customer, entity_type) is empty or older than `max_age_seconds` it is refreshed: upsert of
//! the fetched rows, then removal of the rows no longer returned. Upserts are idempotent
//! (ID ↔ name cache), so interleaved refreshes from several processes are harmless.
//!
//! ## Quirks kept for output compatibility
//!
//! - With `customer_id` missing/empty and `entity_type != account` the refresh is a no-op
//!   (early return), but the resolver still reports `refreshed: true`.
//! - A numeric input NOT in the cache triggers a direct GAQL verify even with
//!   `context="read"` (and `verified: true` in the output).
//! - On the numeric path with `context="write"` the `verified` field is emitted for
//!   `entity_type=account` too (always `true`, no verify possible); on the by-name path
//!   `verified` is emitted only for the entity types that have a verify query (account
//!   excluded).
//! - Refresh errors are swallowed scope by scope: a stale cache means lookups on old data,
//!   never a tool error.
//! - By-name matching on SQLite uses SQL `lower(name)` (ASCII-only) against a needle lowercased
//!   with full Unicode rules; the in-memory cache compares names with `to_lowercase()`.
//! - A pass-through ID is made of ASCII digits only.
//! - The type of `name_or_id` (a string or a list of strings) is validated here and reported
//!   as `Err`.

use crate::metrics::i64_of;
use crate::transport::results_from_chunks;
use activemind_utils::cache::{EntityCache as EntityCacheStore, EntityRow as CacheRow};
use activemind_utils::Error;
use serde_json::{json, Map, Value};

use activemind_utils::tool::Tool;

use crate::AdsContext;

pub const MCC_SENTINEL: &str = "__MCC__";

/// Entity types in sorted order — the order used in the error message.
const ENTITY_TYPES_SORTED: [&str; 7] = [
    "account",
    "ad",
    "ad_group",
    "campaign",
    "extension",
    "label",
    "shared_set",
];

/// Strips dashes only — NOT `crate::gaql::clean_customer_id`, which keeps digits only: the
/// cache key must match the stored keys byte for byte.
fn clean_customer_id(raw: &str) -> String {
    raw.replace('-', "")
}

use activemind_utils::pyish::epoch_now;

// ── Refresh, one scope at a time ───────────────────────────────────

const GAQL_ACCOUNTS: &str = "SELECT customer_client.id, customer_client.descriptive_name, \
customer_client.currency_code, customer_client.manager, customer_client.status \
FROM customer_client WHERE customer_client.status = 'ENABLED'";

const GAQL_CAMPAIGNS: &str = "SELECT campaign.id, campaign.name, \
campaign.advertising_channel_type, campaign.status \
FROM campaign WHERE campaign.status != 'REMOVED'";

const GAQL_AD_GROUPS: &str = "SELECT ad_group.id, ad_group.name, ad_group.campaign, \
ad_group.status FROM ad_group WHERE ad_group.status != 'REMOVED'";

const GAQL_ADS: &str = "SELECT ad_group_ad.ad.id, ad_group_ad.ad.name, ad_group_ad.ad.type, \
ad_group_ad.ad.responsive_search_ad.headlines, \
ad_group_ad.ad_group, ad_group_ad.status \
FROM ad_group_ad WHERE ad_group_ad.status != 'REMOVED'";

const GAQL_LABELS: &str =
    "SELECT label.id, label.name, label.status FROM label WHERE label.status != 'REMOVED'";

const GAQL_SHARED_SETS: &str = "SELECT shared_set.id, shared_set.name, shared_set.type, \
shared_set.status FROM shared_set WHERE shared_set.status != 'REMOVED'";

/// The array order is the query order.
const EXT_QUERIES: [(&str, &str); 3] = [
    (
        "SITELINK",
        "SELECT asset.id, asset.name, asset.type, asset.sitelink_asset.link_text \
         FROM asset WHERE asset.type = 'SITELINK'",
    ),
    (
        "CALLOUT",
        "SELECT asset.id, asset.name, asset.type, asset.callout_asset.callout_text \
         FROM asset WHERE asset.type = 'CALLOUT'",
    ),
    (
        "STRUCTURED_SNIPPET",
        "SELECT asset.id, asset.name, asset.type, asset.structured_snippet_asset.header, \
         asset.structured_snippet_asset.values \
         FROM asset WHERE asset.type = 'STRUCTURED_SNIPPET'",
    ),
];

/// REST enum as a string; missing/unset → "UNSPECIFIED" (the name of the zero value).
fn enum_name(v: &Value) -> String {
    v.as_str().unwrap_or("UNSPECIFIED").to_string()
}

/// Last segment of a resource name (campaign or ad group ID); empty input → empty string.
fn id_from_resource(resource: &str) -> String {
    if resource.is_empty() {
        String::new()
    } else {
        resource.rsplit('/').next().unwrap_or("").to_string()
    }
}

fn map_account(row: &Value) -> CacheRow {
    let cc = &row["customerClient"];
    CacheRow {
        entity_id: i64_of(&cc["id"]).to_string(),
        name: cc["descriptiveName"].as_str().unwrap_or("").to_string(),
        parent_id: None,
        subtype: Some(
            if cc["manager"].as_bool().unwrap_or(false) {
                "MANAGER"
            } else {
                "CLIENT"
            }
            .to_string(),
        ),
        status: Some(enum_name(&cc["status"])),
    }
}

fn map_campaign(row: &Value) -> CacheRow {
    let c = &row["campaign"];
    CacheRow {
        entity_id: i64_of(&c["id"]).to_string(),
        name: c["name"].as_str().unwrap_or("").to_string(),
        parent_id: None,
        subtype: Some(enum_name(&c["advertisingChannelType"])),
        status: Some(enum_name(&c["status"])),
    }
}

fn map_ad_group(row: &Value) -> CacheRow {
    let ag = &row["adGroup"];
    CacheRow {
        entity_id: i64_of(&ag["id"]).to_string(),
        name: ag["name"].as_str().unwrap_or("").to_string(),
        parent_id: Some(id_from_resource(ag["campaign"].as_str().unwrap_or(""))),
        subtype: None,
        status: Some(enum_name(&ag["status"])),
    }
}

/// Display name of an ad: `ad.name`, otherwise the first RSA headline, otherwise
/// `{type}_{id}`.
fn map_ad(row: &Value) -> CacheRow {
    let aga = &row["adGroupAd"];
    let ad = &aga["ad"];
    let ad_id = i64_of(&ad["id"]).to_string();
    let ad_type = enum_name(&ad["type"]);
    let mut display = ad["name"].as_str().unwrap_or("").to_string();
    if display.is_empty() && ad_type == "RESPONSIVE_SEARCH_AD" {
        if let Some(first) = ad["responsiveSearchAd"]["headlines"]
            .as_array()
            .and_then(|a| a.first())
        {
            display = first["text"].as_str().unwrap_or("").to_string();
        }
    }
    if display.is_empty() {
        display = format!("{ad_type}_{ad_id}");
    }
    CacheRow {
        entity_id: ad_id,
        name: display,
        parent_id: Some(id_from_resource(aga["adGroup"].as_str().unwrap_or(""))),
        subtype: Some(ad_type),
        status: Some(enum_name(&aga["status"])),
    }
}

fn map_label(row: &Value) -> CacheRow {
    let lbl = &row["label"];
    CacheRow {
        entity_id: i64_of(&lbl["id"]).to_string(),
        name: lbl["name"].as_str().unwrap_or("").to_string(),
        parent_id: None,
        subtype: None,
        status: Some(enum_name(&lbl["status"])),
    }
}

fn map_shared_set(row: &Value) -> CacheRow {
    let ss = &row["sharedSet"];
    CacheRow {
        entity_id: i64_of(&ss["id"]).to_string(),
        name: ss["name"].as_str().unwrap_or("").to_string(),
        parent_id: None,
        subtype: Some(enum_name(&ss["type"])),
        status: Some(enum_name(&ss["status"])),
    }
}

/// Display name of an extension asset.
fn ext_display_name(asset: &Value, subtype: &str) -> String {
    if let Some(name) = asset["name"].as_str() {
        if !name.is_empty() {
            return name.to_string();
        }
    }
    match subtype {
        "SITELINK" => asset["sitelinkAsset"]["linkText"]
            .as_str()
            .unwrap_or("")
            .to_string(),
        "CALLOUT" => asset["calloutAsset"]["calloutText"]
            .as_str()
            .unwrap_or("")
            .to_string(),
        "STRUCTURED_SNIPPET" => {
            let ss = &asset["structuredSnippetAsset"];
            let values = ss["values"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            let header = ss["header"].as_str().unwrap_or("");
            if header.is_empty() {
                values
            } else {
                format!("{header}: {values}")
            }
        }
        _ => String::new(),
    }
}

fn fetch_rows_res<C: AdsContext>(
    ctx: &C,
    customer_id: &str,
    gaql: &str,
) -> Result<Vec<Value>, Error> {
    let body = ctx.ads().search_stream(customer_id, gaql)?;
    results_from_chunks(&body)
}

fn fetch_map_res<C: AdsContext>(
    ctx: &C,
    customer_id: &str,
    gaql: &str,
    map: fn(&Value) -> CacheRow,
) -> Result<Vec<CacheRow>, Error> {
    Ok(fetch_rows_res(ctx, customer_id, gaql)?
        .iter()
        .map(map)
        .collect())
}

fn fetch_map<C: AdsContext>(
    ctx: &C,
    customer_id: &str,
    gaql: &str,
    map: fn(&Value) -> CacheRow,
) -> Option<Vec<CacheRow>> {
    fetch_map_res(ctx, customer_id, gaql, map).ok()
}

/// Three separate queries; a failed query aborts the whole scope without writing.
fn fetch_extensions_res<C: AdsContext>(ctx: &C, customer_id: &str) -> Result<Vec<CacheRow>, Error> {
    let mut all = Vec::new();
    for (subtype, gaql) in EXT_QUERIES {
        for row in fetch_rows_res(ctx, customer_id, gaql)? {
            let asset = &row["asset"];
            all.push(CacheRow {
                entity_id: i64_of(&asset["id"]).to_string(),
                name: ext_display_name(asset, subtype),
                parent_id: None,
                subtype: Some(subtype.to_string()),
                status: None,
            });
        }
    }
    Ok(all)
}

fn fetch_extensions<C: AdsContext>(ctx: &C, customer_id: &str) -> Option<Vec<CacheRow>> {
    fetch_extensions_res(ctx, customer_id).ok()
}

/// Upsert + pruning; returns `{count, removed}`.
fn store(
    cache: &dyn EntityCacheStore,
    customer_id: &str,
    entity_type: &str,
    entries: Vec<CacheRow>,
) -> (usize, usize) {
    let keep: Vec<String> = entries.iter().map(|e| e.entity_id.clone()).collect();
    // Store errors are swallowed (`unwrap_or`): never a tool error.
    let count = cache
        .upsert_batch(customer_id, entity_type, &entries, epoch_now())
        .unwrap_or(entries.len());
    let removed = cache
        .delete_missing(customer_id, entity_type, &keep)
        .unwrap_or(0);
    (count, removed)
}

/// The subset of the refresh invoked by the resolver (a single scope). Errors are
/// swallowed.
fn run_refresh<C: AdsContext>(
    ctx: &C,
    cache: &dyn EntityCacheStore,
    entity_type: &str,
    customer_id: Option<&str>,
) {
    if entity_type == "account" {
        let mcc = ctx.ads().login_customer_id();
        if let Some(entries) = fetch_map(ctx, &mcc, GAQL_ACCOUNTS, map_account) {
            store(cache, MCC_SENTINEL, "account", entries);
        }
        return;
    }
    // Nothing to refresh when `customer_id` is missing or an empty string.
    let Some(raw) = customer_id else { return };
    if raw.is_empty() {
        return;
    }
    let cid = clean_customer_id(raw);
    let entries = match entity_type {
        "campaign" => fetch_map(ctx, &cid, GAQL_CAMPAIGNS, map_campaign),
        "ad_group" => fetch_map(ctx, &cid, GAQL_AD_GROUPS, map_ad_group),
        "ad" => fetch_map(ctx, &cid, GAQL_ADS, map_ad),
        "label" => fetch_map(ctx, &cid, GAQL_LABELS, map_label),
        "shared_set" => fetch_map(ctx, &cid, GAQL_SHARED_SETS, map_shared_set),
        "extension" => fetch_extensions(ctx, &cid),
        _ => return, // unreachable: entity_type already validated upstream
    };
    if let Some(entries) = entries {
        store(cache, &cid, entity_type, entries);
    }
}

// ── Point verify ───────────────────────────────────────────────────

fn verify_query(entity_type: &str) -> Option<&'static str> {
    match entity_type {
        "campaign" => Some(
            "SELECT campaign.id, campaign.name, campaign.status \
             FROM campaign WHERE campaign.id = {id}",
        ),
        "ad_group" => Some(
            "SELECT ad_group.id, ad_group.name, ad_group.status \
             FROM ad_group WHERE ad_group.id = {id}",
        ),
        "ad" => Some(
            "SELECT ad_group_ad.ad.id, ad_group_ad.status \
             FROM ad_group_ad WHERE ad_group_ad.ad.id = {id}",
        ),
        "label" => Some("SELECT label.id, label.name FROM label WHERE label.id = {id}"),
        "shared_set" => Some(
            "SELECT shared_set.id, shared_set.name \
             FROM shared_set WHERE shared_set.id = {id}",
        ),
        "extension" => Some("SELECT asset.id, asset.type FROM asset WHERE asset.id = {id}"),
        _ => None,
    }
}

/// Point check on Google Ads that the ID still exists; a lookup error = not verified.
fn verify_entity_id<C: AdsContext>(
    ctx: &C,
    customer_id: &str,
    entity_type: &str,
    entity_id: &str,
) -> bool {
    let Some(template) = verify_query(entity_type) else {
        // account / unknown types: cannot be verified with a query.
        return true;
    };
    // Parsing to an integer normalizes leading zeros. ASCII digits are guaranteed upstream;
    // overflow >u128 (39+ digits, impossible for a Google Ads ID) → not verified.
    let Ok(id_num) = entity_id.parse::<u128>() else {
        return false;
    };
    let gaql = template.replace("{id}", &id_num.to_string());
    let Ok(body) = ctx.ads().search_stream(customer_id, &gaql) else {
        return false;
    };
    match results_from_chunks(&body) {
        Ok(rows) => !rows.is_empty(),
        Err(_) => false,
    }
}

// ── Resolver ───────────────────────────────────────────────────────

pub fn resolve_impl<C: AdsContext>(
    ctx: &C,
    args: &Value,
    cache: &dyn EntityCacheStore,
) -> Result<Value, Error> {
    let entity_type = args["entity_type"].as_str().unwrap_or("");
    if !ENTITY_TYPES_SORTED.contains(&entity_type) {
        // The sorted entity types rendered as a quoted list in the message.
        let listing = ENTITY_TYPES_SORTED
            .iter()
            .map(|t| format!("'{t}'"))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(Error::invalid(format!(
            "invalid entity_type: '{entity_type}'. Allowed values: [{listing}]"
        )));
    }
    let is_account = entity_type == "account";

    let (inputs, single_input): (Vec<String>, bool) = match &args["name_or_id"] {
        Value::String(s) => (vec![s.clone()], true),
        Value::Array(items) => {
            let mut v = Vec::with_capacity(items.len());
            for item in items {
                match item.as_str() {
                    Some(s) => v.push(s.to_string()),
                    None => {
                        return Err(Error::invalid(
                            "name_or_id: every item of the list must be a string",
                        ))
                    }
                }
            }
            (v, false)
        }
        _ => {
            return Err(Error::invalid(
                "name_or_id must be a string or a list of strings",
            ))
        }
    };

    let customer_id_raw = args["customer_id"].as_str();
    // `customer_id` counts as set only when present and non-empty.
    let customer_id_truthy = customer_id_raw.is_some_and(|s| !s.is_empty());
    let fuzzy = args["fuzzy"].as_bool().unwrap_or(false);
    let max_age_seconds = args["max_age_seconds"].as_f64().unwrap_or(86400.0);
    let context = args["context"].as_str().unwrap_or("read");

    let cache_key_customer = if is_account {
        MCC_SENTINEL.to_string()
    } else {
        clean_customer_id(customer_id_raw.unwrap_or(""))
    };
    let verify_cid = clean_customer_id(customer_id_raw.unwrap_or(""));

    // Decide whether to refresh: cache empty or too old.
    // Unreadable store (missing file, error) = empty cache → refresh.
    let needs_refresh = match cache
        .oldest_update(&cache_key_customer, entity_type)
        .ok()
        .flatten()
    {
        None => true,
        Some(oldest) => epoch_now() - oldest > max_age_seconds,
    };
    let mut refreshed = false;
    if needs_refresh {
        // Quirk kept for output compatibility: refreshed=true even when the refresh is a no-op
        // (customer_id missing on a non-account scope).
        run_refresh(
            ctx,
            cache,
            entity_type,
            if is_account { None } else { customer_id_raw },
        );
        refreshed = true;
    }

    let mut resolved: Vec<Value> = Vec::new();
    let mut not_found: Vec<Value> = Vec::new();

    for raw in &inputs {
        let needle = raw.trim();
        if needle.is_empty() {
            not_found.push(json!(raw));
            continue;
        }

        // Direct ID pass-through (ASCII digits only).
        if needle.chars().all(|c| c.is_ascii_digit()) {
            match cache
                .get(&cache_key_customer, entity_type, needle)
                .ok()
                .flatten()
            {
                None => {
                    // Not cached but formally valid: direct verify before treating it as
                    // not_found (in the read context too).
                    if customer_id_truthy && verify_entity_id(ctx, &verify_cid, entity_type, needle)
                    {
                        let mut e = Map::new();
                        e.insert("input".into(), json!(raw));
                        e.insert("entity_id".into(), json!(needle));
                        e.insert("name".into(), Value::Null);
                        e.insert("subtype".into(), Value::Null);
                        e.insert("status".into(), Value::Null);
                        e.insert("matched".into(), json!("id"));
                        e.insert("verified".into(), json!(true));
                        resolved.push(Value::Object(e));
                        continue;
                    }
                    not_found.push(json!(raw));
                    continue;
                }
                Some(row) => {
                    let mut e = Map::new();
                    e.insert("input".into(), json!(raw));
                    e.insert("entity_id".into(), json!(row.entity_id));
                    e.insert("name".into(), json!(row.name));
                    e.insert("subtype".into(), json!(row.subtype));
                    e.insert("status".into(), json!(row.status));
                    e.insert("matched".into(), json!("id"));
                    if context == "write" {
                        e.insert(
                            "verified".into(),
                            json!(verify_entity_id(ctx, &verify_cid, entity_type, needle)),
                        );
                    }
                    resolved.push(Value::Object(e));
                    continue;
                }
            }
        }

        // Name lookup: exact first, then substring if fuzzy=true.
        let needle_lower = needle.to_lowercase();
        let mut matches = cache
            .find_by_name(&cache_key_customer, entity_type, &needle_lower, false)
            .unwrap_or_default();
        let mut matched_kind = "exact";
        if matches.is_empty() && fuzzy {
            matches = cache
                .find_by_name(&cache_key_customer, entity_type, &needle_lower, true)
                .unwrap_or_default();
            matched_kind = "fuzzy";
        }

        if matches.is_empty() {
            not_found.push(json!(raw));
            continue;
        }

        // More than one match: all returned, flagged as ambiguous.
        let ambiguous = matches.len() > 1;
        for m in &matches {
            let mut e = Map::new();
            e.insert("input".into(), json!(raw));
            e.insert("entity_id".into(), json!(m.entity_id));
            e.insert("name".into(), json!(m.name));
            e.insert("subtype".into(), json!(m.subtype));
            e.insert("status".into(), json!(m.status));
            e.insert("matched".into(), json!(matched_kind));
            e.insert("ambiguous".into(), json!(ambiguous));
            if context == "write" && verify_query(entity_type).is_some() {
                e.insert(
                    "verified".into(),
                    json!(verify_entity_id(
                        ctx,
                        &verify_cid,
                        entity_type,
                        &m.entity_id
                    )),
                );
            }
            resolved.push(Value::Object(e));
        }
    }

    Ok(json!({
        "customer_id": if is_account {
            Value::Null
        } else {
            json!(clean_customer_id(customer_id_raw.unwrap_or("")))
        },
        "entity_type": entity_type,
        "context": context,
        "refreshed": refreshed,
        "resolved": resolved,
        "not_found": not_found,
        "input_count": inputs.len(),
        "single_input": single_input,
    }))
}

fn handler<C: AdsContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    let cache = ctx.entity_cache();
    resolve_impl(ctx, args, cache.as_ref())
}

// ── gads_cache_refresh ─────────────────────────────────────────────

/// Default refresh scopes: every account-level entity type, without `account`.
const DEFAULT_REFRESH_SCOPES: [&str; 6] = [
    "campaign",
    "ad_group",
    "ad",
    "label",
    "shared_set",
    "extension",
];

/// The sorted entity types rendered as a quoted list (used in the error message).
const VALID_SCOPES_REPR: &str =
    "['account', 'ad', 'ad_group', 'campaign', 'extension', 'label', 'shared_set']";

fn is_valid_scope(s: &str) -> bool {
    s == "account" || DEFAULT_REFRESH_SCOPES.contains(&s)
}

/// Error entry of a scope: Google Ads API error → `{"error": <formatted error>}`;
/// any other error → `{"error": {"message": <error text>, "error_code": <code>}}`.
fn scope_error_entry(err: &Error) -> Value {
    let formatted = crate::error::error_shape(err);
    if formatted["source"] == "google_ads_api" {
        json!({ "error": formatted })
    } else {
        json!({ "error": { "message": err.message, "error_code": err.code.as_str() } })
    }
}

/// One counted refresh pass for a single account-level scope (not `account`).
fn refresh_scope_counted<C: AdsContext>(
    ctx: &C,
    cache: &dyn EntityCacheStore,
    scope: &str,
    cid: &str,
) -> Value {
    let fetched = match scope {
        "campaign" => fetch_map_res(ctx, cid, GAQL_CAMPAIGNS, map_campaign),
        "ad_group" => fetch_map_res(ctx, cid, GAQL_AD_GROUPS, map_ad_group),
        "ad" => fetch_map_res(ctx, cid, GAQL_ADS, map_ad),
        "label" => fetch_map_res(ctx, cid, GAQL_LABELS, map_label),
        "shared_set" => fetch_map_res(ctx, cid, GAQL_SHARED_SETS, map_shared_set),
        "extension" => fetch_extensions_res(ctx, cid),
        other => {
            return json!({ "error": {
                "message": format!("unknown scope: {other}"),
                "error_code": activemind_utils::ErrorCode::InvalidArgument.as_str(),
            } })
        }
    };
    match fetched {
        Ok(entries) => {
            let (count, removed) = store(cache, cid, scope, entries);
            json!({ "count": count, "removed": removed })
        }
        Err(e) => scope_error_entry(&e),
    }
}

/// Forced refresh behind `gads_cache_refresh`:
/// - default scopes: all the account-level ones when customer_id is set, otherwise only
///   `account`;
/// - `account` is processed first (through the MCC), then the others in the given order
///   (duplicates overwrite the same key);
/// - quirk: empty customer_id with non-account scopes → no refresh and `scopes: {}`;
/// - errors are captured in the entry of their scope, never a tool error.
pub fn cache_refresh_impl<C: AdsContext>(
    ctx: &C,
    args: &Value,
    cache: &dyn EntityCacheStore,
) -> Result<Value, Error> {
    let customer_id = args["customer_id"].as_str().filter(|s| !s.is_empty());

    let scopes: Vec<String> = match &args["scopes"] {
        Value::Null => {
            if customer_id.is_some() {
                DEFAULT_REFRESH_SCOPES
                    .iter()
                    .map(std::string::ToString::to_string)
                    .collect()
            } else {
                vec!["account".to_string()]
            }
        }
        Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for it in items {
                match it.as_str() {
                    Some(s) => out.push(s.to_string()),
                    None => return Err(Error::invalid("scopes must be a list of strings")),
                }
            }
            out
        }
        _ => return Err(Error::invalid("scopes must be a list of strings")),
    };

    let invalid: Vec<&String> = scopes.iter().filter(|s| !is_valid_scope(s)).collect();
    if !invalid.is_empty() {
        // Quoted list rendering: ['x', 'y'].
        let repr = format!(
            "[{}]",
            invalid
                .iter()
                .map(|s| format!("'{s}'"))
                .collect::<Vec<_>>()
                .join(", ")
        );
        return Err(Error::invalid(format!(
            "Invalid scopes: {repr}. Allowed values: {VALID_SCOPES_REPR}"
        )));
    }

    let mut results = Map::new();

    if scopes.iter().any(|s| s == "account") {
        let mcc = ctx.ads().login_customer_id();
        let entry = match fetch_map_res(ctx, &mcc, GAQL_ACCOUNTS, map_account) {
            Ok(entries) => {
                let (count, removed) = store(cache, MCC_SENTINEL, "account", entries);
                json!({ "count": count, "removed": removed })
            }
            Err(e) => scope_error_entry(&e),
        };
        results.insert("account".into(), entry);
    }

    let Some(raw_cid) = customer_id else {
        return Ok(json!({ "customer_id": null, "scopes": results }));
    };
    let cid = clean_customer_id(raw_cid);
    for scope in &scopes {
        if scope == "account" {
            continue;
        }
        let entry = refresh_scope_counted(ctx, cache, scope, &cid);
        results.insert(scope.clone(), entry);
    }

    Ok(json!({ "customer_id": cid, "scopes": results }))
}

fn cache_refresh_handler<C: AdsContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    let cache = ctx.entity_cache();
    cache_refresh_impl(ctx, args, cache.as_ref())
}

pub fn tools<C: AdsContext>() -> Vec<Tool<C>> {
    vec![Tool {
        name: "gads_resolve_entity_ids",
        description: "Resolves human-readable name(s) <-> numeric IDs through the local entity cache. entity_type: account | campaign | ad_group | ad | label | shared_set | extension (SITELINK/CALLOUT/STRUCTURED_SNIPPET). name_or_id: name or ID (single or list); all-numeric = ID pass-through, otherwise case-insensitive exact match on the name. customer_id: required except for entity_type=account. fuzzy: substring fallback when the exact match fails (default false). max_age_seconds: cache TTL before the automatic refresh, default 86400 (24h). context: 'read' (trust the cache) | 'write' (GAQL verification after the cache lookup, adds verified: bool as a safety guard for mutations). Returns: JSON with resolved, not_found, refreshed, customer_id. Duplicate names are returned with ambiguous: true — the caller chooses.",
        input_schema: || {
            json!({
                "type": "object",
                "properties": {
                    "entity_type": {
                        "type": "string",
                        "description": "account | campaign | ad_group | ad | label | shared_set | extension"
                    },
                    "name_or_id": {
                        "type": ["string", "array"],
                        "items": { "type": "string" },
                        "description": "Name or ID (single or list); all-numeric = ID pass-through"
                    },
                    "customer_id": {
                        "type": ["string", "null"],
                        "description": "Account ID without dashes; required except for entity_type=account"
                    },
                    "fuzzy": {
                        "type": "boolean",
                        "default": false,
                        "description": "Substring fallback when the exact match fails"
                    },
                    "max_age_seconds": {
                        "type": "integer",
                        "default": 86400,
                        "description": "Cache TTL before the automatic refresh (default 24h)"
                    },
                    "context": {
                        "type": "string",
                        "default": "read",
                        "description": "read (trust the cache) | write (GAQL verification after the cache lookup)"
                    }
                },
                "required": ["entity_type", "name_or_id"]
            })
        },
        handler,
        cap: None,
        row_sink: None,
    },
    Tool {
        name: "gads_cache_refresh",
        description: "Forced refresh of the local entity cache by scope. Use cases: warm-up before a batch of reads; invalidation after a mutation; resolving an ambiguity reported by gads_resolve_entity_ids. Scopes: account (MCC, requires customer_id=null) · campaign · ad_group · ad · label · shared_set · extension (SITELINK/CALLOUT/STRUCTURED_SNIPPET). customer_id: account ID; null = MCC level (account scope only). scopes: list of scopes; default: customer_id set → all per-account scopes (not account); customer_id null → account only. Returns: JSON {customer_id, scopes: {scope: {count, removed}, ...}}.",
        input_schema: || {
            json!({
                "type": "object",
                "properties": {
                    "customer_id": {
                        "type": ["string", "null"],
                        "description": "Account ID; null = MCC level (account scope only)"
                    },
                    "scopes": {
                        "type": ["array", "null"],
                        "items": { "type": "string" },
                        "description": "List of scopes; default: all per-account scopes if customer_id is set, otherwise account only"
                    }
                },
                "required": []
            })
        },
        handler: cache_refresh_handler,
        cap: None,
        row_sink: None,
    }]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::AdsTransport;
    use crate::Context;
    use activemind_utils::cache::MemoryEntityCache;
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    // ── Scaffolding: transport stub + in-memory cache ─────────────

    struct Stub {
        responses: Mutex<VecDeque<Result<Value, String>>>,
        calls: Mutex<Vec<(String, String)>>,
        mcc: &'static str,
    }

    impl Stub {
        fn new(responses: Vec<Result<Value, String>>) -> Self {
            Self {
                responses: Mutex::new(responses.into()),
                calls: Mutex::new(Vec::new()),
                mcc: "9990001111",
            }
        }

        fn rows(rows: Vec<Value>) -> Result<Value, String> {
            Ok(json!([{ "results": rows }]))
        }
    }

    impl AdsTransport for Stub {
        fn search_stream(&self, cid: &str, gaql: &str) -> Result<Value, Error> {
            self.calls
                .lock()
                .unwrap()
                .push((cid.to_string(), gaql.to_string()));
            self.responses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Err("stub exhausted".into()))
                .map_err(Into::into)
        }
        fn login_customer_id(&self) -> String {
            self.mcc.to_string()
        }
        fn post(&self, _p: &str, _b: &Value) -> Result<Value, Error> {
            unimplemented!()
        }
        fn get(&self, _p: &str) -> Result<Value, Error> {
            unimplemented!()
        }
    }

    fn entity(id: &str, name: &str, subtype: &str, status: &str) -> CacheRow {
        CacheRow {
            entity_id: id.to_string(),
            name: name.to_string(),
            parent_id: None,
            subtype: Some(subtype.to_string()),
            status: Some(status.to_string()),
        }
    }

    /// A cached campaign: SEARCH, ENABLED.
    fn campaign(id: &str, name: &str) -> CacheRow {
        entity(id, name, "SEARCH", "ENABLED")
    }

    /// Writes the rows in the cache as if they had been fetched at `updated_at`.
    fn seed(
        cache: &MemoryEntityCache,
        scope: &str,
        entity_type: &str,
        rows: &[CacheRow],
        updated_at: f64,
    ) {
        cache
            .upsert_batch(scope, entity_type, rows, updated_at)
            .unwrap();
    }

    /// A campaign row as the API returns it.
    fn campaign_row(id: &str, name: &str) -> Value {
        json!({ "campaign": {
            "id": id, "name": name,
            "advertisingChannelType": "SEARCH", "status": "ENABLED"
        }})
    }

    fn run(
        cache: &MemoryEntityCache,
        stub: Stub,
        args: Value,
    ) -> (Result<Value, Error>, Arc<Stub>) {
        let stub = Arc::new(stub);
        let ctx = Context::new(stub.clone());
        let out = resolve_impl(&ctx, &args, cache);
        (out, stub)
    }

    // ── Validation ────────────────────────────────────────────────

    #[test]
    fn invalid_entity_type_exact_message() {
        let cache = MemoryEntityCache::new();
        let (out, stub) = run(
            &cache,
            Stub::new(vec![]),
            json!({"entity_type": "budget", "name_or_id": "x"}),
        );
        assert_eq!(
            out.unwrap_err().message,
            "invalid entity_type: 'budget'. Allowed values: ['account', 'ad', 'ad_group', \
             'campaign', 'extension', 'label', 'shared_set']"
        );
        assert!(stub.calls.lock().unwrap().is_empty());
    }

    // ── Fresh cache: hit without refresh + shape and key order ────

    #[test]
    fn fresh_cache_exact_match_without_refresh_and_key_order() {
        let cache = MemoryEntityCache::new();
        seed(
            &cache,
            "1234567890",
            "campaign",
            &[campaign("11", "Brand")],
            epoch_now(),
        );
        let (out, stub) = run(
            &cache,
            Stub::new(vec![]),
            json!({
                "entity_type": "campaign",
                "name_or_id": "Brand",
                "customer_id": "123-456-7890"
            }),
        );
        // No API call: fresh cache, neither refresh nor verify.
        assert!(stub.calls.lock().unwrap().is_empty());
        // The whole output, keys in insertion order.
        assert_eq!(
            serde_json::to_string(&out.unwrap()).unwrap(),
            r#"{"customer_id":"1234567890","entity_type":"campaign","context":"read","refreshed":false,"resolved":[{"input":"Brand","entity_id":"11","name":"Brand","subtype":"SEARCH","status":"ENABLED","matched":"exact","ambiguous":false}],"not_found":[],"input_count":1,"single_input":true}"#
        );
    }

    // ── Stale / empty → refresh + upsert + pruning ────────────────

    #[test]
    fn stale_cache_refresh_upserts_and_prunes() {
        let cache = MemoryEntityCache::new();
        let stale = epoch_now() - 90000.0; // older than the 86400 default
        seed(
            &cache,
            "1",
            "campaign",
            &[campaign("11", "Old Name"), campaign("99", "Removed")],
            stale,
        );
        let (out, stub) = run(
            &cache,
            Stub::new(vec![Stub::rows(vec![campaign_row("11", "Brand")])]),
            json!({"entity_type": "campaign", "name_or_id": "Brand", "customer_id": "1"}),
        );
        let out = out.unwrap();
        assert_eq!(out["refreshed"], true);
        assert_eq!(out["resolved"][0]["entity_id"], "11");
        assert_eq!(out["resolved"][0]["name"], "Brand");
        // The refresh query, word for word.
        let calls = stub.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "1");
        assert_eq!(
            calls[0].1,
            "SELECT campaign.id, campaign.name, campaign.advertising_channel_type, \
             campaign.status FROM campaign WHERE campaign.status != 'REMOVED'"
        );
        // In the cache: row 11 updated, row 99 removed.
        assert_eq!(
            cache.get("1", "campaign", "11").unwrap().unwrap().name,
            "Brand"
        );
        assert!(cache.get("1", "campaign", "99").unwrap().is_none());
        let oldest = cache.oldest_update("1", "campaign").unwrap().unwrap();
        assert!(oldest > stale + 80000.0);
    }

    #[test]
    fn empty_cache_triggers_refresh() {
        let cache = MemoryEntityCache::new();
        let (out, stub) = run(
            &cache,
            Stub::new(vec![Stub::rows(vec![campaign_row("7", "Campaign A")])]),
            json!({"entity_type": "campaign", "name_or_id": "Campaign A", "customer_id": "1"}),
        );
        let out = out.unwrap();
        assert_eq!(out["refreshed"], true);
        assert_eq!(out["resolved"][0]["entity_id"], "7");
        assert_eq!(stub.calls.lock().unwrap().len(), 1);
    }

    #[test]
    fn failed_refresh_is_swallowed_and_stale_rows_still_resolve() {
        // An API error during the refresh is swallowed: the lookup runs on the
        // stale rows and refreshed stays true.
        let cache = MemoryEntityCache::new();
        seed(
            &cache,
            "1",
            "campaign",
            &[campaign("11", "Brand")],
            epoch_now() - 90000.0,
        );
        let (out, _) = run(
            &cache,
            Stub::new(vec![Err("API down".into())]),
            json!({"entity_type": "campaign", "name_or_id": "Brand", "customer_id": "1"}),
        );
        let out = out.unwrap();
        assert_eq!(out["refreshed"], true);
        assert_eq!(out["resolved"][0]["entity_id"], "11");
    }

    #[test]
    fn missing_customer_id_reports_refreshed_without_any_query() {
        // Non-account scope without customer_id: the refresh is a no-op but
        // refreshed is true; customer_id in the output is "".
        let cache = MemoryEntityCache::new();
        let (out, stub) = run(
            &cache,
            Stub::new(vec![]),
            json!({"entity_type": "campaign", "name_or_id": "Brand"}),
        );
        let out = out.unwrap();
        assert!(stub.calls.lock().unwrap().is_empty());
        assert_eq!(out["refreshed"], true);
        assert_eq!(out["customer_id"], "");
        assert_eq!(out["not_found"], json!(["Brand"]));
    }

    // ── Fuzzy on/off ──────────────────────────────────────────────

    #[test]
    fn fuzzy_off_substring_does_not_match() {
        let cache = MemoryEntityCache::new();
        seed(
            &cache,
            "1",
            "campaign",
            &[campaign("11", "Search Brand One")],
            epoch_now(),
        );
        let (out, _) = run(
            &cache,
            Stub::new(vec![]),
            json!({"entity_type": "campaign", "name_or_id": "brand", "customer_id": "1"}),
        );
        let out = out.unwrap();
        assert_eq!(out["resolved"], json!([]));
        assert_eq!(out["not_found"], json!(["brand"]));
    }

    #[test]
    fn fuzzy_on_substring_is_case_insensitive() {
        let cache = MemoryEntityCache::new();
        seed(
            &cache,
            "1",
            "campaign",
            &[campaign("11", "Search Brand One")],
            epoch_now(),
        );
        let (out, _) = run(
            &cache,
            Stub::new(vec![]),
            json!({
                "entity_type": "campaign", "name_or_id": "brand",
                "customer_id": "1", "fuzzy": true
            }),
        );
        let r = &out.unwrap()["resolved"][0];
        assert_eq!(r["entity_id"], "11");
        assert_eq!(r["matched"], "fuzzy");
        assert_eq!(r["ambiguous"], false);
    }

    #[test]
    fn exact_match_is_case_insensitive() {
        let cache = MemoryEntityCache::new();
        seed(
            &cache,
            "1",
            "campaign",
            &[campaign("11", "Search Brand One")],
            epoch_now(),
        );
        let (out, _) = run(
            &cache,
            Stub::new(vec![]),
            json!({
                "entity_type": "campaign", "name_or_id": "search brand one",
                "customer_id": "1"
            }),
        );
        let r = &out.unwrap()["resolved"][0];
        assert_eq!(r["entity_id"], "11");
        assert_eq!(r["matched"], "exact");
    }

    #[test]
    fn duplicate_names_are_all_ambiguous() {
        let cache = MemoryEntityCache::new();
        seed(
            &cache,
            "1",
            "campaign",
            &[
                campaign("11", "Brand"),
                entity("12", "Brand", "PERFORMANCE_MAX", "PAUSED"),
            ],
            epoch_now(),
        );
        let (out, _) = run(
            &cache,
            Stub::new(vec![]),
            json!({"entity_type": "campaign", "name_or_id": "Brand", "customer_id": "1"}),
        );
        let out = out.unwrap();
        let resolved = out["resolved"].as_array().unwrap();
        assert_eq!(resolved.len(), 2);
        assert!(resolved.iter().all(|r| r["ambiguous"] == true));
        assert_eq!(out["input_count"], 1);
    }

    // ── ID pass-through ───────────────────────────────────────────

    #[test]
    fn cached_id_in_read_context_has_no_verify_and_no_ambiguous_key() {
        let cache = MemoryEntityCache::new();
        seed(
            &cache,
            "1",
            "campaign",
            &[campaign("11", "Brand")],
            epoch_now(),
        );
        let (out, stub) = run(
            &cache,
            Stub::new(vec![]),
            json!({"entity_type": "campaign", "name_or_id": "11", "customer_id": "1"}),
        );
        assert!(stub.calls.lock().unwrap().is_empty());
        // Keys of the ID path: no ambiguous, no verified in the read context.
        assert_eq!(
            serde_json::to_string(&out.unwrap()["resolved"][0]).unwrap(),
            r#"{"input":"11","entity_id":"11","name":"Brand","subtype":"SEARCH","status":"ENABLED","matched":"id"}"#
        );
    }

    #[test]
    fn uncached_id_is_verified_even_in_read_context() {
        let cache = MemoryEntityCache::new();
        seed(
            &cache,
            "1",
            "campaign",
            &[campaign("11", "Brand")],
            epoch_now(),
        );
        let (out, stub) = run(
            &cache,
            Stub::new(vec![Stub::rows(vec![campaign_row("99", "Other")])]),
            json!({"entity_type": "campaign", "name_or_id": "99", "customer_id": "1"}),
        );
        // The verify query, word for word.
        let calls = stub.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(
            calls[0].1,
            "SELECT campaign.id, campaign.name, campaign.status \
             FROM campaign WHERE campaign.id = 99"
        );
        assert_eq!(
            serde_json::to_string(&out.unwrap()["resolved"][0]).unwrap(),
            r#"{"input":"99","entity_id":"99","name":null,"subtype":null,"status":null,"matched":"id","verified":true}"#
        );
    }

    #[test]
    fn uncached_id_with_failed_verify_is_not_found() {
        let cache = MemoryEntityCache::new();
        seed(
            &cache,
            "1",
            "campaign",
            &[campaign("11", "Brand")],
            epoch_now(),
        );
        let (out, _) = run(
            &cache,
            Stub::new(vec![Err("lookup failed".into())]),
            json!({"entity_type": "campaign", "name_or_id": "99", "customer_id": "1"}),
        );
        assert_eq!(out.unwrap()["not_found"], json!(["99"]));
    }

    // ── context=write ─────────────────────────────────────────────

    #[test]
    fn write_context_adds_verified_after_name_match() {
        let cache = MemoryEntityCache::new();
        seed(
            &cache,
            "1",
            "campaign",
            &[campaign("11", "Brand")],
            epoch_now(),
        );
        let (out, stub) = run(
            &cache,
            Stub::new(vec![Stub::rows(vec![campaign_row("11", "Brand")])]),
            json!({
                "entity_type": "campaign", "name_or_id": "Brand",
                "customer_id": "1", "context": "write"
            }),
        );
        let out = out.unwrap();
        assert_eq!(out["context"], "write");
        let r = &out["resolved"][0];
        assert_eq!(r["verified"], true);
        // verified comes AFTER ambiguous (insertion order).
        let keys: Vec<&String> = r.as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            [
                "input",
                "entity_id",
                "name",
                "subtype",
                "status",
                "matched",
                "ambiguous",
                "verified"
            ]
        );
        assert!(stub.calls.lock().unwrap()[0].1.contains("campaign.id = 11"));
    }

    #[test]
    fn write_context_failed_verify_is_false() {
        let cache = MemoryEntityCache::new();
        seed(
            &cache,
            "1",
            "campaign",
            &[campaign("11", "Brand")],
            epoch_now(),
        );
        let (out, _) = run(
            &cache,
            Stub::new(vec![Err("down".into())]),
            json!({
                "entity_type": "campaign", "name_or_id": "Brand",
                "customer_id": "1", "context": "write"
            }),
        );
        assert_eq!(out.unwrap()["resolved"][0]["verified"], false);
    }

    // ── account (manager account + sentinel scope) ────────────────

    #[test]
    fn account_refresh_runs_on_manager_and_customer_id_is_null() {
        let cache = MemoryEntityCache::new();
        let (out, stub) = run(
            &cache,
            Stub::new(vec![Stub::rows(vec![json!({ "customerClient": {
                "id": "111", "descriptiveName": "Account A",
                "currencyCode": "EUR", "manager": false, "status": "ENABLED"
            }})])]),
            json!({"entity_type": "account", "name_or_id": "Account A"}),
        );
        let out = out.unwrap();
        assert_eq!(out["customer_id"], Value::Null);
        assert_eq!(out["refreshed"], true);
        let r = &out["resolved"][0];
        assert_eq!(r["entity_id"], "111");
        assert_eq!(r["subtype"], "CLIENT");
        // The query runs on the login customer id; its text, word for word.
        let calls = stub.calls.lock().unwrap();
        assert_eq!(calls[0].0, "9990001111");
        assert_eq!(
            calls[0].1,
            "SELECT customer_client.id, customer_client.descriptive_name, \
             customer_client.currency_code, customer_client.manager, \
             customer_client.status FROM customer_client \
             WHERE customer_client.status = 'ENABLED'"
        );
        // The row is stored under the sentinel scope.
        assert!(cache.get(MCC_SENTINEL, "account", "111").unwrap().is_some());
    }

    #[test]
    fn uncached_account_id_without_customer_id_is_not_found() {
        let cache = MemoryEntityCache::new();
        seed(
            &cache,
            MCC_SENTINEL,
            "account",
            &[entity("111", "Account A", "CLIENT", "ENABLED")],
            epoch_now(),
        );
        let (out, stub) = run(
            &cache,
            Stub::new(vec![]),
            json!({"entity_type": "account", "name_or_id": "222"}),
        );
        // No customer_id → no verify: not_found straight away.
        assert!(stub.calls.lock().unwrap().is_empty());
        assert_eq!(out.unwrap()["not_found"], json!(["222"]));
    }

    // ── Input list, blank items, mixed not_found ──────────────────

    #[test]
    fn input_list_with_not_found_and_blank_items() {
        let cache = MemoryEntityCache::new();
        seed(
            &cache,
            "1",
            "campaign",
            &[campaign("11", "Brand")],
            epoch_now(),
        );
        let (out, _) = run(
            &cache,
            Stub::new(vec![]),
            json!({
                "entity_type": "campaign",
                "name_or_id": ["Brand", "Missing", "  "],
                "customer_id": "1"
            }),
        );
        let out = out.unwrap();
        assert_eq!(out["single_input"], false);
        assert_eq!(out["input_count"], 3);
        assert_eq!(out["resolved"].as_array().unwrap().len(), 1);
        assert_eq!(out["not_found"], json!(["Missing", "  "]));
    }

    // ── Refresh of the ad scope: derived display name ─────────────

    #[test]
    fn ad_refresh_derives_display_names() {
        let cache = MemoryEntityCache::new();
        let ad_rows = vec![
            json!({ "adGroupAd": {
                "ad": { "id": "1", "name": "Real Name", "type": "RESPONSIVE_SEARCH_AD" },
                "adGroup": "customers/1/adGroups/500", "status": "ENABLED"
            }}),
            json!({ "adGroupAd": {
                "ad": { "id": "2", "type": "RESPONSIVE_SEARCH_AD",
                        "responsiveSearchAd": { "headlines": [{ "text": "First Headline" }] } },
                "adGroup": "customers/1/adGroups/500", "status": "ENABLED"
            }}),
            json!({ "adGroupAd": {
                "ad": { "id": "77", "type": "VIDEO_RESPONSIVE_AD" },
                "adGroup": "customers/1/adGroups/501", "status": "ENABLED"
            }}),
        ];
        let (out, _) = run(
            &cache,
            Stub::new(vec![Stub::rows(ad_rows)]),
            json!({
                "entity_type": "ad",
                "name_or_id": ["Real Name", "First Headline", "VIDEO_RESPONSIVE_AD_77"],
                "customer_id": "1"
            }),
        );
        let out = out.unwrap();
        assert_eq!(out["not_found"], json!([]));
        let ids: Vec<&str> = out["resolved"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["entity_id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["1", "2", "77"]);
        // parent_id comes from the ad group resource name.
        let stored = cache.get("1", "ad", "77").unwrap().unwrap();
        assert_eq!(stored.parent_id.as_deref(), Some("501"));
    }

    // ── The cache of the context ──────────────────────────────────

    #[test]
    fn default_context_cache_resolves_through_a_refresh() {
        // The default context hands out an empty in-memory cache: the tool
        // refreshes it and resolves from what it fetched.
        let stub = Arc::new(Stub::new(vec![Stub::rows(vec![campaign_row(
            "11", "Brand",
        )])]));
        let ctx = Context::new(stub.clone());
        let out = handler(
            &ctx,
            &json!({"entity_type": "campaign", "name_or_id": "Brand", "customer_id": "1"}),
        )
        .unwrap();
        assert_eq!(out["refreshed"], true);
        assert_eq!(out["resolved"][0]["entity_id"], "11");
        assert_eq!(stub.calls.lock().unwrap().len(), 1);
    }

    // ── gads_cache_refresh ────────────────────────────────────────

    fn run_cache_refresh(
        cache: &MemoryEntityCache,
        stub: Stub,
        args: Value,
    ) -> (Result<Value, Error>, Arc<Stub>) {
        let stub = Arc::new(stub);
        let ctx = Context::new(stub.clone());
        let out = cache_refresh_impl(&ctx, &args, cache);
        (out, stub)
    }

    #[test]
    fn cache_refresh_default_scopes_order_and_counts() {
        let cache = MemoryEntityCache::new();
        // A cached campaign the fetch no longer returns → removed=1.
        seed(
            &cache,
            "1112223334",
            "campaign",
            &[entity("999", "Old", "SEARCH", "PAUSED")],
            epoch_now() - 100.0,
        );
        // In sequence: campaign, ad_group, ad, label, shared_set, extension
        // (3 queries: SITELINK, CALLOUT, STRUCTURED_SNIPPET).
        let stub = Stub::new(vec![
            Stub::rows(vec![campaign_row("10", "Brand")]),
            Stub::rows(vec![]),
            Stub::rows(vec![]),
            Stub::rows(vec![]),
            Stub::rows(vec![]),
            Stub::rows(vec![]),
            Stub::rows(vec![]),
            Stub::rows(vec![]),
        ]);
        let (out, stub) = run_cache_refresh(&cache, stub, json!({"customer_id": "111-222-3334"}));
        let out = out.unwrap();
        assert_eq!(out["customer_id"], "1112223334");
        let scopes = out["scopes"].as_object().unwrap();
        let keys: Vec<&String> = scopes.keys().collect();
        assert_eq!(
            keys,
            [
                "campaign",
                "ad_group",
                "ad",
                "label",
                "shared_set",
                "extension"
            ]
        );
        assert_eq!(out["scopes"]["campaign"], json!({"count": 1, "removed": 1}));
        assert_eq!(
            out["scopes"]["extension"],
            json!({"count": 0, "removed": 0})
        );
        // 5 single-query scopes + 3 extension queries = 8 calls, all on the
        // cleaned customer id.
        let calls = stub.calls.lock().unwrap();
        assert_eq!(calls.len(), 8);
        assert!(calls.iter().all(|(cid, _)| cid == "1112223334"));
        // The new campaign is cached, the old one has been pruned.
        assert!(cache.get("1112223334", "campaign", "10").unwrap().is_some());
        assert!(cache
            .get("1112223334", "campaign", "999")
            .unwrap()
            .is_none());
    }

    #[test]
    fn cache_refresh_without_customer_id_only_account_on_manager() {
        let cache = MemoryEntityCache::new();
        let stub = Stub::new(vec![Stub::rows(vec![json!({ "customerClient": {
            "id": "555", "descriptiveName": "Account B",
            "manager": false, "status": "ENABLED"
        }})])]);
        let (out, stub) = run_cache_refresh(&cache, stub, json!({}));
        let out = out.unwrap();
        assert_eq!(out["customer_id"], Value::Null);
        assert_eq!(
            out["scopes"],
            json!({"account": {"count": 1, "removed": 0}})
        );
        // The account query runs on the login customer id and the rows are
        // stored under the sentinel scope.
        let calls = stub.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "9990001111");
        assert!(cache.get(MCC_SENTINEL, "account", "555").unwrap().is_some());
    }

    #[test]
    fn cache_refresh_invalid_scope_exact_message() {
        let cache = MemoryEntityCache::new();
        let (out, stub) = run_cache_refresh(
            &cache,
            Stub::new(vec![]),
            json!({"customer_id": "1", "scopes": ["budget", "campaign"]}),
        );
        assert!(stub.calls.lock().unwrap().is_empty());
        assert_eq!(
            out.unwrap_err().message,
            "Invalid scopes: ['budget']. Allowed values: ['account', 'ad', 'ad_group', \
             'campaign', 'extension', 'label', 'shared_set']"
        );
    }

    #[test]
    fn cache_refresh_per_scope_errors_api_and_generic() {
        let cache = MemoryEntityCache::new();
        let api_err = r#"[{"error": {"details": [{"@type": "type.googleapis.com/google.ads.googleads.v24.errors.GoogleAdsFailure", "requestId": "req-1", "errors": [{"message": "denied", "errorCode": {"authorizationError": "USER_PERMISSION_DENIED"}}]}]}}]"#;
        let stub = Stub::new(vec![
            Err(api_err.to_string()),
            Err("connection refused".to_string()),
        ]);
        let (out, _) = run_cache_refresh(
            &cache,
            stub,
            json!({"customer_id": "1", "scopes": ["campaign", "ad_group"]}),
        );
        let out = out.unwrap();
        // API error → the formatted error nested under "error".
        let camp = &out["scopes"]["campaign"]["error"];
        assert_eq!(camp["source"], "google_ads_api");
        assert_eq!(camp["request_id"], "req-1");
        assert_eq!(camp["error_code"], "unclassified");
        // Any other error → {"message", "error_code"}; the stub fails with a
        // bare text, so the code is "unclassified".
        assert_eq!(
            out["scopes"]["ad_group"],
            json!({"error": {"message": "connection refused", "error_code": "unclassified"}})
        );
    }

    #[test]
    fn cache_refresh_without_customer_id_non_account_scopes_is_a_noop() {
        // Early return before the loop: empty scopes, no query.
        let cache = MemoryEntityCache::new();
        let (out, stub) =
            run_cache_refresh(&cache, Stub::new(vec![]), json!({"scopes": ["campaign"]}));
        assert!(stub.calls.lock().unwrap().is_empty());
        assert_eq!(out.unwrap(), json!({"customer_id": null, "scopes": {}}));
    }

    #[test]
    fn cache_refresh_account_first_then_the_given_order() {
        let cache = MemoryEntityCache::new();
        let stub = Stub::new(vec![
            Stub::rows(vec![]), // account (manager) — processed first
            Stub::rows(vec![]), // label
            Stub::rows(vec![]), // campaign
        ]);
        let (out, stub) = run_cache_refresh(
            &cache,
            stub,
            json!({"customer_id": "1", "scopes": ["label", "account", "campaign"]}),
        );
        let out = out.unwrap();
        let keys: Vec<&String> = out["scopes"].as_object().unwrap().keys().collect();
        assert_eq!(keys, ["account", "label", "campaign"]);
        let calls = stub.calls.lock().unwrap();
        assert_eq!(calls[0].0, "9990001111"); // the manager account before anything else
    }
}
