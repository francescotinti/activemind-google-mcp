//! `gads_forecast_keywords` + `gads_forecast_campaign` (KeywordPlanIdeaService). Built on
//! `ctx.ads().post`: no searchStream; the request goes out as a lowerCamelCase REST body and the
//! REST response is mapped to the output object.

use crate::gaql;
use crate::metrics::{i64_of, micros_to_decimal, quantize2_f64};
use activemind_utils::Error;
use serde_json::{json, Value};

use activemind_utils::tool::Tool;

use crate::AdsContext;

/// Validates the network; the error message format is kept for output compatibility. `pub(crate)`:
/// reused by `keyword_ideas.rs`.
pub(crate) fn validate_network(value: &str) -> Result<String, Error> {
    let norm = value.trim().to_uppercase();
    if norm == "GOOGLE_SEARCH" || norm == "GOOGLE_SEARCH_AND_PARTNERS" {
        Ok(norm)
    } else {
        Err(Error::invalid(format!(
            "invalid network: '{value}'. Allowed values: \
             ['GOOGLE_SEARCH', 'GOOGLE_SEARCH_AND_PARTNERS']"
        )))
    }
}

/// Normalizes keywords: trim, drop empty ones, error on an empty list.
fn normalize_keywords(v: &Value) -> Result<Vec<String>, Error> {
    let mut out: Vec<String> = Vec::new();
    if let Some(items) = v.as_array() {
        for kw in items {
            let kw = kw.as_str().unwrap_or("").trim();
            if !kw.is_empty() {
                out.push(kw.to_string());
            }
        }
    }
    if out.is_empty() {
        return Err(Error::invalid("keywords must not be empty."));
    }
    Ok(out)
}

/// Parses an integer; the error message format is kept for output compatibility.
fn py_int(raw: &str) -> Result<i64, Error> {
    raw.trim()
        .parse::<i64>()
        .map_err(|_| Error::invalid(format!("invalid literal for int() with base 10: '{raw}'")))
}

/// The given list, or the host's default geo ids when it is missing or empty (no default = all
/// locations). `pub(crate)`: reused by `keyword_ideas.rs`.
pub(crate) fn geo_ids_from_args(v: &Value, default: &[String]) -> Vec<String> {
    match v.as_array() {
        Some(items) if !items.is_empty() => items
            .iter()
            .map(|g| match g {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            })
            .collect(),
        _ => default.to_vec(),
    }
}

/// Builds the `geoTargetConstants/{id}` resource names. `pub(crate)`: reused by `keyword_ideas.rs`.
pub(crate) fn geo_resource_names(geo_ids: &[String]) -> Result<Vec<String>, Error> {
    geo_ids
        .iter()
        .map(|g| py_int(g).map(|n| format!("geoTargetConstants/{n}")))
        .collect()
}

/// Builds the `languageConstants/{id}` resource name. `pub(crate)`: reused by `keyword_ideas.rs`.
pub(crate) fn language_constant(language_id: &str) -> Result<String, Error> {
    py_int(language_id).map(|n| format!("languageConstants/{n}"))
}

/// The `language_id` argument, or the host's default language (no default = all languages).
/// `pub(crate)`: reused by `keyword_ideas.rs`.
pub(crate) fn language_from_args(v: &Value, default: Option<String>) -> Option<String> {
    v.as_str().map(str::to_string).or(default)
}

use activemind_utils::pyish::round2_f64;

// ── Historical metrics ────────────────────────────────────────────────────

/// Maps a camelCase REST result to the historical-metrics object.
///
/// With `keyword_metrics` missing, the output carries the proto defaults: avg=0,
/// competition="UNSPECIFIED", index=0, bid 0.0.
fn historical_to_dict(result: &Value) -> Value {
    let metrics = &result["keywordMetrics"];
    let competition = match metrics["competition"].as_str() {
        Some(name) if !name.is_empty() => name,
        _ => "UNSPECIFIED",
    };
    let low = i64_of(&metrics["lowTopOfPageBidMicros"]);
    let high = i64_of(&metrics["highTopOfPageBidMicros"]);
    json!({
        "keyword": result["text"].as_str().unwrap_or(""),
        "avg_monthly_searches": i64_of(&metrics["avgMonthlySearches"]),
        "competition": competition,
        "competition_index": i64_of(&metrics["competitionIndex"]),
        "top_of_page_bid_low": quantize2_f64(micros_to_decimal(low)),
        "top_of_page_bid_high": quantize2_f64(micros_to_decimal(high)),
    })
}

fn forecast_keywords_handler<C: AdsContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    let customer_id = gaql::clean_customer_id(args["customer_id"].as_str().unwrap_or(""));
    if customer_id.is_empty() {
        return Err(Error::invalid("missing customer_id"));
    }
    let keywords = normalize_keywords(&args["keywords"])?;
    let network = validate_network(args["network"].as_str().unwrap_or("GOOGLE_SEARCH"))?;
    let market = ctx.market();
    let language_id = language_from_args(&args["language_id"], market.language_id);
    let geo_ids = geo_ids_from_args(&args["geo_target_ids"], &market.geo_target_ids);
    let geo_rns = geo_resource_names(&geo_ids)?;

    // GenerateKeywordHistoricalMetricsRequest → lowerCamelCase; the proto's customer_id lives in
    // the REST path. No geo target = all locations, no language = all languages.
    let mut body = json!({
        "keywords": keywords,
        "keywordPlanNetwork": network,
    });
    if !geo_rns.is_empty() {
        body["geoTargetConstants"] = json!(geo_rns);
    }
    if let Some(id) = &language_id {
        body["language"] = json!(language_constant(id)?);
    }
    let response = ctx.ads().post(
        &format!("customers/{customer_id}:generateKeywordHistoricalMetrics"),
        &body,
    )?;

    let out: Vec<Value> = response["results"]
        .as_array()
        .map(|rs| rs.iter().map(historical_to_dict).collect())
        .unwrap_or_default();

    Ok(json!({
        "customer_id": customer_id,
        "geo_target_ids": geo_ids,
        "language_id": language_id,
        "network": network,
        "total": out.len(),
        "keywords": out,
    }))
}

// ── Campaign-level forecast (v24: KeywordPlanIdeaService) ──────────────────

fn forecast_campaign_handler<C: AdsContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    let customer_id = gaql::clean_customer_id(args["customer_id"].as_str().unwrap_or(""));
    if customer_id.is_empty() {
        return Err(Error::invalid("missing customer_id"));
    }
    let plan_keywords = normalize_keywords(&args["plan_keywords"])?;
    let market = ctx.market();
    let geo_ids = geo_ids_from_args(&args["plan_geo_ids"], &market.geo_target_ids);
    let max_cpc = match &args["plan_max_cpc_micros"] {
        Value::Null => 1_000_000,
        v => i64_of(v),
    };
    if max_cpc <= 0 {
        return Err(Error::invalid("plan_max_cpc_micros must be > 0."));
    }
    let language_id = language_from_args(&args["language_id"], market.language_id);
    let currency_code = args["currency_code"]
        .as_str()
        .map(str::to_string)
        .or(market.currency_code);
    let geo_rns = geo_resource_names(&geo_ids)?;
    let language_rns: Vec<String> = match &language_id {
        Some(id) => vec![language_constant(id)?],
        None => Vec::new(),
    };

    // v24: an explicit forecast_period is required (empty → INVALID_STRING_DATE). Window: 30 days
    // from tomorrow, so the totals are "monthly estimates".
    let period_start = ctx.today() + chrono::Duration::days(1);
    let period_end = period_start + chrono::Duration::days(30);

    // In-memory CampaignToForecast: one ad group, BROAD keywords (bid ONLY in the
    // CampaignBiddingStrategy).
    let kw_infos: Vec<Value> = plan_keywords
        .iter()
        .map(|kw| json!({ "text": kw, "matchType": "BROAD" }))
        .collect();
    // No currency = the account currency; no language or geo target = all of them.
    let mut body = json!({
        "forecastPeriod": {
            "startDate": period_start.format("%Y-%m-%d").to_string(),
            "endDate": period_end.format("%Y-%m-%d").to_string(),
        },
        "campaign": {
            "biddingStrategy": {
                "manualCpcBiddingStrategy": { "maxCpcBidMicros": max_cpc.to_string() }
            },
            "adGroups": [{ "keywords": kw_infos }],
        },
    });
    if let Some(code) = &currency_code {
        body["currencyCode"] = json!(code);
    }
    if !language_rns.is_empty() {
        body["campaign"]["languageConstants"] = json!(language_rns);
    }
    if !geo_rns.is_empty() {
        body["campaign"]["geoTargetConstants"] = json!(geo_rns);
    }
    let response = ctx.ads().post(
        &format!("customers/{customer_id}:generateKeywordForecastMetrics"),
        &body,
    )?;

    // Guard against silent zeros: checks that `campaign_forecast_metrics` is set. In REST a
    // set-but-empty field arrives as an object (even `{}`); missing = not set.
    let Some(metrics) = response
        .get("campaignForecastMetrics")
        .filter(|m| m.is_object())
    else {
        return Err(Error::upstream(
            "generate_keyword_forecast_metrics responded without \
             campaign_forecast_metrics: possible API drift or a plan that cannot be \
             forecast — do NOT read this as a zero forecast.",
        ));
    };

    let clicks = metrics["clicks"].as_f64().unwrap_or(0.0);
    let cost = micros_to_decimal(i64_of(&metrics["costMicros"]));
    let avg_cpc = micros_to_decimal(i64_of(&metrics["averageCpcMicros"]));
    let conversions = metrics["conversions"].as_f64().unwrap_or(0.0);
    let avg_cpa = micros_to_decimal(i64_of(&metrics["averageCpaMicros"]));

    Ok(json!({
        "customer_id": customer_id,
        "plan_geo_ids": geo_ids,
        "language_id": language_id,
        "plan_max_cpc_micros": max_cpc,
        "currency_code": currency_code,
        "totals": {
            "forecast_clicks": round2_f64(clicks),
            "forecast_impressions": Value::Null,
            "forecast_ctr": Value::Null,
            "forecast_cost": quantize2_f64(cost),
            "forecast_avg_cpc": quantize2_f64(avg_cpc),
            "forecast_conversions": round2_f64(conversions),
            "forecast_avg_cpa": quantize2_f64(avg_cpa),
        },
        "total_keywords": plan_keywords.len(),
        "keywords": [],
        "api_note": "impressions and CTR were removed from the forecast in Google Ads API v24 \
                     (KeywordForecastMetrics); the fields stay None for \
                     schema backward compatibility. New: forecast_avg_cpa.",
        "note": "Per-keyword breakdown not available \
                 (generate_keyword_forecast_metrics returns only \
                 campaign-level aggregate metrics).",
    }))
}

pub fn tools<C: AdsContext>() -> Vec<Tool<C>> {
    vec![
        Tool {
            name: "gads_forecast_keywords",
            description: "Estimates historical volumes and CPC for a set of candidate keywords via KeywordPlanIdeaService.generate_keyword_historical_metrics. Per keyword: avg_monthly_searches, competition (LOW|MEDIUM|HIGH), top_of_page_bid_low/high. Without geo_target_ids / language_id the host's default market applies; with none configured, all locations and all languages. Default network GOOGLE_SEARCH.",
            input_schema: || {
                json!({
                    "type": "object",
                    "properties": {
                        "customer_id": { "type": "string", "description": "Account ID without dashes" },
                        "keywords": { "type": "array", "items": { "type": "string" }, "description": "Keywords to estimate (max ~700)" },
                        "geo_target_ids": { "type": ["array", "null"], "items": { "type": "string" }, "description": "Geo target constant IDs, e.g. [\"2840\"] (default: the host's market, otherwise all locations)" },
                        "language_id": { "type": "string", "description": "Language constant ID, e.g. 1000 (default: the host's market, otherwise all languages)" },
                        "network": { "type": "string", "default": "GOOGLE_SEARCH", "description": "GOOGLE_SEARCH | GOOGLE_SEARCH_AND_PARTNERS" }
                    },
                    "required": ["customer_id", "keywords"]
                })
            },
            handler: forecast_keywords_handler,
            cap: None,
            row_sink: None,
        },
        Tool {
            name: "gads_forecast_campaign",
            description: "Aggregate forecast (clicks, cost, avg_cpc, conversions, avg_cpa) for a campaign-level keyword plan via KeywordPlanIdeaService.generate_keyword_forecast_metrics (in-memory CampaignToForecast, BROAD keywords, 30-day window starting tomorrow). NOTE v24: forecast_impressions/forecast_ctr are always null; per-keyword breakdown is not available.",
            input_schema: || {
                json!({
                    "type": "object",
                    "properties": {
                        "customer_id": { "type": "string", "description": "Account ID without dashes" },
                        "plan_keywords": { "type": "array", "items": { "type": "string" }, "description": "Plan keywords (BROAD match)" },
                        "plan_geo_ids": { "type": ["array", "null"], "items": { "type": "string" }, "description": "Geo target constant IDs, e.g. [\"2840\"] (default: the host's market, otherwise all locations)" },
                        "plan_max_cpc_micros": { "type": "integer", "default": 1000000, "description": "Max CPC in micros (default 1.0 in the forecast currency)" },
                        "language_id": { "type": "string", "description": "Language constant ID, e.g. 1000 (default: the host's market, otherwise all languages)" },
                        "currency_code": { "type": "string", "description": "ISO currency code (default: the host's market, otherwise the account currency)" }
                    },
                    "required": ["customer_id", "plan_keywords"]
                })
            },
            handler: forecast_campaign_handler,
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
        // ctx.today is fixed by the test context.
        c.today = Arc::new(|| chrono::NaiveDate::from_ymd_opt(2026, 8, 18).unwrap());
        // A host that declares its market: the tools fall back on it.
        c.market = crate::Market {
            country: Some("IT".to_string()),
            geo_target_ids: vec!["2380".to_string()],
            language_id: Some("1004".to_string()),
            currency_code: Some("EUR".to_string()),
        };
        c
    }

    #[test]
    fn without_a_market_nothing_is_targeted_by_default() {
        let stub = Stub::new(json!({ "campaignForecastMetrics": {} }));
        let mut c = ctx(&stub);
        c.market = crate::Market::default();
        let out = forecast_campaign_handler(
            &c,
            &json!({ "customer_id": "1234567890", "plan_keywords": ["kw one"] }),
        )
        .unwrap();
        forecast_keywords_handler(&c, &json!({ "customer_id": "1", "keywords": ["a"] })).unwrap();

        let calls = stub.calls.lock().unwrap();
        let campaign_body = &calls[0].1;
        assert!(campaign_body.get("currencyCode").is_none());
        assert!(campaign_body["campaign"].get("languageConstants").is_none());
        assert!(campaign_body["campaign"]
            .get("geoTargetConstants")
            .is_none());
        assert_eq!(out["plan_geo_ids"], json!([]));
        assert_eq!(out["language_id"], Value::Null);
        assert_eq!(out["currency_code"], Value::Null);
        let keywords_body = &calls[1].1;
        assert!(keywords_body.get("language").is_none());
        assert!(keywords_body.get("geoTargetConstants").is_none());
    }

    #[test]
    fn keywords_body_rest_and_output() {
        let stub = Stub::new(json!({ "results": [
            { "text": "running shoes", "keywordMetrics": {
                "avgMonthlySearches": "12100", "competition": "HIGH",
                "competitionIndex": "83", "lowTopOfPageBidMicros": "310000",
                "highTopOfPageBidMicros": "1250000" } },
            { "text": "rare keyword" },
        ] }));
        let c = ctx(&stub);
        let out = forecast_keywords_handler(
            &c,
            &json!({ "customer_id": "123-4567890", "keywords": [" running shoes ", "", "rare keyword"] }),
        )
        .unwrap();

        let calls = stub.calls.lock().unwrap();
        let (path, body) = &calls[0];
        assert_eq!(
            path,
            "customers/1234567890:generateKeywordHistoricalMetrics"
        );
        assert_eq!(body["keywords"], json!(["running shoes", "rare keyword"]));
        assert_eq!(
            body["geoTargetConstants"],
            json!(["geoTargetConstants/2380"])
        );
        assert_eq!(body["language"], "languageConstants/1004");
        assert_eq!(body["keywordPlanNetwork"], "GOOGLE_SEARCH");

        assert_eq!(out["customer_id"], "1234567890");
        assert_eq!(out["geo_target_ids"], json!(["2380"]));
        assert_eq!(out["language_id"], "1004");
        assert_eq!(out["network"], "GOOGLE_SEARCH");
        assert_eq!(out["total"], 2);
        let kw = &out["keywords"][0];
        assert_eq!(kw["keyword"], "running shoes");
        assert_eq!(kw["avg_monthly_searches"], 12100);
        assert_eq!(kw["competition"], "HIGH");
        assert_eq!(kw["competition_index"], 83);
        assert_eq!(kw["top_of_page_bid_low"], 0.31);
        assert_eq!(kw["top_of_page_bid_high"], 1.25);
        // missing metrics → proto defaults
        let rara = &out["keywords"][1];
        assert_eq!(rara["avg_monthly_searches"], 0);
        assert_eq!(rara["competition"], "UNSPECIFIED");
        assert_eq!(rara["competition_index"], 0);
        assert_eq!(rara["top_of_page_bid_low"], 0.0);
        // key order of the output object
        let keys: Vec<&String> = kw.as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            [
                "keyword",
                "avg_monthly_searches",
                "competition",
                "competition_index",
                "top_of_page_bid_low",
                "top_of_page_bid_high"
            ]
        );
    }

    #[test]
    fn keywords_validations() {
        let stub = Stub::new(json!({}));
        let c = ctx(&stub);
        assert_eq!(
            forecast_keywords_handler(&c, &json!({ "customer_id": "1", "keywords": ["  "] }))
                .unwrap_err(),
            "keywords must not be empty."
        );
        let err = forecast_keywords_handler(
            &c,
            &json!({ "customer_id": "1", "keywords": ["a"], "network": "DISPLAY" }),
        )
        .unwrap_err();
        assert_eq!(
            err,
            "invalid network: 'DISPLAY'. Allowed values: \
             ['GOOGLE_SEARCH', 'GOOGLE_SEARCH_AND_PARTNERS']"
        );
        let err = forecast_keywords_handler(
            &c,
            &json!({ "customer_id": "1", "keywords": ["a"], "geo_target_ids": ["IT"] }),
        )
        .unwrap_err();
        assert_eq!(err, "invalid literal for int() with base 10: 'IT'");
    }

    #[test]
    fn campaign_body_rest_and_forecast_period() {
        let stub = Stub::new(json!({ "campaignForecastMetrics": {
            "clicks": 1234.5678, "costMicros": "2500000",
            "averageCpcMicros": "1850000", "conversions": 12.345,
            "averageCpaMicros": "18500000" } }));
        let c = ctx(&stub);
        let out = forecast_campaign_handler(
            &c,
            &json!({ "customer_id": "1234567890",
                     "plan_keywords": ["kw one", "kw two"],
                     "plan_geo_ids": ["2380", "2276"] }),
        )
        .unwrap();

        let calls = stub.calls.lock().unwrap();
        let (path, body) = &calls[0];
        assert_eq!(path, "customers/1234567890:generateKeywordForecastMetrics");
        assert_eq!(body["currencyCode"], "EUR");
        // fixed today → tomorrow + 30 days
        assert_eq!(body["forecastPeriod"]["startDate"], "2026-08-19");
        assert_eq!(body["forecastPeriod"]["endDate"], "2026-09-18");
        let campaign = &body["campaign"];
        assert_eq!(
            campaign["languageConstants"],
            json!(["languageConstants/1004"])
        );
        assert_eq!(
            campaign["geoTargetConstants"],
            json!(["geoTargetConstants/2380", "geoTargetConstants/2276"])
        );
        assert_eq!(
            campaign["biddingStrategy"]["manualCpcBiddingStrategy"]["maxCpcBidMicros"],
            "1000000"
        );
        assert_eq!(
            campaign["adGroups"][0]["keywords"],
            json!([{ "text": "kw one", "matchType": "BROAD" },
                   { "text": "kw two", "matchType": "BROAD" }])
        );

        assert_eq!(out["plan_geo_ids"], json!(["2380", "2276"]));
        assert_eq!(out["plan_max_cpc_micros"], 1_000_000);
        assert_eq!(out["totals"]["forecast_clicks"], 1234.57);
        assert_eq!(out["totals"]["forecast_impressions"], Value::Null);
        assert_eq!(out["totals"]["forecast_ctr"], Value::Null);
        assert_eq!(out["totals"]["forecast_cost"], 2.5);
        assert_eq!(out["totals"]["forecast_avg_cpc"], 1.85);
        // 12.345 rounds to 12.35 at 2 decimals: the double 12.345 is 12.34500000000000063…, ABOVE
        // the midpoint; rounding acts on the true binary value (from_f64_retain, not the lossy
        // from_f64).
        assert_eq!(out["totals"]["forecast_conversions"], 12.35);
        assert_eq!(out["totals"]["forecast_avg_cpa"], 18.5);
        assert_eq!(out["total_keywords"], 2);
        assert_eq!(out["keywords"], json!([]));
        assert!(out["api_note"]
            .as_str()
            .unwrap()
            .contains("forecast_avg_cpa"));
        let keys: Vec<&String> = out["totals"].as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            [
                "forecast_clicks",
                "forecast_impressions",
                "forecast_ctr",
                "forecast_cost",
                "forecast_avg_cpc",
                "forecast_conversions",
                "forecast_avg_cpa"
            ]
        );
    }

    #[test]
    fn campaign_guard_anti_silent_zero() {
        let stub = Stub::new(json!({}));
        let c = ctx(&stub);
        let err =
            forecast_campaign_handler(&c, &json!({ "customer_id": "1", "plan_keywords": ["kw"] }))
                .unwrap_err();
        assert!(err.message.contains("campaign_forecast_metrics"));
        assert!(err.message.contains("do NOT read this as a zero forecast"));
    }

    #[test]
    fn campaign_metrics_empty_but_present_ok() {
        // An empty message still counts as set: `{}` does NOT trigger the guard.
        let stub = Stub::new(json!({ "campaignForecastMetrics": {} }));
        let c = ctx(&stub);
        let out =
            forecast_campaign_handler(&c, &json!({ "customer_id": "1", "plan_keywords": ["kw"] }))
                .unwrap();
        assert_eq!(out["totals"]["forecast_clicks"], 0.0);
        assert_eq!(out["totals"]["forecast_cost"], 0.0);
    }

    #[test]
    fn campaign_max_cpc_validated() {
        let stub = Stub::new(json!({}));
        let c = ctx(&stub);
        let err = forecast_campaign_handler(
            &c,
            &json!({ "customer_id": "1", "plan_keywords": ["kw"],
                     "plan_max_cpc_micros": 0 }),
        )
        .unwrap_err();
        assert_eq!(err, "plan_max_cpc_micros must be > 0.");
    }
}
