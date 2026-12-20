//! `gads_list_audiences` + `gads_list_user_lists` (both always return the short
//! shape, no cap). Also exposes `audience_performance` (called with
//! `compact` true and `top_n` 50), used by `gads_get_segment_performance`
//! for `segment == "audience"`.
//!
//! Behaviours kept on purpose for output compatibility:
//! - a non-numeric `campaign_id` in the audience path yields a fixed
//!   integer-parsing error message;
//! - enums missing from the response → "UNSPECIFIED".

use activemind_utils::Error;
use std::collections::{HashMap, HashSet};

use crate::dates::DateWindow;
use crate::gaql;
use crate::metrics::{dec_from_json_number, i64_of, micros_to_decimal, quantize2_f64};
use crate::transport::results_from_chunks;
use serde_json::{json, Map, Value};

use activemind_utils::tool::Tool;

use crate::AdsContext;

const GAQL_AUDIENCES: &str = "SELECT audience.id, audience.name, audience.status, \
    audience.description, audience.resource_name, audience.dimensions FROM audience";

const GAQL_USER_LISTS: &str = "SELECT user_list.id, user_list.name, \
    user_list.description, user_list.membership_status, user_list.size_for_display, \
    user_list.size_for_search, user_list.type, user_list.resource_name, \
    user_list.access_reason, user_list.eligible_for_search, \
    user_list.eligible_for_display, user_list.match_rate_percentage FROM user_list";

/// The `dimension` oneof member name is snake_case in the proto and camelCase
/// in REST. Generic conversion: `householdIncome` → `HOUSEHOLD_INCOME`.
fn camel_to_snake_upper(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 4);
    for ch in s.chars() {
        if ch.is_ascii_uppercase() {
            out.push('_');
            out.push(ch);
        } else {
            out.push(ch.to_ascii_uppercase());
        }
    }
    out
}

// ── gads_list_audiences ───────────────────────────────────────────

fn handler_list_audiences<C: AdsContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    let customer_id = gaql::clean_customer_id(args["customer_id"].as_str().unwrap_or(""));
    if customer_id.is_empty() {
        return Err(Error::invalid("missing customer_id"));
    }
    let audience_type = args["audience_type"].as_str();
    let needle = audience_type.map(str::to_uppercase);

    let rows = results_from_chunks(&ctx.ads().search_stream(&customer_id, GAQL_AUDIENCES)?)?;

    let mut out: Vec<Value> = Vec::new();
    for row in &rows {
        let a = &row["audience"];
        // `dimensions` is a repeated AudienceDimension: each element has a
        // single member of the `dimension` oneof (camelCase key in REST).
        let mut dim_kinds: Vec<String> = Vec::new();
        if let Some(dims) = a["dimensions"].as_array() {
            for dim in dims {
                if let Some(kind) = dim.as_object().and_then(|o| o.keys().next()) {
                    dim_kinds.push(camel_to_snake_upper(kind));
                }
            }
        }
        if let Some(n) = &needle {
            if !dim_kinds.iter().any(|k| k == n) {
                continue;
            }
        }
        let mut entry = Map::new();
        entry.insert("audience_id".into(), json!(i64_of(&a["id"]).to_string()));
        entry.insert("name".into(), json!(a["name"].as_str().unwrap_or("")));
        entry.insert(
            "status".into(),
            json!(a["status"].as_str().unwrap_or("UNSPECIFIED")),
        );
        entry.insert("dimension_count".into(), json!(dim_kinds.len()));
        out.push(Value::Object(entry));
    }

    Ok(json!({
        "customer_id": customer_id,
        "audience_type_filter": audience_type,
        "total": out.len(),
        "audiences": out,
    }))
}

// ── gads_list_user_lists ──────────────────────────────────────────

fn handler_list_user_lists<C: AdsContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    let customer_id = gaql::clean_customer_id(args["customer_id"].as_str().unwrap_or(""));
    if customer_id.is_empty() {
        return Err(Error::invalid("missing customer_id"));
    }

    let rows = results_from_chunks(&ctx.ads().search_stream(&customer_id, GAQL_USER_LISTS)?)?;

    let mut out: Vec<Value> = Vec::new();
    for row in &rows {
        let ul = &row["userList"];
        let mut entry = Map::new();
        entry.insert("user_list_id".into(), json!(i64_of(&ul["id"]).to_string()));
        entry.insert("name".into(), json!(ul["name"].as_str().unwrap_or("")));
        // proto `type_` → REST `type`.
        entry.insert(
            "type".into(),
            json!(ul["type"].as_str().unwrap_or("UNSPECIFIED")),
        );
        entry.insert(
            "membership_status".into(),
            json!(ul["membershipStatus"].as_str().unwrap_or("UNSPECIFIED")),
        );
        entry.insert(
            "members_count_display".into(),
            json!(i64_of(&ul["sizeForDisplay"])),
        );
        entry.insert(
            "members_count_search".into(),
            json!(i64_of(&ul["sizeForSearch"])),
        );
        entry.insert(
            "match_rate_pct".into(),
            json!(ul["matchRatePercentage"].as_f64().unwrap_or(0.0)),
        );
        out.push(Value::Object(entry));
    }

    Ok(json!({
        "customer_id": customer_id,
        "total": out.len(),
        "user_lists": out,
    }))
}

// ── audience performance (for gads_get_segment_performance) ───────

const GAQL_AUDIENCE_PERFORMANCE_FIELDS: &str = "SELECT \
    ad_group_criterion.criterion_id, ad_group_criterion.type, \
    ad_group_criterion.user_list.user_list, \
    ad_group_criterion.user_interest.user_interest_category, \
    ad_group_criterion.custom_audience.custom_audience, \
    ad_group_criterion.display_name, ad_group.id, ad_group.name, \
    campaign.id, campaign.name, metrics.impressions, metrics.clicks, \
    metrics.cost_micros, metrics.conversions, metrics.conversions_value \
    FROM ad_group_audience_view";

/// The lookback branch of the audience path only allows 7/14/30/90 (same
/// message for values outside 1-365 too).
pub(crate) fn audience_lookback(lookback_days: i64) -> Result<i64, Error> {
    if matches!(lookback_days, 7 | 14 | 30 | 90) {
        Ok(lookback_days)
    } else {
        Err(Error::invalid(format!(
            "invalid lookback_days: {lookback_days}. Allowed values: [7, 14, 30, 90]"
        )))
    }
}

/// Default `top_n`, not exposed by the segment dispatcher.
const AUDIENCE_TOP_N: usize = 50;

/// (kind, ref_id) from the REST criterion.
fn resolve_audience_ref(cr: &Value) -> (String, String) {
    let type_name = cr["type"].as_str().unwrap_or("").to_uppercase();

    let last_id = |r: &str| -> String {
        if r.is_empty() {
            String::new()
        } else {
            r.rsplit('/').next().unwrap_or("").to_string()
        }
    };

    match type_name.as_str() {
        "USER_LIST" => (
            "USER_LIST".into(),
            last_id(cr["userList"]["userList"].as_str().unwrap_or("")),
        ),
        "USER_INTEREST" => (
            "USER_INTEREST".into(),
            last_id(
                cr["userInterest"]["userInterestCategory"]
                    .as_str()
                    .unwrap_or(""),
            ),
        ),
        "CUSTOM_AUDIENCE" => (
            "CUSTOM_AUDIENCE".into(),
            last_id(
                cr["customAudience"]["customAudience"]
                    .as_str()
                    .unwrap_or(""),
            ),
        ),
        "" => ("OTHER".into(), i64_of(&cr["criterionId"]).to_string()),
        other => (other.to_string(), i64_of(&cr["criterionId"]).to_string()),
    }
}

struct AudAgg {
    kind: String,
    id: String,
    name: String,
    ad_groups: HashSet<String>,
    campaigns: HashSet<String>,
    impressions: i64,
    clicks: i64,
    cost_micros: i64,
    conversions: f64,
    conversions_value: f64,
}

/// Audience performance with `compact=true` and `top_n=50`, the defaults
/// used by the `gads_get_segment_performance` dispatcher.
pub(crate) fn audience_performance<C: AdsContext>(
    ctx: &C,
    customer_id_raw: &str,
    campaign_id: Option<&str>,
    window: &DateWindow,
) -> Result<Value, Error> {
    let customer_id = gaql::clean_customer_id(customer_id_raw);
    if customer_id.is_empty() {
        return Err(Error::invalid("missing customer_id"));
    }

    // Lookback branch: {7,14,30,90} → the LAST_<n>_DAYS preset (90 as BETWEEN,
    // up to yesterday); with a preset or free dates the given window applies.
    let clause = match window.lookback_days {
        None => window.gaql_clause(),
        Some(n) => {
            DateWindow::preset(&format!("LAST_{}_DAYS", audience_lookback(n)?), ctx.today())?
                .gaql_clause()
        }
    };

    let mut campaign_filter = String::new();
    if let Some(cid) = campaign_id {
        if !cid.is_empty() {
            // Integer parsing of `campaign_id`, with a fixed error message.
            let parsed: i64 = cid.trim().parse().map_err(|_| {
                Error::invalid(format!("invalid literal for int() with base 10: '{cid}'"))
            })?;
            campaign_filter = format!(" AND campaign.id = {parsed}");
        }
    }

    let gaql_query = format!(
        "{GAQL_AUDIENCE_PERFORMANCE_FIELDS} \
         WHERE segments.date {clause}{campaign_filter}"
    );
    let rows = results_from_chunks(&ctx.ads().search_stream(&customer_id, &gaql_query)?)?;

    // Aggregation by (kind, ref_id), in first-occurrence order.
    let mut order: Vec<(String, String)> = Vec::new();
    let mut agg: HashMap<(String, String), AudAgg> = HashMap::new();
    for row in &rows {
        let cr = &row["adGroupCriterion"];
        let (kind, ref_id) = resolve_audience_ref(cr);
        let key = (kind.clone(), ref_id.clone());
        let display_name = cr["displayName"].as_str().unwrap_or("");
        let bucket = agg.entry(key.clone()).or_insert_with(|| {
            order.push(key.clone());
            AudAgg {
                kind,
                id: ref_id,
                name: display_name.to_string(),
                ad_groups: HashSet::new(),
                campaigns: HashSet::new(),
                impressions: 0,
                clicks: 0,
                cost_micros: 0,
                conversions: 0.0,
                conversions_value: 0.0,
            }
        });
        bucket
            .ad_groups
            .insert(i64_of(&row["adGroup"]["id"]).to_string());
        bucket
            .campaigns
            .insert(i64_of(&row["campaign"]["id"]).to_string());
        bucket.impressions += i64_of(&row["metrics"]["impressions"]);
        bucket.clicks += i64_of(&row["metrics"]["clicks"]);
        bucket.cost_micros += i64_of(&row["metrics"]["costMicros"]);
        // Accumulated in float here (not decimal as in the segment tools).
        bucket.conversions += row["metrics"]["conversions"].as_f64().unwrap_or(0.0);
        bucket.conversions_value += row["metrics"]["conversionsValue"].as_f64().unwrap_or(0.0);
        if bucket.name.is_empty() && !display_name.is_empty() {
            bucket.name = display_name.to_string();
        }
    }

    let mut out: Vec<Value> = Vec::new();
    for key in &order {
        let e = agg.remove(key).expect("key present");
        let cost = quantize2_f64(micros_to_decimal(e.cost_micros));
        // Float sum converted to decimal through its string form, quantized to 0.01.
        let conversions = quantize2_f64(dec_from_json_number(&Value::from(e.conversions)));
        let conversions_value =
            quantize2_f64(dec_from_json_number(&Value::from(e.conversions_value)));
        let mut record = Map::new();
        record.insert("audience_kind".into(), json!(e.kind));
        record.insert("audience_id".into(), json!(e.id));
        record.insert("name".into(), json!(e.name));
        record.insert("ad_group_count".into(), json!(e.ad_groups.len()));
        record.insert("campaign_count".into(), json!(e.campaigns.len()));
        record.insert("impressions".into(), json!(e.impressions));
        record.insert("clicks".into(), json!(e.clicks));
        record.insert("cost".into(), json!(cost));
        record.insert("conversions".into(), json!(conversions));
        record.insert("conversions_value".into(), json!(conversions_value));
        // compact=true from the dispatcher: no derived metrics.
        out.push(Value::Object(record));
    }

    // Sort by cost desc (stable).
    out.sort_by(|a, b| {
        let fa = a["cost"].as_f64().unwrap_or(0.0);
        let fb = b["cost"].as_f64().unwrap_or(0.0);
        fb.partial_cmp(&fa).unwrap_or(std::cmp::Ordering::Equal)
    });

    let total = out.len();
    if total > AUDIENCE_TOP_N {
        out.truncate(AUDIENCE_TOP_N);
    }
    let returned = out.len();

    let mut envelope = Map::new();
    envelope.insert("customer_id".into(), json!(customer_id));
    envelope.insert("campaign_id".into(), json!(campaign_id));
    super::segment_performance::insert_period(&mut envelope, window);
    envelope.insert("total".into(), json!(total));
    envelope.insert("returned".into(), json!(returned));
    envelope.insert("audiences".into(), Value::Array(out));
    Ok(Value::Object(envelope))
}

pub fn tools<C: AdsContext>() -> Vec<Tool<C>> {
    vec![
        Tool {
            name: "gads_list_audiences",
            description: "Lists the custom audiences created by the account. audience_type: optional filter on the dimension type present (case-insensitive), e.g. AGE, GENDER, AUDIENCE_SEGMENTS, HOUSEHOLD_INCOME — when given, returns only the audiences that contain at least one dimension of that type. Returns JSON with: audience_id, name, status, dimension_count.",
            input_schema: || {
                json!({
                    "type": "object",
                    "properties": {
                        "customer_id": { "type": "string", "description": "Account ID without dashes" },
                        "audience_type": { "type": ["string", "null"], "description": "Filter on the dimension type (e.g. AGE, GENDER, AUDIENCE_SEGMENTS, HOUSEHOLD_INCOME)" }
                    },
                    "required": ["customer_id"]
                })
            },
            handler: handler_list_audiences,
            cap: None,
            row_sink: None,
        },
        Tool {
            name: "gads_list_user_lists",
            description: "Lists user_list entries (Customer Match, Remarketing, CRM-based). Returns JSON with: user_list_id, name, type, membership_status, members_count_display, members_count_search, match_rate_pct.",
            input_schema: || {
                json!({
                    "type": "object",
                    "properties": {
                        "customer_id": { "type": "string", "description": "Account ID without dashes" }
                    },
                    "required": ["customer_id"]
                })
            },
            handler: handler_list_user_lists,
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
    use std::sync::Arc;

    struct Stub(Value, Arc<std::sync::Mutex<Vec<String>>>);
    impl AdsTransport for Stub {
        fn search_stream(&self, _c: &str, g: &str) -> Result<Value, Error> {
            self.1.lock().unwrap().push(g.to_string());
            Ok(self.0.clone())
        }
        fn post(&self, _p: &str, _b: &Value) -> Result<Value, Error> {
            unimplemented!()
        }
        fn get(&self, _p: &str) -> Result<Value, Error> {
            unimplemented!()
        }
    }

    fn ctx_with_log(rows: Vec<Value>) -> (Context, Arc<std::sync::Mutex<Vec<String>>>) {
        let log = Arc::new(std::sync::Mutex::new(vec![]));
        let mut c = Context::new(Arc::new(Stub(json!([{ "results": rows }]), log.clone())));
        c.today = Arc::new(|| chrono::NaiveDate::from_ymd_opt(2026, 8, 18).unwrap());
        (c, log)
    }

    fn ctx(rows: Vec<Value>) -> Context {
        ctx_with_log(rows).0
    }

    /// Window of the `lookback_days` branch (today fixed at 2026-08-18).
    fn lb(days: i64) -> DateWindow {
        DateWindow::from_lookback(days, chrono::NaiveDate::from_ymd_opt(2026, 8, 18).unwrap())
            .unwrap()
    }

    fn audience_row(id: &str, name: &str, dims: Vec<Value>) -> Value {
        json!({ "audience": { "id": id, "name": name, "status": "ENABLED",
                              "resourceName": format!("customers/1/audiences/{id}"),
                              "dimensions": dims } })
    }

    #[test]
    fn list_audiences_shape_and_dimension_kinds() {
        let c = ctx(vec![audience_row(
            "77",
            "Aud",
            vec![json!({"age": {}}), json!({"householdIncome": {}})],
        )]);
        let out = handler_list_audiences(&c, &json!({"customer_id": "123-456"})).unwrap();
        assert_eq!(out["customer_id"], "123456");
        assert_eq!(out["audience_type_filter"], Value::Null);
        assert_eq!(out["total"], 1);
        let a = &out["audiences"][0];
        assert_eq!(a["audience_id"], "77");
        assert_eq!(a["name"], "Aud");
        assert_eq!(a["status"], "ENABLED");
        assert_eq!(a["dimension_count"], 2);
        // short shape: no description/dimension_types/resource_name
        assert!(a.get("resource_name").is_none());
        let keys: Vec<&String> = a.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["audience_id", "name", "status", "dimension_count"]);
    }

    #[test]
    fn list_audiences_filter_case_insensitive_on_camel() {
        let rows = vec![
            audience_row("1", "A", vec![json!({"audienceSegments": {}})]),
            audience_row("2", "B", vec![json!({"gender": {}})]),
        ];
        let c = ctx(rows.clone());
        let out = handler_list_audiences(
            &c,
            &json!({"customer_id": "1", "audience_type": "audience_segments"}),
        )
        .unwrap();
        assert_eq!(out["total"], 1);
        assert_eq!(out["audiences"][0]["audience_id"], "1");
        assert_eq!(out["audience_type_filter"], "audience_segments");
        // no match → empty list
        let c2 = ctx(rows);
        let out2 = handler_list_audiences(
            &c2,
            &json!({"customer_id": "1", "audience_type": "HOUSEHOLD_INCOME"}),
        )
        .unwrap();
        assert_eq!(out2["total"], 0);
        assert_eq!(out2["audiences"], json!([]));
    }

    #[test]
    fn list_user_lists_shape() {
        let c = ctx(vec![json!({ "userList": {
            "id": "555", "name": "Customers", "type": "REMARKETING",
            "membershipStatus": "OPEN", "sizeForDisplay": "1200",
            "sizeForSearch": "900", "matchRatePercentage": 85.5 } })]);
        let out = handler_list_user_lists(&c, &json!({"customer_id": "1"})).unwrap();
        assert_eq!(out["total"], 1);
        let ul = &out["user_lists"][0];
        assert_eq!(ul["user_list_id"], "555");
        assert_eq!(ul["type"], "REMARKETING");
        assert_eq!(ul["membership_status"], "OPEN");
        assert_eq!(ul["members_count_display"], 1200);
        assert_eq!(ul["members_count_search"], 900);
        assert_eq!(ul["match_rate_pct"], 85.5);
        let keys: Vec<&String> = ul.as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            [
                "user_list_id",
                "name",
                "type",
                "membership_status",
                "members_count_display",
                "members_count_search",
                "match_rate_pct"
            ]
        );
    }

    #[test]
    fn list_user_lists_default_on_fields_missing() {
        let c = ctx(vec![json!({ "userList": { "id": "9", "name": "Empty" } })]);
        let out = handler_list_user_lists(&c, &json!({"customer_id": "1"})).unwrap();
        let ul = &out["user_lists"][0];
        assert_eq!(ul["type"], "UNSPECIFIED");
        assert_eq!(ul["membership_status"], "UNSPECIFIED");
        assert_eq!(ul["members_count_display"], 0);
        assert_eq!(ul["match_rate_pct"], 0.0);
    }

    fn perf_row(
        criterion_id: &str,
        type_name: &str,
        extra: Value,
        display: &str,
        cost_micros: &str,
    ) -> Value {
        let mut cr = json!({ "criterionId": criterion_id, "type": type_name,
                             "displayName": display });
        if let (Some(obj), Some(add)) = (cr.as_object_mut(), extra.as_object()) {
            for (k, v) in add {
                obj.insert(k.clone(), v.clone());
            }
        }
        json!({ "adGroupCriterion": cr,
                "adGroup": { "id": "10", "name": "AG" },
                "campaign": { "id": "20", "name": "C" },
                "metrics": { "impressions": "100", "clicks": "10",
                              "costMicros": cost_micros,
                              "conversions": 1.5, "conversionsValue": 30.0 } })
    }

    #[test]
    fn audience_performance_kind_resolution_and_sort_cost() {
        let rows = vec![
            perf_row(
                "1",
                "USER_LIST",
                json!({"userList": {"userList": "customers/1/userLists/555"}}),
                "List A",
                "2000000",
            ),
            perf_row(
                "2",
                "CUSTOM_AUDIENCE",
                json!({"customAudience": {"customAudience": "customers/1/customAudiences/777"}}),
                "Custom B",
                "5000000",
            ),
            perf_row("3", "KEYWORD", json!({}), "Other", "1000000"),
        ];
        let (c, log) = ctx_with_log(rows);
        let out = audience_performance(&c, "123-456", None, &lb(30)).unwrap();
        assert!(log.lock().unwrap()[0].contains("DURING LAST_30_DAYS"));
        assert_eq!(out["customer_id"], "123456");
        assert_eq!(out["campaign_id"], Value::Null);
        assert_eq!(out["lookback_days"], 30);
        assert_eq!(out["total"], 3);
        assert_eq!(out["returned"], 3);
        let auds = out["audiences"].as_array().unwrap();
        // sorted by cost desc: Custom B (5.0), List A (2.0), Altro (1.0)
        assert_eq!(auds[0]["audience_kind"], "CUSTOM_AUDIENCE");
        assert_eq!(auds[0]["audience_id"], "777");
        assert_eq!(auds[0]["cost"], 5.0);
        assert_eq!(auds[1]["audience_kind"], "USER_LIST");
        assert_eq!(auds[1]["audience_id"], "555");
        assert_eq!(auds[2]["audience_kind"], "KEYWORD");
        assert_eq!(auds[2]["audience_id"], "3"); // fallback criterion_id
        assert_eq!(auds[0]["conversions"], 1.5);
        assert_eq!(auds[0]["ad_group_count"], 1);
        assert_eq!(auds[0]["campaign_count"], 1);
        let keys: Vec<&String> = auds[0].as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            [
                "audience_kind",
                "audience_id",
                "name",
                "ad_group_count",
                "campaign_count",
                "impressions",
                "clicks",
                "cost",
                "conversions",
                "conversions_value"
            ]
        );
    }

    #[test]
    fn audience_performance_aggregates_and_backfill_name() {
        let mut r1 = perf_row(
            "1",
            "USER_LIST",
            json!({"userList": {"userList": "customers/1/userLists/555"}}),
            "",
            "1000000",
        );
        r1["adGroup"]["id"] = json!("11");
        let r2 = perf_row(
            "1",
            "USER_LIST",
            json!({"userList": {"userList": "customers/1/userLists/555"}}),
            "Late name",
            "2000000",
        );
        let c = ctx(vec![r1, r2]);
        let out = audience_performance(&c, "1", None, &lb(7)).unwrap();
        assert_eq!(out["total"], 1);
        let a = &out["audiences"][0];
        assert_eq!(a["name"], "Late name"); // backfill of the empty name
        assert_eq!(a["impressions"], 200);
        assert_eq!(a["cost"], 3.0);
        assert_eq!(a["ad_group_count"], 2);
        assert_eq!(a["campaign_count"], 1);
        assert_eq!(a["conversions"], 3.0);
    }

    #[test]
    fn audience_performance_top_n_50() {
        let rows: Vec<Value> = (1..=60)
            .map(|i| {
                perf_row(
                    &i.to_string(),
                    "KEYWORD",
                    json!({}),
                    "X",
                    &(i * 1_000_000).to_string(),
                )
            })
            .collect();
        let c = ctx(rows);
        let out = audience_performance(&c, "1", None, &lb(30)).unwrap();
        assert_eq!(out["total"], 60);
        assert_eq!(out["returned"], 50);
        assert_eq!(out["audiences"].as_array().unwrap().len(), 50);
        assert_eq!(out["audiences"][0]["cost"], 60.0); // the most expensive one stays
    }

    #[test]
    fn audience_performance_lookback_and_campaign_id_invalid() {
        let c = ctx(vec![]);
        let err = audience_performance(&c, "1", None, &lb(21)).unwrap_err();
        assert_eq!(
            err,
            "invalid lookback_days: 21. Allowed values: [7, 14, 30, 90]"
        );
        let err = audience_performance(&c, "1", Some("abc"), &lb(30)).unwrap_err();
        assert_eq!(err, "invalid literal for int() with base 10: 'abc'");
    }

    #[test]
    fn audience_performance_lookback_90_in_between() {
        // never `DURING LAST_90_DAYS` (a literal the API rejects): the
        // LAST_90_DAYS preset becomes BETWEEN up to yesterday
        let (c, log) = ctx_with_log(vec![]);
        let out = audience_performance(&c, "1", Some("55"), &lb(90)).unwrap();
        let gaql_sent = log.lock().unwrap()[0].clone();
        assert!(!gaql_sent.contains("DURING"));
        assert!(gaql_sent.contains("segments.date BETWEEN '2026-05-20' AND '2026-08-17'"));
        assert!(gaql_sent.contains("AND campaign.id = 55"));
        assert_eq!(out["lookback_days"], 90);
        assert!(out.get("date_range").is_none());
    }

    #[test]
    fn audience_performance_preset_and_custom() {
        let today = chrono::NaiveDate::from_ymd_opt(2026, 8, 18).unwrap();
        let (c, log) = ctx_with_log(vec![]);
        let w = DateWindow::preset("LAST_WEEK_SUN_SAT", today).unwrap();
        let out = audience_performance(&c, "1", None, &w).unwrap();
        assert!(log.lock().unwrap()[0].contains("segments.date DURING LAST_WEEK_SUN_SAT"));
        let keys: Vec<&String> = out.as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            [
                "customer_id",
                "campaign_id",
                "lookback_days",
                "date_range",
                "total",
                "returned",
                "audiences"
            ]
        );
        assert_eq!(out["lookback_days"], Value::Null);
        assert_eq!(out["date_range"], "LAST_WEEK_SUN_SAT");

        let (c, log) = ctx_with_log(vec![]);
        let w = DateWindow::custom(Some("2026-07-01"), Some("2026-07-31"), today).unwrap();
        let out = audience_performance(&c, "1", None, &w).unwrap();
        assert!(
            log.lock().unwrap()[0].contains("segments.date BETWEEN '2026-07-01' AND '2026-07-31'")
        );
        assert_eq!(out["date_range"], "2026-07-01_to_2026-07-31");
    }
}
