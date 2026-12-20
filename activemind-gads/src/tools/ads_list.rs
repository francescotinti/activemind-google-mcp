//! `gads_get_ads`: read-only listing of ads. Missing enums → proto default name ("UNSPECIFIED").

use crate::gaql;
use crate::metrics::i64_of;
use crate::transport::results_from_chunks;
use activemind_utils::Error;
use serde_json::{json, Map, Value};

use activemind_utils::tool::Tool;

use crate::AdsContext;

const GAQL_GET_ADS: &str = "SELECT ad_group_ad.ad.id, ad_group_ad.ad.type, \
    ad_group_ad.ad.name, ad_group_ad.ad.final_urls, ad_group_ad.status, \
    ad_group_ad.ad.responsive_search_ad.headlines, \
    ad_group_ad.ad.responsive_search_ad.descriptions, \
    ad_group_ad.ad.responsive_search_ad.path1, \
    ad_group_ad.ad.responsive_search_ad.path2, \
    ad_group.id, ad_group.name, campaign.id, campaign.name \
    FROM ad_group_ad \
    WHERE ad_group_ad.status != 'REMOVED' AND campaign.status != 'REMOVED'";

/// Non-empty texts of the AdTextAssets.
fn texts_of(assets: &Value) -> Vec<String> {
    assets
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|a| a["text"].as_str())
                .filter(|t| !t.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn format_ad_row(row: &Value) -> Value {
    let ad = &row["adGroupAd"]["ad"];
    let mut entry = Map::new();
    entry.insert("ad_id".into(), json!(i64_of(&ad["id"]).to_string()));
    entry.insert(
        "ad_type".into(),
        json!(ad["type"].as_str().unwrap_or("UNSPECIFIED")),
    );
    entry.insert(
        "status".into(),
        json!(row["adGroupAd"]["status"].as_str().unwrap_or("UNSPECIFIED")),
    );
    entry.insert(
        "campaign_id".into(),
        json!(i64_of(&row["campaign"]["id"]).to_string()),
    );
    entry.insert(
        "campaign_name".into(),
        json!(row["campaign"]["name"].as_str().unwrap_or("")),
    );
    entry.insert(
        "adgroup_id".into(),
        json!(i64_of(&row["adGroup"]["id"]).to_string()),
    );
    entry.insert(
        "adgroup_name".into(),
        json!(row["adGroup"]["name"].as_str().unwrap_or("")),
    );
    entry.insert(
        "final_urls".into(),
        ad["finalUrls"]
            .as_array()
            .cloned()
            .map(Value::Array)
            .unwrap_or(json!([])),
    );
    // RSA details: keys present ONLY if non-empty.
    let rsa = &ad["responsiveSearchAd"];
    let headlines = texts_of(&rsa["headlines"]);
    if !headlines.is_empty() {
        entry.insert("headlines".into(), json!(headlines));
    }
    let descriptions = texts_of(&rsa["descriptions"]);
    if !descriptions.is_empty() {
        entry.insert("descriptions".into(), json!(descriptions));
    }
    if let Some(p) = rsa["path1"].as_str() {
        if !p.is_empty() {
            entry.insert("path1".into(), json!(p));
        }
    }
    if let Some(p) = rsa["path2"].as_str() {
        if !p.is_empty() {
            entry.insert("path2".into(), json!(p));
        }
    }
    Value::Object(entry)
}

fn handler<C: AdsContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    let customer_id = gaql::clean_customer_id(args["customer_id"].as_str().unwrap_or(""));
    if customer_id.is_empty() {
        return Err(Error::invalid("missing customer_id"));
    }
    // Clamp the limit (max 10_000, min 1).
    let limit = args["limit"].as_i64().unwrap_or(50).clamp(1, 10_000) as usize;

    let mut query = String::from(GAQL_GET_ADS);
    if let Some(id) = args["adgroup_id"].as_str() {
        if !id.is_empty() {
            let id = gaql::numeric_id(id, "adgroup_id")?;
            query.push_str(&format!(" AND ad_group.id = {id}"));
        }
    }
    if let Some(id) = args["campaign_id"].as_str() {
        if !id.is_empty() {
            let id = gaql::numeric_id(id, "campaign_id")?;
            query.push_str(&format!(" AND campaign.id = {id}"));
        }
    }
    if let Some(t) = args["ad_type"].as_str() {
        if !t.is_empty() {
            let t = gaql::enum_name(t, "ad_type")?;
            query.push_str(&format!(" AND ad_group_ad.ad.type = '{t}'"));
        }
    }
    if let Some(s) = args["status"].as_str() {
        if !s.is_empty() {
            let s = gaql::enum_name(s, "status")?;
            query.push_str(&format!(" AND ad_group_ad.status = '{s}'"));
        }
    }
    // +1 to detect truncation (the query asks for `LIMIT {limit + 1}`).
    query.push_str(&format!(" LIMIT {}", limit + 1));

    let rows = results_from_chunks(&ctx.ads().search_stream(&customer_id, &query)?)?;
    let truncated = rows.len() > limit;
    let ads: Vec<Value> = rows.iter().take(limit).map(format_ad_row).collect();

    Ok(json!({
        "customer_id": customer_id,
        "total": ads.len(),
        "truncated": truncated,
        "ads": ads,
    }))
}

pub fn tools<C: AdsContext>() -> Vec<Tool<C>> {
    vec![Tool {
        name: "gads_get_ads",
        description: "Lists the ads in the account (REMOVED excluded) with optional filters: adgroup_id, campaign_id, ad_type (RESPONSIVE_SEARCH_AD | RESPONSIVE_DISPLAY_AD | VIDEO_AD | DEMAND_GEN_MULTI_ASSET_AD | DEMAND_GEN_VIDEO_RESPONSIVE_AD | DEMAND_GEN_CAROUSEL_AD), status (ENABLED | PAUSED). Use it to find the ad_id before updating/removing ads, count the ENABLED ads of an ad group, inspect the current RSA texts. limit default 50; `truncated` flags that there are more ads beyond the limit.",
        input_schema: || {
            json!({
                "type": "object",
                "properties": {
                    "customer_id": { "type": "string", "description": "Account ID without dashes" },
                    "adgroup_id": { "type": ["string", "null"], "description": "Filter by ad group ID" },
                    "campaign_id": { "type": ["string", "null"], "description": "Filter by campaign ID" },
                    "ad_type": { "type": ["string", "null"], "description": "Filter by ad type" },
                    "status": { "type": ["string", "null"], "description": "ENABLED | PAUSED" },
                    "limit": { "type": "integer", "default": 50, "description": "Max results (default 50)" }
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

    fn rsa_row() -> Value {
        json!({
            "adGroupAd": { "status": "ENABLED", "ad": {
                "id": "42", "type": "RESPONSIVE_SEARCH_AD",
                "finalUrls": ["https://example.com/"],
                "responsiveSearchAd": {
                    "headlines": [ { "text": "H1" }, { "text": "" }, { "text": "H2" } ],
                    "descriptions": [ { "text": "D1" } ],
                    "path1": "promo", "path2": ""
                }
            }},
            "adGroup": { "id": "55", "name": "AG" },
            "campaign": { "id": "9", "name": "C" }
        })
    }

    fn video_row() -> Value {
        json!({
            "adGroupAd": { "status": "PAUSED", "ad": { "id": "43", "type": "VIDEO_AD" } },
            "adGroup": { "id": "55", "name": "AG" },
            "campaign": { "id": "9", "name": "C" }
        })
    }

    fn ctx_with(rows: Vec<Value>) -> (Context, Arc<Stub>) {
        let stub = Arc::new(Stub {
            body: json!([{ "results": rows }]),
            last_query: Mutex::new(String::new()),
        });
        (Context::new(stub.clone()), stub)
    }

    #[test]
    fn shape_rsa_and_not_rsa() {
        let (c, _) = ctx_with(vec![rsa_row(), video_row()]);
        let out = handler(&c, &json!({"customer_id": "1-23"})).unwrap();
        assert_eq!(out["customer_id"], "123");
        assert_eq!(out["total"], 2);
        assert_eq!(out["truncated"], false);
        let rsa = &out["ads"][0];
        assert_eq!(rsa["ad_id"], "42");
        assert_eq!(rsa["ad_type"], "RESPONSIVE_SEARCH_AD");
        assert_eq!(rsa["status"], "ENABLED");
        assert_eq!(rsa["campaign_id"], "9");
        assert_eq!(rsa["adgroup_id"], "55");
        assert_eq!(rsa["final_urls"], json!(["https://example.com/"]));
        assert_eq!(rsa["headlines"], json!(["H1", "H2"])); // "" filtered out
        assert_eq!(rsa["descriptions"], json!(["D1"]));
        assert_eq!(rsa["path1"], "promo");
        assert!(rsa.get("path2").is_none()); // empty → key missing
        let vid = &out["ads"][1];
        assert_eq!(vid["ad_type"], "VIDEO_AD");
        assert_eq!(vid["final_urls"], json!([]));
        assert!(vid.get("headlines").is_none());
    }

    #[test]
    fn filters_and_limit_in_the_query_and_truncated() {
        let (c, stub) = ctx_with(vec![rsa_row(), video_row()]);
        let out = handler(
            &c,
            &json!({"customer_id": "1", "adgroup_id": "55", "campaign_id": "9",
                    "ad_type": "video_ad", "status": " paused ", "limit": 1}),
        )
        .unwrap();
        assert_eq!(out["total"], 1);
        assert_eq!(out["truncated"], true); // 2 rows > limit 1
        let q = stub.last_query.lock().unwrap().clone();
        assert!(q.contains("AND ad_group.id = 55"));
        assert!(q.contains("AND campaign.id = 9"));
        assert!(q.contains("AND ad_group_ad.ad.type = 'VIDEO_AD'"));
        assert!(q.contains("AND ad_group_ad.status = 'PAUSED'"));
        assert!(q.ends_with("LIMIT 2")); // limit + 1
    }

    #[test]
    fn limit_clamp() {
        let (c, stub) = ctx_with(vec![]);
        handler(&c, &json!({"customer_id": "1", "limit": 999999})).unwrap();
        assert!(stub.last_query.lock().unwrap().ends_with("LIMIT 10001"));
        handler(&c, &json!({"customer_id": "1", "limit": 0})).unwrap();
        assert!(stub.last_query.lock().unwrap().ends_with("LIMIT 2"));
    }
}
