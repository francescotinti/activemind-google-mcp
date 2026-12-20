//! `gads_get_asset_groups` + `gads_get_asset_group_assets`: the read-only
//! side of the asset group tools (no mutations here).

use crate::gaql;
use crate::metrics::i64_of;
use crate::transport::results_from_chunks;
use activemind_utils::Error;
use serde_json::{json, Map, Value};

use activemind_utils::tool::Tool;

use crate::AdsContext;

const GAQL_ASSET_GROUP_ASSETS: &str = "SELECT asset_group_asset.asset_group, \
    asset_group_asset.asset, asset_group_asset.field_type, \
    asset_group_asset.status, asset.id, asset.name, asset.type, \
    asset.text_asset.text, asset.image_asset.full_size.width_pixels, \
    asset.image_asset.full_size.height_pixels, \
    asset.youtube_video_asset.youtube_video_id, \
    asset.youtube_video_asset.youtube_video_title \
    FROM asset_group_asset";

const GAQL_LIST_ASSET_GROUPS: &str = "SELECT asset_group.id, asset_group.name, \
    asset_group.status, asset_group.primary_status, asset_group.ad_strength, \
    asset_group.final_urls, asset_group.path1, asset_group.path2, \
    campaign.id, campaign.name \
    FROM asset_group \
    WHERE campaign.advertising_channel_type = 'PERFORMANCE_MAX' \
    AND campaign.status != 'REMOVED' AND asset_group.status != 'REMOVED'";

use activemind_utils::pyish::{enum_name, str_or_null};

fn get_asset_group_assets_handler<C: AdsContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    let customer_id = gaql::clean_customer_id(args["customer_id"].as_str().unwrap_or(""));
    if customer_id.is_empty() {
        return Err(Error::invalid("missing customer_id"));
    }
    let asset_group_id = gaql::numeric_id(
        args["asset_group_id"].as_str().unwrap_or(""),
        "asset_group_id",
    )?;
    let asset_group_rn = format!("customers/{customer_id}/assetGroups/{asset_group_id}");

    let query = format!(
        "{GAQL_ASSET_GROUP_ASSETS} \
         WHERE asset_group_asset.asset_group = '{asset_group_rn}' \
         AND asset_group_asset.status != 'REMOVED'"
    );
    let rows = results_from_chunks(&ctx.ads().search_stream(&customer_id, &query)?)?;

    // Grouped by field_type in first-occurrence order.
    let mut by_field_type: Map<String, Value> = Map::new();
    let mut total = 0usize;
    for row in &rows {
        let aga = &row["assetGroupAsset"];
        let asset = &row["asset"];
        let field_type = enum_name(&aga["fieldType"]).to_string();
        let asset_type = enum_name(&asset["type"]).to_string();

        let mut entry = Map::new();
        entry.insert("asset_id".into(), json!(i64_of(&asset["id"]).to_string()));
        entry.insert("asset_name".into(), str_or_null(&asset["name"]));
        entry.insert("asset_type".into(), json!(asset_type));
        entry.insert("status".into(), json!(enum_name(&aga["status"])));

        if asset_type == "TEXT" {
            entry.insert("text".into(), str_or_null(&asset["textAsset"]["text"]));
        } else if asset_type == "IMAGE" {
            let full = &asset["imageAsset"]["fullSize"];
            entry.insert(
                "dimensions".into(),
                json!({
                    "width": i64_of(&full["widthPixels"]),
                    "height": i64_of(&full["heightPixels"]),
                }),
            );
        } else if asset_type == "YOUTUBE_VIDEO" {
            let vid = &asset["youtubeVideoAsset"];
            entry.insert(
                "youtube_video_id".into(),
                str_or_null(&vid["youtubeVideoId"]),
            );
            entry.insert("title".into(), str_or_null(&vid["youtubeVideoTitle"]));
        }

        by_field_type
            .entry(field_type)
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .expect("array")
            .push(Value::Object(entry));
        total += 1;
    }

    Ok(json!({
        "customer_id": customer_id,
        "asset_group_id": asset_group_id,
        "total_assets": total,
        "assets_by_field_type": Value::Object(by_field_type),
    }))
}

fn get_asset_groups_handler<C: AdsContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    let customer_id = gaql::clean_customer_id(args["customer_id"].as_str().unwrap_or(""));
    if customer_id.is_empty() {
        return Err(Error::invalid("missing customer_id"));
    }

    let mut query = String::from(GAQL_LIST_ASSET_GROUPS);
    if let Some(cid) = args["campaign_id"].as_str() {
        if !cid.is_empty() {
            let cid = gaql::numeric_id(cid, "campaign_id")?;
            query.push_str(&format!(" AND campaign.id = {cid}"));
        }
    }

    let rows = results_from_chunks(&ctx.ads().search_stream(&customer_id, &query)?)?;

    let groups: Vec<Value> = rows
        .iter()
        .map(|row| {
            let ag = &row["assetGroup"];
            let mut g = Map::new();
            g.insert(
                "asset_group_id".into(),
                json!(i64_of(&ag["id"]).to_string()),
            );
            g.insert("name".into(), json!(ag["name"].as_str().unwrap_or("")));
            g.insert("status".into(), json!(enum_name(&ag["status"])));
            g.insert(
                "primary_status".into(),
                json!(enum_name(&ag["primaryStatus"])),
            );
            g.insert("ad_strength".into(), json!(enum_name(&ag["adStrength"])));
            g.insert(
                "final_urls".into(),
                ag["finalUrls"]
                    .as_array()
                    .cloned()
                    .map(Value::Array)
                    .unwrap_or(json!([])),
            );
            g.insert("path1".into(), str_or_null(&ag["path1"]));
            g.insert("path2".into(), str_or_null(&ag["path2"]));
            g.insert(
                "campaign_id".into(),
                json!(i64_of(&row["campaign"]["id"]).to_string()),
            );
            g.insert(
                "campaign_name".into(),
                json!(row["campaign"]["name"].as_str().unwrap_or("")),
            );
            Value::Object(g)
        })
        .collect();

    Ok(json!({
        "customer_id": customer_id,
        "total": groups.len(),
        "asset_groups": groups,
    }))
}

pub fn tools<C: AdsContext>() -> Vec<Tool<C>> {
    vec![
        Tool {
            name: "gads_get_asset_group_assets",
            description: "All assets linked to a PMax asset group, grouped by field_type. Use it to check how many assets of each type are present (PMax minimums), get asset_id and field_type for removals, diagnose ad_strength issues (missing assets).",
            input_schema: || {
                json!({
                    "type": "object",
                    "properties": {
                        "customer_id": { "type": "string", "description": "Account ID without dashes" },
                        "asset_group_id": { "type": "string", "description": "Asset group ID" }
                    },
                    "required": ["customer_id", "asset_group_id"]
                })
            },
            handler: get_asset_group_assets_handler,
            cap: None,
            row_sink: None,
        },
        Tool {
            name: "gads_get_asset_groups",
            description: "Lists the PMax asset groups in the account (id, name, status, primary_status, ad_strength, final_urls, path); optional campaign_id filter for a PMax campaign.",
            input_schema: || {
                json!({
                    "type": "object",
                    "properties": {
                        "customer_id": { "type": "string", "description": "Account ID without dashes" },
                        "campaign_id": { "type": ["string", "null"], "description": "Filter by PMax campaign" }
                    },
                    "required": ["customer_id"]
                })
            },
            handler: get_asset_groups_handler,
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
    use std::sync::{Arc, Mutex};

    struct Stub {
        body: Value,
        last_query: Mutex<String>,
    }
    impl AdsTransport for Stub {
        fn search_stream(&self, _c: &str, g: &str) -> Result<Value, Error> {
            *self.last_query.lock().unwrap() = g.to_string();
            Ok(self.body.clone())
        }
        fn post(&self, _p: &str, _b: &Value) -> Result<Value, Error> {
            unimplemented!()
        }
        fn get(&self, _p: &str) -> Result<Value, Error> {
            unimplemented!()
        }
    }

    fn ctx_with(rows: Vec<Value>) -> (Context, Arc<Stub>) {
        let stub = Arc::new(Stub {
            body: json!([{ "results": rows }]),
            last_query: Mutex::new(String::new()),
        });
        (Context::new(stub.clone()), stub)
    }

    fn aga_row(field_type: &str, asset: Value) -> Value {
        json!({
            "assetGroupAsset": {
                "assetGroup": "customers/1/assetGroups/500",
                "fieldType": field_type, "status": "ENABLED"
            },
            "asset": asset
        })
    }

    #[test]
    fn asset_group_assets_groups_by_field_type() {
        let (c, stub) = ctx_with(vec![
            aga_row(
                "HEADLINE",
                json!({ "id": "1", "name": "", "type": "TEXT", "textAsset": { "text": "H1" } }),
            ),
            aga_row(
                "MARKETING_IMAGE",
                json!({ "id": "2", "name": "Img", "type": "IMAGE",
                        "imageAsset": { "fullSize": { "widthPixels": "600", "heightPixels": "314" } } }),
            ),
            aga_row(
                "HEADLINE",
                json!({ "id": "3", "type": "TEXT", "textAsset": { "text": "H2" } }),
            ),
            aga_row(
                "YOUTUBE_VIDEO",
                json!({ "id": "4", "type": "YOUTUBE_VIDEO",
                        "youtubeVideoAsset": { "youtubeVideoId": "yt1", "youtubeVideoTitle": "T" } }),
            ),
        ]);
        let out = get_asset_group_assets_handler(
            &c,
            &json!({"customer_id": "1", "asset_group_id": "500"}),
        )
        .unwrap();
        assert_eq!(out["asset_group_id"], "500");
        assert_eq!(out["total_assets"], 4);
        let by = &out["assets_by_field_type"];
        assert_eq!(by["HEADLINE"].as_array().unwrap().len(), 2);
        assert_eq!(by["HEADLINE"][0]["text"], "H1");
        assert_eq!(by["HEADLINE"][0]["asset_name"], Value::Null); // "" → null
        assert_eq!(by["HEADLINE"][0]["status"], "ENABLED");
        assert_eq!(by["MARKETING_IMAGE"][0]["dimensions"]["width"], 600);
        assert_eq!(by["MARKETING_IMAGE"][0]["dimensions"]["height"], 314);
        assert_eq!(by["YOUTUBE_VIDEO"][0]["youtube_video_id"], "yt1");
        assert_eq!(by["YOUTUBE_VIDEO"][0]["title"], "T");
        // first-occurrence order preserved
        let keys: Vec<&String> = by.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["HEADLINE", "MARKETING_IMAGE", "YOUTUBE_VIDEO"]);
        let q = stub.last_query.lock().unwrap().clone();
        assert!(q.contains("asset_group_asset.asset_group = 'customers/1/assetGroups/500'"));
        assert!(q.contains("asset_group_asset.status != 'REMOVED'"));
    }

    #[test]
    fn asset_groups_shape_and_filter_campaign() {
        let (c, stub) = ctx_with(vec![json!({
            "assetGroup": {
                "id": "500", "name": "AG PMax", "status": "ENABLED",
                "primaryStatus": "ELIGIBLE", "adStrength": "GOOD",
                "finalUrls": ["https://example.com/"], "path1": "promo", "path2": ""
            },
            "campaign": { "id": "9", "name": "PMax" }
        })]);
        let out =
            get_asset_groups_handler(&c, &json!({"customer_id": "1", "campaign_id": "9"})).unwrap();
        assert_eq!(out["total"], 1);
        let g = &out["asset_groups"][0];
        assert_eq!(g["asset_group_id"], "500");
        assert_eq!(g["name"], "AG PMax");
        assert_eq!(g["primary_status"], "ELIGIBLE");
        assert_eq!(g["ad_strength"], "GOOD");
        assert_eq!(g["final_urls"], json!(["https://example.com/"]));
        assert_eq!(g["path1"], "promo");
        assert_eq!(g["path2"], Value::Null); // "" → null
        assert_eq!(g["campaign_id"], "9");
        assert!(stub
            .last_query
            .lock()
            .unwrap()
            .ends_with("AND campaign.id = 9"));
    }
}
