//! `gads_get_assets` + `gads_get_asset_details`: read tools for assets.

use crate::gaql;
use crate::metrics::i64_of;
use crate::transport::results_from_chunks;
use activemind_utils::Error;
use serde_json::{json, Map, Value};

use activemind_utils::tool::Tool;

use crate::AdsContext;

const GAQL_LIST_ASSETS: &str = "SELECT asset.id, asset.name, asset.type, \
    asset.image_asset.file_size, asset.image_asset.mime_type, \
    asset.image_asset.full_size.width_pixels, \
    asset.image_asset.full_size.height_pixels, \
    asset.youtube_video_asset.youtube_video_id, \
    asset.youtube_video_asset.youtube_video_title, \
    asset.text_asset.text \
    FROM asset";

const GAQL_ASSET_DETAIL_SELECT: &str = "SELECT asset.id, asset.name, asset.type, \
    asset.image_asset.file_size, asset.image_asset.mime_type, \
    asset.image_asset.full_size.width_pixels, \
    asset.image_asset.full_size.height_pixels, \
    asset.youtube_video_asset.youtube_video_id, \
    asset.youtube_video_asset.youtube_video_title, \
    asset.text_asset.text, asset.final_urls \
    FROM asset";

/// Escapes a GAQL string: backslash first, then the single quote.
fn escape_gaql_string(value: &str) -> String {
    value.replace('\\', "\\\\").replace('\'', "\\'")
}

/// Escapes a GAQL LIKE pattern: also neutralizes `%` and `_`.
fn escape_gaql_like_pattern(value: &str) -> String {
    escape_gaql_string(value)
        .replace('%', "\\%")
        .replace('_', "\\_")
}

use activemind_utils::pyish::str_or_null;

/// Formats one asset from a camelCase REST row.
fn format_asset_row(row: &Value) -> Value {
    let asset = &row["asset"];
    let asset_type = asset["type"].as_str().unwrap_or("UNSPECIFIED").to_string();

    let mut entry = Map::new();
    entry.insert("asset_id".into(), json!(i64_of(&asset["id"]).to_string()));
    entry.insert("name".into(), str_or_null(&asset["name"]));
    entry.insert("type".into(), json!(asset_type));

    if asset_type == "IMAGE" {
        let img = &asset["imageAsset"];
        entry.insert(
            "image".into(),
            json!({
                "file_size_bytes": i64_of(&img["fileSize"]),
                "mime_type": img["mimeType"].as_str().unwrap_or("UNSPECIFIED"),
                "width_px": i64_of(&img["fullSize"]["widthPixels"]),
                "height_px": i64_of(&img["fullSize"]["heightPixels"]),
            }),
        );
    } else if asset_type == "YOUTUBE_VIDEO" {
        let vid = &asset["youtubeVideoAsset"];
        entry.insert(
            "video".into(),
            json!({
                "youtube_video_id": str_or_null(&vid["youtubeVideoId"]),
                "title": str_or_null(&vid["youtubeVideoTitle"]),
            }),
        );
    } else if asset_type == "TEXT" {
        entry.insert("text".into(), str_or_null(&asset["textAsset"]["text"]));
    }

    Value::Object(entry)
}

fn get_assets_handler<C: AdsContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    let customer_id = gaql::clean_customer_id(args["customer_id"].as_str().unwrap_or(""));
    if customer_id.is_empty() {
        return Err(Error::invalid("missing customer_id"));
    }
    // Limit clamp (max 10_000, min 1).
    let limit = args["limit"].as_i64().unwrap_or(50).clamp(1, 10_000) as usize;

    // asset_type_filter is echoed: normalized only when truthy.
    let mut asset_type_filter = args["asset_type"].clone();
    let mut where_clauses: Vec<String> = Vec::new();
    if let Some(t) = args["asset_type"].as_str() {
        if !t.is_empty() {
            let norm = gaql::enum_name(t, "asset_type")?;
            where_clauses.push(format!("asset.type = '{norm}'"));
            asset_type_filter = json!(norm);
        }
    }
    if let Some(n) = args["name_contains"].as_str() {
        if !n.is_empty() {
            let escaped = escape_gaql_like_pattern(n);
            where_clauses.push(format!("asset.name LIKE '%{escaped}%'"));
        }
    }

    let mut query = String::from(GAQL_LIST_ASSETS);
    if !where_clauses.is_empty() {
        query.push_str(" WHERE ");
        query.push_str(&where_clauses.join(" AND "));
    }
    // +1 to detect truncation (`LIMIT {limit + 1}`).
    query.push_str(&format!(" LIMIT {}", limit + 1));

    let rows = results_from_chunks(&ctx.ads().search_stream(&customer_id, &query)?)?;
    let truncated = rows.len() > limit;

    // Defensive filtering of the sentinel types (they cannot be filtered in
    // GAQL: PROHIBITED_ENUM_CONSTANT).
    let mut assets: Vec<Value> = Vec::new();
    for row in rows.iter().take(limit) {
        let formatted = format_asset_row(row);
        if matches!(formatted["type"].as_str(), Some("UNSPECIFIED" | "UNKNOWN")) {
            continue;
        }
        assets.push(formatted);
    }

    Ok(json!({
        "customer_id": customer_id,
        "total": assets.len(),
        "truncated": truncated,
        "asset_type_filter": asset_type_filter,
        "name_filter": args["name_contains"].clone(),
        "assets": assets,
    }))
}

fn get_asset_details_handler<C: AdsContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    let customer_id = gaql::clean_customer_id(args["customer_id"].as_str().unwrap_or(""));
    if customer_id.is_empty() {
        return Err(Error::invalid("missing customer_id"));
    }
    let asset_id = gaql::numeric_id(args["asset_id"].as_str().unwrap_or(""), "asset_id")?;

    let query = format!("{GAQL_ASSET_DETAIL_SELECT} WHERE asset.id = {asset_id}");
    let rows = results_from_chunks(&ctx.ads().search_stream(&customer_id, &query)?)?;

    let Some(row) = rows.first() else {
        return Err(Error::not_found(format!(
            "Asset {asset_id} not found in account {customer_id}."
        )));
    };

    let mut result = format_asset_row(row);
    // final_urls only when present.
    if let Some(urls) = row["asset"]["finalUrls"].as_array() {
        if !urls.is_empty() {
            result["final_urls"] = json!(urls);
        }
    }
    Ok(result)
}

pub fn tools<C: AdsContext>() -> Vec<Tool<C>> {
    vec![
        Tool {
            name: "gads_get_assets",
            description: "Lists the assets in the account. Use it to find an asset_id before creating ads that need existing images or videos. asset_type: IMAGE | YOUTUBE_VIDEO | TEXT | SITELINK | CALLOUT | STRUCTURED_SNIPPET (optional); name_contains filters by name; limit default 50 with the `truncated` flag.",
            input_schema: || {
                json!({
                    "type": "object",
                    "properties": {
                        "customer_id": { "type": "string", "description": "Account ID without dashes" },
                        "asset_type": { "type": ["string", "null"], "description": "Filter by asset type" },
                        "name_contains": { "type": ["string", "null"], "description": "Filter by name (contains)" },
                        "limit": { "type": "integer", "default": 50, "description": "Max results (default 50)" }
                    },
                    "required": ["customer_id"]
                })
            },
            handler: get_assets_handler,
            cap: None,
            row_sink: None,
        },
        Tool {
            name: "gads_get_asset_details",
            description: "Details of a single asset (image, video, text): id, name, type, type-specific fields and final_urls when present.",
            input_schema: || {
                json!({
                    "type": "object",
                    "properties": {
                        "customer_id": { "type": "string", "description": "Account ID without dashes" },
                        "asset_id": { "type": "string", "description": "Numeric asset ID" }
                    },
                    "required": ["customer_id", "asset_id"]
                })
            },
            handler: get_asset_details_handler,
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

    fn image_row() -> Value {
        json!({ "asset": {
            "id": "11", "name": "Logo", "type": "IMAGE",
            "imageAsset": { "fileSize": "2048", "mimeType": "IMAGE_JPEG",
                             "fullSize": { "widthPixels": "600", "heightPixels": "314" } }
        }})
    }

    fn video_row() -> Value {
        json!({ "asset": {
            "id": "12", "name": "", "type": "YOUTUBE_VIDEO",
            "youtubeVideoAsset": { "youtubeVideoId": "abc123" }
        }})
    }

    fn text_row() -> Value {
        json!({ "asset": { "id": "13", "type": "TEXT", "textAsset": { "text": "Promo" } } })
    }

    fn ctx_with(rows: Vec<Value>) -> (Context, Arc<Stub>) {
        let stub = Arc::new(Stub {
            body: json!([{ "results": rows }]),
            last_query: Mutex::new(String::new()),
        });
        (Context::new(stub.clone()), stub)
    }

    #[test]
    fn get_assets_shape_by_type() {
        let (c, _) = ctx_with(vec![image_row(), video_row(), text_row()]);
        let out = get_assets_handler(&c, &json!({"customer_id": "1"})).unwrap();
        assert_eq!(out["total"], 3);
        assert_eq!(out["truncated"], false);
        assert_eq!(out["asset_type_filter"], Value::Null);
        assert_eq!(out["name_filter"], Value::Null);
        let img = &out["assets"][0];
        assert_eq!(img["asset_id"], "11");
        assert_eq!(img["name"], "Logo");
        assert_eq!(img["image"]["file_size_bytes"], 2048);
        assert_eq!(img["image"]["mime_type"], "IMAGE_JPEG");
        assert_eq!(img["image"]["width_px"], 600);
        assert_eq!(img["image"]["height_px"], 314);
        let vid = &out["assets"][1];
        assert_eq!(vid["name"], Value::Null); // "" → null
        assert_eq!(vid["video"]["youtube_video_id"], "abc123");
        assert_eq!(vid["video"]["title"], Value::Null);
        let txt = &out["assets"][2];
        assert_eq!(txt["text"], "Promo");
        assert!(txt.get("image").is_none());
    }

    #[test]
    fn get_assets_filters_escape_and_truncated() {
        let (c, stub) = ctx_with(vec![image_row(), video_row()]);
        let out = get_assets_handler(
            &c,
            &json!({"customer_id": "1", "asset_type": "image",
                    "name_contains": "50%_o'k", "limit": 1}),
        )
        .unwrap();
        assert_eq!(out["truncated"], true);
        assert_eq!(out["total"], 1);
        assert_eq!(out["asset_type_filter"], "IMAGE");
        assert_eq!(out["name_filter"], "50%_o'k");
        let q = stub.last_query.lock().unwrap().clone();
        assert!(q.contains("asset.type = 'IMAGE'"));
        assert!(q.contains("asset.name LIKE '%50\\%\\_o\\'k%'"));
        assert!(q.ends_with("LIMIT 2"));
    }

    #[test]
    fn get_assets_drops_type_sentinel() {
        let (c, _) = ctx_with(vec![
            json!({ "asset": { "id": "9", "type": "UNKNOWN" } }),
            text_row(),
        ]);
        let out = get_assets_handler(&c, &json!({"customer_id": "1"})).unwrap();
        assert_eq!(out["total"], 1);
        assert_eq!(out["assets"][0]["asset_id"], "13");
    }

    #[test]
    fn asset_details_with_final_urls_and_not_found() {
        let mut row = image_row();
        row["asset"]["finalUrls"] = json!(["https://example.com/"]);
        let (c, stub) = ctx_with(vec![row]);
        let out =
            get_asset_details_handler(&c, &json!({"customer_id": "1", "asset_id": "11"})).unwrap();
        assert_eq!(out["asset_id"], "11");
        assert_eq!(out["final_urls"], json!(["https://example.com/"]));
        assert!(stub
            .last_query
            .lock()
            .unwrap()
            .ends_with("WHERE asset.id = 11"));

        let (c, _) = ctx_with(vec![]);
        let err = get_asset_details_handler(&c, &json!({"customer_id": "1", "asset_id": "77"}))
            .unwrap_err();
        assert_eq!(err, "Asset 77 not found in account 1.");
    }
}
