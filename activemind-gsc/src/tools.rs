//! `gsc_*` family — Google Search Console reads.
//!
//! The reference is the behaviour of the Search Console APIs; outputs are
//! designed for LLM consumption — flattened rows `{dimension: value, clicks,
//! impressions, ctr, position}`, siteUrl percent-encoded internally.
//!
//! Read-only by construction: the transport ([`crate::GscRest`]) mints tokens
//! restricted to `webmasters.readonly`. The few GSC writes (sitemap submit) are
//! out of scope here.

use activemind_utils::Error;
use chrono::{Days, NaiveDate};
use serde_json::{json, Value};

use activemind_utils::tool::Tool;

use crate::{percent_encode_site, GscContext, GscTransport};

/// Defensive cap on search analytics rows (the requested `row_limit` is still
/// passed to the API: this is only the server-side ceiling).
const MAX_QUERY_ROWS: u64 = 1000;
const DEFAULT_QUERY_ROWS: u64 = 50;
/// Default and maximum `days` window (GSC keeps ~16 months of data).
const DEFAULT_DAYS: u64 = 28;
const MAX_DAYS: u64 = 480;
/// Search Console data arrives with a ~2 day delay: the window derived from
/// `days` ends 2 days ago so that empty days are not included.
const DATA_LAG_DAYS: u64 = 2;

const SEARCH_TYPES: [&str; 6] = ["web", "image", "video", "news", "discover", "googleNews"];
const FILTER_OPERATORS: [&str; 6] = [
    "contains",
    "equals",
    "notContains",
    "notEquals",
    "includingRegex",
    "excludingRegex",
];

/// `site_url` from the args: the exact URL of the GSC property, verbatim.
fn site_url(args: &Value) -> Result<String, Error> {
    let raw = args["site_url"].as_str().unwrap_or_default().trim();
    if raw.is_empty() {
        return Err(Error::invalid(
            "missing site_url: use the exact URL of the GSC property \
                    (e.g. sc-domain:example.com or https://www.example.com/)"
                .to_string(),
        ));
    }
    Ok(raw.to_string())
}

/// Webmasters API path for a property: `sites/{siteUrl encoded}/{suffix}`.
fn site_path(site: &str, suffix: &str) -> String {
    format!("sites/{}/{suffix}", percent_encode_site(site))
}

/// List of strings from an array arg; `default` when absent.
fn string_list(args: &Value, key: &str, default: &[&str]) -> Vec<String> {
    args[key].as_array().map_or_else(
        || default.iter().map(ToString::to_string).collect(),
        |arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        },
    )
}

fn parse_iso_date(value: &str, label: &str) -> Result<NaiveDate, Error> {
    NaiveDate::parse_from_str(value.trim(), "%Y-%m-%d").map_err(|_| {
        Error::invalid(format!(
            "invalid {label}: '{value}'. Expected format 'YYYY-MM-DD'."
        ))
    })
}

/// Date range of the report: explicit `start_date`+`end_date` win over `days`;
/// with `days` the window ends `DATA_LAG_DAYS` days ago.
fn resolve_dates(args: &Value, today: NaiveDate) -> Result<(String, String), Error> {
    let start = args["start_date"].as_str();
    let end = args["end_date"].as_str();
    if start.is_some() || end.is_some() {
        let (Some(s), Some(e)) = (start, end) else {
            return Err(Error::invalid(
                "start_date and end_date must be provided together \
                        (or neither, using days)."
                    .to_string(),
            ));
        };
        let start = parse_iso_date(s, "start_date")?;
        let end = parse_iso_date(e, "end_date")?;
        if start > end {
            return Err(Error::invalid(format!(
                "start_date ({start}) must be <= end_date ({end})."
            )));
        }
        return Ok((start.to_string(), end.to_string()));
    }
    let days = args["days"]
        .as_u64()
        .unwrap_or(DEFAULT_DAYS)
        .clamp(1, MAX_DAYS);
    let end = today - Days::new(DATA_LAG_DAYS);
    let start = end - Days::new(days - 1);
    Ok((start.to_string(), end.to_string()))
}

/// int64 integers of the Webmasters wire format (strings) → JSON numbers.
fn int_value(v: &Value) -> Value {
    match v {
        Value::String(s) => s.parse::<i64>().map_or_else(|_| v.clone(), |i| json!(i)),
        _ => v.clone(),
    }
}

/// searchAnalytics rows → flat objects `{dim: key, metrics}`.
fn flatten_query_rows(resp: &Value, dims: &[String]) -> Vec<Value> {
    resp["rows"]
        .as_array()
        .map(|rows| {
            rows.iter()
                .map(|row| {
                    let mut obj = serde_json::Map::new();
                    let keys = row["keys"].as_array();
                    for (i, name) in dims.iter().enumerate() {
                        let v = keys
                            .and_then(|a| a.get(i))
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        obj.insert(name.clone(), json!(v));
                    }
                    for field in ["clicks", "impressions", "ctr", "position"] {
                        obj.insert(field.to_string(), row[field].clone());
                    }
                    Value::Object(obj)
                })
                .collect()
        })
        .unwrap_or_default()
}

// ---------------------------------------------------------------- handlers

fn list_sites_impl(t: &dyn GscTransport) -> Result<Value, Error> {
    let resp = t.api_get("sites")?;
    let mut sites: Vec<Value> = resp["siteEntry"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .map(|s| {
                    json!({
                        "site_url": s["siteUrl"].as_str().unwrap_or_default(),
                        "permission_level": s["permissionLevel"].as_str().unwrap_or_default(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    sites.sort_by(|a, b| a["site_url"].as_str().cmp(&b["site_url"].as_str()));
    Ok(json!({
        "site_count": sites.len(),
        "sites": sites,
    }))
}

pub fn query_search_analytics_impl(
    t: &dyn GscTransport,
    args: &Value,
    today: NaiveDate,
) -> Result<Value, Error> {
    let site = site_url(args)?;
    let dimensions = string_list(args, "dimensions", &["query"]);
    let (start, end) = resolve_dates(args, today)?;
    let limit = args["row_limit"]
        .as_u64()
        .unwrap_or(DEFAULT_QUERY_ROWS)
        .clamp(1, MAX_QUERY_ROWS);

    let mut body = json!({
        "startDate": start,
        "endDate": end,
        "dimensions": dimensions,
        "rowLimit": limit,
    });
    if let Some(st) = args["search_type"].as_str() {
        if !SEARCH_TYPES.contains(&st) {
            return Err(Error::invalid(format!(
                "invalid search_type: '{st}'. Allowed values: {}",
                SEARCH_TYPES.join(", ")
            )));
        }
        body["type"] = json!(st);
    }
    if let (Some(dim), Some(expr)) = (
        args["filter_dimension"].as_str(),
        args["filter_expression"].as_str(),
    ) {
        let op = args["filter_operator"].as_str().unwrap_or("contains");
        if !FILTER_OPERATORS.contains(&op) {
            return Err(Error::invalid(format!(
                "invalid filter_operator: '{op}'. Allowed values: {}",
                FILTER_OPERATORS.join(", ")
            )));
        }
        body["dimensionFilterGroups"] = json!([{
            "filters": [{"dimension": dim, "operator": op, "expression": expr}]
        }]);
    }

    let resp = t.api_post(&site_path(&site, "searchAnalytics/query"), &body)?;
    let rows = flatten_query_rows(&resp, &dimensions);
    Ok(json!({
        "site_url": site,
        "start_date": body["startDate"],
        "end_date": body["endDate"],
        "row_count": rows.len(),
        "rows": rows,
    }))
}

fn list_sitemaps_impl(t: &dyn GscTransport, args: &Value) -> Result<Value, Error> {
    let site = site_url(args)?;
    let resp = t.api_get(&site_path(&site, "sitemaps"))?;
    let sitemaps: Vec<Value> = resp["sitemap"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .map(|s| {
                    let contents: Vec<Value> = s["contents"]
                        .as_array()
                        .map(|cs| {
                            cs.iter()
                                .map(|c| {
                                    json!({
                                        "type": c["type"].as_str().unwrap_or_default(),
                                        "submitted": int_value(&c["submitted"]),
                                        "indexed": int_value(&c["indexed"]),
                                    })
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    json!({
                        "path": s["path"].as_str().unwrap_or_default(),
                        "type": s["type"].as_str().unwrap_or_default(),
                        "last_submitted": s["lastSubmitted"].as_str().unwrap_or_default(),
                        "last_downloaded": s["lastDownloaded"].as_str().unwrap_or_default(),
                        "is_pending": s["isPending"].as_bool(),
                        "is_index": s["isSitemapsIndex"].as_bool(),
                        "errors": int_value(&s["errors"]),
                        "warnings": int_value(&s["warnings"]),
                        "contents": contents,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(json!({
        "site_url": site,
        "sitemap_count": sitemaps.len(),
        "sitemaps": sitemaps,
    }))
}

fn inspect_url_impl(t: &dyn GscTransport, args: &Value) -> Result<Value, Error> {
    let site = site_url(args)?;
    let url = args["inspection_url"].as_str().unwrap_or_default().trim();
    if url.is_empty() {
        return Err(Error::invalid(
            "missing inspection_url: the full URL of the page to inspect".to_string(),
        ));
    }
    let mut body = json!({"inspectionUrl": url, "siteUrl": site});
    if let Some(lang) = args["language_code"].as_str() {
        body["languageCode"] = json!(lang);
    }
    let resp = t.inspect(&body)?;
    let result = &resp["inspectionResult"];
    let idx = &result["indexStatusResult"];
    Ok(json!({
        "inspection_url": url,
        "site_url": site,
        "verdict": idx["verdict"],
        "coverage_state": idx["coverageState"],
        "robots_txt_state": idx["robotsTxtState"],
        "indexing_state": idx["indexingState"],
        "page_fetch_state": idx["pageFetchState"],
        "last_crawl_time": idx["lastCrawlTime"],
        "crawled_as": idx["crawledAs"],
        "google_canonical": idx["googleCanonical"],
        "user_canonical": idx["userCanonical"],
        "referring_urls": idx["referringUrls"],
        "sitemaps": idx["sitemap"],
        "mobile_usability_verdict": result["mobileUsabilityResult"]["verdict"],
        "rich_results_verdict": result["richResultsResult"]["verdict"],
        "result_link": result["inspectionResultLink"],
    }))
}

// ---------------------------------------------------------------- wiring

fn sites_handler<C: GscContext>(ctx: &C, _args: &Value) -> Result<Value, Error> {
    list_sites_impl(ctx.gsc()?)
}

fn query_handler<C: GscContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    query_search_analytics_impl(ctx.gsc()?, args, ctx.today())
}

fn sitemaps_handler<C: GscContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    list_sitemaps_impl(ctx.gsc()?, args)
}

fn inspect_handler<C: GscContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    inspect_url_impl(ctx.gsc()?, args)
}

fn site_url_schema() -> Value {
    json!({
        "type": "string",
        "description": "Exact URL of the GSC property, verbatim from gsc_list_sites (e.g. sc-domain:example.com or https://www.example.com/)"
    })
}

pub fn tools<C: GscContext>() -> Vec<Tool<C>> {
    vec![
        Tool {
            name: "gsc_list_sites",
            description: "Lists the Search Console properties visible to the credentials, with their permission level. Starting point to resolve a site name → site_url (to be passed verbatim to the other gsc_* tools). Returns: site_count, sites[]: {site_url, permission_level}.",
            input_schema: || json!({"type": "object", "properties": {}}),
            handler: sites_handler,
            cap: None,
            row_sink: None,
        },
        Tool {
            name: "gsc_query_search_analytics",
            description: "Search Console report (search analytics): clicks, impressions, ctr and average position by dimension. Dimensions: query, page, country, device, date, searchAppearance (can be combined). Period: days (default 28, window ending 2 days ago because of the GSC data lag) or explicit start_date/end_date. Optional simple filter on one dimension. Rows sorted by clicks DESC by the API. Returns: site_url, start_date, end_date, row_count, rows[]: {<dimensions>, clicks, impressions, ctr, position}.",
            input_schema: || {
                json!({
                    "type": "object",
                    "properties": {
                        "site_url": site_url_schema(),
                        "dimensions": {
                            "type": "array", "items": {"type": "string"}, "default": ["query"],
                            "description": "GSC dimensions: query | page | country | device | date | searchAppearance"
                        },
                        "days": {"type": "integer", "default": 28, "description": "Days in the window (max 480), ending 2 days ago; ignored when start_date/end_date are set"},
                        "start_date": {"type": "string", "description": "YYYY-MM-DD (together with end_date)"},
                        "end_date": {"type": "string", "description": "YYYY-MM-DD (together with start_date)"},
                        "search_type": {"type": "string", "description": "web (default) | image | video | news | discover | googleNews"},
                        "row_limit": {"type": "integer", "default": 50, "description": "Max rows (cap 1000)"},
                        "filter_dimension": {"type": "string", "description": "Dimension to filter on (with filter_expression)"},
                        "filter_operator": {"type": "string", "default": "contains", "description": "contains | equals | notContains | notEquals | includingRegex | excludingRegex"},
                        "filter_expression": {"type": "string", "description": "Filter value/expression"}
                    },
                    "required": ["site_url"]
                })
            },
            handler: query_handler,
            cap: None,
            row_sink: None,
        },
        Tool {
            name: "gsc_list_sitemaps",
            description: "Lists the sitemaps submitted for a Search Console property: status, errors, warnings and submitted/indexed counts by content type. Returns: site_url, sitemap_count, sitemaps[]: {path, type, last_submitted, last_downloaded, is_pending, is_index, errors, warnings, contents[]}.",
            input_schema: || {
                json!({
                    "type": "object",
                    "properties": {"site_url": site_url_schema()},
                    "required": ["site_url"]
                })
            },
            handler: sitemaps_handler,
            cap: None,
            row_sink: None,
        },
        Tool {
            name: "gsc_inspect_url",
            description: "Inspects a URL in the Google index (URL Inspection API): indexing verdict, coverage state, robots.txt state, last crawl, Google-selected vs declared canonical, sitemaps and referring URLs, mobile usability and rich results verdicts. API quota of 2000 inspections/day per property: use it for single URLs, never in a loop. Returns: verdict, coverage_state, robots_txt_state, indexing_state, page_fetch_state, last_crawl_time, crawled_as, google_canonical, user_canonical, referring_urls, sitemaps, mobile_usability_verdict, rich_results_verdict, result_link.",
            input_schema: || {
                json!({
                    "type": "object",
                    "properties": {
                        "site_url": site_url_schema(),
                        "inspection_url": {"type": "string", "description": "Full URL of the page to inspect (must belong to the property)"},
                        "language_code": {"type": "string", "description": "Language of the messages (BCP-47, e.g. it; default en)"}
                    },
                    "required": ["site_url", "inspection_url"]
                })
            },
            handler: inspect_handler,
            cap: None,
            row_sink: None,
        },
    ]
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;

    use super::*;

    struct Stub {
        responses: Mutex<VecDeque<Result<Value, Error>>>,
        calls: Mutex<Vec<(String, String, Option<Value>)>>,
    }

    impl Stub {
        fn new(responses: Vec<Result<Value, Error>>) -> Self {
            Self {
                responses: Mutex::new(responses.into()),
                calls: Mutex::new(Vec::new()),
            }
        }
        fn next(&self) -> Result<Value, Error> {
            self.responses
                .lock()
                .unwrap()
                .pop_front()
                .expect("stub: unexpected response")
        }
        fn calls(&self) -> Vec<(String, String, Option<Value>)> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl GscTransport for Stub {
        fn api_get(&self, path: &str) -> Result<Value, Error> {
            self.calls
                .lock()
                .unwrap()
                .push(("GET".into(), path.to_string(), None));
            self.next()
        }
        fn api_post(&self, path: &str, body: &Value) -> Result<Value, Error> {
            self.calls
                .lock()
                .unwrap()
                .push(("POST".into(), path.to_string(), Some(body.clone())));
            self.next()
        }
        fn inspect(&self, body: &Value) -> Result<Value, Error> {
            self.calls
                .lock()
                .unwrap()
                .push(("INSPECT".into(), String::new(), Some(body.clone())));
            self.next()
        }
    }

    fn today() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 8, 27).unwrap()
    }

    // Fixtures shaped like the API responses (invented values).
    #[test]
    fn list_sites_flattens_and_sorts() {
        let stub = Stub::new(vec![Ok(json!({
            "siteEntry": [
                {"siteUrl": "sc-domain:example.org", "permissionLevel": "siteFullUser"},
                {"siteUrl": "sc-domain:example.com", "permissionLevel": "siteOwner"},
            ]
        }))]);
        let out = list_sites_impl(&stub).unwrap();
        assert_eq!(out["site_count"], 2);
        assert_eq!(out["sites"][0]["site_url"], "sc-domain:example.com");
        assert_eq!(out["sites"][0]["permission_level"], "siteOwner");
        assert_eq!(stub.calls()[0].1, "sites");
    }

    #[test]
    fn query_default_28_days_and_flattening() {
        let stub = Stub::new(vec![Ok(json!({
            "rows": [
                {"keys": ["acme books"], "clicks": 1200.0, "impressions": 34000.0,
                 "ctr": 0.0353, "position": 1.4},
            ]
        }))]);
        let args = json!({"site_url": "sc-domain:example.com"});
        let out = query_search_analytics_impl(&stub, &args, today()).unwrap();
        assert_eq!(out["start_date"], "2026-07-29");
        assert_eq!(out["end_date"], "2026-08-25");
        assert_eq!(out["row_count"], 1);
        assert_eq!(out["rows"][0]["query"], "acme books");
        assert_eq!(out["rows"][0]["clicks"], 1200.0);
        assert_eq!(out["rows"][0]["ctr"], 0.0353);

        let calls = stub.calls();
        assert_eq!(
            calls[0].1,
            "sites/sc-domain%3Aexample.com/searchAnalytics/query"
        );
        let body = calls[0].2.as_ref().unwrap();
        assert_eq!(body["startDate"], "2026-07-29");
        assert_eq!(body["endDate"], "2026-08-25");
        assert_eq!(body["dimensions"][0], "query");
        assert_eq!(body["rowLimit"], 50);
        assert!(body.get("type").is_none());
    }

    #[test]
    fn query_filter_search_type_and_date_explicit() {
        let stub = Stub::new(vec![Ok(json!({"rows": []}))]);
        let args = json!({
            "site_url": "https://www.example.com/",
            "dimensions": ["page", "device"],
            "start_date": "2026-08-01",
            "end_date": "2026-08-10",
            "search_type": "discover",
            "row_limit": 5000,
            "filter_dimension": "country",
            "filter_expression": "ita",
        });
        let out = query_search_analytics_impl(&stub, &args, today()).unwrap();
        assert_eq!(out["row_count"], 0);
        let body = stub.calls()[0].2.clone().unwrap();
        assert_eq!(body["startDate"], "2026-08-01");
        assert_eq!(body["endDate"], "2026-08-10");
        assert_eq!(body["type"], "discover");
        assert_eq!(body["rowLimit"], 1000, "clamped to the cap");
        let filter = &body["dimensionFilterGroups"][0]["filters"][0];
        assert_eq!(filter["dimension"], "country");
        assert_eq!(filter["operator"], "contains");
        assert_eq!(filter["expression"], "ita");
    }

    #[test]
    fn query_single_date_error() {
        let stub = Stub::new(vec![]);
        let args = json!({"site_url": "sc-domain:example.com", "start_date": "2026-08-01"});
        let err = query_search_analytics_impl(&stub, &args, today()).unwrap_err();
        assert!(err.message.contains("together"), "{err}");
    }

    #[test]
    fn query_date_malformed_or_reversed_error() {
        let stub = Stub::new(vec![]);
        let args = json!({"site_url": "sc-domain:example.com",
                          "start_date": "01/08/2026", "end_date": "2026-08-10"});
        let err = query_search_analytics_impl(&stub, &args, today()).unwrap_err();
        assert!(err.message.contains("YYYY-MM-DD"), "{err}");

        let args = json!({"site_url": "sc-domain:example.com",
                          "start_date": "2026-08-10", "end_date": "2026-08-01"});
        let err = query_search_analytics_impl(&stub, &args, today()).unwrap_err();
        assert!(err.message.contains("<="), "{err}");
    }

    #[test]
    fn query_search_type_invalid_error() {
        let stub = Stub::new(vec![]);
        let args = json!({"site_url": "sc-domain:example.com", "search_type": "shopping"});
        let err = query_search_analytics_impl(&stub, &args, today()).unwrap_err();
        assert!(err.message.contains("invalid search_type"), "{err}");
    }

    #[test]
    fn sitemaps_flatten_with_int64_string() {
        let stub = Stub::new(vec![Ok(json!({
            "sitemap": [{
                "path": "https://www.example.com/sitemap.xml",
                "type": "sitemap",
                "lastSubmitted": "2026-08-01T00:00:00.000Z",
                "lastDownloaded": "2026-08-26T04:11:00.000Z",
                "isPending": false,
                "isSitemapsIndex": true,
                "errors": "0",
                "warnings": "3",
                "contents": [{"type": "web", "submitted": "45210", "indexed": "39800"}],
            }]
        }))]);
        let out = list_sitemaps_impl(&stub, &json!({"site_url": "sc-domain:example.com"})).unwrap();
        assert_eq!(out["sitemap_count"], 1);
        let s = &out["sitemaps"][0];
        assert_eq!(s["errors"], 0);
        assert_eq!(s["warnings"], 3);
        assert_eq!(s["is_index"], true);
        assert_eq!(s["contents"][0]["submitted"], 45210);
        assert_eq!(s["contents"][0]["indexed"], 39800);
        assert_eq!(stub.calls()[0].1, "sites/sc-domain%3Aexample.com/sitemaps");
    }

    #[test]
    fn inspect_shape_and_body() {
        let stub = Stub::new(vec![Ok(json!({
            "inspectionResult": {
                "inspectionResultLink": "https://search.google.com/search-console/inspect?...",
                "indexStatusResult": {
                    "verdict": "PASS",
                    "coverageState": "Submitted and indexed",
                    "robotsTxtState": "ALLOWED",
                    "indexingState": "INDEXING_ALLOWED",
                    "lastCrawlTime": "2026-08-25T09:00:00Z",
                    "pageFetchState": "SUCCESSFUL",
                    "googleCanonical": "https://www.example.com/books/x",
                    "userCanonical": "https://www.example.com/books/x",
                    "referringUrls": ["https://www.example.com/books/"],
                    "sitemap": ["https://www.example.com/sitemap.xml"],
                    "crawledAs": "MOBILE",
                },
                "mobileUsabilityResult": {"verdict": "PASS"},
            }
        }))]);
        let args = json!({
            "site_url": "sc-domain:example.com",
            "inspection_url": "https://www.example.com/books/x",
            "language_code": "it",
        });
        let out = inspect_url_impl(&stub, &args).unwrap();
        assert_eq!(out["verdict"], "PASS");
        assert_eq!(out["coverage_state"], "Submitted and indexed");
        assert_eq!(out["google_canonical"], out["user_canonical"]);
        assert_eq!(out["mobile_usability_verdict"], "PASS");
        assert!(out["rich_results_verdict"].is_null());

        let body = stub.calls()[0].2.clone().unwrap();
        assert_eq!(body["inspectionUrl"], "https://www.example.com/books/x");
        assert_eq!(body["siteUrl"], "sc-domain:example.com");
        assert_eq!(body["languageCode"], "it");
    }

    #[test]
    fn site_url_missing_error() {
        let stub = Stub::new(vec![]);
        let err = list_sitemaps_impl(&stub, &json!({})).unwrap_err();
        assert!(err.message.contains("missing site_url"), "{err}");
        let err =
            inspect_url_impl(&stub, &json!({"site_url": "sc-domain:example.com"})).unwrap_err();
        assert!(err.message.contains("missing inspection_url"), "{err}");
    }

    #[test]
    fn query_days_explicit() {
        let stub = Stub::new(vec![Ok(json!({"rows": []}))]);
        let args = json!({"site_url": "sc-domain:example.com", "days": 7});
        query_search_analytics_impl(&stub, &args, today()).unwrap();
        let body = stub.calls()[0].2.clone().unwrap();
        assert_eq!(body["startDate"], "2026-08-19");
        assert_eq!(body["endDate"], "2026-08-25");
    }
}
