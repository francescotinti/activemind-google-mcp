//! `gads_check_landing_pages`: HTTP health check of the final URLs used by ads.
//!
//! Collects the `final_urls` of non-REMOVED ads via GAQL, deduplicates them
//! and runs real HTTP checks (HEAD with a GET fallback on 405), then
//! classifies each URL by status.
//!
//! Behaviour notes:
//! - `compact` defaults to `false`;
//! - the GAQL sent is the template as written, NOT trimmed (leading newline
//!   and indentation included), with `{campaign_status_filter}` substituted;
//! - URL dedup keeps first-occurrence order, deterministic (trim + skip
//!   empty); the same `ad_ref` is appended to every URL of the ad;
//! - `results` is sorted with a STABLE sort on `(status_category == "OK",
//!   url)`: errors first, then alphabetical; **`errors_only` stays in check
//!   order** (= first occurrence), NOT in the sorted one, because it is
//!   built before the sort;
//! - HTTP: `reqwest::blocking` with a 10 s timeout and the default redirect
//!   policy (at most 10 redirects);
//! - concurrency: a pool of at most 10 threads over a shared queue (caps the
//!   requests in flight);
//! - error categories: `TIMEOUT` with the fixed message "Request timed out";
//!   `CONNECTION_ERROR`/`ERROR` carry the error text of the HTTP client;
//!   `SSL_ERROR` is part of the classification but in practice unreachable
//!   in production: reqwest reports TLS failures as connection errors, so
//!   they end up in `CONNECTION_ERROR`;
//! - **403 is NOT special-cased**: it stays `CLIENT_ERROR` with
//!   `error: null` and ends up in `errors_only`. Reading a 403 as "often bot
//!   protection/WAF, a warning to verify by hand, not a broken landing page"
//!   is left to the caller;
//! - GAQL errors: a transport error propagates as `Err` and fails
//!   the tool.

use activemind_utils::Error;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Instant;

use crate::gaql;
use crate::transport::results_from_chunks;
use serde_json::{json, Value};

use activemind_utils::tool::Tool;

use crate::AdsContext;

// The template is sent as written (NOT trimmed).
const GAQL_FINAL_URLS: &str = "
    SELECT
        ad_group_ad.ad.id,
        ad_group_ad.ad.final_urls,
        campaign.name,
        campaign.id,
        ad_group.name
    FROM ad_group_ad
    WHERE ad_group_ad.status != 'REMOVED'
      AND {campaign_status_filter}
      AND ad_group.status != 'REMOVED'
";

/// Maximum number of HTTP requests in flight.
const MAX_CONCURRENT: usize = 10;

// ── HTTP fetch (injectable: tests stub it, never the real network) ─────

/// Outcome of a single HEAD/GET request to the landing page. The client
/// follows redirects internally: `Status` is the FINAL status.
#[derive(Clone)]
enum FetchOutcome {
    Status(u16),
    /// Request timeout: fixed message "Request timed out".
    Timeout,
    /// TLS error. See the module header: unreachable in production
    /// (only test stubs build it, to keep the output shape).
    #[allow(dead_code)]
    Ssl(String),
    /// Connection error.
    Connect(String),
    /// Catch-all for any other error.
    Other(String),
}

trait LpFetch: Sync {
    fn head(&self, url: &str) -> FetchOutcome;
    fn get(&self, url: &str) -> FetchOutcome;
}

struct HttpFetch {
    client: reqwest::blocking::Client,
}

impl HttpFetch {
    fn new() -> Result<Self, Error> {
        // 10 s timeout, redirects followed, TLS verified.
        // User-Agent: reqwest sends NONE by default, and bot protections
        // discriminate on it (a request without one can get a 403 where the same
        // request with one gets a 200). The value is kept for output compatibility.
        let client = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(10))
            .user_agent("python-httpx/0.28.1")
            .build()
            .map_err(|e| Error::io(e.to_string()))?;
        Ok(Self { client })
    }
}

fn classify_reqwest(e: &reqwest::Error) -> FetchOutcome {
    if e.is_timeout() {
        FetchOutcome::Timeout
    } else if e.is_connect() {
        FetchOutcome::Connect(e.to_string())
    } else {
        FetchOutcome::Other(e.to_string())
    }
}

impl LpFetch for HttpFetch {
    fn head(&self, url: &str) -> FetchOutcome {
        match self.client.head(url).send() {
            Ok(r) => FetchOutcome::Status(r.status().as_u16()),
            Err(e) => classify_reqwest(&e),
        }
    }

    fn get(&self, url: &str) -> FetchOutcome {
        match self.client.get(url).send() {
            Ok(r) => FetchOutcome::Status(r.status().as_u16()),
            Err(e) => classify_reqwest(&e),
        }
    }
}

// ── Helpers ──────────────────────────────────────────────────────

use activemind_utils::pyish::id_str;

/// Maps an HTTP status code to its category.
const fn categorize_status(status_code: u16) -> &'static str {
    match status_code {
        200..=299 => "OK",
        300..=399 => "REDIRECT",
        400..=499 => "CLIENT_ERROR",
        500..=599 => "SERVER_ERROR",
        _ => "UNKNOWN",
    }
}

/// Collects the URLs: dedup in first-occurrence order, trim + skip empty
/// URLs, one `ad_ref` per row appended to each of its URLs.
fn collect_urls(rows: &[Value], compact: bool) -> Vec<(String, Vec<Value>)> {
    let mut url_map: Vec<(String, Vec<Value>)> = Vec::new();
    for row in rows {
        let ad = &row["adGroupAd"]["ad"];
        let ad_ref = if compact {
            json!({
                "ad": id_str(&ad["id"]),
                "cid": id_str(&row["campaign"]["id"]),
                "ag": row["adGroup"]["name"].as_str().unwrap_or(""),
            })
        } else {
            json!({
                "ad_id": id_str(&ad["id"]),
                "campaign_name": row["campaign"]["name"].as_str().unwrap_or(""),
                "campaign_id": id_str(&row["campaign"]["id"]),
                "ad_group_name": row["adGroup"]["name"].as_str().unwrap_or(""),
            })
        };
        let empty: Vec<Value> = Vec::new();
        for url in ad["finalUrls"].as_array().unwrap_or(&empty) {
            let url = url.as_str().unwrap_or("").trim();
            if url.is_empty() {
                continue;
            }
            match url_map.iter_mut().find(|(u, _)| u == url) {
                Some((_, refs)) => refs.push(ad_ref.clone()),
                None => url_map.push((url.to_string(), vec![ad_ref.clone()])),
            }
        }
    }
    url_map
}

/// Checks one URL: HEAD, with a GET fallback on 405; elapsed time in whole
/// ms measured around both requests.
fn check_url(fetch: &dyn LpFetch, url: &str) -> Value {
    let start = Instant::now();
    let mut outcome = fetch.head(url);
    if matches!(outcome, FetchOutcome::Status(405)) {
        outcome = fetch.get(url);
    }
    let elapsed_ms = start.elapsed().as_millis() as i64;

    let (status_code, status_category, error) = match outcome {
        FetchOutcome::Status(code) => (
            json!(code),
            categorize_status(code).to_string(),
            Value::Null,
        ),
        FetchOutcome::Timeout => (Value::Null, "TIMEOUT".into(), json!("Request timed out")),
        FetchOutcome::Ssl(msg) => (Value::Null, "SSL_ERROR".into(), json!(msg)),
        FetchOutcome::Connect(msg) => (Value::Null, "CONNECTION_ERROR".into(), json!(msg)),
        FetchOutcome::Other(msg) => (Value::Null, "ERROR".into(), json!(msg)),
    };

    json!({
        "url": url,
        "status_code": status_code,
        "status_category": status_category,
        "response_time_ms": elapsed_ms,
        "error": error,
    })
}

/// Runs the checks on a pool of at most 10 threads over a shared queue of
/// indexes (caps the requests in flight); results come back in the order of
/// `urls` (= first-occurrence order).
fn run_checks(fetch: &dyn LpFetch, urls: &[String]) -> Vec<Value> {
    let n = urls.len();
    let slots: Vec<Mutex<Option<Value>>> = (0..n).map(|_| Mutex::new(None)).collect();
    let next = AtomicUsize::new(0);
    let workers = n.min(MAX_CONCURRENT);
    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::SeqCst);
                if i >= n {
                    break;
                }
                let checked = check_url(fetch, &urls[i]);
                *slots[i].lock().unwrap() = Some(checked);
            });
        }
    });
    slots
        .into_iter()
        .map(|slot| slot.into_inner().unwrap().expect("slot not filled"))
        .collect()
}

// ── Main tool ────────────────────────────────────────────────────

fn run<C: AdsContext>(ctx: &C, args: &Value, fetch: &dyn LpFetch) -> Result<Value, Error> {
    // Validation order: campaign_status first.
    let campaign_status = gaql::validate_campaign_status_filter(args["campaign_status"].as_str())?;
    let customer_id = gaql::clean_customer_id(args["customer_id"].as_str().unwrap_or(""));
    if customer_id.is_empty() {
        return Err(Error::invalid("missing customer_id"));
    }
    let compact = args["compact"].as_bool().unwrap_or(false);
    let status_clause = ctx.campaign_status_clause(campaign_status.as_deref());

    let gaql_text = GAQL_FINAL_URLS.replace("{campaign_status_filter}", status_clause);
    // A query error is not caught: it propagates.
    let rows = ctx
        .ads()
        .search_stream(&customer_id, &gaql_text)
        .and_then(|body| results_from_chunks(&body))?;
    let url_map = collect_urls(&rows, compact);

    if url_map.is_empty() {
        return Ok(json!({
            "customer_id": customer_id,
            "total_urls_checked": 0,
            "total_errors": 0,
            "results": [],
            "errors_only": [],
        }));
    }

    let urls: Vec<String> = url_map.iter().map(|(u, _)| u.clone()).collect();
    let checks = run_checks(fetch, &urls);

    // Merge the results with the ad references (key order: the 5 of the
    // check + ads_using_url).
    let mut results: Vec<Value> = Vec::new();
    let mut errors_only: Vec<Value> = Vec::new();
    for (check, (_, ad_refs)) in checks.into_iter().zip(&url_map) {
        let mut entry = check;
        entry["ads_using_url"] = json!(ad_refs);
        if entry["status_category"] != "OK" {
            errors_only.push(entry.clone());
        }
        results.push(entry);
    }

    // Sort: errors first, then by URL (stable sort);
    // errors_only is NOT reordered.
    results.sort_by(|a, b| {
        let ka = (
            a["status_category"] == "OK",
            a["url"].as_str().unwrap_or(""),
        );
        let kb = (
            b["status_category"] == "OK",
            b["url"].as_str().unwrap_or(""),
        );
        ka.cmp(&kb)
    });

    Ok(json!({
        "customer_id": customer_id,
        "total_urls_checked": results.len(),
        "total_errors": errors_only.len(),
        "results": results,
        "errors_only": errors_only,
    }))
}

fn handler<C: AdsContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    let fetch = HttpFetch::new()?;
    run(ctx, args, &fetch)
}

/// HTTP check of arbitrary URLs with the PRODUCTION fetcher (same client,
/// UA, timeout and pool as the tool), for callers that already hold a list
/// of URLs. Same shape as the `results` entries (without `ads_using_url`),
/// in the order of `urls`.
pub fn check_urls(urls: &[String]) -> Result<Vec<Value>, Error> {
    if urls.is_empty() {
        return Ok(Vec::new());
    }
    let fetch = HttpFetch::new()?;
    Ok(run_checks(&fetch, urls))
}

pub fn tools<C: AdsContext>() -> Vec<Tool<C>> {
    vec![Tool {
        name: "gads_check_landing_pages",
        description: "HTTP check of the landing pages of active ads. Reports 404s and errors. Collects the final_url values via GAQL (ads and ad groups not REMOVED), deduplicates them and makes real requests: HEAD with GET fallback on 405, redirects followed, 10s timeout, max 10 concurrent requests. campaign_status: ENABLED (active only) | ENABLED_AND_PAUSED (active + paused). Default: ENABLED_AND_PAUSED. compact: when true, shortens the ad references (ad/cid/ag). Returns JSON with the HTTP status of each URL (status_category OK/REDIRECT/CLIENT_ERROR/SERVER_ERROR/TIMEOUT/SSL_ERROR/CONNECTION_ERROR/ERROR), response times, the ads using each URL and an errors_only list. Domain note: a 403 is often the site's bot protection/WAF, not a broken landing page — it stays classified as CLIENT_ERROR; verify manually before raising an alarm.",
        input_schema: || {
            json!({
                "type": "object",
                "properties": {
                    "customer_id": { "type": "string", "description": "Account ID without dashes, e.g. 1234567890" },
                    "campaign_status": { "type": ["string", "null"], "description": "ENABLED | ENABLED_AND_PAUSED (default)" },
                    "compact": { "type": "boolean", "default": false, "description": "When true, shortens the ad references (ad/cid/ag)" }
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
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    // ── Infrastructure: stub transport (GAQL) + stub fetch (HTTP) ─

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

    fn ad_row(ad_id: &str, urls: &[&str], cname: &str, cid: &str, ag: &str) -> Value {
        json!({
            "adGroupAd": { "ad": { "id": ad_id, "finalUrls": urls } },
            "campaign": { "name": cname, "id": cid },
            "adGroup": { "name": ag }
        })
    }

    /// Stub fetch: maps URL → outcome for HEAD and (optionally) for GET;
    /// records the calls. Sync via Mutex (the workers run in threads).
    struct StubFetch {
        head_map: HashMap<String, FetchOutcome>,
        get_map: HashMap<String, FetchOutcome>,
        head_calls: Mutex<Vec<String>>,
        get_calls: Mutex<Vec<String>>,
    }

    impl StubFetch {
        fn new(head: &[(&str, FetchOutcome)]) -> Self {
            Self {
                head_map: head
                    .iter()
                    .map(|(u, o)| (u.to_string(), o.clone()))
                    .collect(),
                get_map: HashMap::new(),
                head_calls: Mutex::new(Vec::new()),
                get_calls: Mutex::new(Vec::new()),
            }
        }

        fn with_get(mut self, get: &[(&str, FetchOutcome)]) -> Self {
            self.get_map = get
                .iter()
                .map(|(u, o)| (u.to_string(), o.clone()))
                .collect();
            self
        }
    }

    impl LpFetch for StubFetch {
        fn head(&self, url: &str) -> FetchOutcome {
            self.head_calls.lock().unwrap().push(url.to_string());
            self.head_map
                .get(url)
                .cloned()
                .unwrap_or(FetchOutcome::Other("stub exhausted".into()))
        }

        fn get(&self, url: &str) -> FetchOutcome {
            self.get_calls.lock().unwrap().push(url.to_string());
            self.get_map
                .get(url)
                .cloned()
                .unwrap_or(FetchOutcome::Other("stub exhausted".into()))
        }
    }

    fn keys_of(v: &Value) -> Vec<&str> {
        v.as_object()
            .expect("object")
            .keys()
            .map(String::as_str)
            .collect()
    }

    // ── GAQL and validation ──────────────────────────────────────

    #[test]
    fn gaql_template_and_status_clause() {
        let (c, stub) = ctx(vec![Ok(chunks(vec![]))]);
        let fetch = StubFetch::new(&[]);
        run(&c, &json!({"customer_id": "123-456-7890"}), &fetch).unwrap();
        let gaqls = stub.2.lock().unwrap();
        // template sent as written, NOT trimmed
        assert!(gaqls[0].starts_with("\n    SELECT"));
        assert!(gaqls[0].contains("campaign.status != 'REMOVED'"));
        assert!(!gaqls[0].contains("{campaign_status_filter}"));
        drop(gaqls);

        let (c2, stub2) = ctx(vec![Ok(chunks(vec![]))]);
        run(
            &c2,
            &json!({"customer_id": "1", "campaign_status": "enabled"}),
            &fetch,
        )
        .unwrap();
        assert!(stub2.2.lock().unwrap()[0].contains("campaign.status = 'ENABLED'"));
    }

    #[test]
    fn campaign_status_not_valid() {
        let (c, _) = ctx(vec![]);
        let fetch = StubFetch::new(&[]);
        let err = run(
            &c,
            &json!({"customer_id": "1", "campaign_status": "PAUSED"}),
            &fetch,
        )
        .unwrap_err();
        assert!(err.message.contains("invalid campaign_status"));
    }

    #[test]
    fn customer_id_missing() {
        let (c, _) = ctx(vec![]);
        let fetch = StubFetch::new(&[]);
        let err = run(&c, &json!({}), &fetch).unwrap_err();
        assert_eq!(err, "missing customer_id");
    }

    #[test]
    fn query_error_propagates() {
        // A query error is not caught: the tool fails.
        let (c, _) = ctx(vec![Err("Google Ads API HTTP 400".into())]);
        let fetch = StubFetch::new(&[]);
        let err = run(&c, &json!({"customer_id": "1"}), &fetch).unwrap_err();
        assert_eq!(err, "Google Ads API HTTP 400");
        assert!(fetch.head_calls.lock().unwrap().is_empty());
    }

    #[test]
    fn without_ads_shape_minimal() {
        let (c, _) = ctx(vec![Ok(chunks(vec![]))]);
        let fetch = StubFetch::new(&[]);
        let out = run(&c, &json!({"customer_id": "123"}), &fetch).unwrap();
        assert_eq!(
            serde_json::to_string(&out).unwrap(),
            r#"{"customer_id":"123","total_urls_checked":0,"total_errors":0,"results":[],"errors_only":[]}"#
        );
        assert!(fetch.head_calls.lock().unwrap().is_empty());
    }

    #[test]
    fn url_empty_or_blank_skipped() {
        let (c, _) = ctx(vec![Ok(chunks(vec![ad_row(
            "1",
            &["", "   "],
            "C",
            "9",
            "AG",
        )]))]);
        let fetch = StubFetch::new(&[]);
        let out = run(&c, &json!({"customer_id": "1"}), &fetch).unwrap();
        assert_eq!(out["total_urls_checked"], 0);
        assert_eq!(out["results"], json!([]));
    }

    // ── Classification by status ─────────────────────────────────

    #[test]
    fn classifications_status_code() {
        let (c, _) = ctx(vec![Ok(chunks(vec![ad_row(
            "1",
            &[
                "https://ok.com",
                "https://redirect.com",
                "https://forbidden.com",
                "https://notfound.com",
                "https://boom.com",
                "https://strange.com",
            ],
            "C",
            "9",
            "AG",
        )]))]);
        let fetch = StubFetch::new(&[
            ("https://ok.com", FetchOutcome::Status(200)),
            // 3xx NOT followed by the client (e.g. 304): REDIRECT category.
            ("https://redirect.com", FetchOutcome::Status(304)),
            ("https://forbidden.com", FetchOutcome::Status(403)),
            ("https://notfound.com", FetchOutcome::Status(404)),
            ("https://boom.com", FetchOutcome::Status(500)),
            ("https://strange.com", FetchOutcome::Status(100)),
        ]);
        let out = run(&c, &json!({"customer_id": "1"}), &fetch).unwrap();
        assert_eq!(out["total_urls_checked"], 6);
        assert_eq!(out["total_errors"], 5);

        let by_url: HashMap<&str, &Value> = out["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| (r["url"].as_str().unwrap(), r))
            .collect();
        assert_eq!(by_url["https://ok.com"]["status_category"], "OK");
        assert_eq!(
            by_url["https://redirect.com"]["status_category"],
            "REDIRECT"
        );
        // Domain quirk: 403 (often bot protection) is NOT
        // special-cased: CLIENT_ERROR with a null error, inside errors_only.
        let forbidden = by_url["https://forbidden.com"];
        assert_eq!(forbidden["status_category"], "CLIENT_ERROR");
        assert_eq!(forbidden["status_code"], 403);
        assert_eq!(forbidden["error"], Value::Null);
        assert!(out["errors_only"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["url"] == "https://forbidden.com"));
        assert_eq!(
            by_url["https://notfound.com"]["status_category"],
            "CLIENT_ERROR"
        );
        assert_eq!(
            by_url["https://boom.com"]["status_category"],
            "SERVER_ERROR"
        );
        assert_eq!(by_url["https://strange.com"]["status_category"], "UNKNOWN");
    }

    #[test]
    fn redirect_followed_by_the_client_is_ok() {
        // 301 → 200: redirects are followed by the HTTP client;
        // the fetch reports the FINAL status → OK.
        let (c, _) = ctx(vec![Ok(chunks(vec![ad_row(
            "1",
            &["https://moved.com"],
            "C",
            "9",
            "AG",
        )]))]);
        let fetch = StubFetch::new(&[("https://moved.com", FetchOutcome::Status(200))]);
        let out = run(&c, &json!({"customer_id": "1"}), &fetch).unwrap();
        let r = &out["results"][0];
        assert_eq!(r["status_code"], 200);
        assert_eq!(r["status_category"], "OK");
        assert_eq!(out["total_errors"], 0);
        assert_eq!(out["errors_only"], json!([]));
    }

    #[test]
    fn network_errors() {
        let (c, _) = ctx(vec![Ok(chunks(vec![ad_row(
            "1",
            &[
                "https://slow.com",
                "https://tls.com",
                "https://refused.com",
                "https://weird.com",
            ],
            "C",
            "9",
            "AG",
        )]))]);
        let fetch = StubFetch::new(&[
            ("https://slow.com", FetchOutcome::Timeout),
            (
                "https://tls.com",
                FetchOutcome::Ssl("certificate expired".into()),
            ),
            (
                "https://refused.com",
                FetchOutcome::Connect("connection refused".into()),
            ),
            ("https://weird.com", FetchOutcome::Other("boom".into())),
        ]);
        let out = run(&c, &json!({"customer_id": "1"}), &fetch).unwrap();
        assert_eq!(out["total_errors"], 4);

        let by_url: HashMap<&str, &Value> = out["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| (r["url"].as_str().unwrap(), r))
            .collect();
        let slow = by_url["https://slow.com"];
        assert_eq!(slow["status_category"], "TIMEOUT");
        assert_eq!(slow["status_code"], Value::Null);
        assert_eq!(slow["error"], "Request timed out"); // fixed message
        let tls = by_url["https://tls.com"];
        assert_eq!(tls["status_category"], "SSL_ERROR");
        assert_eq!(tls["error"], "certificate expired");
        let refused = by_url["https://refused.com"];
        assert_eq!(refused["status_category"], "CONNECTION_ERROR");
        assert_eq!(refused["error"], "connection refused");
        let weird = by_url["https://weird.com"];
        assert_eq!(weird["status_category"], "ERROR");
        assert_eq!(weird["error"], "boom");
    }

    #[test]
    fn head_405_fallback_get() {
        let (c, _) = ctx(vec![Ok(chunks(vec![ad_row(
            "1",
            &["https://nohead.com", "https://ok.com"],
            "C",
            "9",
            "AG",
        )]))]);
        let fetch = StubFetch::new(&[
            ("https://nohead.com", FetchOutcome::Status(405)),
            ("https://ok.com", FetchOutcome::Status(200)),
        ])
        .with_get(&[("https://nohead.com", FetchOutcome::Status(200))]);
        let out = run(&c, &json!({"customer_id": "1"}), &fetch).unwrap();
        let by_url: HashMap<&str, &Value> = out["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| (r["url"].as_str().unwrap(), r))
            .collect();
        // The result is the one of the GET, not the 405 of the HEAD.
        assert_eq!(by_url["https://nohead.com"]["status_code"], 200);
        assert_eq!(by_url["https://nohead.com"]["status_category"], "OK");
        // GET called ONLY for the URL with the 405.
        assert_eq!(
            *fetch.get_calls.lock().unwrap(),
            vec!["https://nohead.com".to_string()]
        );
        // HEAD called once per URL (worker order is not guaranteed).
        let mut heads = fetch.head_calls.lock().unwrap().clone();
        heads.sort();
        assert_eq!(heads, ["https://nohead.com", "https://ok.com"]);
    }

    // ── Dedup, ad references, sorting, shape ─────────────────────

    #[test]
    fn dedup_first_occurrence_and_ads_using_url() {
        // ad 1 uses u1 (with spaces) and u2; ad 2 reuses u1 → a single check for
        // u1, with both references in row order.
        let (c, _) = ctx(vec![Ok(chunks(vec![
            ad_row(
                "1",
                &[" https://a.com ", "https://b.com"],
                "Camp A",
                "10",
                "AG1",
            ),
            ad_row("2", &["https://a.com"], "Camp B", "20", "AG2"),
        ]))]);
        let fetch = StubFetch::new(&[
            ("https://a.com", FetchOutcome::Status(200)),
            ("https://b.com", FetchOutcome::Status(200)),
        ]);
        let out = run(&c, &json!({"customer_id": "1"}), &fetch).unwrap();
        assert_eq!(out["total_urls_checked"], 2);
        assert_eq!(fetch.head_calls.lock().unwrap().len(), 2);

        // All OK → sort by (true, url): alphabetical order a, b.
        let r0 = &out["results"][0];
        assert_eq!(r0["url"], "https://a.com");
        assert_eq!(
            r0["ads_using_url"],
            json!([
                {"ad_id": "1", "campaign_name": "Camp A", "campaign_id": "10",
                 "ad_group_name": "AG1"},
                {"ad_id": "2", "campaign_name": "Camp B", "campaign_id": "20",
                 "ad_group_name": "AG2"},
            ])
        );
        assert_eq!(out["results"][1]["url"], "https://b.com");
        assert_eq!(
            out["results"][1]["ads_using_url"].as_array().unwrap().len(),
            1
        );
    }

    #[test]
    fn compact_refs() {
        let (c, _) = ctx(vec![Ok(chunks(vec![ad_row(
            "77",
            &["https://a.com"],
            "Camp A",
            "10",
            "AG1",
        )]))]);
        let fetch = StubFetch::new(&[("https://a.com", FetchOutcome::Status(200))]);
        let out = run(&c, &json!({"customer_id": "1", "compact": true}), &fetch).unwrap();
        assert_eq!(
            out["results"][0]["ads_using_url"][0],
            json!({"ad": "77", "cid": "10", "ag": "AG1"})
        );
    }

    #[test]
    fn sorting_errors_first_and_errors_only_in_order_of_check() {
        // Insertion: z (OK), b (404), a (500). Sorted results = errors
        // by url (a, b) then OK (z); errors_only NOT reordered = b, a.
        let (c, _) = ctx(vec![Ok(chunks(vec![ad_row(
            "1",
            &["https://z.com", "https://b.com", "https://a.com"],
            "C",
            "9",
            "AG",
        )]))]);
        let fetch = StubFetch::new(&[
            ("https://z.com", FetchOutcome::Status(200)),
            ("https://b.com", FetchOutcome::Status(404)),
            ("https://a.com", FetchOutcome::Status(500)),
        ]);
        let out = run(&c, &json!({"customer_id": "1"}), &fetch).unwrap();
        let ordered: Vec<&str> = out["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["url"].as_str().unwrap())
            .collect();
        assert_eq!(ordered, ["https://a.com", "https://b.com", "https://z.com"]);
        let errs: Vec<&str> = out["errors_only"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["url"].as_str().unwrap())
            .collect();
        assert_eq!(errs, ["https://b.com", "https://a.com"]);
        assert_eq!(out["total_errors"], 2);
    }

    #[test]
    fn shape_order_keys() {
        let (c, _) = ctx(vec![Ok(chunks(vec![ad_row(
            "1",
            &["https://a.com"],
            "C",
            "9",
            "AG",
        )]))]);
        let fetch = StubFetch::new(&[("https://a.com", FetchOutcome::Status(200))]);
        let out = run(&c, &json!({"customer_id": "007"}), &fetch).unwrap();
        assert_eq!(
            keys_of(&out),
            [
                "customer_id",
                "total_urls_checked",
                "total_errors",
                "results",
                "errors_only"
            ]
        );
        assert_eq!(out["customer_id"], "007"); // clean_customer_id
        let r = &out["results"][0];
        assert_eq!(
            keys_of(r),
            [
                "url",
                "status_code",
                "status_category",
                "response_time_ms",
                "error",
                "ads_using_url"
            ]
        );
        assert!(r["response_time_ms"].is_i64());
        assert!(r["response_time_ms"].as_i64().unwrap() >= 0);
        assert_eq!(
            keys_of(&r["ads_using_url"][0]),
            ["ad_id", "campaign_name", "campaign_id", "ad_group_name"]
        );
    }

    #[test]
    fn many_urls_all_processed_by_the_pool() {
        // 25 URLs > MAX_CONCURRENT: the pool processes them all, exactly once.
        let url_strings: Vec<String> = (0..25).map(|i| format!("https://s{i:02}.com")).collect();
        let url_refs: Vec<&str> = url_strings.iter().map(String::as_str).collect();
        let (c, _) = ctx(vec![Ok(chunks(vec![ad_row(
            "1", &url_refs, "C", "9", "AG",
        )]))]);
        let head: Vec<(&str, FetchOutcome)> = url_refs
            .iter()
            .map(|u| (*u, FetchOutcome::Status(200)))
            .collect();
        let fetch = StubFetch::new(&head);
        let out = run(&c, &json!({"customer_id": "1"}), &fetch).unwrap();
        assert_eq!(out["total_urls_checked"], 25);
        assert_eq!(out["total_errors"], 0);
        let mut calls = fetch.head_calls.lock().unwrap().clone();
        calls.sort();
        let mut expected = url_strings.clone();
        expected.sort();
        assert_eq!(calls, expected);
    }
}
