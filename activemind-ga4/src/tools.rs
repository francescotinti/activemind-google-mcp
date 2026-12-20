//! `ga4_*` family — Google Analytics 4 reads (Admin + Data API).
//!
//! The reference is the behaviour of the GA4 APIs; outputs are designed for LLM
//! consumption — flattened rows `{dimension: value, metric: value}`, numeric IDs
//! extracted from resource names, pagination resolved internally.
//!
//! Read-only by construction: the transport ([`crate::Ga4Rest`]) mints tokens
//! restricted to `analytics.readonly`. GA4 writes (key events, audiences) are
//! out of scope here.

use activemind_utils::Error;
use serde_json::{json, Value};

use activemind_utils::tool::Tool;

use crate::{Ga4Context, Ga4Transport};

/// Defensive cap on report rows (the requested `limit` is still passed to the
/// API: this is only the server-side ceiling).
const MAX_REPORT_ROWS: u64 = 1000;
const DEFAULT_REPORT_ROWS: u64 = 50;
const MAX_REALTIME_ROWS: u64 = 100;
const DEFAULT_REALTIME_ROWS: u64 = 20;
/// Page size for Admin API lists (one page is almost always enough).
const ADMIN_PAGE_SIZE: u64 = 200;

/// `property_id` from the args: accepts `"200000001"`, `200000001` or
/// `"properties/200000001"` and returns the bare ID.
fn property_id(args: &Value) -> Result<String, Error> {
    let raw = match &args["property_id"] {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    };
    let id = raw.trim().trim_start_matches("properties/").to_string();
    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Error::invalid(format!(
            "missing or non-numeric property_id: '{raw}' (expected e.g. 200000001)"
        )));
    }
    Ok(id)
}

/// Last segment of a resource name (`accounts/123` → `123`).
fn last_segment(resource: &Value) -> String {
    resource
        .as_str()
        .and_then(|s| s.rsplit('/').next())
        .unwrap_or_default()
        .to_string()
}

/// GA4 metric value (a string in the wire format) → JSON number when it parses.
fn metric_value(raw: &str) -> Value {
    if let Ok(i) = raw.parse::<i64>() {
        return json!(i);
    }
    if let Ok(f) = raw.parse::<f64>() {
        return json!(f);
    }
    json!(raw)
}

/// Paginated GET on an Admin API list: accumulates `resp[item_key]` while there
/// is a `nextPageToken`. `path` has no query string.
fn admin_list_all(t: &dyn Ga4Transport, path: &str, item_key: &str) -> Result<Vec<Value>, Error> {
    let mut items: Vec<Value> = Vec::new();
    let mut page_token: Option<String> = None;
    loop {
        let mut url = format!("{path}?pageSize={ADMIN_PAGE_SIZE}");
        if let Some(tok) = &page_token {
            url.push_str("&pageToken=");
            url.push_str(tok);
        }
        let resp = t.admin_get(&url)?;
        if let Some(arr) = resp[item_key].as_array() {
            items.extend(arr.iter().cloned());
        }
        match resp["nextPageToken"].as_str().filter(|s| !s.is_empty()) {
            Some(tok) => page_token = Some(tok.to_string()),
            None => break,
        }
    }
    Ok(items)
}

/// Like [`admin_list_all`] but on the Admin API v1alpha (GA4 audiences).
fn admin_alpha_list_all(
    t: &dyn Ga4Transport,
    path: &str,
    item_key: &str,
) -> Result<Vec<Value>, Error> {
    let mut items: Vec<Value> = Vec::new();
    let mut page_token: Option<String> = None;
    loop {
        let mut url = format!("{path}?pageSize={ADMIN_PAGE_SIZE}");
        if let Some(tok) = &page_token {
            url.push_str("&pageToken=");
            url.push_str(tok);
        }
        let resp = t.admin_get_alpha(&url)?;
        if let Some(arr) = resp[item_key].as_array() {
            items.extend(arr.iter().cloned());
        }
        match resp["nextPageToken"].as_str().filter(|s| !s.is_empty()) {
            Some(tok) => page_token = Some(tok.to_string()),
            None => break,
        }
    }
    Ok(items)
}

/// Data API rows → flat objects `{dim: value, metric: number}`.
fn flatten_rows(resp: &Value, dims: &[String], mets: &[String]) -> Vec<Value> {
    resp["rows"]
        .as_array()
        .map(|rows| {
            rows.iter()
                .map(|row| {
                    let mut obj = serde_json::Map::new();
                    let dim_vals = row["dimensionValues"].as_array();
                    for (i, name) in dims.iter().enumerate() {
                        let v = dim_vals
                            .and_then(|a| a.get(i))
                            .and_then(|d| d["value"].as_str())
                            .unwrap_or_default();
                        obj.insert(name.clone(), json!(v));
                    }
                    let met_vals = row["metricValues"].as_array();
                    for (i, name) in mets.iter().enumerate() {
                        let raw = met_vals
                            .and_then(|a| a.get(i))
                            .and_then(|m| m["value"].as_str())
                            .unwrap_or_default();
                        obj.insert(name.clone(), metric_value(raw));
                    }
                    Value::Object(obj)
                })
                .collect()
        })
        .unwrap_or_default()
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

// ---------------------------------------------------------------- handlers

fn account_summaries_impl(t: &dyn Ga4Transport) -> Result<Value, Error> {
    let summaries = admin_list_all(t, "accountSummaries", "accountSummaries")?;
    let mut property_count = 0usize;
    let accounts: Vec<Value> = summaries
        .iter()
        .map(|s| {
            let properties: Vec<Value> = s["propertySummaries"]
                .as_array()
                .map(|props| {
                    props
                        .iter()
                        .map(|p| {
                            json!({
                                "property_id": last_segment(&p["property"]),
                                "name": p["displayName"].as_str().unwrap_or_default(),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            property_count += properties.len();
            json!({
                "account_id": last_segment(&s["account"]),
                "name": s["displayName"].as_str().unwrap_or_default(),
                "properties": properties,
            })
        })
        .collect();
    Ok(json!({
        "account_count": accounts.len(),
        "property_count": property_count,
        "accounts": accounts,
    }))
}

fn property_details_impl(t: &dyn Ga4Transport, args: &Value) -> Result<Value, Error> {
    let id = property_id(args)?;
    let prop = t.admin_get(&format!("properties/{id}"))?;
    let streams = admin_list_all(t, &format!("properties/{id}/dataStreams"), "dataStreams")?;
    let stream_objs: Vec<Value> = streams
        .iter()
        .map(|s| {
            let mut obj = json!({
                "stream_id": last_segment(&s["name"]),
                "type": s["type"].as_str().unwrap_or_default(),
                "name": s["displayName"].as_str().unwrap_or_default(),
            });
            if let Some(web) = s["webStreamData"].as_object() {
                obj["site_url"] = web.get("defaultUri").cloned().unwrap_or(Value::Null);
                obj["measurement_id"] = web.get("measurementId").cloned().unwrap_or(Value::Null);
            }
            obj
        })
        .collect();
    Ok(json!({
        "property_id": id,
        "name": prop["displayName"].as_str().unwrap_or_default(),
        "account_id": last_segment(&prop["parent"]),
        "time_zone": prop["timeZone"].as_str().unwrap_or_default(),
        "currency": prop["currencyCode"].as_str().unwrap_or_default(),
        "industry": prop["industryCategory"].as_str().unwrap_or_default(),
        "created": prop["createTime"].as_str().unwrap_or_default(),
        "streams": stream_objs,
    }))
}

fn ads_links_impl(t: &dyn Ga4Transport, args: &Value) -> Result<Value, Error> {
    let id = property_id(args)?;
    let links = admin_list_all(
        t,
        &format!("properties/{id}/googleAdsLinks"),
        "googleAdsLinks",
    )?;
    let link_objs: Vec<Value> = links
        .iter()
        .map(|l| {
            json!({
                "ads_customer_id": l["customerId"].as_str().unwrap_or_default(),
                "personalization_enabled": l["adsPersonalizationEnabled"].as_bool(),
                "created": l["createTime"].as_str().unwrap_or_default(),
            })
        })
        .collect();
    Ok(json!({
        "property_id": id,
        "link_count": link_objs.len(),
        "links": link_objs,
    }))
}

/// `ga4_list_audiences`: GA4 audiences of the property (Admin API
/// v1alpha). System audiences ("All Users", "Purchasers") come like the
/// others: `system` = true when the resource name marks them
/// (`audiences/-1`, `-2`) — the caller can exclude them.
pub(crate) fn audiences_impl(t: &dyn Ga4Transport, args: &Value) -> Result<Value, Error> {
    let id = property_id(args)?;
    let items = admin_alpha_list_all(t, &format!("properties/{id}/audiences"), "audiences")?;
    let objs: Vec<Value> = items
        .iter()
        .map(|a| {
            let aid = last_segment(&a["name"]);
            let filters = a["filterClauses"].as_array().map_or(0, Vec::len);
            let (summary, events) = filter_summary(&a["filterClauses"]);
            json!({
                "audience_id": aid,
                "display_name": a["displayName"].as_str().unwrap_or_default(),
                "description": a["description"].as_str().unwrap_or_default(),
                "membership_duration_days": a["membershipDurationDays"].as_i64(),
                "ads_personalization_enabled": a["adsPersonalizationEnabled"].as_bool(),
                "system": aid.starts_with('-'),
                "filter_clause_count": filters,
                "filter_summary": summary,
                "event_filters": events,
                "event_trigger": a["eventTrigger"]["eventName"].as_str(),
                "created": a["createTime"].as_str().unwrap_or_default(),
            })
        })
        .collect();
    Ok(json!({
        "property_id": id,
        "audience_count": objs.len(),
        "audiences": objs,
    }))
}

/// Scope of a GA4 dimension from its name prefix (`sessionSource` → session,
/// `firstUserMedium`/`userAgeBracket` → user, otherwise event).
fn field_scope(field: &str) -> &'static str {
    if field.starts_with("session") {
        "session"
    } else if field.starts_with("firstUser") || field.starts_with("user") {
        "user"
    } else {
        "event"
    }
}

fn string_match_op(match_type: &str) -> &'static str {
    match match_type {
        "EXACT" => "exact",
        "BEGINS_WITH" => "begins_with",
        "ENDS_WITH" => "ends_with",
        "CONTAINS" => "contains",
        "FULL_REGEXP" => "full_regexp",
        "PARTIAL_REGEXP" => "partial_regexp",
        _ => "string",
    }
}

/// Flattens the `andGroup`/`orGroup`/`notExpression` tree of a clause into
/// leaves `{clause, scope, dimension, op, values, case_sensitive}` and events
/// (`eventFilter.eventName`).
fn walk_filter_expression(
    expr: &Value,
    clause: &str,
    leaves: &mut Vec<Value>,
    events: &mut Vec<String>,
) {
    for key in ["andGroup", "orGroup"] {
        if let Some(group) = expr.get(key) {
            for sub in group["filterExpressions"].as_array().into_iter().flatten() {
                walk_filter_expression(sub, clause, leaves, events);
            }
            return;
        }
    }
    if let Some(inner) = expr.get("notExpression") {
        let flipped = if clause == "include" {
            "exclude"
        } else {
            "include"
        };
        walk_filter_expression(inner, flipped, leaves, events);
        return;
    }
    if let Some(ev) = expr.get("eventFilter") {
        let name = ev["eventName"].as_str().unwrap_or("").trim();
        if !name.is_empty() {
            events.push(name.to_string());
        }
        return;
    }
    let Some(dm) = expr.get("dimensionOrMetricFilter") else {
        return;
    };
    let field = dm["fieldName"].as_str().unwrap_or("");
    let mut op = "unknown".to_string();
    let mut values: Vec<String> = Vec::new();
    let mut case_sensitive = false;
    if let Some(il) = dm.get("inListFilter") {
        op = "in_list".into();
        values = il["values"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_string))
            .collect();
        case_sensitive = il["caseSensitive"].as_bool().unwrap_or(false);
    } else if let Some(sf) = dm.get("stringFilter") {
        op = string_match_op(sf["matchType"].as_str().unwrap_or("")).into();
        values = vec![sf["value"].as_str().unwrap_or("").to_string()];
        case_sensitive = sf["caseSensitive"].as_bool().unwrap_or(false);
    } else if let Some(nf) = dm.get("numericFilter") {
        op = format!(
            "numeric:{}",
            nf["operation"].as_str().unwrap_or("").to_lowercase()
        );
        let v = &nf["value"];
        let shown = v
            .get("int64Value")
            .or_else(|| v.get("doubleValue"))
            .map(|x| x.as_str().map_or_else(|| x.to_string(), str::to_string))
            .unwrap_or_default();
        values = vec![shown];
    } else if dm.get("betweenFilter").is_some() {
        op = "between".into();
    }
    leaves.push(json!({
        "clause": clause,
        "scope": field_scope(field),
        "dimension": field,
        "op": op,
        "values": values,
        "case_sensitive": case_sensitive,
    }));
}

/// Summary of the `filterClauses` of an audience: dimension/metric leaves
/// (`filter_summary`) and events (`event_filters`). Lets a caller verify the
/// source/medium condition, not just the name.
pub(crate) fn filter_summary(clauses: &Value) -> (Vec<Value>, Vec<String>) {
    let mut leaves = Vec::new();
    let mut events = Vec::new();
    for c in clauses.as_array().into_iter().flatten() {
        let clause = if c["clauseType"].as_str() == Some("EXCLUDE") {
            "exclude"
        } else {
            "include"
        };
        if let Some(expr) = c
            .get("simpleFilter")
            .and_then(|s| s.get("filterExpression"))
        {
            walk_filter_expression(expr, clause, &mut leaves, &mut events);
        } else if c.get("sequenceFilter").is_some() {
            leaves.push(json!({
                "clause": clause,
                "scope": "event",
                "dimension": "",
                "op": "sequence",
                "values": [],
                "case_sensitive": false,
            }));
        }
    }
    (leaves, events)
}

fn custom_definitions_impl(t: &dyn Ga4Transport, args: &Value) -> Result<Value, Error> {
    let id = property_id(args)?;
    let dims = admin_list_all(
        t,
        &format!("properties/{id}/customDimensions"),
        "customDimensions",
    )?;
    let mets = admin_list_all(
        t,
        &format!("properties/{id}/customMetrics"),
        "customMetrics",
    )?;
    let events = admin_list_all(t, &format!("properties/{id}/keyEvents"), "keyEvents")?;
    Ok(json!({
        "property_id": id,
        "custom_dimensions": dims.iter().map(|d| json!({
            "parameter": d["parameterName"].as_str().unwrap_or_default(),
            "name": d["displayName"].as_str().unwrap_or_default(),
            "scope": d["scope"].as_str().unwrap_or_default(),
        })).collect::<Vec<_>>(),
        "custom_metrics": mets.iter().map(|m| json!({
            "parameter": m["parameterName"].as_str().unwrap_or_default(),
            "name": m["displayName"].as_str().unwrap_or_default(),
            "unit": m["measurementUnit"].as_str().unwrap_or_default(),
            "scope": m["scope"].as_str().unwrap_or_default(),
        })).collect::<Vec<_>>(),
        "key_events": events.iter().map(|e| json!({
            "event_name": e["eventName"].as_str().unwrap_or_default(),
            "counting_method": e["countingMethod"].as_str().unwrap_or_default(),
            "custom": e["custom"].as_bool(),
        })).collect::<Vec<_>>(),
    }))
}

pub fn run_report_impl(t: &dyn Ga4Transport, args: &Value) -> Result<Value, Error> {
    let id = property_id(args)?;
    let metrics = string_list(args, "metrics", &[]);
    if metrics.is_empty() {
        return Err(Error::invalid(
            "metrics is required: at least one GA4 metric (e.g. activeUsers)".to_string(),
        ));
    }
    let dimensions = string_list(args, "dimensions", &[]);
    let start = args["start_date"]
        .as_str()
        .unwrap_or("7daysAgo")
        .to_string();
    let end = args["end_date"].as_str().unwrap_or("yesterday").to_string();
    let limit = args["limit"]
        .as_u64()
        .unwrap_or(DEFAULT_REPORT_ROWS)
        .clamp(1, MAX_REPORT_ROWS);

    let mut body = json!({
        "dateRanges": [{"startDate": start, "endDate": end}],
        "metrics": metrics.iter().map(|m| json!({"name": m})).collect::<Vec<_>>(),
        "limit": limit,
    });
    if !dimensions.is_empty() {
        body["dimensions"] = dimensions.iter().map(|d| json!({"name": d})).collect();
    }
    // Ordering: explicit when requested, otherwise first metric DESC (with a
    // low limit, a deterministic order is what an LLM needs).
    let desc = args["desc"].as_bool().unwrap_or(true);
    let order_field = args["order_by"]
        .as_str()
        .map_or_else(|| metrics[0].clone(), ToString::to_string);
    body["orderBys"] = if metrics.contains(&order_field) {
        json!([{"metric": {"metricName": order_field}, "desc": desc}])
    } else {
        json!([{"dimension": {"dimensionName": order_field}, "desc": desc}])
    };
    if let (Some(field), Some(values)) = (
        args["filter_dimension"].as_str(),
        args["filter_values"].as_array(),
    ) {
        body["dimensionFilter"] = json!({
            "filter": {
                "fieldName": field,
                "inListFilter": {"values": values}
            }
        });
    }

    let resp = t.data_post(&format!("properties/{id}:runReport"), &body)?;
    let rows = flatten_rows(&resp, &dimensions, &metrics);
    let total = resp["rowCount"].as_u64().unwrap_or(rows.len() as u64);
    Ok(json!({
        "property_id": id,
        "start_date": body["dateRanges"][0]["startDate"],
        "end_date": body["dateRanges"][0]["endDate"],
        "row_count": rows.len(),
        "total_rows": total,
        "truncated": total > rows.len() as u64,
        "rows": rows,
    }))
}

fn realtime_report_impl(t: &dyn Ga4Transport, args: &Value) -> Result<Value, Error> {
    let id = property_id(args)?;
    let metrics = string_list(args, "metrics", &["activeUsers"]);
    let dimensions = string_list(args, "dimensions", &[]);
    let limit = args["limit"]
        .as_u64()
        .unwrap_or(DEFAULT_REALTIME_ROWS)
        .clamp(1, MAX_REALTIME_ROWS);

    let mut body = json!({
        "metrics": metrics.iter().map(|m| json!({"name": m})).collect::<Vec<_>>(),
        "limit": limit,
    });
    if !dimensions.is_empty() {
        body["dimensions"] = dimensions.iter().map(|d| json!({"name": d})).collect();
    }
    let resp = t.data_post(&format!("properties/{id}:runRealtimeReport"), &body)?;
    let rows = flatten_rows(&resp, &dimensions, &metrics);
    Ok(json!({
        "property_id": id,
        "row_count": rows.len(),
        "rows": rows,
    }))
}

// ---------------------------------------------------------------- wiring

fn summaries_handler<C: Ga4Context>(ctx: &C, _args: &Value) -> Result<Value, Error> {
    account_summaries_impl(ctx.ga4()?)
}

fn details_handler<C: Ga4Context>(ctx: &C, args: &Value) -> Result<Value, Error> {
    property_details_impl(ctx.ga4()?, args)
}

fn links_handler<C: Ga4Context>(ctx: &C, args: &Value) -> Result<Value, Error> {
    ads_links_impl(ctx.ga4()?, args)
}

fn definitions_handler<C: Ga4Context>(ctx: &C, args: &Value) -> Result<Value, Error> {
    custom_definitions_impl(ctx.ga4()?, args)
}

fn audiences_handler<C: Ga4Context>(ctx: &C, args: &Value) -> Result<Value, Error> {
    audiences_impl(ctx.ga4()?, args)
}

fn report_handler<C: Ga4Context>(ctx: &C, args: &Value) -> Result<Value, Error> {
    run_report_impl(ctx.ga4()?, args)
}

fn realtime_handler<C: Ga4Context>(ctx: &C, args: &Value) -> Result<Value, Error> {
    realtime_report_impl(ctx.ga4()?, args)
}

fn property_id_schema() -> Value {
    json!({
        "type": "string",
        "description": "Numeric ID of the GA4 property (e.g. 200000001; properties/200000001 is also accepted)"
    })
}

pub fn tools<C: Ga4Context>() -> Vec<Tool<C>> {
    vec![
        Tool {
            name: "ga4_get_account_summaries",
            description: "Lists all GA4 accounts and properties visible to the credentials (Admin API, pagination resolved). Starting point to resolve an account name → property_id. Returns: account_count, property_count, accounts[] with {account_id, name, properties[]: {property_id, name}}.",
            input_schema: || json!({"type": "object", "properties": {}}),
            handler: summaries_handler,
            cap: None,
            row_sink: None,
        },
        Tool {
            name: "ga4_get_property_details",
            description: "Details of a GA4 property: name, account, time zone, currency, industry, creation date and data streams (with site_url and measurement_id for web streams). Returns: property_id, name, account_id, time_zone, currency, industry, created, streams[].",
            input_schema: || {
                json!({
                    "type": "object",
                    "properties": {"property_id": property_id_schema()},
                    "required": ["property_id"]
                })
            },
            handler: details_handler,
            cap: None,
            row_sink: None,
        },
        Tool {
            name: "ga4_list_google_ads_links",
            description: "Lists the GA4 ↔ Google Ads links of a property: for each link the linked Google Ads customer_id, the ads personalization state and the date. Use it to verify through which link GA4 audiences and conversions flow into Google Ads. Returns: property_id, link_count, links[]: {ads_customer_id, personalization_enabled, created}.",
            input_schema: || {
                json!({
                    "type": "object",
                    "properties": {"property_id": property_id_schema()},
                    "required": ["property_id"]
                })
            },
            handler: links_handler,
            cap: None,
            row_sink: None,
        },
        Tool {
            name: "ga4_list_audiences",
            description: "Lists the audiences of a GA4 property (Admin API v1alpha): name, description, membership duration in days, ads personalization, summarized filter clauses (filter_summary: for each condition dimension, operator, values — e.g. sessionSource in_list [newsletter, partner]), filtered events, trigger event, system flag for predefined audiences ('All Users', 'Purchasers'). Use it to check that an audience exists and that its condition is the expected one before using it in Google Ads. Returns: property_id, audience_count, audiences[]: {audience_id, display_name, description, membership_duration_days, ads_personalization_enabled, system, filter_clause_count, filter_summary[]: {clause, scope, dimension, op, values, case_sensitive}, event_filters[], event_trigger, created}.",
            input_schema: || {
                json!({
                    "type": "object",
                    "properties": {"property_id": property_id_schema()},
                    "required": ["property_id"]
                })
            },
            handler: audiences_handler,
            cap: None,
            row_sink: None,
        },
        Tool {
            name: "ga4_get_custom_definitions",
            description: "Custom definitions of a GA4 property: custom dimensions, custom metrics and key events (events counted as conversions, with counting method). Useful before writing a run_report with custom fields or for a tracking audit. Returns: property_id, custom_dimensions[], custom_metrics[], key_events[].",
            input_schema: || {
                json!({
                    "type": "object",
                    "properties": {"property_id": property_id_schema()},
                    "required": ["property_id"]
                })
            },
            handler: definitions_handler,
            cap: None,
            row_sink: None,
        },
        Tool {
            name: "ga4_run_report",
            description: "GA4 report (Data API runReport): arbitrary metrics and dimensions over a date range. Flattened rows {dimension: value, metric: number}, sorted by the first metric DESC unless order_by is given. Common metrics: activeUsers, sessions, keyEvents, totalRevenue, purchaserRate, screenPageViews. Common dimensions: date, sessionDefaultChannelGroup, sessionSourceMedium, landingPage, deviceCategory, country, itemName. Dates: YYYY-MM-DD or yesterday/today/NdaysAgo. Returns: property_id, date range, row_count, total_rows, truncated, rows[].",
            input_schema: || {
                json!({
                    "type": "object",
                    "properties": {
                        "property_id": property_id_schema(),
                        "metrics": {
                            "type": "array", "items": {"type": "string"},
                            "description": "GA4 metrics (at least one, e.g. [\"activeUsers\",\"keyEvents\"])"
                        },
                        "dimensions": {
                            "type": "array", "items": {"type": "string"}, "default": [],
                            "description": "GA4 dimensions (e.g. [\"date\"] or [\"sessionDefaultChannelGroup\"])"
                        },
                        "start_date": {"type": "string", "default": "7daysAgo", "description": "YYYY-MM-DD | yesterday | NdaysAgo"},
                        "end_date": {"type": "string", "default": "yesterday", "description": "YYYY-MM-DD | yesterday | today"},
                        "limit": {"type": "integer", "default": 50, "description": "Max rows (cap 1000)"},
                        "order_by": {"type": "string", "description": "Metric or dimension to sort by (default: first metric)"},
                        "desc": {"type": "boolean", "default": true, "description": "Descending order"},
                        "filter_dimension": {"type": "string", "description": "Dimension to filter on (with filter_values)"},
                        "filter_values": {
                            "type": "array", "items": {"type": "string"},
                            "description": "Allowed values for filter_dimension (exact match, OR)"
                        }
                    },
                    "required": ["property_id", "metrics"]
                })
            },
            handler: report_handler,
            cap: None,
            row_sink: None,
        },
        Tool {
            name: "ga4_run_realtime_report",
            description: "GA4 realtime report (last 30 minutes): users active right now, optionally segmented by a realtime dimension (e.g. unifiedScreenName, country, deviceCategory). Default: total activeUsers. Returns: property_id, row_count, rows[].",
            input_schema: || {
                json!({
                    "type": "object",
                    "properties": {
                        "property_id": property_id_schema(),
                        "metrics": {"type": "array", "items": {"type": "string"}, "default": ["activeUsers"]},
                        "dimensions": {"type": "array", "items": {"type": "string"}, "default": []},
                        "limit": {"type": "integer", "default": 20, "description": "Max rows (cap 100)"}
                    },
                    "required": ["property_id"]
                })
            },
            handler: realtime_handler,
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

    impl Ga4Transport for Stub {
        fn admin_get(&self, path: &str) -> Result<Value, Error> {
            self.calls
                .lock()
                .unwrap()
                .push(("GET".into(), path.to_string(), None));
            self.next()
        }
        fn admin_get_alpha(&self, path: &str) -> Result<Value, Error> {
            self.calls
                .lock()
                .unwrap()
                .push(("GET-alpha".into(), path.to_string(), None));
            self.next()
        }
        fn data_post(&self, path: &str, body: &Value) -> Result<Value, Error> {
            self.calls
                .lock()
                .unwrap()
                .push(("POST".into(), path.to_string(), Some(body.clone())));
            self.next()
        }
    }

    // Fixtures shaped like the API responses (invented values).
    fn summary_page(account: &str, name: &str, props: Value, next: Option<&str>) -> Value {
        let mut page = json!({
            "accountSummaries": [{
                "name": format!("accountSummaries/{account}"),
                "account": format!("accounts/{account}"),
                "displayName": name,
                "propertySummaries": props,
            }]
        });
        if let Some(tok) = next {
            page["nextPageToken"] = json!(tok);
        }
        page
    }

    #[test]
    fn account_summaries_paginates_and_flattens() {
        let stub = Stub::new(vec![
            Ok(summary_page(
                "1000001",
                "Acme Books",
                json!([{"property": "properties/200000001",
                        "displayName": "www.example.com - GA4 [PROD]",
                        "propertyType": "PROPERTY_TYPE_ORDINARY"}]),
                Some("tok2"),
            )),
            Ok(summary_page("1000002", "Beta Shop", json!([]), None)),
        ]);
        let out = account_summaries_impl(&stub).unwrap();
        assert_eq!(out["account_count"], 2);
        assert_eq!(out["property_count"], 1);
        assert_eq!(out["accounts"][0]["account_id"], "1000001");
        assert_eq!(
            out["accounts"][0]["properties"][0]["property_id"],
            "200000001"
        );
        let calls = stub.calls();
        assert!(calls[0].1.starts_with("accountSummaries?pageSize=200"));
        assert!(calls[1].1.contains("pageToken=tok2"));
    }

    #[test]
    fn property_details_with_stream_web() {
        let stub = Stub::new(vec![
            Ok(json!({
                "name": "properties/200000001",
                "parent": "accounts/1000001",
                "displayName": "www.example.com - GA4 [PROD]",
                "timeZone": "Europe/Rome",
                "currencyCode": "EUR",
                "industryCategory": "SHOPPING",
                "createTime": "2023-04-01T10:00:00Z",
            })),
            Ok(json!({
                "dataStreams": [{
                    "name": "properties/200000001/dataStreams/111",
                    "type": "WEB_DATA_STREAM",
                    "displayName": "Website",
                    "webStreamData": {"defaultUri": "https://www.example.com",
                                       "measurementId": "G-ABC123"}
                }]
            })),
        ]);
        let out = property_details_impl(&stub, &json!({"property_id": "200000001"})).unwrap();
        assert_eq!(out["account_id"], "1000001");
        assert_eq!(out["currency"], "EUR");
        assert_eq!(out["streams"][0]["stream_id"], "111");
        assert_eq!(out["streams"][0]["measurement_id"], "G-ABC123");
    }

    #[test]
    fn ads_links_shape() {
        let stub = Stub::new(vec![Ok(json!({
            "googleAdsLinks": [{
                "name": "properties/200000001/googleAdsLinks/999",
                "customerId": "1234567890",
                "adsPersonalizationEnabled": true,
                "createTime": "2023-05-01T00:00:00Z",
            }]
        }))]);
        let out = ads_links_impl(&stub, &json!({"property_id": "200000001"})).unwrap();
        assert_eq!(out["link_count"], 1);
        assert_eq!(out["links"][0]["ads_customer_id"], "1234567890");
        assert_eq!(out["links"][0]["personalization_enabled"], true);
    }

    #[test]
    fn audiences_alpha_paginated_and_flag_system() {
        let stub = Stub::new(vec![
            Ok(json!({
                "audiences": [{
                    "name": "properties/200000001/audiences/-1",
                    "displayName": "All Users",
                    "description": "All users",
                    "membershipDurationDays": 540,
                    "adsPersonalizationEnabled": true,
                }],
                "nextPageToken": "p2"
            })),
            Ok(json!({
                "audiences": [{
                    "name": "properties/200000001/audiences/123",
                    "displayName": "Paid social visitors",
                    "membershipDurationDays": 90,
                    "adsPersonalizationEnabled": true,
                    "filterClauses": [{"clauseType": "INCLUDE"}],
                    "eventTrigger": {"eventName": "purchase"},
                    "createTime": "2026-09-01T00:00:00Z",
                }]
            })),
        ]);
        let out = audiences_impl(&stub, &json!({"property_id": "properties/200000001"})).unwrap();
        assert_eq!(out["audience_count"], 2);
        assert_eq!(out["audiences"][0]["system"], true);
        assert_eq!(out["audiences"][1]["audience_id"], "123");
        assert_eq!(out["audiences"][1]["display_name"], "Paid social visitors");
        assert_eq!(out["audiences"][1]["membership_duration_days"], 90);
        assert_eq!(out["audiences"][1]["filter_clause_count"], 1);
        assert_eq!(out["audiences"][1]["filter_summary"], json!([]));
        assert_eq!(out["audiences"][1]["event_filters"], json!([]));
        assert_eq!(out["audiences"][1]["event_trigger"], "purchase");
        let calls = stub.calls();
        assert_eq!(calls[0].0, "GET-alpha");
        assert!(calls[0]
            .1
            .starts_with("properties/200000001/audiences?pageSize=200"));
        assert!(calls[1].1.contains("pageToken=p2"));
    }

    #[test]
    fn filter_summary_flattens_source_medium_events_and_exclusions() {
        let clauses = json!([
            {
                "clauseType": "INCLUDE",
                "simpleFilter": {
                    "scope": "AUDIENCE_FILTER_SCOPE_ACROSS_ALL_SESSIONS",
                    "filterExpression": {"andGroup": {"filterExpressions": [
                        {"orGroup": {"filterExpressions": [
                            {"dimensionOrMetricFilter": {
                                "fieldName": "sessionSource",
                                "inListFilter": {"values": ["facebook", "instagram"], "caseSensitive": false}
                            }}
                        ]}},
                        {"orGroup": {"filterExpressions": [
                            {"dimensionOrMetricFilter": {
                                "fieldName": "firstUserMedium",
                                "stringFilter": {"matchType": "EXACT", "value": "cpc"}
                            }},
                            {"eventFilter": {"eventName": "purchase"}},
                            {"notExpression": {"dimensionOrMetricFilter": {
                                "fieldName": "eventCount",
                                "numericFilter": {"operation": "GREATER_THAN", "value": {"int64Value": "3"}}
                            }}}
                        ]}}
                    ]}}
                }
            },
            {"clauseType": "EXCLUDE", "sequenceFilter": {"scope": "x"}}
        ]);
        let (leaves, events) = filter_summary(&clauses);
        assert_eq!(events, vec!["purchase".to_string()]);
        assert_eq!(
            leaves,
            vec![
                json!({"clause": "include", "scope": "session", "dimension": "sessionSource",
                       "op": "in_list", "values": ["facebook", "instagram"], "case_sensitive": false}),
                json!({"clause": "include", "scope": "user", "dimension": "firstUserMedium",
                       "op": "exact", "values": ["cpc"], "case_sensitive": false}),
                json!({"clause": "exclude", "scope": "event", "dimension": "eventCount",
                       "op": "numeric:greater_than", "values": ["3"], "case_sensitive": false}),
                json!({"clause": "exclude", "scope": "event", "dimension": "",
                       "op": "sequence", "values": [], "case_sensitive": false}),
            ]
        );
        let (none, no_events) = filter_summary(&Value::Null);
        assert!(none.is_empty() && no_events.is_empty());
    }

    #[test]
    fn custom_definitions_three_lists() {
        let stub = Stub::new(vec![
            Ok(json!({"customDimensions": [{"parameterName": "author",
                "displayName": "Author", "scope": "EVENT"}]})),
            Ok(json!({"customMetrics": [{"parameterName": "margin",
                "displayName": "Margin", "measurementUnit": "CURRENCY", "scope": "EVENT"}]})),
            Ok(json!({"keyEvents": [{"eventName": "purchase",
                "countingMethod": "ONCE_PER_EVENT", "custom": false}]})),
        ]);
        let out = custom_definitions_impl(&stub, &json!({"property_id": "1"})).unwrap();
        assert_eq!(out["custom_dimensions"][0]["parameter"], "author");
        assert_eq!(out["custom_metrics"][0]["unit"], "CURRENCY");
        assert_eq!(out["key_events"][0]["event_name"], "purchase");
        assert_eq!(stub.calls().len(), 3);
    }

    #[test]
    fn run_report_default_and_flattening() {
        let stub = Stub::new(vec![Ok(json!({
            "metricHeaders": [{"name": "activeUsers", "type_": "TYPE_INTEGER"},
                               {"name": "keyEvents", "type_": "TYPE_FLOAT"}],
            "rows": [{"dimensionValues": [{"value": "20260826"}],
                       "metricValues": [{"value": "24888"}, {"value": "1127.5"}]}],
            "rowCount": 3,
        }))]);
        let args = json!({
            "property_id": "properties/200000001",
            "metrics": ["activeUsers", "keyEvents"],
            "dimensions": ["date"],
        });
        let out = run_report_impl(&stub, &args).unwrap();
        assert_eq!(out["property_id"], "200000001");
        assert_eq!(out["rows"][0]["date"], "20260826");
        assert_eq!(out["rows"][0]["activeUsers"], 24888);
        assert_eq!(out["rows"][0]["keyEvents"], 1127.5);
        assert_eq!(out["total_rows"], 3);
        assert_eq!(out["truncated"], true);

        let calls = stub.calls();
        assert_eq!(calls[0].1, "properties/200000001:runReport");
        let body = calls[0].2.as_ref().unwrap();
        assert_eq!(body["dateRanges"][0]["startDate"], "7daysAgo");
        assert_eq!(body["dateRanges"][0]["endDate"], "yesterday");
        assert_eq!(body["limit"], 50);
        assert_eq!(body["orderBys"][0]["metric"]["metricName"], "activeUsers");
        assert_eq!(body["orderBys"][0]["desc"], true);
    }

    #[test]
    fn run_report_filter_and_order_by_dimension() {
        let stub = Stub::new(vec![Ok(json!({"rows": [], "rowCount": 0}))]);
        let args = json!({
            "property_id": "1",
            "metrics": ["sessions"],
            "dimensions": ["date"],
            "order_by": "date",
            "desc": false,
            "filter_dimension": "sessionDefaultChannelGroup",
            "filter_values": ["Paid Search", "Cross-network"],
        });
        run_report_impl(&stub, &args).unwrap();
        let body = stub.calls()[0].2.clone().unwrap();
        assert_eq!(body["orderBys"][0]["dimension"]["dimensionName"], "date");
        assert_eq!(body["orderBys"][0]["desc"], false);
        assert_eq!(
            body["dimensionFilter"]["filter"]["fieldName"],
            "sessionDefaultChannelGroup"
        );
        assert_eq!(
            body["dimensionFilter"]["filter"]["inListFilter"]["values"][1],
            "Cross-network"
        );
    }

    #[test]
    fn run_report_without_metrics_error() {
        let stub = Stub::new(vec![]);
        let err = run_report_impl(&stub, &json!({"property_id": "1"})).unwrap_err();
        assert!(err.message.contains("metrics is required"), "{err}");
    }

    #[test]
    fn property_id_not_numeric_error() {
        let stub = Stub::new(vec![]);
        let err = ads_links_impl(&stub, &json!({"property_id": "not-a-number"})).unwrap_err();
        assert!(err.message.contains("property_id"), "{err}");
    }

    #[test]
    fn realtime_default_active_users() {
        let stub = Stub::new(vec![Ok(json!({
            "rows": [{"metricValues": [{"value": "42"}]}]
        }))]);
        let out = realtime_report_impl(&stub, &json!({"property_id": "1"})).unwrap();
        assert_eq!(out["rows"][0]["activeUsers"], 42);
        let body = stub.calls()[0].2.clone().unwrap();
        assert_eq!(body["metrics"][0]["name"], "activeUsers");
        assert_eq!(body["limit"], 20);
    }
}
