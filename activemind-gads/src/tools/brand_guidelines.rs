//! `gads_get_brand_guidelines` — the READ side of brand guidelines (enabling them is a
//! mutation and is not in this module). No cap, full output.

use activemind_utils::Error;
use std::collections::{BTreeSet, HashMap};

use crate::gaql;
use crate::metrics::i64_of;
use crate::transport::results_from_chunks;
use serde_json::{json, Map, Value};

use activemind_utils::tool::Tool;

use crate::AdsContext;

/// Core brand field types (the order matters for missing_core).
const BRAND_CORE_FIELD_TYPES: [&str; 2] = ["LOGO", "BUSINESS_NAME"];

/// Campaign filter: `campaign_id` must parse as an integer; the error message on
/// non-numeric input is kept for output compatibility.
fn campaign_filter(campaign_id: Option<&str>) -> Result<String, Error> {
    match campaign_id {
        Some(cid) if !cid.is_empty() => {
            let n: i64 = cid.trim().parse().map_err(|_| {
                Error::invalid(format!("invalid literal for int() with base 10: '{cid}'"))
            })?;
            Ok(format!(" AND campaign.id = {n}"))
        }
        _ => Ok(String::new()),
    }
}

fn handler<C: AdsContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    let customer_id = gaql::clean_customer_id(args["customer_id"].as_str().unwrap_or(""));
    if customer_id.is_empty() {
        return Err(Error::invalid("missing customer_id"));
    }
    let flt = campaign_filter(args["campaign_id"].as_str())?;

    let gaql_campaigns = format!(
        "SELECT campaign.id, campaign.name, campaign.status, \
         campaign.advertising_channel_type, campaign.brand_guidelines_enabled \
         FROM campaign WHERE campaign.status != 'REMOVED' \
         AND campaign.advertising_channel_type = 'PERFORMANCE_MAX'{flt}"
    );
    // NB GAQL: fields used in the WHERE on attributed resources must also appear
    // in the SELECT (EXPECTED_REFERENCED_FIELD_IN_SELECT_CLAUSE).
    let gaql_brand = format!(
        "SELECT campaign.id, campaign.status, campaign.advertising_channel_type, \
         campaign_asset.asset, campaign_asset.field_type, campaign_asset.status \
         FROM campaign_asset WHERE campaign_asset.status != 'REMOVED' \
         AND campaign.advertising_channel_type = 'PERFORMANCE_MAX' \
         AND campaign_asset.field_type IN ('LOGO', 'BUSINESS_NAME', 'LANDSCAPE_LOGO'){flt}"
    );

    let rows_campaigns =
        results_from_chunks(&ctx.ads().search_stream(&customer_id, &gaql_campaigns)?)?;
    let rows_brand = results_from_chunks(&ctx.ads().search_stream(&customer_id, &gaql_brand)?)?;

    // Index of brand assets by campaign (row order preserved).
    let mut brand_by_campaign: HashMap<String, Vec<Value>> = HashMap::new();
    for row in &rows_brand {
        let cid = i64_of(&row["campaign"]["id"]).to_string();
        let ca = &row["campaignAsset"];
        let asset_rn = ca["asset"].as_str().unwrap_or("");
        // resource name customers/X/assets/Y → asset_id = last segment
        let asset_id = if asset_rn.is_empty() {
            ""
        } else {
            asset_rn.rsplit('/').next().unwrap_or("")
        };
        brand_by_campaign.entry(cid).or_default().push(json!({
            "field_type": ca["fieldType"].as_str().unwrap_or(""),
            "asset_id": asset_id,
            "status": ca["status"].as_str().unwrap_or(""),
        }));
    }

    let mut campaigns: Vec<Value> = Vec::new();
    for row in &rows_campaigns {
        let cid = i64_of(&row["campaign"]["id"]).to_string();
        // bool field: REST omits false → a missing value reads as false.
        let enabled = row["campaign"]["brandGuidelinesEnabled"]
            .as_bool()
            .unwrap_or(false);
        let brand_assets = brand_by_campaign.get(&cid).cloned().unwrap_or_default();
        // present = sorted, deduplicated field types — BTreeSet = lexicographic sort.
        let present: Vec<String> = brand_assets
            .iter()
            .map(|a| a["field_type"].as_str().unwrap_or("").to_string())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let missing_core: Vec<&str> = BRAND_CORE_FIELD_TYPES
            .iter()
            .filter(|ft| !present.iter().any(|p| p == **ft))
            .copied()
            .collect();
        let complete = enabled && missing_core.is_empty();

        let mut entry = Map::new();
        entry.insert("campaign_id".into(), json!(cid));
        entry.insert(
            "campaign_name".into(),
            json!(row["campaign"]["name"].as_str().unwrap_or("")),
        );
        entry.insert(
            "status".into(),
            json!(row["campaign"]["status"].as_str().unwrap_or("")),
        );
        entry.insert("brand_guidelines_enabled".into(), json!(enabled));
        entry.insert("brand_assets".into(), Value::Array(brand_assets));
        entry.insert(
            "gap_diagnosis".into(),
            json!({
                "present": present,
                "missing_core": missing_core,
                "complete": complete,
            }),
        );
        campaigns.push(Value::Object(entry));
    }

    campaigns.sort_by(|a, b| {
        a["campaign_id"]
            .as_str()
            .unwrap_or("")
            .cmp(b["campaign_id"].as_str().unwrap_or(""))
    });
    Ok(json!({ "customer_id": customer_id, "campaigns": campaigns }))
}

pub fn tools<C: AdsContext>() -> Vec<Tool<C>> {
    vec![Tool {
        name: "gads_get_brand_guidelines",
        description: "Reads the Brand Guidelines status of Performance Max campaigns. For each PMax it returns: brand_guidelines_enabled (bool — when enabled, logo + business name must be linked as CampaignAsset at campaign level, NOT as AssetGroupAsset); brand_assets (the LOGO/BUSINESS_NAME/LANDSCAPE_LOGO brand assets linked at campaign level, with field_type, asset_id and status); gap_diagnosis (present, missing_core = LOGO/BUSINESS_NAME missing at campaign level, complete = enabled AND core present). Use it BEFORE planning to link brand assets to a PMax, to pick the right level (campaign vs asset group) and avoid an API rejection. campaign_id filters on a single PMax campaign (optional). Returns JSON with customer_id and the campaigns list.",
        input_schema: || {
            json!({
                "type": "object",
                "properties": {
                    "customer_id": { "type": "string", "description": "Account ID without dashes" },
                    "campaign_id": { "type": ["string", "null"], "description": "Filter on a single PMax campaign (optional)" }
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
    use std::sync::Arc;

    /// Sequential stub: first response = campaigns, second = campaign_asset.
    struct SeqStub(std::sync::Mutex<Vec<Value>>);
    impl AdsTransport for SeqStub {
        fn search_stream(&self, _c: &str, _g: &str) -> Result<Value, Error> {
            let mut guard = self.0.lock().unwrap();
            if guard.is_empty() {
                return Err("stub exhausted".into());
            }
            Ok(guard.remove(0))
        }
        fn post(&self, _p: &str, _b: &Value) -> Result<Value, Error> {
            unimplemented!()
        }
        fn get(&self, _p: &str) -> Result<Value, Error> {
            unimplemented!()
        }
    }

    fn ctx(campaigns: Value, brand: Value) -> Context {
        Context::new(Arc::new(SeqStub(std::sync::Mutex::new(vec![
            campaigns, brand,
        ]))))
    }

    fn campaign_row(id: &str, name: &str, enabled: bool) -> Value {
        let mut c = json!({
            "id": id, "name": name, "status": "ENABLED",
            "advertisingChannelType": "PERFORMANCE_MAX",
        });
        if enabled {
            c["brandGuidelinesEnabled"] = json!(true);
        }
        json!({ "campaign": c })
    }

    fn brand_row(cid: &str, asset_id: &str, field_type: &str) -> Value {
        json!({
            "campaign": { "id": cid, "status": "ENABLED",
                          "advertisingChannelType": "PERFORMANCE_MAX" },
            "campaignAsset": {
                "asset": format!("customers/1/assets/{asset_id}"),
                "fieldType": field_type,
                "status": "ENABLED",
            }
        })
    }

    #[test]
    fn shape_gap_diagnosis_and_sort() {
        // Campaigns out of order: 20 enabled with LOGO only, 10 with the full core
        // but guidelines OFF.
        let campaigns = json!([{ "results": [
            campaign_row("20", "PMax B", true),
            campaign_row("10", "PMax A", false),
        ] }]);
        let brand = json!([{ "results": [
            brand_row("20", "501", "LOGO"),
            brand_row("10", "502", "LOGO"),
            brand_row("10", "503", "BUSINESS_NAME"),
        ] }]);
        let c = ctx(campaigns, brand);
        let out = handler(&c, &json!({"customer_id": "123-456-7890"})).unwrap();
        assert_eq!(out["customer_id"], "1234567890");
        // sorted by campaign_id (string): "10" < "20"
        assert_eq!(out["campaigns"][0]["campaign_id"], "10");
        assert_eq!(out["campaigns"][1]["campaign_id"], "20");

        let ten = &out["campaigns"][0];
        assert_eq!(ten["brand_guidelines_enabled"], false);
        assert_eq!(
            ten["gap_diagnosis"]["present"],
            json!(["BUSINESS_NAME", "LOGO"]) // sorted
        );
        assert_eq!(ten["gap_diagnosis"]["missing_core"], json!([]));
        // complete = enabled AND core present → false here (guidelines OFF)
        assert_eq!(ten["gap_diagnosis"]["complete"], false);
        assert_eq!(ten["brand_assets"][0]["asset_id"], "502");
        assert_eq!(ten["brand_assets"][0]["field_type"], "LOGO");
        assert_eq!(ten["brand_assets"][0]["status"], "ENABLED");

        let twenty = &out["campaigns"][1];
        assert_eq!(twenty["brand_guidelines_enabled"], true);
        // enabled BUT core to be completed → complete=false
        assert_eq!(
            twenty["gap_diagnosis"]["missing_core"],
            json!(["BUSINESS_NAME"])
        );
        assert_eq!(twenty["gap_diagnosis"]["complete"], false);

        // key order is part of the output contract
        let keys: Vec<_> = ten.as_object().unwrap().keys().cloned().collect();
        assert_eq!(
            keys,
            vec![
                "campaign_id",
                "campaign_name",
                "status",
                "brand_guidelines_enabled",
                "brand_assets",
                "gap_diagnosis"
            ]
        );
    }

    #[test]
    fn campaign_without_brand_assets() {
        let campaigns = json!([{ "results": [campaign_row("7", "PMax", true)] }]);
        let c = ctx(campaigns, json!([]));
        let out = handler(&c, &json!({"customer_id": "1"})).unwrap();
        let seven = &out["campaigns"][0];
        assert_eq!(seven["brand_assets"], json!([]));
        assert_eq!(seven["gap_diagnosis"]["present"], json!([]));
        assert_eq!(
            seven["gap_diagnosis"]["missing_core"],
            json!(["LOGO", "BUSINESS_NAME"]) // order of BRAND_CORE_FIELD_TYPES
        );
        assert_eq!(seven["gap_diagnosis"]["complete"], false);
    }

    #[test]
    fn campaign_id_not_numeric() {
        let c = ctx(json!([]), json!([]));
        let err = handler(&c, &json!({"customer_id": "1", "campaign_id": "abc"})).unwrap_err();
        assert_eq!(err, "invalid literal for int() with base 10: 'abc'");
    }

    #[test]
    fn empty_campaign_id_does_not_filter() {
        assert_eq!(campaign_filter(Some("")).unwrap(), "");
        assert_eq!(campaign_filter(None).unwrap(), "");
        assert_eq!(
            campaign_filter(Some("123")).unwrap(),
            " AND campaign.id = 123"
        );
    }
}
