//! `gads_generate_keyword_ideas` — keyword ideas from the Keyword Planner
//! (KeywordPlanIdeaService.generate_keyword_ideas); it follows `forecast.rs` for the
//! geo/language/network helpers (default market from the context, network GOOGLE_SEARCH).

use activemind_utils::Error;
use serde_json::{json, Value};

use crate::gaql;
use crate::metrics::{i64_of, micros_to_decimal, quantize2_f64};

use super::forecast;
use activemind_utils::tool::Tool;

use crate::AdsContext;

/// Like `normalize_keywords` of `forecast.rs`, but with no error on an empty list
/// (keywords are optional here: the url alone can be enough).
/// Trims, drops empty entries, caps at 20 (practical limit of the seed).
fn normalize_keywords_opt(v: &Value) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    if let Some(items) = v.as_array() {
        for kw in items {
            let kw = kw.as_str().unwrap_or("").trim();
            if !kw.is_empty() {
                out.push(kw.to_string());
            }
        }
    }
    out.truncate(20);
    out
}

/// Trims the optional url; an empty string counts as missing.
fn normalize_url_opt(v: &Value) -> Option<String> {
    v.as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Picks EXACTLY one of `keywordSeed`/`urlSeed`/`keywordAndUrlSeed` depending on
/// which arguments are present; neither -> Err.
fn build_seed(keywords: &[String], url: &Option<String>) -> Result<Value, Error> {
    match (keywords.is_empty(), url) {
        (false, Some(u)) => Ok(json!({
            "keywordAndUrlSeed": { "url": u, "keywords": keywords }
        })),
        (false, None) => Ok(json!({ "keywordSeed": { "keywords": keywords } })),
        (true, Some(u)) => Ok(json!({ "urlSeed": { "url": u } })),
        (true, None) => Err(Error::invalid(
            "at least one of keywords or url is required",
        )),
    }
}

/// An optional REST field: `Value::Null`/missing -> `Value::Null` in the output
/// (never the zero default — a row here is an idea, not a historical
/// metric: missing is genuinely unknown).
fn opt_i64(v: &Value) -> Value {
    match v {
        Value::Null => Value::Null,
        other => Value::from(i64_of(other)),
    }
}

fn opt_bid_currency(v: &Value) -> Value {
    match v {
        Value::Null => Value::Null,
        other => Value::from(quantize2_f64(micros_to_decimal(i64_of(other)))),
    }
}

/// Row mapping: `text, avg_monthly_searches, competition,
/// competition_index, low_top_of_page_bid, high_top_of_page_bid`.
fn idea_to_row(item: &Value) -> Value {
    let metrics = &item["keywordIdeaMetrics"];
    let competition = match metrics["competition"].as_str() {
        Some(name) if !name.is_empty() => name,
        _ => "UNSPECIFIED",
    };
    json!({
        "text": item["text"].as_str().unwrap_or(""),
        "avg_monthly_searches": i64_of(&metrics["avgMonthlySearches"]),
        "competition": competition,
        "competition_index": opt_i64(&metrics["competitionIndex"]),
        "low_top_of_page_bid": opt_bid_currency(&metrics["lowTopOfPageBidMicros"]),
        "high_top_of_page_bid": opt_bid_currency(&metrics["highTopOfPageBidMicros"]),
    })
}

fn generate_keyword_ideas_handler<C: AdsContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    let customer_id = gaql::clean_customer_id(args["customer_id"].as_str().unwrap_or(""));
    if customer_id.is_empty() {
        return Err(Error::invalid("missing customer_id"));
    }

    let keywords = normalize_keywords_opt(&args["keywords"]);
    let url = normalize_url_opt(&args["url"]);
    let seed = build_seed(&keywords, &url)?;

    let network = forecast::validate_network(args["network"].as_str().unwrap_or("GOOGLE_SEARCH"))?;
    let market = ctx.market();
    let language_id = forecast::language_from_args(&args["language_id"], market.language_id);
    let geo_ids = forecast::geo_ids_from_args(&args["geo_ids"], &market.geo_target_ids);
    let geo_rns = forecast::geo_resource_names(&geo_ids)?;

    let limit = args["limit"].as_i64().unwrap_or(200).clamp(1, 1000);

    // No geo target = all locations, no language = all languages.
    let mut body = json!({
        "keywordPlanNetwork": network,
        "includeAdultKeywords": false,
        "pageSize": limit,
    });
    if !geo_rns.is_empty() {
        body["geoTargetConstants"] = json!(geo_rns);
    }
    if let Some(id) = &language_id {
        body["language"] = json!(forecast::language_constant(id)?);
    }
    if let (Some(body_obj), Some(seed_obj)) = (body.as_object_mut(), seed.as_object()) {
        for (k, v) in seed_obj {
            body_obj.insert(k.clone(), v.clone());
        }
    }

    let response = ctx.ads().post(
        &format!("customers/{customer_id}:generateKeywordIdeas"),
        &body,
    )?;

    let rows: Vec<Value> = response["results"]
        .as_array()
        .map(|rs| rs.iter().map(idea_to_row).collect())
        .unwrap_or_default();

    Ok(json!({
        "total": rows.len(),
        "rows": rows,
        "seed": seed,
    }))
}

pub fn tools<C: AdsContext>() -> Vec<Tool<C>> {
    vec![Tool {
        name: "gads_generate_keyword_ideas",
        description: "Keyword ideas from the Keyword Planner starting from seed keywords and/or a URL, with monthly volume, competition and top-of-page CPC range. Read-only.",
        input_schema: || {
            json!({
                "type": "object",
                "properties": {
                    "customer_id": { "type": "string", "description": "Account ID without dashes" },
                    "keywords": { "type": ["array", "null"], "items": { "type": "string" }, "description": "Seed keywords (max 20)" },
                    "url": { "type": ["string", "null"], "description": "Seed URL (product/category page)" },
                    "geo_ids": { "type": ["array", "null"], "items": { "type": "string" }, "description": "Geo target constant IDs, e.g. [\"2840\"] (default: the host's market, otherwise all locations)" },
                    "language_id": { "type": "string", "description": "Language constant ID, e.g. 1000 (default: the host's market, otherwise all languages)" },
                    "network": { "type": "string", "default": "GOOGLE_SEARCH", "description": "GOOGLE_SEARCH | GOOGLE_SEARCH_AND_PARTNERS" },
                    "limit": { "type": "integer", "default": 200, "description": "Maximum number of ideas (1-1000)" }
                },
                "required": ["customer_id"]
            })
        },
        handler: generate_keyword_ideas_handler,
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
        response: Value,
        calls: Mutex<Vec<(String, Value)>>,
    }

    impl Stub {
        fn new(response: Value) -> Arc<Self> {
            Arc::new(Self {
                response,
                calls: Mutex::new(Vec::new()),
            })
        }
    }

    impl AdsTransport for Stub {
        fn search_stream(&self, _c: &str, _g: &str) -> Result<Value, Error> {
            unimplemented!()
        }
        fn post(&self, p: &str, b: &Value) -> Result<Value, Error> {
            self.calls.lock().unwrap().push((p.to_string(), b.clone()));
            Ok(self.response.clone())
        }
        fn get(&self, _p: &str) -> Result<Value, Error> {
            unimplemented!()
        }
    }

    fn ctx(stub: &Arc<Stub>) -> Context {
        let mut c = Context::new(stub.clone());
        // A host that declares its market: the tool falls back on it.
        c.market.geo_target_ids = vec!["2380".to_string()];
        c.market.language_id = Some("1004".to_string());
        c
    }

    #[test]
    fn without_a_market_all_locations_and_languages() {
        let stub = Stub::new(json!({}));
        let c = Context::new(stub.clone());
        generate_keyword_ideas_handler(&c, &json!({ "customer_id": "1", "keywords": ["a"] }))
            .unwrap();
        let calls = stub.calls.lock().unwrap();
        assert!(calls[0].1.get("language").is_none());
        assert!(calls[0].1.get("geoTargetConstants").is_none());
    }

    #[test]
    fn seed_keywords_only() {
        let stub = Stub::new(json!({}));
        let c = ctx(&stub);
        let out = generate_keyword_ideas_handler(
            &c,
            &json!({ "customer_id": "1234567890", "keywords": ["trail shoes", " "] }),
        )
        .unwrap();

        let calls = stub.calls.lock().unwrap();
        let (path, body) = &calls[0];
        assert_eq!(path, "customers/1234567890:generateKeywordIdeas");
        assert_eq!(
            body,
            &json!({
                "keywordSeed": { "keywords": ["trail shoes"] },
                "language": "languageConstants/1004",
                "geoTargetConstants": ["geoTargetConstants/2380"],
                "keywordPlanNetwork": "GOOGLE_SEARCH",
                "includeAdultKeywords": false,
                "pageSize": 200
            })
        );
        assert_eq!(
            out["seed"],
            json!({ "keywordSeed": { "keywords": ["trail shoes"] } })
        );
    }

    #[test]
    fn seed_url_only() {
        let stub = Stub::new(json!({}));
        let c = ctx(&stub);
        generate_keyword_ideas_handler(
            &c,
            &json!({ "customer_id": "1234567890", "url": "https://example.com/shoes" }),
        )
        .unwrap();

        let calls = stub.calls.lock().unwrap();
        let (_path, body) = &calls[0];
        assert_eq!(
            body["urlSeed"],
            json!({ "url": "https://example.com/shoes" })
        );
        assert!(body.get("keywordSeed").is_none());
        assert!(body.get("keywordAndUrlSeed").is_none());
    }

    #[test]
    fn seed_keywords_and_url() {
        let stub = Stub::new(json!({}));
        let c = ctx(&stub);
        generate_keyword_ideas_handler(
            &c,
            &json!({ "customer_id": "1234567890", "keywords": ["trail shoes"],
                     "url": "https://example.com/shoes" }),
        )
        .unwrap();

        let calls = stub.calls.lock().unwrap();
        let (_path, body) = &calls[0];
        assert_eq!(
            body["keywordAndUrlSeed"],
            json!({ "url": "https://example.com/shoes", "keywords": ["trail shoes"] })
        );
    }

    #[test]
    fn no_seed_error() {
        let stub = Stub::new(json!({}));
        let c = ctx(&stub);
        let err = generate_keyword_ideas_handler(&c, &json!({ "customer_id": "1234567890" }))
            .unwrap_err();
        assert_eq!(err, "at least one of keywords or url is required");
    }

    #[test]
    fn mapping_response() {
        let stub = Stub::new(json!({ "results": [
            { "text": "trail shoes", "keywordIdeaMetrics": {
                "avgMonthlySearches": "1300", "competition": "MEDIUM",
                "competitionIndex": "45", "lowTopOfPageBidMicros": "350000",
                "highTopOfPageBidMicros": "1200000" } }
        ] }));
        let c = ctx(&stub);
        let out = generate_keyword_ideas_handler(
            &c,
            &json!({ "customer_id": "1234567890", "keywords": ["trail shoes"] }),
        )
        .unwrap();

        assert_eq!(out["total"], 1);
        let row = &out["rows"][0];
        assert_eq!(row["text"], "trail shoes");
        assert_eq!(row["avg_monthly_searches"], 1300);
        assert_eq!(row["competition"], "MEDIUM");
        assert_eq!(row["competition_index"], 45);
        assert_eq!(row["low_top_of_page_bid"], 0.35);
        assert_eq!(row["high_top_of_page_bid"], 1.2);
    }

    #[test]
    fn limit_over_1000_clamped() {
        let stub = Stub::new(json!({}));
        let c = ctx(&stub);
        generate_keyword_ideas_handler(
            &c,
            &json!({ "customer_id": "1234567890", "keywords": ["kw"], "limit": 5000 }),
        )
        .unwrap();

        let calls = stub.calls.lock().unwrap();
        let (_path, body) = &calls[0];
        assert_eq!(body["pageSize"], 1000);
    }
}
