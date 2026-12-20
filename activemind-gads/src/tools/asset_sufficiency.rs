//! `gads_analyze_asset_sufficiency` — asset coverage audit for Search and PMax campaigns
//! (`compact` defaults to true, no cap/row-sink).
//!
//! Output contract:
//! - 10 fault-tolerant GAQL queries in a fixed order: an error on one query does not abort the
//!   others (partial coverage + `query_errors` with `gaql_snippet` = the trimmed query cut to
//!   200 characters); the GAQL texts are kept VERBATIM (indentation included) because the
//!   snippet is visible in the output;
//! - requirement tables: min 2 ads per ad group, sitelinks 4/6, PMAX image formats
//!   (MARKETING_IMAGE, SQUARE_MARKETING_IMAGE, PORTRAIT_MARKETING_IMAGE), core brand
//!   LOGO+BUSINESS_NAME (+LANDSCAPE_LOGO only with brand guidelines off), Ad Strength
//!   POOR→CAUTION / AVERAGE→INFO;
//! - retail PMAX (shopping_setting.merchant_id ≠ 0): PMAX_IMAGE/PMAX_VIDEO downgraded to INFO
//!   with a retail note in the message;
//! - insertion order is preserved everywhere (serde_json preserve_order): campaigns in row
//!   order, alerts in emission order, `caution_by_type`/`info_by_type` by first occurrence;
//!   stable sort CAUTION→INFO→OK on the search audit and on the PMAX asset groups;
//! - missing REST enums → "UNSPECIFIED" (the name of the zero value), in particular
//!   `asset_group.ad_strength`, which is visible in the output.
//!
//! Error path: a failed query is reported with the formatted Google Ads error (source
//! "google_ads_api", request_id, typed errors) when the transport error carries one, otherwise
//! with the generic shape (source "internal").

use activemind_utils::Error;
use std::collections::{BTreeSet, HashMap, HashSet};

use crate::gaql;
use crate::metrics::i64_of;
use crate::transport::results_from_chunks;
use serde_json::{json, Map, Value};

use activemind_utils::tool::Tool;

use crate::AdsContext;

// ── Thresholds ─────────────────────────────────────────────────────

const MIN_ADS_PER_ADGROUP: i64 = 2; // Search: < 2 ENABLED ads → CAUTION
const SITELINK_OK: i64 = 6; // >= 6 campaign sitelinks → OK
const SITELINK_WARN: i64 = 4; // 4-5 → INFO; < 4 → CAUTION

const PMAX_IMAGE_FIELD_TYPES: [&str; 3] = [
    "MARKETING_IMAGE",          // landscape 1.91:1 — required
    "SQUARE_MARKETING_IMAGE",   // 1:1 — required
    "PORTRAIT_MARKETING_IMAGE", // 4:5 — optional/recommended
];

const PMAX_BRAND_CORE_FIELD_TYPES: [&str; 2] = ["LOGO", "BUSINESS_NAME"];
const PMAX_BRAND_OPTIONAL_FIELD_TYPES: [&str; 1] = ["LANDSCAPE_LOGO"]; // 4:1

// Ad Strength: POOR → CAUTION, AVERAGE → INFO — inlined in the match.

// ── GAQL (text kept VERBATIM: the error snippet is visible in the output) ──

const GAQL_CAMPAIGNS: &str = "
    SELECT
        campaign.id,
        campaign.name,
        campaign.status,
        campaign.advertising_channel_type,
        campaign.brand_guidelines_enabled,
        campaign.shopping_setting.merchant_id
    FROM campaign
    WHERE {campaign_status_filter}
      AND campaign.advertising_channel_type IN ('SEARCH', 'PERFORMANCE_MAX')
";

// On campaign_asset the campaign fields filtered in the WHERE must also appear
// in the SELECT: the host status clause may reference both.
const GAQL_PMAX_CAMPAIGN_BRAND: &str = "
    SELECT
        campaign.id,
        campaign.status,
        campaign.serving_status,
        campaign.advertising_channel_type,
        campaign_asset.field_type,
        campaign_asset.status
    FROM campaign_asset
    WHERE campaign_asset.status != 'REMOVED'
      AND {campaign_status_filter}
      AND campaign.advertising_channel_type = 'PERFORMANCE_MAX'
      AND campaign_asset.field_type IN ('LOGO', 'BUSINESS_NAME', 'LANDSCAPE_LOGO')
";

const GAQL_SEARCH_ADS: &str = "
    SELECT
        campaign.id,
        campaign.status,
        campaign.advertising_channel_type,
        ad_group.id,
        ad_group.status,
        ad_group_ad.status,
        ad_group_ad.ad.id
    FROM ad_group_ad
    WHERE {campaign_status_filter}
      AND campaign.advertising_channel_type = 'SEARCH'
      AND ad_group.status = 'ENABLED'
      AND ad_group_ad.status = 'ENABLED'
";

const GAQL_SEARCH_ADGROUPS: &str = "
    SELECT
        campaign.id,
        campaign.name,
        campaign.status,
        campaign.advertising_channel_type,
        ad_group.id,
        ad_group.name,
        ad_group.status
    FROM ad_group
    WHERE {campaign_status_filter}
      AND campaign.advertising_channel_type = 'SEARCH'
      AND ad_group.status = 'ENABLED'
";

const GAQL_SEARCH_CAMPAIGN_ASSETS: &str = "
    SELECT
        campaign.id,
        campaign.status,
        campaign.serving_status,
        campaign.advertising_channel_type,
        campaign_asset.field_type,
        campaign_asset.status
    FROM campaign_asset
    WHERE campaign_asset.status != 'REMOVED'
      AND {campaign_status_filter}
      AND campaign.advertising_channel_type = 'SEARCH'
      AND campaign_asset.field_type IN (
          'SITELINK', 'CALLOUT', 'STRUCTURED_SNIPPET', 'BUSINESS_LOGO', 'BUSINESS_NAME'
      )
";

const GAQL_SEARCH_ADGROUP_ASSETS: &str = "
    SELECT
        campaign.id,
        campaign.status,
        campaign.advertising_channel_type,
        ad_group.id,
        ad_group.status,
        ad_group_asset.field_type,
        ad_group_asset.status
    FROM ad_group_asset
    WHERE ad_group_asset.status != 'REMOVED'
      AND {campaign_status_filter}
      AND campaign.advertising_channel_type = 'SEARCH'
      AND ad_group.status = 'ENABLED'
";

const GAQL_ACCOUNT_BRAND: &str = "
    SELECT
        customer_asset.field_type,
        customer_asset.status
    FROM customer_asset
    WHERE customer_asset.status != 'REMOVED'
      AND customer_asset.field_type IN ('BUSINESS_LOGO', 'BUSINESS_NAME')
";

const GAQL_PMAX_ASSET_GROUPS: &str = "
    SELECT
        campaign.id,
        campaign.name,
        campaign.status,
        campaign.advertising_channel_type,
        asset_group.id,
        asset_group.name,
        asset_group.status,
        asset_group.ad_strength
    FROM asset_group
    WHERE {campaign_status_filter}
      AND campaign.advertising_channel_type = 'PERFORMANCE_MAX'
      AND asset_group.status != 'REMOVED'
";

const GAQL_PMAX_ASSETS: &str = "
    SELECT
        campaign.id,
        campaign.status,
        campaign.advertising_channel_type,
        asset_group.id,
        asset_group_asset.field_type,
        asset_group_asset.status
    FROM asset_group_asset
    WHERE asset_group_asset.status != 'REMOVED'
      AND {campaign_status_filter}
      AND campaign.advertising_channel_type = 'PERFORMANCE_MAX'
";

const GAQL_PMAX_SIGNALS: &str = "
    SELECT
        campaign.status,
        campaign.advertising_channel_type,
        asset_group.id,
        asset_group_signal.search_theme.text
    FROM asset_group_signal
    WHERE {campaign_status_filter}
      AND campaign.advertising_channel_type = 'PERFORMANCE_MAX'
";

// ── Private helpers ────────────────────────────────────────────────

/// A REST id (int64-as-string or number) as a decimal string.
fn id_str(v: &Value) -> String {
    i64_of(v).to_string()
}

use activemind_utils::pyish::enum_name;

/// The trimmed query cut to its first 200 characters (not bytes).
fn gaql_snippet(gaql: &str) -> String {
    gaql.trim().chars().take(200).collect()
}

/// CAUTION when below the minimum number of ads, otherwise OK.
const fn adgroup_ad_status(n_ads: i64) -> &'static str {
    if n_ads < MIN_ADS_PER_ADGROUP {
        "CAUTION"
    } else {
        "OK"
    }
}

/// < 4 CAUTION · 4-5 INFO · >= 6 OK.
const fn sitelink_status(n: i64) -> &'static str {
    if n >= SITELINK_OK {
        "OK"
    } else if n >= SITELINK_WARN {
        "INFO"
    } else {
        "CAUTION"
    }
}

const fn campaign_status_from_alerts(has_caution: bool, has_info: bool) -> &'static str {
    if has_caution {
        "CAUTION"
    } else if has_info {
        "INFO"
    } else {
        "OK"
    }
}

/// Sort rank of a status: CAUTION 0 · INFO 1 · OK 2 · default 9 (stable sort).
fn status_rank(status: &str) -> u8 {
    match status {
        "CAUTION" => 0,
        "INFO" => 1,
        "OK" => 2,
        _ => 9,
    }
}

/// Count by alert type, keys in order of first occurrence (Map preserve_order).
fn count_by_type(items: &[Value]) -> Value {
    let mut counts = Map::new();
    for a in items {
        let t = a["type"].as_str().unwrap_or("").to_string();
        let c = counts.get(&t).and_then(Value::as_i64).unwrap_or(0);
        counts.insert(t, json!(c + 1));
    }
    Value::Object(counts)
}

// ── Audit builder (Search) ─────────────────────────────────────────

#[allow(clippy::too_many_arguments)] // eight inputs, kept as one flat signature
fn build_search_audit(
    search_campaigns: &Map<String, Value>,
    adgroups_by_campaign: &Map<String, Value>,
    ads_per_adgroup: &HashMap<String, i64>,
    adgroup_asset_types: &HashMap<String, BTreeSet<String>>,
    campaign_asset_counts: &HashMap<String, HashMap<String, i64>>,
    account_has_logo: bool,
    account_has_name: bool,
    alerts: &mut Vec<Value>,
) -> Vec<Value> {
    let empty_counts: HashMap<String, i64> = HashMap::new();
    let empty_ags: Vec<Value> = Vec::new();
    let mut audit: Vec<Value> = Vec::new();
    for (cid, cname_v) in search_campaigns {
        let cname = cname_v.as_str().unwrap_or("");
        let counts = campaign_asset_counts.get(cid).unwrap_or(&empty_counts);
        let n_sitelink = counts.get("SITELINK").copied().unwrap_or(0);
        let n_callout = counts.get("CALLOUT").copied().unwrap_or(0);
        let n_snippet = counts.get("STRUCTURED_SNIPPET").copied().unwrap_or(0);
        let brand_logo = counts.get("BUSINESS_LOGO").copied().unwrap_or(0) > 0 || account_has_logo;
        let brand_name = counts.get("BUSINESS_NAME").copied().unwrap_or(0) > 0 || account_has_name;

        let mut has_caution = false;
        let mut has_info = false;

        // Ads per ad group
        let mut ag_entries: Vec<Value> = Vec::new();
        let ags = adgroups_by_campaign
            .get(cid)
            .and_then(Value::as_array)
            .unwrap_or(&empty_ags);
        for ag in ags {
            let agid = ag["adgroup_id"].as_str().unwrap_or("");
            let ag_name = ag["adgroup_name"].as_str().unwrap_or("");
            let n_ads = ads_per_adgroup.get(agid).copied().unwrap_or(0);
            let ag_status = adgroup_ad_status(n_ads);
            let ag_types: Vec<&String> = adgroup_asset_types
                .get(agid)
                .map(|s| s.iter().collect())
                .unwrap_or_default();
            ag_entries.push(json!({
                "adgroup_id": agid,
                "adgroup_name": ag_name,
                "ad_count": n_ads,
                "status": ag_status,
                "has_adgroup_assets": !ag_types.is_empty(),
                "adgroup_asset_field_types": ag_types,
            }));
            if ag_status == "CAUTION" {
                has_caution = true;
                alerts.push(json!({
                    "level": "CAUTION",
                    "type": "SEARCH_ADS",
                    "campaign_id": cid,
                    "campaign_name": cname,
                    "adgroup_id": agid,
                    "message": format!(
                        "Ad group '{ag_name}': {n_ads} ENABLED ads (minimum {MIN_ADS_PER_ADGROUP})."
                    ),
                }));
            }
        }

        // Campaign sitelinks
        let sl_status = sitelink_status(n_sitelink);
        if sl_status == "CAUTION" {
            has_caution = true;
            alerts.push(json!({
                "level": "CAUTION",
                "type": "SEARCH_SITELINK",
                "campaign_id": cid,
                "campaign_name": cname,
                "message": format!(
                    "{n_sitelink} campaign-level sitelinks (minimum {SITELINK_WARN}, ideal {SITELINK_OK})."
                ),
            }));
        } else if sl_status == "INFO" {
            has_info = true;
            alerts.push(json!({
                "level": "INFO",
                "type": "SEARCH_SITELINK",
                "campaign_id": cid,
                "campaign_name": cname,
                "message": format!(
                    "{n_sitelink} sitelinks: sufficient, but raise to {SITELINK_OK} for full coverage."
                ),
            }));
        }

        // Callouts / snippets
        if n_callout == 0 {
            has_caution = true;
            alerts.push(json!({
                "level": "CAUTION",
                "type": "SEARCH_CALLOUT",
                "campaign_id": cid,
                "campaign_name": cname,
                "message": "No campaign-level callouts.",
            }));
        }
        if n_snippet == 0 {
            has_caution = true;
            alerts.push(json!({
                "level": "CAUTION",
                "type": "SEARCH_SNIPPET",
                "campaign_id": cid,
                "campaign_name": cname,
                "message": "No campaign-level structured snippets.",
            }));
        }

        // Brand identity (campaign or account)
        let brand_missing: Vec<&str> =
            [(brand_logo, "business logo"), (brand_name, "business name")]
                .iter()
                .filter(|(present, _)| !present)
                .map(|(_, label)| *label)
                .collect();
        if !brand_missing.is_empty() {
            has_caution = true;
            alerts.push(json!({
                "level": "CAUTION",
                "type": "SEARCH_BRAND",
                "campaign_id": cid,
                "campaign_name": cname,
                "message": format!(
                    "Missing brand identity (campaign+account): {}.",
                    brand_missing.join(", ")
                ),
            }));
        }

        audit.push(json!({
            "campaign_id": cid,
            "campaign_name": cname,
            "status": campaign_status_from_alerts(has_caution, has_info),
            "campaign_sitelinks": n_sitelink,
            "sitelink_status": sl_status,
            "callouts": n_callout,
            "snippets": n_snippet,
            "brand_logo": brand_logo,
            "brand_name": brand_name,
            "adgroups": ag_entries,
        }));
    }

    audit.sort_by_key(|x| status_rank(x["status"].as_str().unwrap_or("")));
    audit
}

// ── Audit builder (PMax) ───────────────────────────────────────────

#[allow(clippy::too_many_arguments)] // eight inputs, kept as one flat signature
fn build_pmax_audit(
    pmax_campaigns: &Map<String, Value>,
    brand_guidelines: &HashMap<String, bool>,
    retail_pmax: &HashMap<String, bool>,
    pmax_campaign_brand: &HashMap<String, HashSet<String>>,
    ag_meta: &Map<String, Value>,
    ag_field_types: &HashMap<String, HashSet<String>>,
    ag_search_themes: &HashMap<String, i64>,
    alerts: &mut Vec<Value>,
) -> Vec<Value> {
    let mut groups_by_campaign: HashMap<String, Vec<&String>> = HashMap::new();
    for (agid, meta) in ag_meta {
        groups_by_campaign
            .entry(meta["campaign_id"].as_str().unwrap_or("").to_string())
            .or_default()
            .push(agid);
    }

    let empty_present: HashSet<String> = HashSet::new();
    let no_groups: Vec<&String> = Vec::new();
    let mut audit: Vec<Value> = Vec::new();
    for (cid, cname_v) in pmax_campaigns {
        let cname = cname_v.as_str().unwrap_or("");
        let bg_enabled = brand_guidelines.get(cid).copied().unwrap_or(false);

        // Campaign-level brand (only when brand guidelines are on).
        let mut campaign_brand_missing: Vec<&str> = Vec::new();
        if bg_enabled {
            let present_cl = pmax_campaign_brand.get(cid).unwrap_or(&empty_present);
            campaign_brand_missing = PMAX_BRAND_CORE_FIELD_TYPES
                .iter()
                .filter(|ft| !present_cl.contains(**ft))
                .copied()
                .collect();
            if !campaign_brand_missing.is_empty() {
                alerts.push(json!({
                    "level": "CAUTION",
                    "type": "PMAX_BRAND",
                    "campaign_id": cid,
                    "campaign_name": cname,
                    "message": format!(
                        "Missing campaign-level brand identity (brand guidelines enabled): {}.",
                        campaign_brand_missing.join(", ")
                    ),
                }));
            }
        }

        let mut asset_groups: Vec<Value> = Vec::new();
        for agid in groups_by_campaign.get(cid).unwrap_or(&no_groups) {
            let meta = &ag_meta[agid.as_str()];
            let ag_name = meta["name"].as_str().unwrap_or("");
            let present = ag_field_types.get(*agid).unwrap_or(&empty_present);
            let n_themes = ag_search_themes.get(*agid).copied().unwrap_or(0);

            let images_missing: Vec<&str> = PMAX_IMAGE_FIELD_TYPES
                .iter()
                .filter(|ft| !present.contains(**ft))
                .copied()
                .collect();
            let images_present: Vec<&str> = PMAX_IMAGE_FIELD_TYPES
                .iter()
                .filter(|ft| present.contains(**ft))
                .copied()
                .collect();
            let n_videos: i64 = i64::from(present.contains("YOUTUBE_VIDEO"));

            // Asset-group-level brand ONLY when brand guidelines are OFF.
            let ag_brand_expected: Vec<&str> = if bg_enabled {
                Vec::new()
            } else {
                PMAX_BRAND_CORE_FIELD_TYPES
                    .iter()
                    .chain(PMAX_BRAND_OPTIONAL_FIELD_TYPES.iter())
                    .copied()
                    .collect()
            };
            let brand_missing: Vec<&str> = ag_brand_expected
                .iter()
                .filter(|ft| !present.contains(**ft))
                .copied()
                .collect();
            let brand_present: Vec<&str> = ag_brand_expected
                .iter()
                .filter(|ft| present.contains(**ft))
                .copied()
                .collect();

            let ad_strength = meta["ad_strength"].as_str().unwrap_or("UNSPECIFIED");
            // Retail PMAX: images/videos come from the feed → downgraded to INFO.
            let is_retail = retail_pmax.get(cid).copied().unwrap_or(false);
            let media_level = if is_retail { "INFO" } else { "CAUTION" };
            let retail_note = if is_retail {
                " (retail: the feed supplies the images, uploading some is recommended)"
            } else {
                ""
            };

            let mut ag_caution = false;
            let mut ag_info = false;
            let media_is_caution = media_level == "CAUTION";

            if !images_missing.is_empty() {
                ag_caution = ag_caution || media_is_caution;
                ag_info = ag_info || !media_is_caution;
                alerts.push(json!({
                    "level": media_level,
                    "type": "PMAX_IMAGE",
                    "campaign_id": cid,
                    "campaign_name": cname,
                    "asset_group_id": agid,
                    "asset_group_name": ag_name,
                    "message": format!(
                        "Missing image formats: {}.{retail_note}",
                        images_missing.join(", ")
                    ),
                }));
            }
            if n_videos == 0 {
                ag_caution = ag_caution || media_is_caution;
                ag_info = ag_info || !media_is_caution;
                alerts.push(json!({
                    "level": media_level,
                    "type": "PMAX_VIDEO",
                    "campaign_id": cid,
                    "campaign_name": cname,
                    "asset_group_id": agid,
                    "asset_group_name": ag_name,
                    "message": format!(
                        "No video: Google generates one automatically (lower quality).{retail_note}"
                    ),
                }));
            }
            if n_themes == 0 {
                ag_caution = true;
                alerts.push(json!({
                    "level": "CAUTION",
                    "type": "PMAX_SEARCH_THEME",
                    "campaign_id": cid,
                    "campaign_name": cname,
                    "asset_group_id": agid,
                    "asset_group_name": ag_name,
                    "message": "No search themes.",
                }));
            }
            if !brand_missing.is_empty() {
                ag_caution = true;
                alerts.push(json!({
                    "level": "CAUTION",
                    "type": "PMAX_BRAND",
                    "campaign_id": cid,
                    "campaign_name": cname,
                    "asset_group_id": agid,
                    "asset_group_name": ag_name,
                    "message": format!(
                        "Missing brand identity: {}.",
                        brand_missing.join(", ")
                    ),
                }));
            }
            if ad_strength == "POOR" {
                ag_caution = true;
                alerts.push(json!({
                    "level": "CAUTION",
                    "type": "PMAX_AD_STRENGTH",
                    "campaign_id": cid,
                    "campaign_name": cname,
                    "asset_group_id": agid,
                    "asset_group_name": ag_name,
                    "message": format!("Ad Strength {ad_strength}: add more assets."),
                }));
            } else if ad_strength == "AVERAGE" {
                ag_info = true;
                alerts.push(json!({
                    "level": "INFO",
                    "type": "PMAX_AD_STRENGTH",
                    "campaign_id": cid,
                    "campaign_name": cname,
                    "asset_group_id": agid,
                    "asset_group_name": ag_name,
                    "message": format!("Ad Strength {ad_strength}: room for improvement."),
                }));
            }

            let ag_status = if ag_caution {
                "CAUTION"
            } else if ag_info {
                "INFO"
            } else {
                "OK"
            };

            asset_groups.push(json!({
                "asset_group_id": agid,
                "asset_group_name": ag_name,
                "ad_strength": ad_strength,
                "image_formats_present": images_present,
                "image_formats_missing": images_missing,
                "videos": n_videos,
                "search_themes": n_themes,
                "brand_present": brand_present,
                "brand_missing": brand_missing,
                "status": ag_status,
            }));
        }

        asset_groups.sort_by_key(|x| status_rank(x["status"].as_str().unwrap_or("")));
        audit.push(json!({
            "campaign_id": cid,
            "campaign_name": cname,
            "brand_guidelines_enabled": bg_enabled,
            "retail": retail_pmax.get(cid).copied().unwrap_or(false),
            "campaign_brand_missing": campaign_brand_missing,
            "asset_groups": asset_groups,
        }));
    }

    audit
}

// ── Handler ────────────────────────────────────────────────────────

fn handler<C: AdsContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    let status = gaql::validate_campaign_status_filter(args["campaign_status"].as_str())?;
    let customer_id = gaql::clean_customer_id(args["customer_id"].as_str().unwrap_or(""));
    if customer_id.is_empty() {
        return Err(Error::invalid("missing customer_id"));
    }
    let compact = args["compact"].as_bool().unwrap_or(true); // defaults to true
    let status_clause = ctx.campaign_status_clause(status.as_deref());

    // Fault-tolerant queries in a FIXED order (labels included).
    let query_specs: [(&str, String); 10] = [
        (
            "campaigns",
            GAQL_CAMPAIGNS.replace("{campaign_status_filter}", status_clause),
        ),
        (
            "search_ads",
            GAQL_SEARCH_ADS.replace("{campaign_status_filter}", status_clause),
        ),
        (
            "search_adgroups",
            GAQL_SEARCH_ADGROUPS.replace("{campaign_status_filter}", status_clause),
        ),
        (
            "search_campaign_assets",
            GAQL_SEARCH_CAMPAIGN_ASSETS.replace("{campaign_status_filter}", status_clause),
        ),
        (
            "search_adgroup_assets",
            GAQL_SEARCH_ADGROUP_ASSETS.replace("{campaign_status_filter}", status_clause),
        ),
        ("account_brand", GAQL_ACCOUNT_BRAND.to_string()),
        (
            "pmax_campaign_brand",
            GAQL_PMAX_CAMPAIGN_BRAND.replace("{campaign_status_filter}", status_clause),
        ),
        (
            "pmax_asset_groups",
            GAQL_PMAX_ASSET_GROUPS.replace("{campaign_status_filter}", status_clause),
        ),
        (
            "pmax_assets",
            GAQL_PMAX_ASSETS.replace("{campaign_status_filter}", status_clause),
        ),
        (
            "pmax_signals",
            GAQL_PMAX_SIGNALS.replace("{campaign_status_filter}", status_clause),
        ),
    ];

    let mut query_errors: Map<String, Value> = Map::new();
    let mut safe_rows: Vec<Vec<Value>> = Vec::with_capacity(query_specs.len());
    for (label, gaql_text) in &query_specs {
        match ctx
            .ads()
            .search_stream(&customer_id, gaql_text)
            .and_then(|body| results_from_chunks(&body))
        {
            Ok(rows) => safe_rows.push(rows),
            Err(msg) => {
                // The error formatter extracts the GoogleAdsFailure from the REST body
                // (source google_ads_api with request_id and typed errors); fallback
                // internal.
                let mut shape = crate::error::error_shape(&msg);
                shape["gaql_snippet"] = json!(gaql_snippet(gaql_text));
                query_errors.insert((*label).to_string(), shape);
                safe_rows.push(Vec::new());
            }
        }
    }
    let [rows_campaigns, rows_search_ads, rows_search_adgroups, rows_campaign_assets, rows_adgroup_assets, rows_account_brand, rows_pmax_campaign_brand, rows_pmax_groups, rows_pmax_assets, rows_pmax_signals]: [Vec<Value>; 10] =
        safe_rows.try_into().expect("10 queries in the plan");

    let mut alerts: Vec<Value> = Vec::new();

    // ── Campaign index ─────────────────────────────────────────────────
    let mut search_campaigns: Map<String, Value> = Map::new();
    let mut pmax_campaigns: Map<String, Value> = Map::new();
    let mut brand_guidelines: HashMap<String, bool> = HashMap::new();
    let mut retail_pmax: HashMap<String, bool> = HashMap::new();
    for row in &rows_campaigns {
        let cid = id_str(&row["campaign"]["id"]);
        let ch_type = enum_name(&row["campaign"]["advertisingChannelType"]);
        let name = row["campaign"]["name"].as_str().unwrap_or("").to_string();
        if ch_type == "SEARCH" {
            search_campaigns.insert(cid, Value::String(name));
        } else if ch_type == "PERFORMANCE_MAX" {
            pmax_campaigns.insert(cid.clone(), Value::String(name));
            brand_guidelines.insert(
                cid.clone(),
                row["campaign"]["brandGuidelinesEnabled"]
                    .as_bool()
                    .unwrap_or(false),
            );
            // Retail PMAX = linked to Merchant Center (non-zero merchant_id).
            retail_pmax.insert(
                cid,
                i64_of(&row["campaign"]["shoppingSetting"]["merchantId"]) != 0,
            );
        }
    }

    // ── Account-level brand identity ───────────────────────────────────
    let account_brand: HashSet<&str> = rows_account_brand
        .iter()
        .map(|r| enum_name(&r["customerAsset"]["fieldType"]))
        .collect();
    let account_has_logo = account_brand.contains("BUSINESS_LOGO");
    let account_has_name = account_brand.contains("BUSINESS_NAME");

    // ── Search: count of ENABLED ads per ad group ──────────────────────
    let mut ads_per_adgroup: HashMap<String, i64> = HashMap::new();
    for row in &rows_search_ads {
        *ads_per_adgroup
            .entry(id_str(&row["adGroup"]["id"]))
            .or_insert(0) += 1;
    }

    // Universe of ENABLED ad groups per campaign (catches groups with 0 ads).
    let mut adgroups_by_campaign: Map<String, Value> = Map::new();
    for row in &rows_search_adgroups {
        adgroups_by_campaign
            .entry(id_str(&row["campaign"]["id"]))
            .or_insert_with(|| Value::Array(Vec::new()))
            .as_array_mut()
            .expect("array")
            .push(json!({
                "adgroup_id": id_str(&row["adGroup"]["id"]),
                "adgroup_name": row["adGroup"]["name"].as_str().unwrap_or(""),
            }));
    }

    // Ad-group-level assets (informational: field_types present per group).
    let mut adgroup_asset_types: HashMap<String, BTreeSet<String>> = HashMap::new();
    for row in &rows_adgroup_assets {
        adgroup_asset_types
            .entry(id_str(&row["adGroup"]["id"]))
            .or_default()
            .insert(enum_name(&row["adGroupAsset"]["fieldType"]).to_string());
    }

    // Search campaign-level assets by field_type.
    let mut campaign_asset_counts: HashMap<String, HashMap<String, i64>> = HashMap::new();
    for row in &rows_campaign_assets {
        *campaign_asset_counts
            .entry(id_str(&row["campaign"]["id"]))
            .or_default()
            .entry(enum_name(&row["campaignAsset"]["fieldType"]).to_string())
            .or_insert(0) += 1;
    }

    // ── Search audit ───────────────────────────────────────────────────
    let search_audit = build_search_audit(
        &search_campaigns,
        &adgroups_by_campaign,
        &ads_per_adgroup,
        &adgroup_asset_types,
        &campaign_asset_counts,
        account_has_logo,
        account_has_name,
        &mut alerts,
    );

    // ── PMAX: campaign-level brand identity (brand guidelines) ─────────
    let mut pmax_campaign_brand: HashMap<String, HashSet<String>> = HashMap::new();
    for row in &rows_pmax_campaign_brand {
        pmax_campaign_brand
            .entry(id_str(&row["campaign"]["id"]))
            .or_default()
            .insert(enum_name(&row["campaignAsset"]["fieldType"]).to_string());
    }

    // ── PMAX: assets per asset group ───────────────────────────────────
    let mut ag_meta: Map<String, Value> = Map::new();
    for row in &rows_pmax_groups {
        ag_meta.insert(
            id_str(&row["assetGroup"]["id"]),
            json!({
                "name": row["assetGroup"]["name"].as_str().unwrap_or(""),
                "campaign_id": id_str(&row["campaign"]["id"]),
                "campaign_name": row["campaign"]["name"].as_str().unwrap_or(""),
                "ad_strength": enum_name(&row["assetGroup"]["adStrength"]),
            }),
        );
    }

    let mut ag_field_types: HashMap<String, HashSet<String>> = HashMap::new();
    for row in &rows_pmax_assets {
        ag_field_types
            .entry(id_str(&row["assetGroup"]["id"]))
            .or_default()
            .insert(enum_name(&row["assetGroupAsset"]["fieldType"]).to_string());
    }

    let mut ag_search_themes: HashMap<String, i64> = HashMap::new();
    for row in &rows_pmax_signals {
        let text = row["assetGroupSignal"]["searchTheme"]["text"]
            .as_str()
            .unwrap_or("");
        if !text.trim().is_empty() {
            *ag_search_themes
                .entry(id_str(&row["assetGroup"]["id"]))
                .or_insert(0) += 1;
        }
    }

    let pmax_audit = build_pmax_audit(
        &pmax_campaigns,
        &brand_guidelines,
        &retail_pmax,
        &pmax_campaign_brand,
        &ag_meta,
        &ag_field_types,
        &ag_search_themes,
        &mut alerts,
    );

    // flagged = actionable subset (CAUTION only).
    let flagged: Vec<Value> = alerts
        .iter()
        .filter(|a| a["level"] == "CAUTION")
        .cloned()
        .collect();
    let info_alerts: Vec<Value> = alerts
        .iter()
        .filter(|a| a["level"] == "INFO")
        .cloned()
        .collect();

    let partial_results = !query_errors.is_empty();
    let mut out = Map::new();
    out.insert("customer_id".into(), json!(customer_id));
    out.insert(
        "brand_identity".into(),
        json!({
            "business_logo": account_has_logo,
            "business_name": account_has_name,
            "source": "account",
        }),
    );
    out.insert("total_alerts".into(), json!(alerts.len()));
    let mut summary = Map::new();
    summary.insert("search_campaigns".into(), json!(search_audit.len()));
    summary.insert("pmax_campaigns".into(), json!(pmax_audit.len()));
    summary.insert("caution".into(), json!(flagged.len()));
    summary.insert("info".into(), json!(info_alerts.len()));
    summary.insert("caution_by_type".into(), count_by_type(&flagged));
    summary.insert("info_by_type".into(), count_by_type(&info_alerts));
    out.insert("summary".into(), Value::Object(summary));
    out.insert("flagged".into(), Value::Array(flagged));
    out.insert("query_errors".into(), Value::Object(query_errors));
    out.insert("partial_results".into(), json!(partial_results));
    // Compact mode omits the full alerts + the per-campaign trees.
    if !compact {
        out.insert("alerts".into(), Value::Array(alerts));
        out.insert("search_campaigns".into(), Value::Array(search_audit));
        out.insert("pmax_campaigns".into(), Value::Array(pmax_audit));
    }
    Ok(Value::Object(out))
}

pub fn tools<C: AdsContext>() -> Vec<Tool<C>> {
    vec![Tool {
        name: "gads_analyze_asset_sufficiency",
        description: "Checks whether each campaign has enough assets/elements for its type. Search: >= 2 ENABLED ads per ENABLED ad group; at campaign level >= 4 sitelinks (ideally 6), >= 1 callout, >= 1 structured snippet, brand identity (business logo + business name, also inherited from the account); at ad group level the presence of active assets is reported (informational). Performance Max (per asset group): best-practice image formats (landscape 1.91:1, square 1:1, portrait 4:5), at least 1 YouTube video, search themes, brand identity at campaign level if brand guidelines are enabled, otherwise at asset group level, Ad Strength (POOR -> CAUTION, AVERAGE -> INFO). For retail PMAX (Merchant Center) missing images/videos are downgraded to INFO (supplied by the feed). campaign_status: ENABLED | ENABLED_AND_PAUSED (default). compact=true (default): omits the per-campaign trees and returns summary + flagged (the actionable CAUTION subset). Returns JSON with account brand identity, Search/PMAX audit, CAUTION/INFO alerts, flagged list and partial_results.",
        input_schema: || {
            json!({
                "type": "object",
                "properties": {
                    "customer_id": { "type": "string", "description": "Account ID without dashes" },
                    "campaign_status": { "type": ["string", "null"], "description": "ENABLED | ENABLED_AND_PAUSED (default)" },
                    "compact": { "type": "boolean", "default": true }
                },
                "required": ["customer_id"]
            })
        },
        handler,
        cap: None,
        row_sink: None,
    }]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::AdsTransport;
    use crate::Context;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    /// Sequential stub: one response (or error) per call, records the GAQL texts.
    struct SeqStub(
        Vec<Result<Value, Error>>,
        AtomicUsize,
        Arc<Mutex<Vec<String>>>,
    );
    impl AdsTransport for SeqStub {
        fn search_stream(&self, _cid: &str, gaql: &str) -> Result<Value, Error> {
            self.2.lock().unwrap().push(gaql.to_string());
            let i = self.1.fetch_add(1, Ordering::SeqCst);
            self.0
                .get(i)
                .cloned()
                .unwrap_or_else(|| Err("stub exhausted".into()))
        }
        fn post(&self, _p: &str, _b: &Value) -> Result<Value, Error> {
            unimplemented!()
        }
        fn get(&self, _p: &str) -> Result<Value, Error> {
            unimplemented!()
        }
    }

    /// The 10 responses in the order of `query_specs`.
    #[derive(Default)]
    struct Responses {
        campaigns: Vec<Value>,
        search_ads: Vec<Value>,
        search_adgroups: Vec<Value>,
        search_campaign_assets: Vec<Value>,
        search_adgroup_assets: Vec<Value>,
        account_brand: Vec<Value>,
        pmax_campaign_brand: Vec<Value>,
        pmax_asset_groups: Vec<Value>,
        pmax_assets: Vec<Value>,
        pmax_signals: Vec<Value>,
        /// label → error to inject in place of the response.
        errors: Vec<(&'static str, &'static str)>,
    }

    impl Responses {
        fn bodies(self) -> Vec<Result<Value, Error>> {
            let ordered: [(&str, Vec<Value>); 10] = [
                ("campaigns", self.campaigns),
                ("search_ads", self.search_ads),
                ("search_adgroups", self.search_adgroups),
                ("search_campaign_assets", self.search_campaign_assets),
                ("search_adgroup_assets", self.search_adgroup_assets),
                ("account_brand", self.account_brand),
                ("pmax_campaign_brand", self.pmax_campaign_brand),
                ("pmax_asset_groups", self.pmax_asset_groups),
                ("pmax_assets", self.pmax_assets),
                ("pmax_signals", self.pmax_signals),
            ];
            ordered
                .into_iter()
                .map(|(label, rows)| {
                    if let Some((_, msg)) = self.errors.iter().find(|(l, _)| *l == label) {
                        Err((*msg).to_string().into())
                    } else {
                        Ok(json!([{ "results": rows }]))
                    }
                })
                .collect()
        }
    }

    fn ctx_with_log(r: Responses, log: Arc<Mutex<Vec<String>>>) -> Context {
        let mut c = Context::new(Arc::new(SeqStub(r.bodies(), AtomicUsize::new(0), log)));
        c.today = Arc::new(|| chrono::NaiveDate::from_ymd_opt(2026, 8, 18).unwrap());
        c
    }

    fn ctx(r: Responses) -> Context {
        ctx_with_log(r, Arc::new(Mutex::new(Vec::new())))
    }

    // ── Row builders ───────────────────────────────────────────────

    fn camp_search(id: &str, name: &str) -> Value {
        json!({"campaign": {"id": id, "name": name, "status": "ENABLED",
                            "advertisingChannelType": "SEARCH"}})
    }

    fn camp_pmax(id: &str, name: &str, bg: bool, merchant: Option<&str>) -> Value {
        let mut c = json!({"campaign": {"id": id, "name": name, "status": "ENABLED",
                                         "advertisingChannelType": "PERFORMANCE_MAX"}});
        if bg {
            c["campaign"]["brandGuidelinesEnabled"] = json!(true);
        }
        if let Some(m) = merchant {
            c["campaign"]["shoppingSetting"] = json!({"merchantId": m});
        }
        c
    }

    fn ad_row(cid: &str, agid: &str) -> Value {
        json!({"campaign": {"id": cid}, "adGroup": {"id": agid},
               "adGroupAd": {"status": "ENABLED", "ad": {"id": "1"}}})
    }

    fn adgroup_row(cid: &str, agid: &str, name: &str) -> Value {
        json!({"campaign": {"id": cid}, "adGroup": {"id": agid, "name": name}})
    }

    fn campaign_asset_row(cid: &str, ft: &str) -> Value {
        json!({"campaign": {"id": cid}, "campaignAsset": {"fieldType": ft}})
    }

    fn adgroup_asset_row(cid: &str, agid: &str, ft: &str) -> Value {
        json!({"campaign": {"id": cid}, "adGroup": {"id": agid},
               "adGroupAsset": {"fieldType": ft}})
    }

    fn customer_asset_row(ft: &str) -> Value {
        json!({"customerAsset": {"fieldType": ft}})
    }

    fn ag_row(cid: &str, cname: &str, agid: &str, agname: &str, strength: Option<&str>) -> Value {
        let mut r = json!({"campaign": {"id": cid, "name": cname},
                           "assetGroup": {"id": agid, "name": agname}});
        if let Some(s) = strength {
            r["assetGroup"]["adStrength"] = json!(s);
        }
        r
    }

    fn ag_asset_row(agid: &str, ft: &str) -> Value {
        json!({"assetGroup": {"id": agid}, "assetGroupAsset": {"fieldType": ft}})
    }

    fn signal_row(agid: &str, text: &str) -> Value {
        json!({"assetGroup": {"id": agid},
               "assetGroupSignal": {"searchTheme": {"text": text}}})
    }

    // ── Tests ──────────────────────────────────────────────────────

    #[test]
    fn search_complete_zero_alert() {
        let mut assets = vec![campaign_asset_row("1", "SITELINK"); 6];
        assets.push(campaign_asset_row("1", "CALLOUT"));
        assets.push(campaign_asset_row("1", "STRUCTURED_SNIPPET"));
        assets.push(campaign_asset_row("1", "BUSINESS_LOGO"));
        assets.push(campaign_asset_row("1", "BUSINESS_NAME"));
        let c = ctx(Responses {
            campaigns: vec![camp_search("1", "Brand IT")],
            search_ads: vec![ad_row("1", "10"), ad_row("1", "10")],
            search_adgroups: vec![adgroup_row("1", "10", "AG One")],
            search_campaign_assets: assets,
            search_adgroup_assets: vec![adgroup_asset_row("1", "10", "SITELINK")],
            ..Default::default()
        });
        let out = handler(&c, &json!({"customer_id": "1", "compact": false})).unwrap();
        assert_eq!(out["total_alerts"], 0);
        assert_eq!(out["summary"]["search_campaigns"], 1);
        assert_eq!(out["summary"]["pmax_campaigns"], 0);
        assert_eq!(out["summary"]["caution_by_type"], json!({}));
        assert_eq!(out["partial_results"], false);
        let audit = &out["search_campaigns"][0];
        assert_eq!(audit["status"], "OK");
        assert_eq!(audit["campaign_sitelinks"], 6);
        assert_eq!(audit["sitelink_status"], "OK");
        assert_eq!(audit["callouts"], 1);
        assert_eq!(audit["snippets"], 1);
        assert_eq!(audit["brand_logo"], true);
        assert_eq!(audit["brand_name"], true);
        let ag = &audit["adgroups"][0];
        assert_eq!(ag["ad_count"], 2);
        assert_eq!(ag["status"], "OK");
        assert_eq!(ag["has_adgroup_assets"], true);
        assert_eq!(ag["adgroup_asset_field_types"], json!(["SITELINK"]));
        // key order is part of the output contract
        let keys: Vec<&String> = audit.as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            [
                "campaign_id",
                "campaign_name",
                "status",
                "campaign_sitelinks",
                "sitelink_status",
                "callouts",
                "snippets",
                "brand_logo",
                "brand_name",
                "adgroups"
            ]
        );
    }

    #[test]
    fn search_below_minimums_alert_and_messages() {
        let c = ctx(Responses {
            campaigns: vec![camp_search("1", "Search A")],
            search_ads: vec![ad_row("1", "10")], // AG 10: 1 ad; AG 11: 0
            search_adgroups: vec![
                adgroup_row("1", "10", "AG One"),
                adgroup_row("1", "11", "AG Two"),
            ],
            search_campaign_assets: vec![campaign_asset_row("1", "SITELINK"); 4],
            ..Default::default()
        });
        let out = handler(&c, &json!({"customer_id": "1", "compact": false})).unwrap();
        assert_eq!(out["total_alerts"], 6);
        assert_eq!(out["summary"]["caution"], 5);
        assert_eq!(out["summary"]["info"], 1);
        // count by first occurrence (key order = alert order)
        assert_eq!(
            out["summary"]["caution_by_type"],
            json!({"SEARCH_ADS": 2, "SEARCH_CALLOUT": 1, "SEARCH_SNIPPET": 1,
                   "SEARCH_BRAND": 1})
        );
        assert_eq!(
            out["summary"]["info_by_type"],
            json!({"SEARCH_SITELINK": 1})
        );
        let alerts = out["alerts"].as_array().unwrap();
        assert_eq!(
            alerts[0]["message"],
            "Ad group 'AG One': 1 ENABLED ads (minimum 2)."
        );
        assert_eq!(alerts[0]["adgroup_id"], "10");
        assert_eq!(
            alerts[1]["message"],
            "Ad group 'AG Two': 0 ENABLED ads (minimum 2)."
        );
        assert_eq!(alerts[2]["level"], "INFO");
        assert_eq!(
            alerts[2]["message"],
            "4 sitelinks: sufficient, but raise to 6 for full coverage."
        );
        assert_eq!(alerts[3]["message"], "No campaign-level callouts.");
        assert_eq!(
            alerts[4]["message"],
            "No campaign-level structured snippets."
        );
        assert_eq!(
            alerts[5]["message"],
            "Missing brand identity (campaign+account): business logo, business name."
        );
        // flagged = CAUTION only, in order
        let flagged = out["flagged"].as_array().unwrap();
        assert_eq!(flagged.len(), 5);
        assert!(flagged.iter().all(|a| a["level"] == "CAUTION"));
        assert_eq!(out["search_campaigns"][0]["status"], "CAUTION");
        assert_eq!(out["search_campaigns"][0]["sitelink_status"], "INFO");
    }

    #[test]
    fn search_sitelink_below_4_caution_and_brand_from_account() {
        let c = ctx(Responses {
            campaigns: vec![camp_search("1", "Search A")],
            search_adgroups: vec![],
            search_campaign_assets: vec![
                campaign_asset_row("1", "SITELINK"),
                campaign_asset_row("1", "CALLOUT"),
                campaign_asset_row("1", "STRUCTURED_SNIPPET"),
            ],
            account_brand: vec![
                customer_asset_row("BUSINESS_LOGO"),
                customer_asset_row("BUSINESS_NAME"),
            ],
            ..Default::default()
        });
        let out = handler(&c, &json!({"customer_id": "1", "compact": false})).unwrap();
        // only the sitelink CAUTION: brand inherited from the account, no SEARCH_BRAND
        assert_eq!(out["total_alerts"], 1);
        assert_eq!(
            out["alerts"][0]["message"],
            "1 campaign-level sitelinks (minimum 4, ideal 6)."
        );
        assert_eq!(out["brand_identity"]["business_logo"], true);
        assert_eq!(out["brand_identity"]["business_name"], true);
        assert_eq!(out["brand_identity"]["source"], "account");
        assert_eq!(out["search_campaigns"][0]["brand_logo"], true);
        assert_eq!(out["search_campaigns"][0]["adgroups"], json!([]));
    }

    #[test]
    fn pmax_not_retail_all_the_signals_caution() {
        let c = ctx(Responses {
            campaigns: vec![camp_pmax("2", "PMax A", false, None)],
            pmax_asset_groups: vec![ag_row("2", "PMax A", "100", "AG Hundred", Some("POOR"))],
            pmax_assets: vec![ag_asset_row("100", "LOGO")],
            pmax_signals: vec![signal_row("100", "   ")], // blank text → not counted
            ..Default::default()
        });
        let out = handler(&c, &json!({"customer_id": "1", "compact": false})).unwrap();
        assert_eq!(out["summary"]["pmax_campaigns"], 1);
        assert_eq!(out["total_alerts"], 5);
        assert_eq!(
            out["summary"]["caution_by_type"],
            json!({"PMAX_IMAGE": 1, "PMAX_VIDEO": 1, "PMAX_SEARCH_THEME": 1,
                   "PMAX_BRAND": 1, "PMAX_AD_STRENGTH": 1})
        );
        let alerts = out["alerts"].as_array().unwrap();
        assert_eq!(
            alerts[0]["message"],
            "Missing image formats: MARKETING_IMAGE, SQUARE_MARKETING_IMAGE, PORTRAIT_MARKETING_IMAGE."
        );
        assert_eq!(alerts[0]["asset_group_id"], "100");
        assert_eq!(alerts[0]["asset_group_name"], "AG Hundred");
        assert_eq!(
            alerts[1]["message"],
            "No video: Google generates one automatically (lower quality)."
        );
        assert_eq!(alerts[2]["message"], "No search themes.");
        assert_eq!(
            alerts[3]["message"],
            "Missing brand identity: BUSINESS_NAME, LANDSCAPE_LOGO."
        );
        assert_eq!(alerts[4]["message"], "Ad Strength POOR: add more assets.");
        let ag = &out["pmax_campaigns"][0]["asset_groups"][0];
        assert_eq!(ag["ad_strength"], "POOR");
        assert_eq!(ag["image_formats_present"], json!([]));
        assert_eq!(
            ag["image_formats_missing"],
            json!([
                "MARKETING_IMAGE",
                "SQUARE_MARKETING_IMAGE",
                "PORTRAIT_MARKETING_IMAGE"
            ])
        );
        assert_eq!(ag["videos"], 0);
        assert_eq!(ag["search_themes"], 0);
        assert_eq!(ag["brand_present"], json!(["LOGO"]));
        assert_eq!(
            ag["brand_missing"],
            json!(["BUSINESS_NAME", "LANDSCAPE_LOGO"])
        );
        assert_eq!(ag["status"], "CAUTION");
        assert_eq!(out["pmax_campaigns"][0]["retail"], false);
        assert_eq!(out["pmax_campaigns"][0]["brand_guidelines_enabled"], false);
        assert_eq!(
            out["pmax_campaigns"][0]["campaign_brand_missing"],
            json!([])
        );
    }

    #[test]
    fn pmax_retail_downgrades_media_to_info() {
        let c = ctx(Responses {
            campaigns: vec![camp_pmax("2", "PMax Retail", false, Some("555"))],
            pmax_asset_groups: vec![ag_row("2", "PMax Retail", "100", "AG R", Some("GOOD"))],
            pmax_assets: vec![
                ag_asset_row("100", "LOGO"),
                ag_asset_row("100", "BUSINESS_NAME"),
                ag_asset_row("100", "LANDSCAPE_LOGO"),
            ],
            pmax_signals: vec![signal_row("100", "theme one")],
            ..Default::default()
        });
        let out = handler(&c, &json!({"customer_id": "1", "compact": false})).unwrap();
        assert_eq!(out["total_alerts"], 2);
        assert_eq!(out["summary"]["caution"], 0);
        assert_eq!(out["summary"]["info"], 2);
        assert_eq!(out["flagged"], json!([]));
        let alerts = out["alerts"].as_array().unwrap();
        assert_eq!(alerts[0]["level"], "INFO");
        assert_eq!(
            alerts[0]["message"],
            "Missing image formats: MARKETING_IMAGE, SQUARE_MARKETING_IMAGE, \
             PORTRAIT_MARKETING_IMAGE. (retail: the feed supplies the images, \
             uploading some is recommended)"
        );
        assert_eq!(alerts[1]["level"], "INFO");
        assert_eq!(
            alerts[1]["message"],
            "No video: Google generates one automatically (lower quality). \
             (retail: the feed supplies the images, uploading some is recommended)"
        );
        let ag = &out["pmax_campaigns"][0]["asset_groups"][0];
        assert_eq!(ag["status"], "INFO");
        assert_eq!(ag["search_themes"], 1);
        assert_eq!(
            ag["brand_present"],
            json!(["LOGO", "BUSINESS_NAME", "LANDSCAPE_LOGO"])
        );
        assert_eq!(out["pmax_campaigns"][0]["retail"], true);
    }

    #[test]
    fn pmax_brand_guidelines_on_brand_at_campaign_level() {
        let full_assets = vec![
            ag_asset_row("100", "MARKETING_IMAGE"),
            ag_asset_row("100", "SQUARE_MARKETING_IMAGE"),
            ag_asset_row("100", "PORTRAIT_MARKETING_IMAGE"),
            ag_asset_row("100", "YOUTUBE_VIDEO"),
        ];
        let c = ctx(Responses {
            campaigns: vec![camp_pmax("2", "PMax BG", true, None)],
            pmax_campaign_brand: vec![campaign_asset_row("2", "LOGO")],
            pmax_asset_groups: vec![ag_row("2", "PMax BG", "100", "AG BG", Some("EXCELLENT"))],
            pmax_assets: full_assets,
            pmax_signals: vec![signal_row("100", "theme")],
            ..Default::default()
        });
        let out = handler(&c, &json!({"customer_id": "1", "compact": false})).unwrap();
        // a single alert: brand missing at CAMPAIGN level; the asset group is OK
        // (with guidelines ON the brand is not expected at asset group level).
        assert_eq!(out["total_alerts"], 1);
        let alert = &out["alerts"][0];
        assert_eq!(alert["type"], "PMAX_BRAND");
        assert!(alert.get("asset_group_id").is_none());
        assert_eq!(
            alert["message"],
            "Missing campaign-level brand identity (brand guidelines enabled): BUSINESS_NAME."
        );
        let camp = &out["pmax_campaigns"][0];
        assert_eq!(camp["brand_guidelines_enabled"], true);
        assert_eq!(camp["campaign_brand_missing"], json!(["BUSINESS_NAME"]));
        let ag = &camp["asset_groups"][0];
        assert_eq!(ag["status"], "OK");
        assert_eq!(ag["brand_present"], json!([]));
        assert_eq!(ag["brand_missing"], json!([]));
    }

    #[test]
    fn pmax_ad_strength_average_info_and_unspecified_silent() {
        let assets: Vec<Value> = ["100", "101"]
            .iter()
            .flat_map(|agid| {
                vec![
                    ag_asset_row(agid, "MARKETING_IMAGE"),
                    ag_asset_row(agid, "SQUARE_MARKETING_IMAGE"),
                    ag_asset_row(agid, "PORTRAIT_MARKETING_IMAGE"),
                    ag_asset_row(agid, "YOUTUBE_VIDEO"),
                    ag_asset_row(agid, "LOGO"),
                    ag_asset_row(agid, "BUSINESS_NAME"),
                    ag_asset_row(agid, "LANDSCAPE_LOGO"),
                ]
            })
            .collect();
        let c = ctx(Responses {
            campaigns: vec![camp_pmax("2", "PMax S", false, None)],
            pmax_asset_groups: vec![
                ag_row("2", "PMax S", "100", "AG Avg", Some("AVERAGE")),
                ag_row("2", "PMax S", "101", "AG NoStrength", None),
            ],
            pmax_assets: assets,
            pmax_signals: vec![signal_row("100", "t"), signal_row("101", "t")],
            ..Default::default()
        });
        let out = handler(&c, &json!({"customer_id": "1", "compact": false})).unwrap();
        assert_eq!(out["total_alerts"], 1);
        assert_eq!(
            out["alerts"][0]["message"],
            "Ad Strength AVERAGE: room for improvement."
        );
        // asset group sort: INFO before OK (stable)
        let ags = out["pmax_campaigns"][0]["asset_groups"].as_array().unwrap();
        assert_eq!(ags[0]["asset_group_id"], "100");
        assert_eq!(ags[0]["status"], "INFO");
        assert_eq!(ags[1]["asset_group_id"], "101");
        assert_eq!(ags[1]["ad_strength"], "UNSPECIFIED"); // REST enum missing
        assert_eq!(ags[1]["status"], "OK");
    }

    #[test]
    fn query_error_fault_tolerant_partial_results() {
        let c = ctx(Responses {
            campaigns: vec![camp_pmax("2", "PMax A", false, None)],
            pmax_asset_groups: vec![ag_row("2", "PMax A", "100", "AG", Some("GOOD"))],
            pmax_assets: vec![
                ag_asset_row("100", "MARKETING_IMAGE"),
                ag_asset_row("100", "SQUARE_MARKETING_IMAGE"),
                ag_asset_row("100", "PORTRAIT_MARKETING_IMAGE"),
                ag_asset_row("100", "YOUTUBE_VIDEO"),
                ag_asset_row("100", "LOGO"),
                ag_asset_row("100", "BUSINESS_NAME"),
                ag_asset_row("100", "LANDSCAPE_LOGO"),
            ],
            errors: vec![("pmax_signals", "boom")],
            ..Default::default()
        });
        let out = handler(&c, &json!({"customer_id": "1"})).unwrap();
        assert_eq!(out["partial_results"], true);
        let err = &out["query_errors"]["pmax_signals"];
        assert_eq!(err["error"], true);
        assert_eq!(err["errors"][0]["message"], "boom");
        let snippet = err["gaql_snippet"].as_str().unwrap();
        assert!(snippet.starts_with("SELECT\n        campaign.status,"));
        assert!(snippet.chars().count() <= 200);
        // the rest of the tool degrades: 0 themes → PMAX_SEARCH_THEME alert anyway
        assert_eq!(
            out["summary"]["caution_by_type"],
            json!({"PMAX_SEARCH_THEME": 1})
        );
    }

    #[test]
    fn compact_default_omits_trees_and_order_keys_top_level() {
        let c = ctx(Responses {
            campaigns: vec![camp_search("1", "S")],
            search_campaign_assets: vec![campaign_asset_row("1", "SITELINK"); 6],
            ..Default::default()
        });
        let out = handler(&c, &json!({"customer_id": "123-4567890"})).unwrap();
        assert_eq!(out["customer_id"], "1234567890");
        let keys: Vec<&String> = out.as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            [
                "customer_id",
                "brand_identity",
                "total_alerts",
                "summary",
                "flagged",
                "query_errors",
                "partial_results"
            ]
        );
        assert!(out.get("alerts").is_none());
        assert!(out.get("search_campaigns").is_none());
        assert!(out.get("pmax_campaigns").is_none());
        assert_eq!(out["query_errors"], json!({}));
    }

    #[test]
    fn not_compact_appends_the_three_keys_extended() {
        let c = ctx(Responses::default());
        let out = handler(&c, &json!({"customer_id": "1", "compact": false})).unwrap();
        let keys: Vec<&String> = out.as_object().unwrap().keys().collect();
        assert_eq!(&keys[7..], ["alerts", "search_campaigns", "pmax_campaigns"]);
        assert_eq!(out["total_alerts"], 0);
        assert_eq!(out["summary"]["search_campaigns"], 0);
        assert_eq!(out["brand_identity"]["business_logo"], false);
    }

    #[test]
    fn search_audit_sorted_caution_first() {
        let mut assets = vec![campaign_asset_row("1", "SITELINK"); 6];
        assets.push(campaign_asset_row("1", "CALLOUT"));
        assets.push(campaign_asset_row("1", "STRUCTURED_SNIPPET"));
        // campaign 2: no assets → CAUTION
        let c = ctx(Responses {
            campaigns: vec![camp_search("1", "OK Camp"), camp_search("2", "Bad Camp")],
            search_campaign_assets: assets,
            account_brand: vec![
                customer_asset_row("BUSINESS_LOGO"),
                customer_asset_row("BUSINESS_NAME"),
            ],
            ..Default::default()
        });
        let out = handler(&c, &json!({"customer_id": "1", "compact": false})).unwrap();
        let audit = out["search_campaigns"].as_array().unwrap();
        assert_eq!(audit[0]["campaign_id"], "2"); // CAUTION first
        assert_eq!(audit[0]["status"], "CAUTION");
        assert_eq!(audit[1]["campaign_id"], "1");
        assert_eq!(audit[1]["status"], "OK");
        // alerts are NOT re-sorted: they stay in emission order (campaign 2)
        assert!(out["alerts"]
            .as_array()
            .unwrap()
            .iter()
            .all(|a| a["campaign_id"] == "2"));
    }

    #[test]
    fn ten_query_with_clause_status() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let c = ctx_with_log(Responses::default(), Arc::clone(&log));
        handler(
            &c,
            &json!({"customer_id": "1", "campaign_status": "enabled"}),
        )
        .unwrap();
        let queries = log.lock().unwrap();
        assert_eq!(queries.len(), 10);
        // clause formatted into every query except account_brand (index 5)
        for (i, q) in queries.iter().enumerate() {
            if i == 5 {
                assert!(q.contains("FROM customer_asset"));
                assert!(!q.contains("campaign.status"));
            } else {
                assert!(q.contains("campaign.status = 'ENABLED'"), "query {i}: {q}");
            }
        }
        assert!(queries[0].contains("campaign.brand_guidelines_enabled"));
        assert!(queries[9].contains("asset_group_signal.search_theme.text"));
    }

    #[test]
    fn campaign_status_invalid_error_identical() {
        let c = ctx(Responses::default());
        let err = handler(
            &c,
            &json!({"customer_id": "1", "campaign_status": "PAUSED"}),
        )
        .unwrap_err();
        assert_eq!(
            err,
            "invalid campaign_status: 'PAUSED'. Allowed values: ENABLED, ENABLED_AND_PAUSED"
        );
    }
}
