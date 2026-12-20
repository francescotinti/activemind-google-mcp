//! `gads_get_api_resource_metadata` + `gads_get_api_release_notes`:
//! introspection of the Google Ads API.
//!
//! - Resource metadata: `GoogleAdsFieldService.SearchGoogleAdsFields` via
//!   REST (`POST googleAdsFields:search`), filesystem cache with a 30-day TTL.
//! - Release notes: HTTP GET of the public developers.google.com page
//!   (plain blocking reqwest, not the Ads transport), cache with a 7-day TTL
//!   and a stale fallback when the fetch fails.
//!
//! Cache: the `api_introspection/` folder under the sink directory of the
//! context, files `resource_<name>.json` and `release_notes.json`; responses
//! carry `cached`/`cache_age_seconds`.

use activemind_utils::{Error, ErrorCode};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::transport::AdsTransport;
use serde_json::{json, Value};

use activemind_utils::tool::Tool;

use crate::AdsContext;

const RESOURCE_TTL_SECONDS: f64 = 30.0 * 24.0 * 3600.0; // 30 days
const RELEASE_NOTES_TTL_SECONDS: f64 = 7.0 * 24.0 * 3600.0; // 7 days

const RELEASE_NOTES_URL: &str = "https://developers.google.com/google-ads/api/docs/release-notes";
const RELEASE_NOTES_MAX_ITEMS: usize = 50;

// ── Cache helpers ────────────────────────────────────────────────

/// `<sink_dir>/api_introspection`: the sink directory comes from the context.
fn cache_dir<C: AdsContext>(ctx: &C) -> Result<PathBuf, Error> {
    let d = ctx.sink().sink_dir().join("api_introspection");
    std::fs::create_dir_all(&d)
        .map_err(|e| Error::io(format!("mkdir cache api_introspection: {e}")))?;
    Ok(d)
}

/// Seconds since the file's mtime (a future mtime → 0.0, so the entry counts
/// as fresh). Public: reused outside this module.
pub fn cache_age(path: &Path) -> f64 {
    std::fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|mtime| SystemTime::now().duration_since(mtime).ok())
        .map_or(0.0, |d| d.as_secs_f64())
}

fn read_cache(path: &Path, ttl_seconds: f64) -> Option<Value> {
    if !path.exists() {
        return None;
    }
    if cache_age(path) > ttl_seconds {
        return None;
    }
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

fn write_cache(path: &Path, data: &Value) -> Result<(), Error> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| Error::io(e.to_string()))?;
    }
    let raw = serde_json::to_string_pretty(data).map_err(|e| Error::io(e.to_string()))?;
    std::fs::write(path, raw).map_err(|e| Error::io(format!("cache write {}: {e}", path.display())))
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

// ── Tool 1: resource metadata ────────────────────────────────────

/// Matches `^[a-z_][a-z0-9_]*$`.
fn valid_resource_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_lowercase() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

/// Missing/empty REST enum → "UNSPECIFIED" (the name of the enum's zero value).
fn enum_name(v: &Value) -> &str {
    match v.as_str() {
        Some(s) if !s.is_empty() => s,
        _ => "UNSPECIFIED",
    }
}

/// Builds the per-field object (fixed key order).
fn field_entry(f: &Value) -> Value {
    let type_url = match f["typeUrl"].as_str() {
        Some(s) if !s.is_empty() => json!(s),
        _ => Value::Null,
    };
    json!({
        "name": f["name"].as_str().unwrap_or(""),
        "category": enum_name(&f["category"]),
        "data_type": enum_name(&f["dataType"]),
        "selectable": f["selectable"].as_bool().unwrap_or(false),
        "sortable": f["sortable"].as_bool().unwrap_or(false),
        "filterable": f["filterable"].as_bool().unwrap_or(false),
        "is_repeated": f["isRepeated"].as_bool().unwrap_or(false),
        "type_url": type_url,
    })
}

fn resource_metadata(
    ads: &dyn AdsTransport,
    dir: &Path,
    resource_name: &str,
    customer_id_present: bool,
    force_refresh: bool,
) -> Result<Value, Error> {
    if !valid_resource_name(resource_name) {
        return Err(Error::invalid(format!(
            "invalid resource_name '{resource_name}': use snake_case \
             (e.g. 'campaign', 'ad_group', 'keyword_view')"
        )));
    }

    let cache_path = dir.join(format!("resource_{resource_name}.json"));

    if !force_refresh {
        if let Some(mut cached) = read_cache(&cache_path, RESOURCE_TTL_SECONDS) {
            cached["cached"] = json!(true);
            cached["cache_age_seconds"] = json!(cache_age(&cache_path) as i64);
            return Ok(cached);
        }
    }

    // A live fetch requires a customer_id, even though GoogleAdsFieldService
    // does not technically need one: without it the call fails here.
    if !customer_id_present {
        return Err(Error::invalid(
            "a client is required for the live fetch (cache miss). \
             Pass a valid customer_id to authenticate.",
        ));
    }

    // GoogleAdsFieldService syntax: no `google_ads_field.` prefix, no
    // OR in WHERE: only LIKE 'resource.%'.
    let query = format!(
        "SELECT name, category, data_type, selectable, sortable, \
         filterable, type_url, is_repeated \
         WHERE name LIKE '{resource_name}.%' \
         ORDER BY name"
    );

    // Paginate with a loop on nextPageToken.
    let mut fields: Vec<Value> = Vec::new();
    let mut page_token: Option<String> = None;
    loop {
        let mut body = json!({ "query": query });
        if let Some(tok) = &page_token {
            body["pageToken"] = json!(tok);
        }
        let response = ads.post("googleAdsFields:search", &body)?;
        if let Some(results) = response["results"].as_array() {
            fields.extend(results.iter().map(field_entry));
        }
        match response["nextPageToken"].as_str() {
            Some(tok) if !tok.is_empty() => page_token = Some(tok.to_string()),
            _ => break,
        }
    }

    let field_count = fields.len();
    let result = json!({
        "resource_name": resource_name,
        "fields": fields,
        "field_count": field_count,
        "fetched_at": unix_now(),
        "cached": false,
        "cache_age_seconds": 0,
    });
    write_cache(&cache_path, &result)?;
    Ok(result)
}

fn resource_metadata_handler<C: AdsContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    let resource_name = args["resource_name"].as_str().unwrap_or("");
    // null or an empty string counts as no customer_id.
    let customer_id_present = args["customer_id"].as_str().is_some_and(|s| !s.is_empty());
    let force_refresh = args["force_refresh"].as_bool().unwrap_or(false);
    let dir = cache_dir(ctx)?;
    resource_metadata(
        ctx.ads(),
        &dir,
        resource_name,
        customer_id_present,
        force_refresh,
    )
}

// ── Tool 2: release notes ────────────────────────────────────────

struct H2Match {
    start: usize,
    end: usize,
    id: String,
    label: String,
}

/// Matches `\bid="([^"]+)"`, case-insensitive, inside the attribute string.
fn extract_id_attr(attrs: &str) -> Option<String> {
    let lower = attrs.to_ascii_lowercase();
    let bytes = attrs.as_bytes();
    let mut from = 0;
    while let Some(rel) = lower[from..].find("id=\"") {
        let pos = from + rel;
        let boundary = pos == 0 || {
            let b = bytes[pos - 1];
            !(b.is_ascii_alphanumeric() || b == b'_')
        };
        if boundary {
            let val_start = pos + 4;
            if let Some(q) = attrs[val_start..].find('"') {
                if q > 0 {
                    return Some(attrs[val_start..val_start + q].to_string());
                }
            }
        }
        from = pos + 4;
    }
    None
}

/// Matches `<h2[^>]*\bid="([^"]+)"[^>]*>([^<]+)</h2>`,
/// case-insensitive: the id must come before the first `>`, and the inner text
/// cannot contain tags.
fn find_release_headers(html: &str) -> Vec<H2Match> {
    let lower = html.to_ascii_lowercase();
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(rel) = lower[from..].find("<h2") {
        let tag_start = from + rel;
        from = tag_start + 3;
        let Some(gt_rel) = lower[tag_start..].find('>') else {
            break;
        };
        let gt = tag_start + gt_rel;
        let attrs = &html[tag_start + 3..gt];
        let Some(id) = extract_id_attr(attrs) else {
            continue;
        };
        let Some(close_rel) = lower[gt + 1..].find("</h2>") else {
            continue;
        };
        let inner = &html[gt + 1..gt + 1 + close_rel];
        if inner.is_empty() || inner.contains('<') {
            continue;
        }
        let end = gt + 1 + close_rel + "</h2>".len();
        out.push(H2Match {
            start: tag_start,
            end,
            id,
            label: inner.to_string(),
        });
        from = end;
    }
    out
}

fn skip_ws(s: &str, mut i: usize) -> usize {
    while i < s.len() {
        let ch = s[i..].chars().next().unwrap();
        if ch.is_whitespace() {
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    i
}

/// Replaces `</li>\s*` with a newline, case-insensitive.
fn replace_li_close(s: &str) -> String {
    let lower = s.to_ascii_lowercase();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        if lower[i..].starts_with("</li>") {
            out.push('\n');
            i = skip_ws(s, i + 5);
        } else {
            let ch = s[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// Replaces `<br\s*/?>\s*` with a newline, case-insensitive.
fn replace_br(s: &str) -> String {
    let lower = s.to_ascii_lowercase();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        if lower[i..].starts_with("<br") {
            let mut j = skip_ws(s, i + 3);
            if s[j..].starts_with('/') {
                j += 1;
            }
            if s[j..].starts_with('>') {
                out.push('\n');
                i = skip_ws(s, j + 1);
                continue;
            }
        }
        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Removes `<[^>]+>`; a bare "<>" stays.
fn remove_tags(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        if bytes[i] == b'<' {
            if let Some(rel) = s[i + 1..].find('>') {
                if rel > 0 {
                    i = i + 1 + rel + 1;
                    continue;
                }
            }
        }
        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Sequential replacements, in this order (order matters:
/// `&amp;lt;` → `<`).
fn decode_entities(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&nbsp;", " ")
}

/// Collapses each run of spaces/tabs (`[ \t]+`) into one space.
fn collapse_space_tab(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut in_run = false;
    for ch in line.chars() {
        if ch == ' ' || ch == '\t' {
            if !in_run {
                out.push(' ');
                in_run = true;
            }
        } else {
            in_run = false;
            out.push(ch);
        }
    }
    out
}

/// Strips the HTML tags from a fragment.
fn strip_html_tags(s: &str) -> String {
    let s = replace_li_close(s);
    let s = replace_br(&s);
    let s = remove_tags(&s);
    let s = decode_entities(&s);
    // \r is normalised too before splitting into lines.
    let s = s.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<String> = s
        .split('\n')
        .map(|line| collapse_space_tab(line).trim().to_string())
        .filter(|line| !line.is_empty())
        .collect();
    lines.join("\n")
}

/// Parses the release notes page (capped at 50 items, body ~800 chars + "…").
fn parse_release_notes(html: &str) -> Vec<Value> {
    let headers = find_release_headers(html);
    let mut releases: Vec<Value> = Vec::new();
    for (i, h) in headers.iter().enumerate() {
        if releases.len() >= RELEASE_NOTES_MAX_ITEMS {
            break;
        }
        let start = h.end;
        let end = headers.get(i + 1).map_or(html.len(), |n| n.start);
        let mut body_text = strip_html_tags(&html[start..end]);
        if body_text.chars().count() > 800 {
            let cut: String = body_text.chars().take(800).collect();
            body_text = format!("{}…", cut.trim_end());
        }
        releases.push(json!({
            "version_id": h.id,
            "version_label": strip_html_tags(&h.label).trim(),
            "body": body_text,
        }));
    }
    releases
}

/// Applies `limit` to releases + release_count of an existing payload
/// (cache hit, stale fallback and fresh result share this logic).
fn apply_limit(payload: &mut Value, limit: usize) {
    let truncated: Vec<Value> = payload["releases"]
        .as_array()
        .map(|rs| rs.iter().take(limit).cloned().collect())
        .unwrap_or_default();
    let count = truncated.len();
    payload["releases"] = Value::Array(truncated);
    payload["release_count"] = json!(count);
}

fn release_notes(
    fetch: &dyn Fn() -> Result<String, Error>,
    dir: &Path,
    limit: i64,
    force_refresh: bool,
) -> Result<Value, Error> {
    let limit = limit.clamp(1, RELEASE_NOTES_MAX_ITEMS as i64) as usize;
    let cache_path = dir.join("release_notes.json");

    if !force_refresh {
        if let Some(mut cached) = read_cache(&cache_path, RELEASE_NOTES_TTL_SECONDS) {
            cached["cached"] = json!(true);
            cached["cache_age_seconds"] = json!(cache_age(&cache_path) as i64);
            apply_limit(&mut cached, limit);
            return Ok(cached);
        }
    }

    let html = match fetch() {
        Ok(html) => html,
        Err(exc) => {
            // Fallback: stale cache (no TTL check), flagged as such.
            if cache_path.exists() {
                let raw =
                    std::fs::read_to_string(&cache_path).map_err(|e| Error::io(e.to_string()))?;
                let mut cached: Value =
                    serde_json::from_str(&raw).map_err(|e| Error::io(e.to_string()))?;
                cached["cached"] = json!(true);
                cached["cache_age_seconds"] = json!(cache_age(&cache_path) as i64);
                cached["stale_fetch_error_code"] = json!(exc.code.as_str());
                cached["stale_fetch_failed"] = json!(exc.message);
                apply_limit(&mut cached, limit);
                return Ok(cached);
            }
            return Err(exc.map_message(|m| {
                format!(
                    "Cannot fetch release notes from {RELEASE_NOTES_URL}: {m}. \
                     No stale cache available as a fallback."
                )
            }));
        }
    };

    let all_releases = parse_release_notes(&html);
    let release_count = all_releases.len();
    let full_result = json!({
        "releases": all_releases,
        "release_count": release_count,
        "source_url": RELEASE_NOTES_URL,
        "fetched_at": unix_now(),
    });
    write_cache(&cache_path, &full_result)?;

    let mut result = full_result;
    apply_limit(&mut result, limit);
    result["cached"] = json!(false);
    result["cache_age_seconds"] = json!(0);
    Ok(result)
}

/// Live fetch: 15 s timeout, redirects followed (reqwest default).
fn fetch_release_notes_live() -> Result<String, Error> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(|e| Error::io(e.to_string()))?;
    let resp = client
        .get(RELEASE_NOTES_URL)
        .send()
        .map_err(|e| activemind_gauth::net_error("release notes", &e))?
        .error_for_status()
        .map_err(|e| {
            let code = e.status().map_or(ErrorCode::UpstreamError, |s| {
                ErrorCode::from_http_status(s.as_u16())
            });
            Error::new(code, e.to_string())
        })?;
    resp.text().map_err(|e| Error::upstream(e.to_string()))
}

fn release_notes_handler<C: AdsContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    let limit = args["limit"].as_i64().unwrap_or(10);
    let force_refresh = args["force_refresh"].as_bool().unwrap_or(false);
    let dir = cache_dir(ctx)?;
    release_notes(&fetch_release_notes_live, &dir, limit, force_refresh)
}

pub fn tools<C: AdsContext>() -> Vec<Tool<C>> {
    vec![
        Tool {
            name: "gads_get_api_resource_metadata",
            description: "Introspects the structure of a Google Ads API resource (GoogleAdsFieldService) to write well-formed GAQL: per field name/data_type/selectable/sortable/filterable. Local cache for 30 days (the metadata is API-global); customer_id is needed only for the live fetch on a cache miss. force_refresh skips the cache.",
            input_schema: || {
                json!({
                    "type": "object",
                    "properties": {
                        "resource_name": { "type": "string", "description": "snake_case, e.g. \"campaign\", \"ad_group\", \"keyword_view\"" },
                        "customer_id": { "type": ["string", "null"], "description": "Optional; required for the live fetch (not needed on a cache hit)" },
                        "force_refresh": { "type": "boolean", "default": false }
                    },
                    "required": ["resource_name"]
                })
            },
            handler: resource_metadata_handler,
            cap: None,
            row_sink: None,
        },
        Tool {
            name: "gads_get_api_release_notes",
            description: "Latest Google Ads API release notes (public page on developers.google.com) for proactive detection of breaking changes. Local cache for 7 days with a stale fallback (stale_fetch_failed flag) if the HTTP fetch fails. limit default 10, cap 50.",
            input_schema: || {
                json!({
                    "type": "object",
                    "properties": {
                        "limit": { "type": "integer", "default": 10, "description": "Max number of releases returned (cap 50)" },
                        "force_refresh": { "type": "boolean", "default": false }
                    }
                })
            },
            handler: release_notes_handler,
            cap: None,
            row_sink: None,
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn tmp_dir() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path().to_path_buf();
        (tmp, d)
    }

    struct FieldStub {
        pages: Vec<Value>,
        calls: Mutex<Vec<(String, Value)>>,
    }

    impl AdsTransport for FieldStub {
        fn search_stream(&self, _c: &str, _g: &str) -> Result<Value, Error> {
            unimplemented!()
        }
        fn post(&self, p: &str, b: &Value) -> Result<Value, Error> {
            let mut calls = self.calls.lock().unwrap();
            let idx = calls.len();
            calls.push((p.to_string(), b.clone()));
            Ok(self.pages[idx].clone())
        }
        fn get(&self, _p: &str) -> Result<Value, Error> {
            unimplemented!()
        }
    }

    #[test]
    fn resource_name_validated() {
        let stub = FieldStub {
            pages: vec![],
            calls: Mutex::new(Vec::new()),
        };
        let (_tmp, dir) = tmp_dir();
        for bad in ["Campaign", "camp aign", "campaign.field", "", "9x"] {
            let err = resource_metadata(&stub, &dir, bad, true, false).unwrap_err();
            assert!(err.message.contains("use snake_case"), "{bad}: {err}");
        }
    }

    #[test]
    fn fetch_live_paging_cache_and_hit() {
        let stub = FieldStub {
            pages: vec![
                json!({ "results": [
                    { "name": "campaign.id", "category": "ATTRIBUTE",
                      "dataType": "INT64", "selectable": true,
                      "filterable": true, "sortable": true }
                ], "nextPageToken": "tok-2" }),
                json!({ "results": [
                    { "name": "campaign.labels", "category": "ATTRIBUTE",
                      "dataType": "RESOURCE_NAME", "selectable": true,
                      "isRepeated": true,
                      "typeUrl": "google.ads.googleads.v24.resources.Label" }
                ] }),
            ],
            calls: Mutex::new(Vec::new()),
        };
        let (_tmp, dir) = tmp_dir();
        let out = resource_metadata(&stub, &dir, "campaign", true, false).unwrap();

        let calls = stub.calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].0, "googleAdsFields:search");
        let q = calls[0].1["query"].as_str().unwrap();
        assert!(q.starts_with("SELECT name, category, data_type, selectable"));
        assert!(q.contains("WHERE name LIKE 'campaign.%'"));
        assert!(q.ends_with("ORDER BY name"));
        assert!(calls[0].1.get("pageToken").is_none());
        assert_eq!(calls[1].1["pageToken"], "tok-2");
        drop(calls);

        assert_eq!(out["resource_name"], "campaign");
        assert_eq!(out["field_count"], 2);
        assert_eq!(out["cached"], false);
        assert_eq!(out["cache_age_seconds"], 0);
        let f0 = &out["fields"][0];
        assert_eq!(f0["name"], "campaign.id");
        assert_eq!(f0["data_type"], "INT64");
        assert_eq!(f0["is_repeated"], false); // missing in REST → false
        assert_eq!(f0["type_url"], Value::Null); // missing → null
        let f1 = &out["fields"][1];
        assert_eq!(f1["is_repeated"], true);
        assert_eq!(f1["type_url"], "google.ads.googleads.v24.resources.Label");
        let keys: Vec<&String> = f0.as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            [
                "name",
                "category",
                "data_type",
                "selectable",
                "sortable",
                "filterable",
                "is_repeated",
                "type_url"
            ]
        );
        let top: Vec<&String> = out.as_object().unwrap().keys().collect();
        assert_eq!(
            top,
            [
                "resource_name",
                "fields",
                "field_count",
                "fetched_at",
                "cached",
                "cache_age_seconds"
            ]
        );

        // Cache hit: no customer_id required (customer_id_present=false).
        let cached = resource_metadata(&stub, &dir, "campaign", false, false).unwrap();
        assert_eq!(cached["cached"], true);
        assert!(cached["cache_age_seconds"].as_i64().unwrap() >= 0);
        assert_eq!(cached["field_count"], 2);
        assert_eq!(cached["fields"][0]["name"], "campaign.id");
        assert_eq!(stub.calls.lock().unwrap().len(), 2); // no extra fetch
    }

    #[test]
    fn cache_miss_without_customer_id_error() {
        let stub = FieldStub {
            pages: vec![],
            calls: Mutex::new(Vec::new()),
        };
        let (_tmp, dir) = tmp_dir();
        let err = resource_metadata(&stub, &dir, "campaign", false, false).unwrap_err();
        assert!(err
            .message
            .contains("a client is required for the live fetch (cache miss)"));
    }

    #[test]
    fn read_cache_ttl_expired() {
        let (_tmp, dir) = tmp_dir();
        let p = dir.join("resource_x.json");
        write_cache(&p, &json!({ "a": 1 })).unwrap();
        assert!(read_cache(&p, RESOURCE_TTL_SECONDS).is_some());
        // Negative TTL: the age (>= 0) always exceeds the threshold → expired.
        assert!(read_cache(&p, -1.0).is_none());
        // Corrupt JSON → None.
        std::fs::write(&p, "{ non-json").unwrap();
        assert!(read_cache(&p, RESOURCE_TTL_SECONDS).is_none());
    }

    // ── release notes ──

    const SAMPLE_HTML: &str = concat!(
        "<html><body>\n",
        "<h2 id=\"2026-08-01-v24_1_0\">v24.1.0 (2026-08-01)</h2>\n",
        "<ul><li>Added &amp; stuff</li><li>Removed X</li></ul>\n",
        "<h2 id=\"v24_0_0\">v24.0.0</h2>\n",
        "<p>Body two<br/>line two</p>\n",
        "<h2 class=\"x\">ignored</h2>\n",
        "<h2 id=\"nested\"><span>inner markup</span></h2>\n",
        "</body></html>"
    );

    #[test]
    fn header_matching_like_the_regex() {
        let headers = find_release_headers(SAMPLE_HTML);
        // "ignored" (no id) and "nested" (tag in the inner text) are NOT headers.
        assert_eq!(headers.len(), 2);
        assert_eq!(headers[0].id, "2026-08-01-v24_1_0");
        assert_eq!(headers[0].label, "v24.1.0 (2026-08-01)");
        assert_eq!(headers[1].id, "v24_0_0");
        // data-id="y" matches \bid=" ('-' is a word boundary), did="y" does not.
        assert_eq!(extract_id_attr(" data-id=\"y\""), Some("y".to_string()));
        assert_eq!(extract_id_attr(" did=\"y\""), None);
        assert_eq!(extract_id_attr(" id=\"\""), None); // [^"]+ needs ≥1 char
    }

    #[test]
    fn strip_html_and_entities() {
        assert_eq!(
            strip_html_tags("<ul><li>One &amp; two</li>  <li>three</li></ul>"),
            "One & two\nthree"
        );
        assert_eq!(strip_html_tags("a<br>b<BR />c"), "a\nb\nc");
        assert_eq!(strip_html_tags("x   \t y"), "x y");
        // replacement order: &amp;lt; → <
        assert_eq!(strip_html_tags("&amp;lt;"), "<");
        // "<>" is not a tag for the regex <[^>]+>
        assert_eq!(strip_html_tags("a<>b"), "a<>b");
    }

    #[test]
    fn fetch_fresh_parse_and_cache() {
        let (_tmp, dir) = tmp_dir();
        let fetch = || Ok(SAMPLE_HTML.to_string());
        let out = release_notes(&fetch, &dir, 10, false).unwrap();
        assert_eq!(out["release_count"], 2);
        assert_eq!(out["cached"], false);
        assert_eq!(out["cache_age_seconds"], 0);
        assert_eq!(out["source_url"], RELEASE_NOTES_URL);
        let r0 = &out["releases"][0];
        assert_eq!(r0["version_id"], "2026-08-01-v24_1_0");
        assert_eq!(r0["version_label"], "v24.1.0 (2026-08-01)");
        assert_eq!(r0["body"], "Added & stuff\nRemoved X");
        // the body of the second one includes the UNMATCHED h2s (they are not boundaries)
        assert_eq!(
            out["releases"][1]["body"],
            "Body two\nline two\nignored\ninner markup"
        );
        let keys: Vec<&String> = out.as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            [
                "releases",
                "release_count",
                "source_url",
                "fetched_at",
                "cached",
                "cache_age_seconds"
            ]
        );
        assert!(dir.join("release_notes.json").exists());

        // Cache hit with a failing fetch: no error, limit applied.
        let dead_fetch = || Err("no network".to_string().into());
        let hit = release_notes(&dead_fetch, &dir, 1, false).unwrap();
        assert_eq!(hit["cached"], true);
        assert_eq!(hit["release_count"], 1);
        assert_eq!(hit["releases"].as_array().unwrap().len(), 1);
        assert!(hit.get("stale_fetch_failed").is_none());
    }

    #[test]
    fn stale_fallback_and_no_cache() {
        let (_tmp, dir) = tmp_dir();
        let fetch_ok = || Ok(SAMPLE_HTML.to_string());
        release_notes(&fetch_ok, &dir, 10, false).unwrap();

        // force_refresh skips the fresh cache; fetch fails → stale fallback.
        let dead_fetch = || Err("boom".to_string().into());
        let stale = release_notes(&dead_fetch, &dir, 10, true).unwrap();
        assert_eq!(stale["cached"], true);
        assert_eq!(stale["stale_fetch_failed"], "boom");
        assert_eq!(stale["release_count"], 2);

        // No cache at all: an error with the full message.
        let (_tmp, empty) = tmp_dir();
        let err = release_notes(&dead_fetch, &empty, 10, false).unwrap_err();
        assert!(err
            .message
            .starts_with("Cannot fetch release notes from https://"));
        assert!(err
            .message
            .ends_with("No stale cache available as a fallback."));
    }

    #[test]
    fn limit_clamp_and_truncation_body() {
        let (_tmp, dir) = tmp_dir();
        // 900 'x' → body truncated to 800 chars + "…".
        let long_html = format!(
            "<h2 id=\"a\">A</h2><p>{}</p><h2 id=\"b\">B</h2><p>short</p>",
            "x".repeat(900)
        );
        let fetch = move || Ok(long_html.clone());
        let out = release_notes(&fetch, &dir, 0, false).unwrap(); // limit 0 → clamp 1
        assert_eq!(out["release_count"], 1);
        let body = out["releases"][0]["body"].as_str().unwrap();
        assert_eq!(body.chars().count(), 801);
        assert!(body.ends_with('…'));
    }
}
