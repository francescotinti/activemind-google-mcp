//! `gads_list_accounts` (no cap, no row sink; the output is a top-level JSON
//! ARRAY, not an object).
//!
//! The GAQL runs on the manager account, through
//! `ctx.ads().login_customer_id()`.
//!
//! Notes:
//! - the tool has no side effects;
//! - `status_filter` is a truthiness check: an empty string means no filter;
//!   a whitespace-only string filters on "" (in practice an empty list).

use crate::transport::results_from_chunks;
use activemind_utils::Error;
use serde_json::{json, Map, Value};

use activemind_utils::tool::Tool;

use crate::AdsContext;

const GAQL_LIST_ACCOUNTS: &str = "SELECT customer_client.id, \
    customer_client.descriptive_name, customer_client.status, \
    customer_client.currency_code, customer_client.time_zone \
    FROM customer_client WHERE customer_client.manager = FALSE";

/// Formats one account row (fixed key order).
fn format_account(row: &Value) -> Value {
    let cc = &row["customerClient"];
    let id = match &cc["id"] {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    };
    let mut out = Map::new();
    out.insert("customer_id".into(), json!(id));
    out.insert(
        "name".into(),
        json!(cc["descriptiveName"].as_str().unwrap_or("")),
    );
    out.insert("status".into(), json!(cc["status"].as_str().unwrap_or("")));
    out.insert(
        "currency".into(),
        json!(cc["currencyCode"].as_str().unwrap_or("")),
    );
    out.insert(
        "timezone".into(),
        json!(cc["timeZone"].as_str().unwrap_or("")),
    );
    Value::Object(out)
}

fn handler<C: AdsContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    let mcc = ctx.ads().login_customer_id();
    let mut rows = results_from_chunks(&ctx.ads().search_stream(&mcc, GAQL_LIST_ACCOUNTS)?)?;
    // The host of the tool decides which accounts to show.
    ctx.retain_visible_accounts(&mut rows);
    let mut accounts: Vec<Value> = rows.iter().map(format_account).collect();

    // An empty `status_filter` means no filter; otherwise it is uppercased,
    // trimmed and compared for exact equality.
    if let Some(raw) = args["status_filter"].as_str() {
        if !raw.is_empty() {
            let wanted = raw.to_uppercase().trim().to_string();
            accounts.retain(|a| a["status"].as_str() == Some(wanted.as_str()));
        }
    }

    Ok(Value::Array(accounts))
}

pub fn tools<C: AdsContext>() -> Vec<Tool<C>> {
    vec![Tool {
        name: "gads_list_accounts",
        description: "Lists all Google Ads accounts linked to the MCC. Optional status_filter: ENABLED | CANCELED | CLOSED (when omitted, returns all accounts). Returns JSON with: customer_id, name, status, currency, timezone for each non-manager account.",
        input_schema: || {
            json!({
                "type": "object",
                "properties": {
                    "status_filter": {
                        "type": ["string", "null"],
                        "description": "Filter by status — ENABLED | CANCELED | CLOSED"
                    }
                },
                "required": []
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
    use std::sync::Arc;

    /// MCC stub: answers with a fixed response and records the cid used.
    struct MccStub(Value, std::sync::Mutex<Vec<String>>);
    impl AdsTransport for MccStub {
        fn search_stream(&self, cid: &str, _gaql: &str) -> Result<Value, Error> {
            self.1.lock().unwrap().push(cid.to_string());
            Ok(self.0.clone())
        }
        fn login_customer_id(&self) -> String {
            "9990001111".into()
        }
        fn post(&self, _p: &str, _b: &Value) -> Result<Value, Error> {
            unimplemented!()
        }
        fn get(&self, _p: &str) -> Result<Value, Error> {
            unimplemented!()
        }
    }

    fn ctx_with(stub: MccStub) -> (Context, Arc<MccStub>) {
        let stub = Arc::new(stub);
        let mut c = Context::new(stub.clone());
        c.today = Arc::new(|| chrono::NaiveDate::from_ymd_opt(2026, 8, 18).unwrap());
        (c, stub)
    }

    fn cc_row(id: &str, name: &str, status: &str) -> Value {
        json!({ "customerClient": {
            "id": id, "descriptiveName": name, "status": status,
            "currencyCode": "EUR", "timeZone": "Europe/Rome" } })
    }

    fn chunks(rows: Vec<Value>) -> Value {
        json!([{ "results": rows }])
    }

    #[test]
    fn list_account_shape_and_query_on_mcc() {
        let (c, stub) = ctx_with(MccStub(
            chunks(vec![
                cc_row("111", "Client A", "ENABLED"),
                cc_row("222", "Client B", "CANCELED"),
            ]),
            std::sync::Mutex::new(vec![]),
        ));
        let out = handler(&c, &json!({})).unwrap();
        // query run on the login_customer_id
        assert_eq!(stub.1.lock().unwrap().as_slice(), ["9990001111"]);
        let arr = out.as_array().unwrap();
        assert_eq!(arr.len(), 2);
        let a = &arr[0];
        assert_eq!(a["customer_id"], "111");
        assert_eq!(a["name"], "Client A");
        assert_eq!(a["status"], "ENABLED");
        assert_eq!(a["currency"], "EUR");
        assert_eq!(a["timezone"], "Europe/Rome");
        // fixed key order
        let keys: Vec<&String> = a.as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            ["customer_id", "name", "status", "currency", "timezone"]
        );
    }

    #[test]
    fn status_filter_case_insensitive() {
        let (c, _) = ctx_with(MccStub(
            chunks(vec![
                cc_row("111", "A", "ENABLED"),
                cc_row("222", "B", "CANCELED"),
                cc_row("333", "C", "ENABLED"),
            ]),
            std::sync::Mutex::new(vec![]),
        ));
        let out = handler(&c, &json!({"status_filter": "enabled"})).unwrap();
        let ids: Vec<&str> = out
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["customer_id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["111", "333"]);
    }

    #[test]
    fn empty_status_filter_does_not_filter() {
        let (c, _) = ctx_with(MccStub(
            chunks(vec![cc_row("111", "A", "ENABLED")]),
            std::sync::Mutex::new(vec![]),
        ));
        let out = handler(&c, &json!({"status_filter": ""})).unwrap();
        assert_eq!(out.as_array().unwrap().len(), 1);
        let out = handler(&c, &json!({"status_filter": Value::Null})).unwrap();
        assert_eq!(out.as_array().unwrap().len(), 1);
    }

    #[test]
    fn no_account_from_empty_array_and_numeric_id_stringified() {
        let (c, _) = ctx_with(MccStub(chunks(vec![]), std::sync::Mutex::new(vec![])));
        assert_eq!(handler(&c, &json!({})).unwrap(), json!([]));

        // id as a JSON Number (not a string): still output as a string
        let (c, _) = ctx_with(MccStub(
            chunks(vec![
                json!({ "customerClient": { "id": 444, "status": "ENABLED" } }),
            ]),
            std::sync::Mutex::new(vec![]),
        ));
        let out = handler(&c, &json!({})).unwrap();
        let a = &out[0];
        assert_eq!(a["customer_id"], "444");
        assert_eq!(a["name"], ""); // descriptive_name absent → "" (proto default)
    }
}
