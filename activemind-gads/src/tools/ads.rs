//! `gads_get_ad_performance` (`compact` defaults to false; `limit` defaults to
//! 100 unless the host sets a row cap; `include_asset_performance=true` →
//! enrichment through `asset_performance.rs`).

use crate::dates::{DateDefaults, DateWindow};
use crate::gaql;
use crate::metrics::{base_metrics_from_rest, i64_of};
use crate::transport::results_from_chunks;
use activemind_utils::Error;
use serde_json::{json, Map, Value};

use activemind_utils::tool::{RowSink, Tool};

use crate::AdsContext;

/// Formats RSA assets: pinned/performance UNSPECIFIED or absent → null.
fn format_rsa_assets(assets: &Value) -> Value {
    let Some(items) = assets.as_array() else {
        return json!([]);
    };
    Value::Array(
        items
            .iter()
            .map(|asset| {
                let enum_or_null = |v: &Value| match v.as_str() {
                    Some("UNSPECIFIED") | None => Value::Null,
                    Some(name) => json!(name),
                };
                json!({
                    "text": asset["text"].as_str().unwrap_or(""),
                    "pinned_to": enum_or_null(&asset["pinnedField"]),
                    "performance": enum_or_null(&asset["assetPerformanceLabel"]),
                })
            })
            .collect(),
    )
}

fn format_ad(row: &Value, compact: bool, include_assets: bool) -> Value {
    let ad = &row["adGroupAd"]["ad"];
    // proto rename: field `type_` → json_name "type"
    let ad_type = ad["type"].as_str().unwrap_or("");
    let ad_id = i64_of(&ad["id"]).to_string();
    let campaign_id = i64_of(&row["campaign"]["id"]).to_string();
    let status = row["adGroupAd"]["status"].as_str().unwrap_or("");

    let mut result = Map::new();
    if compact {
        result.insert("id".into(), json!(ad_id));
        result.insert("type".into(), json!(ad_type));
        result.insert("cid".into(), json!(campaign_id));
        result.insert(
            "ag".into(),
            json!(row["adGroup"]["name"].as_str().unwrap_or("")),
        );
        result.insert("status".into(), json!(status));
    } else {
        result.insert("ad_id".into(), json!(ad_id));
        result.insert("ad_type".into(), json!(ad_type));
        result.insert(
            "campaign_name".into(),
            json!(row["campaign"]["name"].as_str().unwrap_or("")),
        );
        result.insert("campaign_id".into(), json!(campaign_id));
        result.insert(
            "ad_group_name".into(),
            json!(row["adGroup"]["name"].as_str().unwrap_or("")),
        );
        result.insert("status".into(), json!(status));
        result.insert(
            "final_urls".into(),
            ad["finalUrls"]
                .as_array()
                .cloned()
                .map(Value::Array)
                .unwrap_or(json!([])),
        );
    }

    if include_assets {
        if ad_type == "RESPONSIVE_SEARCH_AD" {
            let rsa = &ad["responsiveSearchAd"];
            result.insert("headlines".into(), format_rsa_assets(&rsa["headlines"]));
            result.insert(
                "descriptions".into(),
                format_rsa_assets(&rsa["descriptions"]),
            );
        } else if !compact {
            result.insert("headlines".into(), json!([]));
            result.insert("descriptions".into(), json!([]));
        }
    }

    for (key, val) in base_metrics_from_rest(&row["metrics"], compact) {
        result.insert(key.into(), val);
    }
    Value::Object(result)
}

/// Campaign name lookup built from the rows.
fn campaign_lookup(rows: &[Value]) -> Value {
    let mut campaigns = Map::new();
    for row in rows {
        if row.get("campaign").is_some() {
            let cid = i64_of(&row["campaign"]["id"]).to_string();
            campaigns
                .entry(cid)
                .or_insert_with(|| json!(row["campaign"]["name"].as_str().unwrap_or("")));
        }
    }
    json!({ "campaigns": campaigns })
}

fn handler<C: AdsContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    let window = DateWindow::from_args(args, &DateDefaults::Preset("LAST_30_DAYS"), ctx.today())?;
    let date_clause = window.gaql_clause();
    let date_label = window.label;
    let status = gaql::validate_campaign_status_filter(args["campaign_status"].as_str())?;
    let customer_id = gaql::clean_customer_id(args["customer_id"].as_str().unwrap_or(""));
    if customer_id.is_empty() {
        return Err(Error::invalid("missing customer_id"));
    }
    let status_clause = ctx.campaign_status_clause(status.as_deref());
    let compact = args["compact"].as_bool().unwrap_or(false);
    let include_assets = args["include_assets"].as_bool().unwrap_or(true);
    let limit = args["limit"].as_u64().unwrap_or(100); // tool default; a host row cap replaces it

    let mut gaql_query = format!(
        "SELECT ad_group_ad.ad.id, ad_group_ad.ad.type, \
         ad_group_ad.ad.responsive_search_ad.headlines, \
         ad_group_ad.ad.responsive_search_ad.descriptions, ad_group_ad.status, \
         ad_group_ad.ad.final_urls, ad_group.name, campaign.name, campaign.id, \
         metrics.impressions, metrics.clicks, metrics.cost_micros, \
         metrics.conversions, metrics.conversions_value \
         FROM ad_group_ad WHERE segments.date {date_clause} \
         AND {status_clause} AND ad_group_ad.status != 'REMOVED'"
    );
    if let Some(cid_filter) = args["campaign_id"].as_str() {
        let cid_filter = cid_filter.replace('-', "");
        let cid_filter = cid_filter.trim();
        if !cid_filter.is_empty() {
            let cid_filter = gaql::numeric_id(cid_filter, "campaign_id")?;
            gaql_query.push_str(&format!(" AND campaign.id = {cid_filter}"));
        }
    }
    gaql_query.push_str(&format!(" ORDER BY metrics.impressions DESC LIMIT {limit}"));

    let rows = results_from_chunks(&ctx.ads().search_stream(&customer_id, &gaql_query)?)?;

    let mut result = Map::new();
    result.insert("customer_id".into(), json!(customer_id));
    result.insert("date_range".into(), json!(date_label));
    if compact {
        result.insert("lookup".into(), campaign_lookup(&rows));
    }
    result.insert(
        "ads".into(),
        Value::Array(
            rows.iter()
                .map(|r| format_ad(r, compact, include_assets))
                .collect(),
        ),
    );
    let mut payload = Value::Object(result);
    if args["include_asset_performance"].as_bool().unwrap_or(false) {
        super::asset_performance::enrich_ads_with_asset_performance(
            ctx.ads(),
            &customer_id,
            &mut payload,
        )?;
    }
    Ok(payload)
}

pub fn tools<C: AdsContext>() -> Vec<Tool<C>> {
    vec![Tool {
        name: "gads_get_ad_performance",
        description: "Ad performance with RSA asset detail (headlines/descriptions with pinning and performance rating). Optional campaign_id filter; ORDER BY impressions DESC with limit (the host may apply a default when it is omitted). compact=true: shortened names + separate campaign lookup. include_assets=false to omit the assets. include_asset_performance=true enriches each RSA with asset_performance from ad_group_ad_asset_view.",
        input_schema: || {
            json!({
                "type": "object",
                "properties": {
                    "customer_id": { "type": "string", "description": "Account ID without dashes" },
                    "date_range": { "type": "string", "default": "LAST_30_DAYS" },
                    "campaign_id": { "type": ["string", "null"] },
                    "campaign_status": { "type": ["string", "null"] },
                    "compact": { "type": "boolean", "default": false },
                    "include_assets": { "type": "boolean", "default": true },
                    "limit": { "type": "integer", "description": "Max ads (the host may apply a default when omitted)" },
                    "start_date": { "type": ["string", "null"], "description": "YYYY-MM-DD" },
                    "end_date": { "type": ["string", "null"], "description": "YYYY-MM-DD" },
                    "include_asset_performance": { "type": "boolean", "default": false }
                },
                "required": ["customer_id"]
            })
        },
        handler,
        cap: None, // a host row cap acts on the default limit
        row_sink: Some(RowSink::export_only("ads", "ad-perf", "ads")),
    }]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::AdsTransport;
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

    fn rsa_row() -> Value {
        json!({
            "adGroupAd": { "status": "ENABLED", "ad": {
                "id": "42", "type": "RESPONSIVE_SEARCH_AD",
                "finalUrls": ["https://example.com/"],
                "responsiveSearchAd": {
                    "headlines": [
                        { "text": "H1", "pinnedField": "HEADLINE_1", "assetPerformanceLabel": "BEST" },
                        { "text": "H2" }
                    ],
                    "descriptions": [ { "text": "D1", "assetPerformanceLabel": "UNSPECIFIED" } ]
                }
            }},
            "adGroup": { "name": "AG" },
            "campaign": { "id": "9", "name": "C" },
            "metrics": { "impressions": "100", "clicks": "10", "costMicros": "2000000",
                          "conversions": 1.0, "conversionsValue": 50.0 }
        })
    }

    fn image_row() -> Value {
        json!({
            "adGroupAd": { "status": "ENABLED", "ad": { "id": "43", "type": "IMAGE_AD" } },
            "adGroup": { "name": "AG" },
            "campaign": { "id": "9", "name": "C" },
            "metrics": { "impressions": "5", "clicks": "0", "costMicros": "0",
                          "conversions": 0.0, "conversionsValue": 0.0 }
        })
    }

    fn ctx(rows: Vec<Value>) -> Context {
        let mut c = Context::new(Arc::new(Stub(json!([{ "results": rows }]))));
        c.today = Arc::new(|| chrono::NaiveDate::from_ymd_opt(2026, 8, 18).unwrap());
        c
    }

    #[test]
    fn rsa_assets_pinning_and_rating() {
        let c = ctx(vec![rsa_row()]);
        let out = handler(&c, &json!({"customer_id": "1"})).unwrap();
        let ad = &out["ads"][0];
        assert_eq!(ad["ad_type"], "RESPONSIVE_SEARCH_AD");
        assert_eq!(ad["final_urls"], json!(["https://example.com/"]));
        assert_eq!(ad["headlines"][0]["pinned_to"], "HEADLINE_1");
        assert_eq!(ad["headlines"][0]["performance"], "BEST");
        assert_eq!(ad["headlines"][1]["pinned_to"], Value::Null);
        assert_eq!(ad["descriptions"][0]["performance"], Value::Null); // UNSPECIFIED
        assert_eq!(ad["cost"], 2.0);
    }

    #[test]
    fn non_rsa_lists_empty_in_full_and_omitted_in_compact() {
        let c = ctx(vec![image_row()]);
        let out = handler(&c, &json!({"customer_id": "1"})).unwrap();
        assert_eq!(out["ads"][0]["headlines"], json!([]));
        assert_eq!(out["ads"][0]["final_urls"], json!([]));
        let out = handler(&c, &json!({"customer_id": "1", "compact": true})).unwrap();
        assert!(out["ads"][0].get("headlines").is_none());
        assert_eq!(out["lookup"]["campaigns"]["9"], "C");
    }

    /// Sequential stub: first response = ads, second = asset view.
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

    #[test]
    fn include_asset_performance_enriches_the_rsa() {
        let asset_view = json!([{ "results": [{
            "adGroupAdAssetView": {
                "adGroupAd": "customers/1/adGroupAds/55~42",
                "fieldType": "HEADLINE", "performanceLabel": "BEST",
            },
            "asset": { "id": "9", "textAsset": { "text": "H1" } },
            "adGroup": { "id": "55", "name": "AG" },
            "campaign": { "id": "9", "name": "C" },
        }] }]);
        let mut c = Context::new(Arc::new(SeqStub(std::sync::Mutex::new(vec![
            json!([{ "results": [rsa_row()] }]),
            asset_view,
        ]))));
        c.today = Arc::new(|| chrono::NaiveDate::from_ymd_opt(2026, 8, 18).unwrap());
        let out = handler(
            &c,
            &json!({"customer_id": "1", "include_asset_performance": true}),
        )
        .unwrap();
        let ap = &out["ads"][0]["asset_performance"];
        assert_eq!(ap["HEADLINE"][0]["performance_label"], "BEST");
        assert_eq!(ap["DESCRIPTION"], json!([]));
    }
}
