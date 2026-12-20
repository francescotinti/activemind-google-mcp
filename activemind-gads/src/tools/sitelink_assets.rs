//! `gads_get_sitelink_assets`.
//!
//! Arguments: `customer_id`, `campaign_status` (default null), `check_urls`
//! (default false), `compact` (default false); no result cap.
//!
//! 4 GAQL queries (customer / campaign / ad group / PMax asset group), run
//! in sequence: the first error propagates and the whole tool fails.
//!
//! Behaviours kept for output compatibility, and notes:
//! - the GAQL sent is the template as written, NOT stripped (leading newline
//!   and indentation included), with `{campaign_status_filter}` replaced;
//! - an empty `description1`/`description2` becomes null; `link_text`
//!   instead stays "" when empty;
//! - `url` = first element of `asset.final_urls` or null; only truthy URLs
//!   (non-empty strings) enter `url_set`, in first-occurrence order, and
//!   `asset_ids` accumulates duplicates too;
//! - `url_checks` is sorted with a STABLE sort on `(status_category == "OK",
//!   url)` (problems first); `errors_only` stays in the insertion order of
//!   `url_set` (built BEFORE the sort);
//! - HTTP check: HEAD with GET fallback on 405, redirects followed, 10s
//!   timeout, TLS verification. Requests run in blocks of 10 threads. Error
//!   classification from reqwest: `is_timeout` → TIMEOUT with the message
//!   "Request timed out", `is_connect` → CONNECTION_ERROR, anything else →
//!   ERROR. The `error` texts are
//!   whatever reqwest reports.

use activemind_utils::Error;
use std::time::Instant;

use crate::gaql;
use crate::transport::results_from_chunks;
use serde_json::{json, Map, Value};

use activemind_utils::tool::Tool;

use crate::AdsContext;

/// Concurrency limit for the HTTP requests.
const MAX_CONCURRENT: usize = 10;
const URL_TIMEOUT_SECONDS: u64 = 10;

// ── GAQL templates (sent as written, NOT stripped) ──

const GAQL_CUSTOMER_SITELINKS: &str = "
    SELECT
        asset.id,
        asset.name,
        asset.sitelink_asset.link_text,
        asset.sitelink_asset.description1,
        asset.sitelink_asset.description2,
        asset.final_urls
    FROM customer_asset
    WHERE customer_asset.field_type = 'SITELINK'
      AND customer_asset.status != 'REMOVED'
";

// NOTE: campaign.status and campaign.serving_status must be in the SELECT
// because the host status clause ({campaign_status_filter}) may reference them.
// Without them the API answers EXPECTED_REFERENCED_FIELD_IN_SELECT_CLAUSE.
const GAQL_CAMPAIGN_SITELINKS: &str = "
    SELECT
        asset.id,
        asset.name,
        asset.sitelink_asset.link_text,
        asset.sitelink_asset.description1,
        asset.sitelink_asset.description2,
        asset.final_urls,
        campaign.id,
        campaign.name,
        campaign.status,
        campaign.serving_status
    FROM campaign_asset
    WHERE campaign_asset.field_type = 'SITELINK'
      AND campaign_asset.status != 'REMOVED'
      AND {campaign_status_filter}
";

const GAQL_ADGROUP_SITELINKS: &str = "
    SELECT
        asset.id,
        asset.name,
        asset.sitelink_asset.link_text,
        asset.sitelink_asset.description1,
        asset.sitelink_asset.description2,
        asset.final_urls,
        campaign.id,
        campaign.name,
        campaign.status,
        ad_group.id,
        ad_group.name,
        ad_group.status
    FROM ad_group_asset
    WHERE ad_group_asset.field_type = 'SITELINK'
      AND ad_group_asset.status != 'REMOVED'
      AND {campaign_status_filter}
      AND ad_group.status != 'REMOVED'
";

const GAQL_ASSET_GROUP_SITELINKS: &str = "
    SELECT
        asset.id,
        asset.name,
        asset.sitelink_asset.link_text,
        asset.sitelink_asset.description1,
        asset.sitelink_asset.description2,
        asset.final_urls,
        campaign.id,
        campaign.name,
        campaign.status,
        campaign.advertising_channel_type,
        asset_group.id,
        asset_group.name
    FROM asset_group_asset
    WHERE asset_group_asset.field_type = 'SITELINK'
      AND asset_group_asset.status != 'REMOVED'
      AND {campaign_status_filter}
      AND campaign.advertising_channel_type = 'PERFORMANCE_MAX'
";

// ── Helpers ──────────────────────────────────────────────────────

use activemind_utils::pyish::id_str;

/// Status category of an HTTP status code.
const fn categorize_status(status_code: u16) -> &'static str {
    match status_code {
        200..=299 => "OK",
        300..=399 => "REDIRECT",
        400..=499 => "CLIENT_ERROR",
        500..=599 => "SERVER_ERROR",
        _ => "UNKNOWN",
    }
}

use activemind_utils::pyish::str_or_null;

/// Formats one sitelink row (fixed key order).
fn format_sitelink(row: &Value, level: &str, compact: bool) -> Value {
    let asset = &row["asset"];
    let url = asset["finalUrls"]
        .as_array()
        .and_then(|urls| urls.first())
        .cloned()
        .unwrap_or(Value::Null);

    let mut entry = Map::new();
    entry.insert("asset_id".into(), json!(id_str(&asset["id"])));
    entry.insert(
        "link_text".into(),
        json!(asset["sitelinkAsset"]["linkText"].as_str().unwrap_or("")),
    );
    entry.insert("url".into(), url);
    entry.insert("level".into(), json!(level));

    if !compact {
        entry.insert(
            "description1".into(),
            str_or_null(&asset["sitelinkAsset"]["description1"]),
        );
        entry.insert(
            "description2".into(),
            str_or_null(&asset["sitelinkAsset"]["description2"]),
        );
    }

    let cid = || json!(id_str(&row["campaign"]["id"]));
    let cname = || json!(row["campaign"]["name"].as_str().unwrap_or(""));
    match level {
        "campaign" => {
            if compact {
                entry.insert("cid".into(), cid());
                entry.insert("c_name".into(), cname());
            } else {
                entry.insert("campaign_id".into(), cid());
                entry.insert("campaign_name".into(), cname());
            }
        }
        "adgroup" => {
            let agid = json!(id_str(&row["adGroup"]["id"]));
            let ag_name = json!(row["adGroup"]["name"].as_str().unwrap_or(""));
            if compact {
                entry.insert("cid".into(), cid());
                entry.insert("c_name".into(), cname());
                entry.insert("agid".into(), agid);
                entry.insert("ag_name".into(), ag_name);
            } else {
                entry.insert("campaign_id".into(), cid());
                entry.insert("campaign_name".into(), cname());
                entry.insert("adgroup_id".into(), agid);
                entry.insert("adgroup_name".into(), ag_name);
            }
        }
        "asset_group" => {
            let agid = json!(id_str(&row["assetGroup"]["id"]));
            let ag_name = json!(row["assetGroup"]["name"].as_str().unwrap_or(""));
            if compact {
                entry.insert("cid".into(), cid());
                entry.insert("c_name".into(), cname());
                entry.insert("agid".into(), agid);
                entry.insert("ag_name".into(), ag_name);
            } else {
                entry.insert("campaign_id".into(), cid());
                entry.insert("campaign_name".into(), cname());
                entry.insert("asset_group_id".into(), agid);
                entry.insert("asset_group_name".into(), ag_name);
            }
        }
        _ => {} // "account": no extra fields
    }

    Value::Object(entry)
}

// ── HTTP check (injectable: tests stub it, never real HTTP) ─────

/// A check returns an object with
/// {status_code, status_category, response_time_ms, error}.
trait UrlCheck: Sync {
    fn check(&self, url: &str) -> Value;
}

struct HttpUrlCheck {
    client: reqwest::blocking::Client,
}

impl HttpUrlCheck {
    fn new() -> Result<Self, Error> {
        // Redirects followed and TLS verified; redirect limit 10 (reqwest default).
        let client = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(URL_TIMEOUT_SECONDS))
            .build()
            .map_err(|e| Error::io(e.to_string()))?;
        Ok(Self { client })
    }
}

fn check_error_entry(category: &str, error: &str, elapsed_ms: i64) -> Value {
    json!({
        "status_code": Value::Null,
        "status_category": category,
        "response_time_ms": elapsed_ms,
        "error": error,
    })
}

impl UrlCheck for HttpUrlCheck {
    fn check(&self, url: &str) -> Value {
        let start = Instant::now();
        let classify = |e: &reqwest::Error, start: &Instant| {
            let elapsed = start.elapsed().as_millis() as i64;
            if e.is_timeout() {
                // Fixed message for timeouts.
                check_error_entry("TIMEOUT", "Request timed out", elapsed)
            } else if e.is_connect() {
                check_error_entry("CONNECTION_ERROR", &e.to_string(), elapsed)
            } else {
                check_error_entry("ERROR", &e.to_string(), elapsed)
            }
        };

        let mut response = match self.client.head(url).send() {
            Ok(r) => r,
            Err(e) => return classify(&e, &start),
        };
        if response.status().as_u16() == 405 {
            response = match self.client.get(url).send() {
                Ok(r) => r,
                Err(e) => return classify(&e, &start),
            };
        }
        let elapsed_ms = start.elapsed().as_millis() as i64;
        let code = response.status().as_u16();
        json!({
            "status_code": code,
            "status_category": categorize_status(code),
            "response_time_ms": elapsed_ms,
            "error": Value::Null,
        })
    }
}

/// Runs the checks preserving the URL order, in blocks of
/// `MAX_CONCURRENT` threads.
fn run_url_checks(checker: &dyn UrlCheck, urls: &[String]) -> Vec<Value> {
    let mut out = Vec::with_capacity(urls.len());
    for chunk in urls.chunks(MAX_CONCURRENT) {
        let results: Vec<Value> = std::thread::scope(|s| {
            let handles: Vec<_> = chunk
                .iter()
                .map(|u| s.spawn(move || checker.check(u)))
                .collect();
            handles
                .into_iter()
                .map(|h| {
                    h.join()
                        .unwrap_or_else(|_| check_error_entry("ERROR", "check panicked", 0))
                })
                .collect()
        });
        out.extend(results);
    }
    out
}

// ── Main tool ────────────────────────────────────────────────────

fn handler<C: AdsContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    run(ctx, args, None)
}

fn run<C: AdsContext>(
    ctx: &C,
    args: &Value,
    checker_override: Option<&dyn UrlCheck>,
) -> Result<Value, Error> {
    // Validation order: campaign_status first.
    let campaign_status = gaql::validate_campaign_status_filter(args["campaign_status"].as_str())?;
    let customer_id = gaql::clean_customer_id(args["customer_id"].as_str().unwrap_or(""));
    if customer_id.is_empty() {
        return Err(Error::invalid("missing customer_id"));
    }
    let check_urls = args["check_urls"].as_bool().unwrap_or(false);
    let compact = args["compact"].as_bool().unwrap_or(false);
    let status_clause = ctx.campaign_status_clause(campaign_status.as_deref());

    // 4 queries in sequence: the first error propagates → Err.
    let query_specs: [(&str, String); 4] = [
        ("account", GAQL_CUSTOMER_SITELINKS.to_string()),
        (
            "campaign",
            GAQL_CAMPAIGN_SITELINKS.replace("{campaign_status_filter}", status_clause),
        ),
        (
            "adgroup",
            GAQL_ADGROUP_SITELINKS.replace("{campaign_status_filter}", status_clause),
        ),
        (
            "asset_group",
            GAQL_ASSET_GROUP_SITELINKS.replace("{campaign_status_filter}", status_clause),
        ),
    ];

    let mut sitelinks: Vec<Value> = Vec::new();
    for (level, gaql_text) in &query_specs {
        let rows = ctx
            .ads()
            .search_stream(&customer_id, gaql_text)
            .and_then(|body| results_from_chunks(&body))?;
        for row in &rows {
            sitelinks.push(format_sitelink(row, level, compact));
        }
    }

    // Collect unique URLs (insertion order, truthy URLs only; asset_ids
    // accumulates duplicates too).
    let mut url_set: Vec<(String, Vec<String>)> = Vec::new();
    for sl in &sitelinks {
        let Some(url) = sl["url"].as_str().filter(|u| !u.is_empty()) else {
            continue;
        };
        let asset_id = sl["asset_id"].as_str().unwrap_or("").to_string();
        match url_set.iter_mut().find(|(u, _)| u == url) {
            Some((_, ids)) => ids.push(asset_id),
            None => url_set.push((url.to_string(), vec![asset_id])),
        }
    }

    let mut result = Map::new();
    result.insert("customer_id".into(), json!(customer_id));
    result.insert("total_sitelinks".into(), json!(sitelinks.len()));
    result.insert("unique_urls".into(), json!(url_set.len()));
    result.insert("sitelinks".into(), Value::Array(sitelinks));

    // Optional HTTP check
    if check_urls && !url_set.is_empty() {
        let default_checker;
        let checker: &dyn UrlCheck = if let Some(c) = checker_override {
            c
        } else {
            default_checker = HttpUrlCheck::new()?;
            &default_checker
        };
        let urls: Vec<String> = url_set.iter().map(|(u, _)| u.clone()).collect();
        let check_results = run_url_checks(checker, &urls);

        let mut url_checks: Vec<Value> = Vec::new();
        let mut errors_only: Vec<Value> = Vec::new();
        for ((url, asset_ids), check) in url_set.iter().zip(check_results) {
            let mut entry = Map::new();
            entry.insert("url".into(), json!(url));
            entry.insert("asset_ids".into(), json!(asset_ids));
            if let Value::Object(check_map) = check {
                for (k, v) in check_map {
                    entry.insert(k, v);
                }
            }
            let entry = Value::Object(entry);
            if entry["status_category"].as_str() != Some("OK") {
                errors_only.push(entry.clone());
            }
            url_checks.push(entry);
        }

        // STABLE sort on (status_category == "OK", url): problems first.
        url_checks.sort_by(|a, b| {
            let ka = (
                a["status_category"].as_str() == Some("OK"),
                a["url"].as_str().unwrap_or(""),
            );
            let kb = (
                b["status_category"].as_str() == Some("OK"),
                b["url"].as_str().unwrap_or(""),
            );
            ka.cmp(&kb)
        });

        result.insert("url_checks".into(), Value::Array(url_checks));
        result.insert("total_errors".into(), json!(errors_only.len()));
        result.insert("errors_only".into(), Value::Array(errors_only));
    } else if check_urls {
        result.insert("url_checks".into(), json!([]));
        result.insert("total_errors".into(), json!(0));
        result.insert("errors_only".into(), json!([]));
    }

    Ok(Value::Object(result))
}

pub fn tools<C: AdsContext>() -> Vec<Tool<C>> {
    vec![Tool {
        name: "gads_get_sitelink_assets",
        description: "Reads sitelink assets at 4 levels (account, campaign, ad group, PMax asset group), with an optional URL check. Returns all active sitelinks with text, URL, descriptions and link level. With check_urls=true runs an HTTP check on every unique URL (HEAD with GET fallback). campaign_status: ENABLED (active only) | ENABLED_AND_PAUSED (active + paused, default). compact: when true, shortens field names (cid/c_name/agid/ag_name). Returns JSON with the sitelink list, the unique URLs and the HTTP check results (if check_urls=true) with errors highlighted.",
        input_schema: || {
            json!({
                "type": "object",
                "properties": {
                    "customer_id": { "type": "string", "description": "Account ID without dashes, e.g. 1234567890" },
                    "campaign_status": { "type": ["string", "null"] },
                    "check_urls": { "type": "boolean", "default": false },
                    "compact": { "type": "boolean", "default": false }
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

    /// Sequential stub: one response (or error) per call, records the GAQL queries.
    struct SeqStub(Vec<Result<Value, Error>>, AtomicUsize, Mutex<Vec<String>>);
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

    fn ctx(responses: Vec<Result<Value, Error>>) -> (Context, Arc<SeqStub>) {
        let stub = Arc::new(SeqStub(responses, AtomicUsize::new(0), Mutex::new(vec![])));
        let c = Context::new(stub.clone());
        (c, stub)
    }

    fn chunks(rows: Vec<Value>) -> Value {
        json!([{ "results": rows }])
    }

    fn asset(id: &str, text: &str, d1: Option<&str>, d2: Option<&str>, urls: &[&str]) -> Value {
        let mut sl = json!({ "linkText": text });
        if let Some(d) = d1 {
            sl["description1"] = json!(d);
        }
        if let Some(d) = d2 {
            sl["description2"] = json!(d);
        }
        let mut a = json!({ "id": id, "sitelinkAsset": sl });
        if !urls.is_empty() {
            a["finalUrls"] = json!(urls);
        }
        a
    }

    /// Stub checker: maps url → check result.
    struct StubCheck(Vec<(String, Value)>);
    impl UrlCheck for StubCheck {
        fn check(&self, url: &str) -> Value {
            self.0.iter().find(|(u, _)| u == url).map_or_else(
                || check_error_entry("ERROR", "url not stubbed", 1),
                |(_, v)| v.clone(),
            )
        }
    }

    fn ok_check(code: u16, ms: i64) -> Value {
        json!({
            "status_code": code,
            "status_category": categorize_status(code),
            "response_time_ms": ms,
            "error": Value::Null,
        })
    }

    #[test]
    fn shape_complete_not_compact() {
        // account: full descriptions + url; campaign: description "" → null,
        // no url; adgroup and asset_group: one sitelink each.
        let account = chunks(vec![json!({
            "asset": asset("10", "Company info", Some("History"), Some("Team"), &["https://a/about"]),
        })]);
        let campaign = chunks(vec![json!({
            "asset": asset("11", "Offers", Some(""), None, &[]),
            "campaign": { "id": "100", "name": "Search Brand", "status": "ENABLED" },
        })]);
        let adgroup = chunks(vec![json!({
            "asset": asset("12", "Contact", None, None, &["https://a/contact", "https://a/alt"]),
            "campaign": { "id": "100", "name": "Search Brand", "status": "ENABLED" },
            "adGroup": { "id": "200", "name": "AdG one", "status": "ENABLED" },
        })]);
        let asset_group = chunks(vec![json!({
            "asset": asset("13", "News", None, None, &["https://a/new"]),
            "campaign": { "id": "300", "name": "PMax", "status": "ENABLED",
                          "advertisingChannelType": "PERFORMANCE_MAX" },
            "assetGroup": { "id": "400", "name": "AG one" },
        })]);
        let (c, _) = ctx(vec![
            Ok(account),
            Ok(campaign),
            Ok(adgroup),
            Ok(asset_group),
        ]);
        let out = handler(&c, &json!({"customer_id": "123"})).unwrap();

        // top-level key order (without check_urls)
        let top: Vec<&String> = out.as_object().unwrap().keys().collect();
        assert_eq!(
            top,
            ["customer_id", "total_sitelinks", "unique_urls", "sitelinks"]
        );
        assert_eq!(out["customer_id"], "123");
        assert_eq!(out["total_sitelinks"], 4);
        assert_eq!(out["unique_urls"], 3);

        let sl = out["sitelinks"].as_array().unwrap();
        // account: no campaign fields, full descriptions
        assert_eq!(
            sl[0].as_object().unwrap().keys().collect::<Vec<_>>(),
            [
                "asset_id",
                "link_text",
                "url",
                "level",
                "description1",
                "description2"
            ]
        );
        assert_eq!(sl[0]["level"], "account");
        assert_eq!(sl[0]["url"], "https://a/about");
        assert_eq!(sl[0]["description1"], "History");
        // campaign: null url (no finalUrls), description "" → null
        assert_eq!(
            sl[1].as_object().unwrap().keys().collect::<Vec<_>>(),
            [
                "asset_id",
                "link_text",
                "url",
                "level",
                "description1",
                "description2",
                "campaign_id",
                "campaign_name"
            ]
        );
        assert_eq!(sl[1]["url"], Value::Null);
        assert_eq!(sl[1]["description1"], Value::Null);
        assert_eq!(sl[1]["description2"], Value::Null);
        assert_eq!(sl[1]["campaign_id"], "100");
        assert_eq!(sl[1]["campaign_name"], "Search Brand");
        // adgroup: url = FIRST element of finalUrls
        assert_eq!(
            sl[2].as_object().unwrap().keys().collect::<Vec<_>>(),
            [
                "asset_id",
                "link_text",
                "url",
                "level",
                "description1",
                "description2",
                "campaign_id",
                "campaign_name",
                "adgroup_id",
                "adgroup_name"
            ]
        );
        assert_eq!(sl[2]["url"], "https://a/contact");
        assert_eq!(sl[2]["adgroup_id"], "200");
        // asset_group
        assert_eq!(
            sl[3].as_object().unwrap().keys().collect::<Vec<_>>(),
            [
                "asset_id",
                "link_text",
                "url",
                "level",
                "description1",
                "description2",
                "campaign_id",
                "campaign_name",
                "asset_group_id",
                "asset_group_name"
            ]
        );
        assert_eq!(sl[3]["level"], "asset_group");
        assert_eq!(sl[3]["asset_group_id"], "400");
        assert_eq!(sl[3]["asset_group_name"], "AG one");
    }

    #[test]
    fn shape_compact() {
        let campaign = chunks(vec![json!({
            "asset": asset("11", "Offers", Some("desc"), None, &["https://a"]),
            "campaign": { "id": "100", "name": "C", "status": "ENABLED" },
        })]);
        let adgroup = chunks(vec![json!({
            "asset": asset("12", "T", None, None, &[]),
            "campaign": { "id": "100", "name": "C", "status": "ENABLED" },
            "adGroup": { "id": "200", "name": "AdG", "status": "ENABLED" },
        })]);
        let asset_group = chunks(vec![json!({
            "asset": asset("13", "N", None, None, &[]),
            "campaign": { "id": "300", "name": "P", "status": "ENABLED" },
            "assetGroup": { "id": "400", "name": "AG" },
        })]);
        let (c, _) = ctx(vec![
            Ok(chunks(vec![])),
            Ok(campaign),
            Ok(adgroup),
            Ok(asset_group),
        ]);
        let out = handler(&c, &json!({"customer_id": "1", "compact": true})).unwrap();
        let sl = out["sitelinks"].as_array().unwrap();
        // no description, short names
        assert_eq!(
            sl[0].as_object().unwrap().keys().collect::<Vec<_>>(),
            ["asset_id", "link_text", "url", "level", "cid", "c_name"]
        );
        assert_eq!(
            sl[1].as_object().unwrap().keys().collect::<Vec<_>>(),
            [
                "asset_id",
                "link_text",
                "url",
                "level",
                "cid",
                "c_name",
                "agid",
                "ag_name"
            ]
        );
        assert_eq!(sl[1]["agid"], "200");
        assert_eq!(
            sl[2].as_object().unwrap().keys().collect::<Vec<_>>(),
            [
                "asset_id",
                "link_text",
                "url",
                "level",
                "cid",
                "c_name",
                "agid",
                "ag_name"
            ]
        );
        assert_eq!(sl[2]["agid"], "400");
        assert_eq!(sl[2]["level"], "asset_group");
    }

    #[test]
    fn gaql_captured_and_status_clause() {
        let (c, stub) = ctx(vec![
            Ok(chunks(vec![])),
            Ok(chunks(vec![])),
            Ok(chunks(vec![])),
            Ok(chunks(vec![])),
        ]);
        handler(
            &c,
            &json!({"customer_id": "1", "campaign_status": "enabled"}),
        )
        .unwrap();
        let gaqls = stub.2.lock().unwrap();
        assert_eq!(gaqls.len(), 4);
        // template NOT stripped
        assert!(gaqls[0].starts_with("\n    SELECT"));
        assert!(gaqls[0].contains("FROM customer_asset"));
        assert!(gaqls[1].contains("FROM campaign_asset"));
        assert!(gaqls[2].contains("FROM ad_group_asset"));
        assert!(gaqls[3].contains("FROM asset_group_asset"));
        // fields filtered in WHERE are present in SELECT (known GAQL requirement)
        assert!(gaqls[1].contains(
            "campaign.status,\n        campaign.serving_status\n    FROM campaign_asset"
        ));
        assert!(gaqls[3].contains("campaign.advertising_channel_type,"));
        for g in gaqls.iter().skip(1) {
            assert!(g.contains("campaign.status = 'ENABLED'"));
            assert!(!g.contains("{campaign_status_filter}"));
        }
        drop(gaqls);
        // default ENABLED_AND_PAUSED → status != 'REMOVED'
        let (c2, stub2) = ctx(vec![
            Ok(chunks(vec![])),
            Ok(chunks(vec![])),
            Ok(chunks(vec![])),
            Ok(chunks(vec![])),
        ]);
        handler(&c2, &json!({"customer_id": "1"})).unwrap();
        assert!(stub2.2.lock().unwrap()[1].contains("campaign.status != 'REMOVED'"));
    }

    #[test]
    fn campaign_status_not_valid() {
        let (c, _) = ctx(vec![]);
        let err = handler(
            &c,
            &json!({"customer_id": "1", "campaign_status": "PAUSED"}),
        )
        .unwrap_err();
        assert!(err.message.contains("invalid campaign_status"));
    }

    #[test]
    fn error_query_propagates() {
        // The first query error propagates: the tool fails.
        let (c, _) = ctx(vec![
            Ok(chunks(vec![])),
            Err("Google Ads API HTTP 400: INVALID_ARGUMENT".into()),
        ]);
        let err = handler(&c, &json!({"customer_id": "1"})).unwrap_err();
        assert!(err.message.contains("INVALID_ARGUMENT"));
    }

    #[test]
    fn check_urls_without_url_lists_empty() {
        // check_urls=true but no sitelink with a url.
        let account = chunks(vec![json!({
            "asset": asset("10", "T", None, None, &[]),
        })]);
        let (c, _) = ctx(vec![
            Ok(account),
            Ok(chunks(vec![])),
            Ok(chunks(vec![])),
            Ok(chunks(vec![])),
        ]);
        let out = handler(&c, &json!({"customer_id": "1", "check_urls": true})).unwrap();
        let top: Vec<&String> = out.as_object().unwrap().keys().collect();
        assert_eq!(
            top,
            [
                "customer_id",
                "total_sitelinks",
                "unique_urls",
                "sitelinks",
                "url_checks",
                "total_errors",
                "errors_only"
            ]
        );
        assert_eq!(out["url_checks"], json!([]));
        assert_eq!(out["total_errors"], 0);
        assert_eq!(out["errors_only"], json!([]));
    }

    #[test]
    fn check_urls_sort_and_errors_only() {
        // 3 URLs in first-occurrence order: z (OK), a (404), b (timeout).
        // The same url z appears on two assets → asset_ids accumulated.
        let account = chunks(vec![
            json!({"asset": asset("10", "T", None, None, &["https://z"])}),
            json!({"asset": asset("11", "T", None, None, &["https://a"])}),
            json!({"asset": asset("12", "T", None, None, &["https://b"])}),
        ]);
        let campaign = chunks(vec![json!({
            "asset": asset("13", "T", None, None, &["https://z"]),
            "campaign": { "id": "1", "name": "C", "status": "ENABLED" },
        })]);
        let (c, _) = ctx(vec![
            Ok(account),
            Ok(campaign),
            Ok(chunks(vec![])),
            Ok(chunks(vec![])),
        ]);
        let checker = StubCheck(vec![
            ("https://z".into(), ok_check(200, 12)),
            ("https://a".into(), ok_check(404, 34)),
            (
                "https://b".into(),
                json!({
                    "status_code": Value::Null,
                    "status_category": "TIMEOUT",
                    "response_time_ms": 10000,
                    "error": "Request timed out",
                }),
            ),
        ]);
        let out = run(
            &c,
            &json!({"customer_id": "1", "check_urls": true}),
            Some(&checker),
        )
        .unwrap();

        assert_eq!(out["unique_urls"], 3);
        let checks = out["url_checks"].as_array().unwrap();
        // stable sort (not-OK first, then by url): a, b, z
        assert_eq!(checks[0]["url"], "https://a");
        assert_eq!(checks[0]["status_category"], "CLIENT_ERROR");
        assert_eq!(checks[1]["url"], "https://b");
        assert_eq!(checks[1]["status_code"], Value::Null);
        assert_eq!(checks[2]["url"], "https://z");
        assert_eq!(checks[2]["status_category"], "OK");
        assert_eq!(checks[2]["asset_ids"], json!(["10", "13"]));
        // entry key order: url, asset_ids, then the check fields
        assert_eq!(
            checks[0].as_object().unwrap().keys().collect::<Vec<_>>(),
            [
                "url",
                "asset_ids",
                "status_code",
                "status_category",
                "response_time_ms",
                "error"
            ]
        );
        // errors_only: INSERTION order of url_set (a, b), not the sorted one
        assert_eq!(out["total_errors"], 2);
        let errs = out["errors_only"].as_array().unwrap();
        assert_eq!(errs[0]["url"], "https://a");
        assert_eq!(errs[1]["url"], "https://b");
    }

    #[test]
    fn categorize_status_bands() {
        assert_eq!(categorize_status(204), "OK");
        assert_eq!(categorize_status(301), "REDIRECT");
        assert_eq!(categorize_status(404), "CLIENT_ERROR");
        assert_eq!(categorize_status(503), "SERVER_ERROR");
        assert_eq!(categorize_status(100), "UNKNOWN");
    }

    #[test]
    fn run_url_checks_preserves_order_on_many_url() {
        // More than MAX_CONCURRENT urls: the output stays aligned with the input.
        let urls: Vec<String> = (0..23).map(|i| format!("https://u{i}")).collect();
        let checker = StubCheck(
            urls.iter()
                .enumerate()
                .map(|(i, u)| (u.clone(), ok_check(200, i as i64)))
                .collect(),
        );
        let results = run_url_checks(&checker, &urls);
        assert_eq!(results.len(), 23);
        for (i, r) in results.iter().enumerate() {
            assert_eq!(r["response_time_ms"], i as i64);
        }
    }
}
