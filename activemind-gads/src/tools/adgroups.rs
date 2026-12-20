//! `gads_get_adgroup_performance` — ad group metrics (`compact` defaults to false; the host
//! may cap `ad_groups`, sorted by cost).

use crate::dates::{DateDefaults, DateWindow};
use crate::gaql;
use crate::metrics::base_metrics_from_rest;
use crate::transport::results_from_chunks;
use activemind_utils::Error;
use serde_json::{json, Map, Value};

use activemind_utils::tool::{CapSpec, RowSink, Tool};

use crate::AdsContext;

fn format_adgroup(row: &Value, compact: bool) -> Value {
    let ag = &row["adGroup"];
    let ag_id = crate::metrics::i64_of(&ag["id"]).to_string();
    let mut result = Map::new();
    if compact {
        result.insert("id".into(), json!(ag_id));
        result.insert("name".into(), json!(ag["name"].as_str().unwrap_or("")));
    } else {
        result.insert("ad_group_id".into(), json!(ag_id));
        result.insert(
            "ad_group_name".into(),
            json!(ag["name"].as_str().unwrap_or("")),
        );
        result.insert("status".into(), json!(ag["status"].as_str().unwrap_or("")));
    }
    for (key, val) in base_metrics_from_rest(&row["metrics"], compact) {
        result.insert(key.into(), val);
    }
    Value::Object(result)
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
    let campaign_id = args["campaign_id"]
        .as_str()
        .unwrap_or("")
        .replace('-', "")
        .trim()
        .to_string();
    if campaign_id.is_empty() {
        return Err(Error::invalid("missing campaign_id"));
    }
    let campaign_id = gaql::numeric_id(&campaign_id, "campaign_id")?;
    let compact = args["compact"].as_bool().unwrap_or(false);
    let status_clause = ctx.campaign_status_clause(status.as_deref());

    let gaql_query = format!(
        "SELECT ad_group.id, ad_group.name, ad_group.status, campaign.id, \
         campaign.name, metrics.impressions, metrics.clicks, metrics.cost_micros, \
         metrics.conversions, metrics.conversions_value \
         FROM ad_group WHERE campaign.id = {campaign_id} \
         AND segments.date {date_clause} AND {status_clause} \
         AND ad_group.status != 'REMOVED'"
    );
    let rows = results_from_chunks(&ctx.ads().search_stream(&customer_id, &gaql_query)?)?;

    Ok(json!({
        "customer_id": customer_id,
        "campaign_id": campaign_id,
        "date_range": date_label,
        "ad_groups": rows.iter().map(|r| format_adgroup(r, compact)).collect::<Vec<_>>(),
    }))
}

pub fn tools<C: AdsContext>() -> Vec<Tool<C>> {
    vec![Tool {
        name: "gads_get_adgroup_performance",
        description: "Performance by ad group for a specific campaign. date_range as in the other performance tools (custom start_date/end_date override it, max 365 days). campaign_status: ENABLED | ENABLED_AND_PAUSED (default). compact=true: abbreviated names without derived metrics. Returns JSON with the ad group list and metrics.",
        input_schema: || {
            json!({
                "type": "object",
                "properties": {
                    "customer_id": { "type": "string", "description": "Account ID without dashes" },
                    "campaign_id": { "type": "string", "description": "Campaign ID" },
                    "date_range": { "type": "string", "default": "LAST_30_DAYS" },
                    "campaign_status": { "type": ["string", "null"] },
                    "compact": { "type": "boolean", "default": false },
                    "start_date": { "type": ["string", "null"], "description": "YYYY-MM-DD" },
                    "end_date": { "type": ["string", "null"], "description": "YYYY-MM-DD" }
                },
                "required": ["customer_id", "campaign_id"]
            })
        },
        handler,
        cap: Some(CapSpec {
            row_key: "ad_groups",
            sort_field: Some("cost"),
        }),
        row_sink: Some(RowSink::export_only("ad_groups", "adgroup-perf", "ad-groups")),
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

    fn ctx(body: Value) -> Context {
        let mut c = Context::new(Arc::new(Stub(body)));
        c.today = Arc::new(|| chrono::NaiveDate::from_ymd_opt(2026, 8, 18).unwrap());
        c
    }

    #[test]
    fn shape_full_and_compact() {
        let body = json!([{ "results": [{
            "adGroup": { "id": "77", "name": "AG", "status": "ENABLED" },
            "campaign": { "id": "1", "name": "C" },
            "metrics": { "impressions": "50", "clicks": "5", "costMicros": "1000000",
                          "conversions": 1.0, "conversionsValue": 30.0 }
        }] }]);
        let c = ctx(body);
        let out = handler(&c, &json!({"customer_id": "1", "campaign_id": "9-9"})).unwrap();
        assert_eq!(out["campaign_id"], "99");
        let ag = &out["ad_groups"][0];
        assert_eq!(ag["ad_group_id"], "77");
        assert_eq!(ag["cost"], 1.0);
        assert_eq!(ag["ctr_percent"], 10.0);

        let out = handler(
            &c,
            &json!({"customer_id": "1", "campaign_id": "99", "compact": true}),
        )
        .unwrap();
        let ag = &out["ad_groups"][0];
        assert_eq!(ag["id"], "77");
        assert_eq!(ag["impressions"], 50); // FULL metric names in compact mode too
        assert!(ag.get("ctr_percent").is_none());
        assert!(ag.get("status").is_none());
    }

    #[test]
    fn campaign_id_required() {
        let c = ctx(json!([]));
        assert!(handler(&c, &json!({"customer_id": "1"})).is_err());
    }
}
