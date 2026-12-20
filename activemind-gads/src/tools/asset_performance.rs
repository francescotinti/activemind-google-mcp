//! `gads_get_rsa_asset_performance` + enrichment for `gads_get_ad_performance`: the
//! BEST/GOOD/LOW/LEARNING/PENDING rating of RSA assets from `ad_group_ad_asset_view`.

use crate::gaql;
use crate::metrics::i64_of;
use crate::transport::{results_from_chunks, AdsTransport};
use activemind_utils::Error;
use serde_json::{json, Map, Value};

use activemind_utils::tool::{RowSink, Tool};

use crate::AdsContext;

const GAQL_ASSET_VIEW: &str = "SELECT ad_group_ad_asset_view.ad_group_ad, \
    ad_group_ad_asset_view.asset, ad_group_ad_asset_view.field_type, \
    ad_group_ad_asset_view.performance_label, ad_group_ad_asset_view.pinned_field, \
    ad_group_ad_asset_view.policy_summary, asset.id, asset.text_asset.text, \
    ad_group.id, ad_group.name, campaign.id, campaign.name \
    FROM ad_group_ad_asset_view";

/// Enum as a string: missing or UNSPECIFIED → default.
fn safe_enum<'a>(v: &'a Value, default: &'a str) -> &'a str {
    match v.as_str() {
        Some(name) if !name.is_empty() && name != "UNSPECIFIED" => name,
        _ => default,
    }
}

/// Extracts the ad id: "customers/X/adGroupAds/AGID~ADID" → ADID.
fn parse_ad_id(resource_name: Option<&str>) -> Option<String> {
    let rn = resource_name?;
    if rn.is_empty() {
        return None;
    }
    let tail = rn.rsplit('/').next().unwrap_or(rn);
    Some(match tail.split_once('~') {
        Some((_, ad)) => ad.to_string(),
        None => tail.to_string(),
    })
}

struct AssetRow {
    ad_id: Option<String>,
    asset_id: String,
    field_type: String,
    text: String,
    performance_label: String,
    pinned_field: Option<String>,
    campaign_id: String,
    campaign_name: String,
    adgroup_id: String,
    adgroup_name: String,
}

/// Formats one asset row from a camelCase REST row.
fn format_asset_row(row: &Value) -> AssetRow {
    let view = &row["adGroupAdAssetView"];
    let field_type = safe_enum(&view["fieldType"], "UNSPECIFIED").to_string();
    let performance_label = safe_enum(&view["performanceLabel"], "PENDING").to_string();
    let pinned = safe_enum(&view["pinnedField"], "");
    AssetRow {
        ad_id: parse_ad_id(view["adGroupAd"].as_str()),
        asset_id: i64_of(&row["asset"]["id"]).to_string(),
        field_type,
        text: row["asset"]["textAsset"]["text"]
            .as_str()
            .unwrap_or("")
            .to_string(),
        performance_label,
        pinned_field: if pinned.is_empty() {
            None
        } else {
            Some(pinned.to_string())
        },
        campaign_id: i64_of(&row["campaign"]["id"]).to_string(),
        campaign_name: row["campaign"]["name"].as_str().unwrap_or("").to_string(),
        adgroup_id: i64_of(&row["adGroup"]["id"]).to_string(),
        adgroup_name: row["adGroup"]["name"].as_str().unwrap_or("").to_string(),
    }
}

fn asset_entry(a: &AssetRow) -> Value {
    json!({
        "asset_id": a.asset_id,
        "text": a.text,
        "performance_label": a.performance_label,
        "pinned_field": a.pinned_field,
    })
}

fn handler<C: AdsContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    let customer_id = gaql::clean_customer_id(args["customer_id"].as_str().unwrap_or(""));
    if customer_id.is_empty() {
        return Err(Error::invalid("missing customer_id"));
    }
    let ad_id = args["ad_id"].as_str();
    let adgroup_id = args["adgroup_id"].as_str();
    let campaign_id = args["campaign_id"].as_str();
    let group_by_ad = args["group_by_ad"].as_bool().unwrap_or(true);
    if ad_id.is_none() && adgroup_id.is_none() && campaign_id.is_none() {
        return Err(Error::invalid(
            "Specify at least one of ad_id, adgroup_id, campaign_id.",
        ));
    }

    let mut where_clauses =
        vec!["ad_group_ad_asset_view.field_type IN ('HEADLINE', 'DESCRIPTION')".to_string()];
    if let Some(id) = ad_id {
        let clean = gaql::numeric_id(id, "ad_id")?;
        where_clauses.push(format!("ad_group_ad.ad.id = {clean}"));
    }
    if let Some(id) = adgroup_id {
        let clean = gaql::numeric_id(id, "adgroup_id")?;
        where_clauses.push(format!("ad_group.id = {clean}"));
    }
    if let Some(id) = campaign_id {
        let clean = gaql::numeric_id(id, "campaign_id")?;
        where_clauses.push(format!("campaign.id = {clean}"));
    }
    let gaql_query = format!("{GAQL_ASSET_VIEW} WHERE {}", where_clauses.join(" AND "));

    let rows = results_from_chunks(&ctx.ads().search_stream(&customer_id, &gaql_query)?)?;
    let assets: Vec<AssetRow> = rows.iter().map(format_asset_row).collect();

    let mut base = Map::new();
    base.insert("customer_id".into(), json!(customer_id));
    base.insert(
        "filter".into(),
        json!({ "ad_id": ad_id, "adgroup_id": adgroup_id, "campaign_id": campaign_id }),
    );
    base.insert("total_assets".into(), json!(assets.len()));

    if !group_by_ad {
        base.insert(
            "assets".into(),
            Value::Array(
                assets
                    .iter()
                    .map(|a| {
                        json!({
                            "ad_id": a.ad_id,
                            "asset_id": a.asset_id,
                            "field_type": a.field_type,
                            "text": a.text,
                            "performance_label": a.performance_label,
                            "pinned_field": a.pinned_field,
                            "campaign_id": a.campaign_id,
                            "campaign_name": a.campaign_name,
                            "adgroup_id": a.adgroup_id,
                            "adgroup_name": a.adgroup_name,
                        })
                    })
                    .collect(),
            ),
        );
        return Ok(Value::Object(base));
    }

    // Group by ad (in order of first occurrence).
    let mut order: Vec<String> = Vec::new();
    let mut grouped: std::collections::HashMap<String, Value> = std::collections::HashMap::new();
    for a in &assets {
        let ad_key = a.ad_id.clone().unwrap_or_else(|| "UNKNOWN".to_string());
        let slot = grouped.entry(ad_key.clone()).or_insert_with(|| {
            order.push(ad_key.clone());
            json!({
                "ad_id": ad_key,
                "campaign_id": a.campaign_id,
                "campaign_name": a.campaign_name,
                "adgroup_id": a.adgroup_id,
                "adgroup_name": a.adgroup_name,
                "headlines": [],
                "descriptions": [],
                "label_distribution": {},
            })
        });
        let count = slot["label_distribution"][&a.performance_label]
            .as_i64()
            .unwrap_or(0);
        slot["label_distribution"][&a.performance_label] = json!(count + 1);
        let target = if a.field_type == "HEADLINE" {
            "headlines"
        } else {
            "descriptions"
        };
        slot[target]
            .as_array_mut()
            .expect("array")
            .push(asset_entry(a));
    }
    base.insert(
        "ads".into(),
        Value::Array(
            order
                .into_iter()
                .map(|k| grouped.remove(&k).expect("slot present"))
                .collect(),
        ),
    );
    Ok(Value::Object(base))
}

/// Mutates the payload of `gads_get_ad_performance`, adding `asset_performance`
/// to every RSA.
pub(crate) fn enrich_ads_with_asset_performance(
    ads: &dyn AdsTransport,
    customer_id: &str,
    payload: &mut Value,
) -> Result<(), Error> {
    let customer_id = gaql::clean_customer_id(customer_id);
    let rsa_indices: Vec<usize> = payload["ads"]
        .as_array()
        .map(|list| {
            list.iter()
                .enumerate()
                .filter(|(_, ad)| {
                    ad["ad_type"]
                        .as_str()
                        .or_else(|| ad["type"].as_str())
                        .is_some_and(|t| t == "RESPONSIVE_SEARCH_AD")
                })
                .map(|(i, _)| i)
                .collect()
        })
        .unwrap_or_default();
    if rsa_indices.is_empty() {
        return Ok(());
    }
    let mut ad_ids: Vec<String> = rsa_indices
        .iter()
        .filter_map(|&i| {
            let ad = &payload["ads"][i];
            ad["ad_id"].as_str().or_else(|| ad["id"].as_str())
        })
        .map(str::to_string)
        .collect::<std::collections::HashSet<_>>()
        .into_iter()
        .collect();
    if ad_ids.is_empty() {
        return Ok(());
    }
    ad_ids.sort();

    // A single query with IN to cut round trips.
    let gaql_query = format!(
        "{GAQL_ASSET_VIEW} WHERE ad_group_ad_asset_view.field_type IN \
         ('HEADLINE', 'DESCRIPTION') AND ad_group_ad.ad.id IN ({})",
        ad_ids.join(", ")
    );
    let rows = results_from_chunks(&ads.search_stream(&customer_id, &gaql_query)?)?;

    let mut by_ad: std::collections::HashMap<String, Value> = std::collections::HashMap::new();
    for r in &rows {
        let a = format_asset_row(r);
        let key = a.ad_id.clone().unwrap_or_default();
        let slot = by_ad
            .entry(key)
            .or_insert_with(|| json!({"HEADLINE": [], "DESCRIPTION": []}));
        let target = if a.field_type == "HEADLINE" {
            "HEADLINE"
        } else {
            "DESCRIPTION"
        };
        slot[target]
            .as_array_mut()
            .expect("array")
            .push(asset_entry(&a));
    }

    for i in rsa_indices {
        let ad = &mut payload["ads"][i];
        let key = ad["ad_id"]
            .as_str()
            .or_else(|| ad["id"].as_str())
            .unwrap_or("")
            .to_string();
        ad["asset_performance"] = by_ad
            .get(&key)
            .cloned()
            .unwrap_or_else(|| json!({"HEADLINE": [], "DESCRIPTION": []}));
    }
    Ok(())
}

pub fn tools<C: AdsContext>() -> Vec<Tool<C>> {
    vec![Tool {
        name: "gads_get_rsa_asset_performance",
        description: "Asset performance rating for RSAs (BEST/GOOD/LOW/LEARNING/PENDING) from ad_group_ad_asset_view: text, pin field and label for each headline/description. Specify AT LEAST one filter among ad_id, adgroup_id, campaign_id. group_by_ad=true (default) groups by ad with label_distribution; false = flat list.",
        input_schema: || {
            json!({
                "type": "object",
                "properties": {
                    "customer_id": { "type": "string", "description": "Account ID without dashes" },
                    "ad_id": { "type": ["string", "null"] },
                    "adgroup_id": { "type": ["string", "null"] },
                    "campaign_id": { "type": ["string", "null"] },
                    "group_by_ad": { "type": "boolean", "default": true }
                },
                "required": ["customer_id"]
            })
        },
        handler,
        cap: None,
        row_sink: Some(RowSink::export_only("ads", "rsa-assets", "rsa-assets").with_alt("assets")),
    }]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Context;
    use std::sync::Arc;

    struct Stub(Value);
    impl AdsTransport for Stub {
        fn search_stream(&self, _c: &str, _g: &str) -> Result<Value, Error> {
            Ok(self.0.clone())
        }
        fn post(&self, _p: &str, _b: &Value) -> Result<Value, Error> {
            unimplemented!()
        }
        fn get(&self, _p: &str) -> Result<Value, Error> {
            unimplemented!()
        }
    }

    fn asset_row(ad: &str, field: &str, label: Option<&str>, pinned: Option<&str>) -> Value {
        let mut view = json!({
            "adGroupAd": format!("customers/1/adGroupAds/55~{ad}"),
            "asset": "customers/1/assets/9",
            "fieldType": field,
        });
        if let Some(l) = label {
            view["performanceLabel"] = json!(l);
        }
        if let Some(p) = pinned {
            view["pinnedField"] = json!(p);
        }
        json!({
            "adGroupAdAssetView": view,
            "asset": { "id": "9", "textAsset": { "text": format!("T-{field}") } },
            "adGroup": { "id": "55", "name": "AG" },
            "campaign": { "id": "7", "name": "C" },
        })
    }

    fn ctx(rows: Vec<Value>) -> Context {
        Context::new(Arc::new(Stub(json!([{ "results": rows }]))))
    }

    #[test]
    fn parse_ad_id_from_resource() {
        assert_eq!(
            parse_ad_id(Some("customers/1/adGroupAds/55~42")),
            Some("42".into())
        );
        assert_eq!(parse_ad_id(Some("bare")), Some("bare".into()));
        assert_eq!(parse_ad_id(None), None);
    }

    #[test]
    fn filter_required() {
        let c = ctx(vec![]);
        assert!(handler(&c, &json!({"customer_id": "1"})).is_err());
    }

    #[test]
    fn group_by_ad_with_label_distribution() {
        let c = ctx(vec![
            asset_row("42", "HEADLINE", Some("BEST"), Some("HEADLINE_1")),
            asset_row("42", "HEADLINE", None, None), // missing label → PENDING
            asset_row("42", "DESCRIPTION", Some("GOOD"), Some("UNSPECIFIED")),
        ]);
        let out = handler(&c, &json!({"customer_id": "1", "campaign_id": "7"})).unwrap();
        assert_eq!(out["total_assets"], 3);
        let ad = &out["ads"][0];
        assert_eq!(ad["ad_id"], "42");
        assert_eq!(ad["headlines"].as_array().unwrap().len(), 2);
        assert_eq!(ad["headlines"][0]["pinned_field"], "HEADLINE_1");
        assert_eq!(ad["headlines"][1]["performance_label"], "PENDING");
        assert_eq!(ad["headlines"][1]["pinned_field"], Value::Null);
        assert_eq!(ad["descriptions"][0]["pinned_field"], Value::Null); // UNSPECIFIED
        assert_eq!(ad["label_distribution"]["BEST"], 1);
        assert_eq!(ad["label_distribution"]["PENDING"], 1);
        assert_eq!(ad["label_distribution"]["GOOD"], 1);
    }

    #[test]
    fn flat_mode() {
        let c = ctx(vec![asset_row("42", "HEADLINE", Some("LOW"), None)]);
        let out = handler(
            &c,
            &json!({"customer_id": "1", "ad_id": "42", "group_by_ad": false}),
        )
        .unwrap();
        assert_eq!(out["assets"][0]["field_type"], "HEADLINE");
        assert_eq!(out["assets"][0]["campaign_name"], "C");
        assert!(out.get("ads").is_none());
    }

    #[test]
    fn enrich_adds_asset_performance_to_rsa_only() {
        let stub = Stub(json!([{ "results": [
            asset_row("42", "HEADLINE", Some("BEST"), None),
            asset_row("42", "DESCRIPTION", Some("GOOD"), None),
        ] }]));
        let mut payload = json!({"ads": [
            {"ad_id": "42", "ad_type": "RESPONSIVE_SEARCH_AD"},
            {"ad_id": "43", "ad_type": "IMAGE_AD"},
            {"id": "44", "type": "RESPONSIVE_SEARCH_AD"},  // compact shape
        ]});
        enrich_ads_with_asset_performance(&stub, "1", &mut payload).unwrap();
        assert_eq!(
            payload["ads"][0]["asset_performance"]["HEADLINE"][0]["performance_label"],
            "BEST"
        );
        assert!(payload["ads"][1].get("asset_performance").is_none());
        // RSA with no rows in the view → empty lists
        assert_eq!(
            payload["ads"][2]["asset_performance"]["HEADLINE"],
            json!([])
        );
    }
}
