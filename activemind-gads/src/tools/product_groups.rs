//! `gads_get_shopping_product_groups` + `gads_get_pmax_product_groups` — the read side of the
//! product group trees. The partition mutations are not in this module.
//!
//! Quirks kept for output compatibility:
//! - `adgroup_id` / `asset_group_id` are interpolated VERBATIM into the GAQL: no numeric
//!   validation.
//! - `cpc_bid_micros`: 0 (or missing) emits null, otherwise a JSON number.
//! - `parent_resource_name`: empty/missing string emits null.
//! - `listing_source` (PMax): an unset enum (0 = UNSPECIFIED, a missing field in REST) emits
//!   null, NEVER the string "UNSPECIFIED".
//! - `dimension`: an empty case value → null. Mind the REST encoding: the caseValue of the
//!   "everything else" nodes arrives as an EMPTY oneof submessage (e.g. `{"productBrand": {}}`)
//!   and an empty oneof submessage maps to null. So: caseValue missing OR recursively empty →
//!   null; {"type": "OTHER", "value": null} is left only for dimensions outside the chain
//!   that carry real content (e.g. product_channel_exclusivity set).
//! - CATEGORY: `value` = the category id as a string; PRODUCT_TYPE/CATEGORY also carry
//!   `level` = the enum name (unset → "UNSPECIFIED").
//! - CUSTOM_LABEL: the type is `CUSTOM_LABEL_<last char of the INDEXn name>`; when the enum
//!   name does not start with "INDEX" (e.g. "UNSPECIFIED") the whole name is appended →
//!   "CUSTOM_LABEL_UNSPECIFIED".
//! - A single `extract_dimension` serves both tools: Shopping and PMax case values share the
//!   same shape.

use crate::gaql;
use crate::metrics::i64_of;
use crate::transport::results_from_chunks;
use activemind_utils::Error;
use serde_json::{json, Value};

use activemind_utils::tool::Tool;

use crate::AdsContext;

use activemind_utils::pyish::{enum_name, str_or_null};

fn nonempty_str(v: &Value) -> Option<&str> {
    v.as_str().filter(|s| !s.is_empty())
}

/// Whether an enum is set: unset (0/UNSPECIFIED, a missing field in REST) counts as not
/// set.
fn truthy_enum(v: &Value) -> Option<&str> {
    v.as_str().filter(|s| !s.is_empty() && *s != "UNSPECIFIED")
}

/// Extracts the dimension from a REST `caseValue` (Shopping and PMax share the shape).
fn extract_dimension(cv: &Value) -> Value {
    if !cv.is_object() {
        return Value::Null;
    }
    if let Some(v) = nonempty_str(&cv["productItemId"]["value"]) {
        return json!({ "type": "ITEM_ID", "value": v });
    }
    if let Some(v) = nonempty_str(&cv["productBrand"]["value"]) {
        return json!({ "type": "BRAND", "value": v });
    }
    if let Some(v) = nonempty_str(&cv["productType"]["value"]) {
        return json!({
            "type": "PRODUCT_TYPE",
            "value": v,
            "level": enum_name(&cv["productType"]["level"]),
        });
    }
    let category_id = i64_of(&cv["productCategory"]["categoryId"]);
    if category_id != 0 {
        return json!({
            "type": "CATEGORY",
            "value": category_id.to_string(),
            "level": enum_name(&cv["productCategory"]["level"]),
        });
    }
    if let Some(v) = nonempty_str(&cv["productCustomAttribute"]["value"]) {
        let idx = enum_name(&cv["productCustomAttribute"]["index"]);
        // Last char of an `INDEXn` name, otherwise the whole name.
        let label_num = if idx.starts_with("INDEX") {
            &idx[idx.len() - 1..]
        } else {
            idx
        };
        return json!({ "type": format!("CUSTOM_LABEL_{label_num}"), "value": v });
    }
    if let Some(v) = truthy_enum(&cv["productCondition"]["condition"]) {
        return json!({ "type": "CONDITION", "value": v });
    }
    if let Some(v) = truthy_enum(&cv["productChannel"]["channel"]) {
        return json!({ "type": "CHANNEL", "value": v });
    }
    // The whole caseValue is checked for content: the REST "everything else"
    // nodes (`{"productBrand": {}}`) are empty → null. OTHER only when there
    // is real content outside the chain above.
    if recursively_empty(cv) {
        return Value::Null;
    }
    json!({ "type": "OTHER", "value": null })
}

/// True when the Value carries no content: null, an empty object, or one whose
/// members are all recursively empty (REST omits defaults, so any scalar
/// present = content).
fn recursively_empty(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::Object(m) => m.values().all(recursively_empty),
        _ => false,
    }
}

fn get_shopping_product_groups_handler<C: AdsContext>(
    ctx: &C,
    args: &Value,
) -> Result<Value, Error> {
    let customer_id = gaql::clean_customer_id(args["customer_id"].as_str().unwrap_or(""));
    if customer_id.is_empty() {
        return Err(Error::invalid("missing customer_id"));
    }
    let adgroup_id = gaql::numeric_id(args["adgroup_id"].as_str().unwrap_or(""), "adgroup_id")?;

    let query = format!(
        "SELECT ad_group_criterion.resource_name, ad_group_criterion.criterion_id, \
         ad_group_criterion.listing_group.type, \
         ad_group_criterion.listing_group.parent_ad_group_criterion, \
         ad_group_criterion.negative, ad_group_criterion.cpc_bid_micros, \
         ad_group_criterion.status, \
         ad_group_criterion.listing_group.case_value.product_item_id.value, \
         ad_group_criterion.listing_group.case_value.product_brand.value, \
         ad_group_criterion.listing_group.case_value.product_condition.condition, \
         ad_group_criterion.listing_group.case_value.product_type.value, \
         ad_group_criterion.listing_group.case_value.product_type.level, \
         ad_group_criterion.listing_group.case_value.product_channel.channel, \
         ad_group_criterion.listing_group.case_value.product_custom_attribute.value, \
         ad_group_criterion.listing_group.case_value.product_custom_attribute.index, \
         ad_group_criterion.listing_group.case_value.product_category.category_id, \
         ad_group_criterion.listing_group.case_value.product_category.level \
         FROM ad_group_criterion \
         WHERE ad_group_criterion.type = LISTING_GROUP \
         AND ad_group.id = {adgroup_id}"
    );
    let rows = results_from_chunks(&ctx.ads().search_stream(&customer_id, &query)?)?;

    let nodes: Vec<Value> = rows
        .iter()
        .map(|row| {
            let crit = &row["adGroupCriterion"];
            let lg = &crit["listingGroup"];
            let bid = i64_of(&crit["cpcBidMicros"]);
            json!({
                "resource_name": crit["resourceName"].as_str().unwrap_or(""),
                "criterion_id": i64_of(&crit["criterionId"]).to_string(),
                "type": enum_name(&lg["type"]),
                "parent_resource_name": str_or_null(&lg["parentAdGroupCriterion"]),
                "negative": crit["negative"].as_bool().unwrap_or(false),
                "cpc_bid_micros": if bid != 0 { json!(bid) } else { Value::Null },
                "status": enum_name(&crit["status"]),
                "dimension": extract_dimension(&lg["caseValue"]),
            })
        })
        .collect();

    Ok(json!({
        "customer_id": customer_id,
        "adgroup_id": adgroup_id,
        "nodes_count": nodes.len(),
        "nodes": nodes,
    }))
}

fn get_pmax_product_groups_handler<C: AdsContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    let customer_id = gaql::clean_customer_id(args["customer_id"].as_str().unwrap_or(""));
    if customer_id.is_empty() {
        return Err(Error::invalid("missing customer_id"));
    }
    let asset_group_id = args["asset_group_id"].as_str().unwrap_or("");
    read_pmax_tree(ctx.ads(), &customer_id, asset_group_id)
}

/// PMax tree read, reusable outside the tool registry: a mutation layer can call it to
/// read the current tree before writing. Same value as the tool handler; cleaning
/// `customer_id` is up to the caller.
pub fn read_pmax_tree(
    ads: &dyn crate::transport::AdsTransport,
    customer_id: &str,
    asset_group_id: &str,
) -> Result<Value, Error> {
    let asset_group_id = &gaql::numeric_id(asset_group_id, "asset_group_id")?;
    let query = format!(
        "SELECT asset_group_listing_group_filter.resource_name, \
         asset_group_listing_group_filter.id, \
         asset_group_listing_group_filter.type, \
         asset_group_listing_group_filter.parent_listing_group_filter, \
         asset_group_listing_group_filter.listing_source, \
         asset_group_listing_group_filter.case_value.product_item_id.value, \
         asset_group_listing_group_filter.case_value.product_brand.value, \
         asset_group_listing_group_filter.case_value.product_condition.condition, \
         asset_group_listing_group_filter.case_value.product_type.value, \
         asset_group_listing_group_filter.case_value.product_type.level, \
         asset_group_listing_group_filter.case_value.product_channel.channel, \
         asset_group_listing_group_filter.case_value.product_custom_attribute.value, \
         asset_group_listing_group_filter.case_value.product_custom_attribute.index, \
         asset_group_listing_group_filter.case_value.product_category.category_id, \
         asset_group_listing_group_filter.case_value.product_category.level \
         FROM asset_group_listing_group_filter \
         WHERE asset_group_listing_group_filter.asset_group = \
         'customers/{customer_id}/assetGroups/{asset_group_id}'"
    );
    let rows = results_from_chunks(&ads.search_stream(customer_id, &query)?)?;

    let nodes: Vec<Value> = rows
        .iter()
        .map(|row| {
            let f = &row["assetGroupListingGroupFilter"];
            // Unset enum → null, never "UNSPECIFIED".
            let listing_source = match truthy_enum(&f["listingSource"]) {
                Some(s) => json!(s),
                None => Value::Null,
            };
            json!({
                "resource_name": f["resourceName"].as_str().unwrap_or(""),
                "filter_id": i64_of(&f["id"]).to_string(),
                "type": enum_name(&f["type"]),
                "parent_resource_name": str_or_null(&f["parentListingGroupFilter"]),
                "listing_source": listing_source,
                "dimension": extract_dimension(&f["caseValue"]),
            })
        })
        .collect();

    Ok(json!({
        "customer_id": customer_id,
        "asset_group_id": asset_group_id,
        "nodes_count": nodes.len(),
        "nodes": nodes,
    }))
}

pub fn tools<C: AdsContext>() -> Vec<Tool<C>> {
    vec![
        Tool {
            name: "gads_get_shopping_product_groups",
            description: "Reads the product group (listing group) tree of a Shopping ad group. Returns the hierarchical structure with node type (SUBDIVISION/UNIT), dimension (ITEM_ID, BRAND, CONDITION, etc.), bid and status.",
            input_schema: || {
                json!({
                    "type": "object",
                    "properties": {
                        "customer_id": { "type": "string", "description": "Account ID without dashes" },
                        "adgroup_id": { "type": "string", "description": "Shopping ad group ID" }
                    },
                    "required": ["customer_id", "adgroup_id"]
                })
            },
            handler: get_shopping_product_groups_handler,
            cap: None,
            row_sink: None,
        },
        Tool {
            name: "gads_get_pmax_product_groups",
            description: "Reads the listing group filter tree of a PMax asset group. Returns the hierarchical structure with node type (SUBDIVISION/UNIT_INCLUDED/UNIT_EXCLUDED), dimension and listing source.",
            input_schema: || {
                json!({
                    "type": "object",
                    "properties": {
                        "customer_id": { "type": "string", "description": "Account ID without dashes" },
                        "asset_group_id": { "type": "string", "description": "PMax asset group ID" }
                    },
                    "required": ["customer_id", "asset_group_id"]
                })
            },
            handler: get_pmax_product_groups_handler,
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
        body: Value,
        last_query: Mutex<String>,
    }
    impl AdsTransport for Stub {
        fn search_stream(&self, _c: &str, g: &str) -> Result<Value, Error> {
            *self.last_query.lock().unwrap() = g.to_string();
            Ok(self.body.clone())
        }
        fn post(&self, _p: &str, _b: &Value) -> Result<Value, Error> {
            unimplemented!()
        }
        fn get(&self, _p: &str) -> Result<Value, Error> {
            unimplemented!()
        }
    }

    struct ErrStub;
    impl AdsTransport for ErrStub {
        fn search_stream(&self, _c: &str, _g: &str) -> Result<Value, Error> {
            Err("simulated API error".into())
        }
        fn post(&self, _p: &str, _b: &Value) -> Result<Value, Error> {
            unimplemented!()
        }
        fn get(&self, _p: &str) -> Result<Value, Error> {
            unimplemented!()
        }
    }

    fn ctx_with(rows: Vec<Value>) -> (Context, Arc<Stub>) {
        let stub = Arc::new(Stub {
            body: json!([{ "results": rows }]),
            last_query: Mutex::new(String::new()),
        });
        (Context::new(stub.clone()), stub)
    }

    fn keys_of(v: &Value) -> Vec<&str> {
        v.as_object()
            .unwrap()
            .keys()
            .map(std::string::String::as_str)
            .collect()
    }

    #[test]
    fn shopping_shape_complete_and_order_keys() {
        let (c, stub) = ctx_with(vec![json!({ "adGroupCriterion": {
            "resourceName": "customers/1/adGroupCriteria/10~100",
            "criterionId": "100",
            "status": "ENABLED",
            "cpcBidMicros": "550000",
            "listingGroup": {
                "type": "UNIT",
                "parentAdGroupCriterion": "customers/1/adGroupCriteria/10~99",
                "caseValue": { "productItemId": { "value": "SKU-1" } }
            }
        }})]);
        let out = get_shopping_product_groups_handler(
            &c,
            &json!({"customer_id": "1-2-3", "adgroup_id": "10"}),
        )
        .unwrap();
        assert_eq!(
            keys_of(&out),
            ["customer_id", "adgroup_id", "nodes_count", "nodes"]
        );
        assert_eq!(out["customer_id"], "123");
        assert_eq!(out["adgroup_id"], "10");
        assert_eq!(out["nodes_count"], 1);
        let n = &out["nodes"][0];
        assert_eq!(
            keys_of(n),
            [
                "resource_name",
                "criterion_id",
                "type",
                "parent_resource_name",
                "negative",
                "cpc_bid_micros",
                "status",
                "dimension"
            ]
        );
        assert_eq!(n["resource_name"], "customers/1/adGroupCriteria/10~100");
        assert_eq!(n["criterion_id"], "100");
        assert_eq!(n["type"], "UNIT");
        assert_eq!(
            n["parent_resource_name"],
            "customers/1/adGroupCriteria/10~99"
        );
        assert_eq!(n["negative"], false);
        assert_eq!(n["cpc_bid_micros"], 550000);
        assert_eq!(n["status"], "ENABLED");
        assert_eq!(
            n["dimension"],
            json!({ "type": "ITEM_ID", "value": "SKU-1" })
        );
        assert_eq!(keys_of(&n["dimension"]), ["type", "value"]);

        let q = stub.last_query.lock().unwrap().clone();
        assert!(q.contains("ad_group_criterion.type = LISTING_GROUP"));
        assert!(q.ends_with("AND ad_group.id = 10"));
        assert!(q.contains("ad_group_criterion.listing_group.case_value.product_category.level"));
    }

    #[test]
    fn shopping_tree_multilevel() {
        // Root SUBDIVISION with no caseValue, UNIT child with a brand, negative
        // "everything else" with an empty submessage (→ null).
        let (c, _) = ctx_with(vec![
            json!({ "adGroupCriterion": {
                "resourceName": "customers/1/adGroupCriteria/10~1",
                "criterionId": "1", "status": "ENABLED",
                "listingGroup": { "type": "SUBDIVISION" }
            }}),
            json!({ "adGroupCriterion": {
                "resourceName": "customers/1/adGroupCriteria/10~2",
                "criterionId": "2", "status": "ENABLED",
                "cpcBidMicros": "300000",
                "listingGroup": {
                    "type": "UNIT",
                    "parentAdGroupCriterion": "customers/1/adGroupCriteria/10~1",
                    "caseValue": { "productBrand": { "value": "Acme" } }
                }
            }}),
            json!({ "adGroupCriterion": {
                "resourceName": "customers/1/adGroupCriteria/10~3",
                "criterionId": "3", "status": "ENABLED", "negative": true,
                "listingGroup": {
                    "type": "UNIT",
                    "parentAdGroupCriterion": "customers/1/adGroupCriteria/10~1",
                    "caseValue": { "productBrand": {} }
                }
            }}),
        ]);
        let out = get_shopping_product_groups_handler(
            &c,
            &json!({"customer_id": "1", "adgroup_id": "10"}),
        )
        .unwrap();
        assert_eq!(out["nodes_count"], 3);
        let root = &out["nodes"][0];
        assert_eq!(root["type"], "SUBDIVISION");
        assert_eq!(root["parent_resource_name"], Value::Null);
        assert_eq!(root["cpc_bid_micros"], Value::Null);
        assert_eq!(root["dimension"], Value::Null); // caseValue missing → null
        let child = &out["nodes"][1];
        assert_eq!(
            child["parent_resource_name"],
            "customers/1/adGroupCriteria/10~1"
        );
        assert_eq!(
            child["dimension"],
            json!({ "type": "BRAND", "value": "Acme" })
        );
        let other = &out["nodes"][2];
        assert_eq!(other["negative"], true);
        assert_eq!(other["cpc_bid_micros"], Value::Null); // 0/missing → null
                                                          // empty caseValue → null
        assert_eq!(other["dimension"], Value::Null);
    }

    #[test]
    fn shopping_dimension_variants() {
        fn node_with(cv: Value) -> Value {
            json!({ "adGroupCriterion": {
                "resourceName": "r", "criterionId": "1", "status": "ENABLED",
                "listingGroup": { "type": "UNIT", "caseValue": cv }
            }})
        }
        let (c, _) = ctx_with(vec![
            node_with(json!({ "productType": { "value": "shoes", "level": "LEVEL2" } })),
            node_with(json!({ "productCategory": { "categoryId": "632", "level": "LEVEL1" } })),
            node_with(
                json!({ "productCustomAttribute": { "value": "seasonal", "index": "INDEX3" } }),
            ),
            node_with(json!({ "productCondition": { "condition": "NEW" } })),
            node_with(json!({ "productChannel": { "channel": "ONLINE" } })),
        ]);
        let out = get_shopping_product_groups_handler(
            &c,
            &json!({"customer_id": "1", "adgroup_id": "10"}),
        )
        .unwrap();
        let dims: Vec<&Value> = out["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| &n["dimension"])
            .collect();
        assert_eq!(
            *dims[0],
            json!({ "type": "PRODUCT_TYPE", "value": "shoes", "level": "LEVEL2" })
        );
        assert_eq!(keys_of(dims[0]), ["type", "value", "level"]);
        assert_eq!(
            *dims[1],
            json!({ "type": "CATEGORY", "value": "632", "level": "LEVEL1" })
        );
        assert_eq!(
            *dims[2],
            json!({ "type": "CUSTOM_LABEL_3", "value": "seasonal" })
        );
        assert_eq!(*dims[3], json!({ "type": "CONDITION", "value": "NEW" }));
        assert_eq!(*dims[4], json!({ "type": "CHANNEL", "value": "ONLINE" }));
    }

    #[test]
    fn shopping_empty() {
        let (c, _) = ctx_with(vec![]);
        let out = get_shopping_product_groups_handler(
            &c,
            &json!({"customer_id": "1", "adgroup_id": "10"}),
        )
        .unwrap();
        assert_eq!(out["nodes_count"], 0);
        assert_eq!(out["nodes"], json!([]));
    }

    #[test]
    fn shopping_error_api_propagated() {
        let c = Context::new(Arc::new(ErrStub));
        let err = get_shopping_product_groups_handler(
            &c,
            &json!({"customer_id": "1", "adgroup_id": "10"}),
        )
        .unwrap_err();
        assert_eq!(err, "simulated API error");
    }

    #[test]
    fn customer_id_missing_error() {
        let (c, _) = ctx_with(vec![]);
        let err =
            get_shopping_product_groups_handler(&c, &json!({"adgroup_id": "10"})).unwrap_err();
        assert_eq!(err, "missing customer_id");
        let err =
            get_pmax_product_groups_handler(&c, &json!({"asset_group_id": "77"})).unwrap_err();
        assert_eq!(err, "missing customer_id");
    }

    #[test]
    fn pmax_shape_complete_and_order_keys() {
        let (c, stub) = ctx_with(vec![json!({ "assetGroupListingGroupFilter": {
            "resourceName": "customers/1/assetGroupListingGroupFilters/77~5",
            "id": "5",
            "type": "UNIT_INCLUDED",
            "parentListingGroupFilter": "customers/1/assetGroupListingGroupFilters/77~4",
            "listingSource": "SHOPPING",
            "caseValue": { "productItemId": { "value": "SKU-9" } }
        }})]);
        let out = get_pmax_product_groups_handler(
            &c,
            &json!({"customer_id": "1", "asset_group_id": "77"}),
        )
        .unwrap();
        assert_eq!(
            keys_of(&out),
            ["customer_id", "asset_group_id", "nodes_count", "nodes"]
        );
        assert_eq!(out["customer_id"], "1");
        assert_eq!(out["asset_group_id"], "77");
        assert_eq!(out["nodes_count"], 1);
        let n = &out["nodes"][0];
        assert_eq!(
            keys_of(n),
            [
                "resource_name",
                "filter_id",
                "type",
                "parent_resource_name",
                "listing_source",
                "dimension"
            ]
        );
        assert_eq!(
            n["resource_name"],
            "customers/1/assetGroupListingGroupFilters/77~5"
        );
        assert_eq!(n["filter_id"], "5");
        assert_eq!(n["type"], "UNIT_INCLUDED");
        assert_eq!(
            n["parent_resource_name"],
            "customers/1/assetGroupListingGroupFilters/77~4"
        );
        assert_eq!(n["listing_source"], "SHOPPING");
        assert_eq!(
            n["dimension"],
            json!({ "type": "ITEM_ID", "value": "SKU-9" })
        );

        let q = stub.last_query.lock().unwrap().clone();
        assert!(q.contains("FROM asset_group_listing_group_filter"));
        assert!(q.ends_with(
            "asset_group_listing_group_filter.asset_group = \
             'customers/1/assetGroups/77'"
        ));
    }

    #[test]
    fn pmax_root_listing_source_and_case_value_missing() {
        // Root SUBDIVISION: missing parent → null, missing listingSource
        // (unset enum) → null, missing caseValue → dimension null.
        let (c, _) = ctx_with(vec![json!({ "assetGroupListingGroupFilter": {
            "resourceName": "customers/1/assetGroupListingGroupFilters/77~4",
            "id": "4",
            "type": "SUBDIVISION"
        }})]);
        let out = get_pmax_product_groups_handler(
            &c,
            &json!({"customer_id": "1", "asset_group_id": "77"}),
        )
        .unwrap();
        let n = &out["nodes"][0];
        assert_eq!(n["parent_resource_name"], Value::Null);
        assert_eq!(n["listing_source"], Value::Null);
        assert_eq!(n["dimension"], Value::Null);
    }

    #[test]
    fn pmax_everything_else_dimension_null() {
        // Real REST shape: the "everything else" node carries an empty oneof
        // submessage → it maps to null, NOT {"type": "OTHER"}.
        let (c, _) = ctx_with(vec![json!({ "assetGroupListingGroupFilter": {
            "resourceName": "customers/1/assetGroupListingGroupFilters/77~6",
            "id": "6",
            "type": "UNIT_EXCLUDED",
            "parentListingGroupFilter": "customers/1/assetGroupListingGroupFilters/77~4",
            "listingSource": "SHOPPING",
            "caseValue": { "productItemId": {} }
        }})]);
        let out = get_pmax_product_groups_handler(
            &c,
            &json!({"customer_id": "1", "asset_group_id": "77"}),
        )
        .unwrap();
        assert_eq!(out["nodes"][0]["dimension"], Value::Null);
    }

    #[test]
    fn pmax_dimension_outside_chain_with_content_other() {
        // caseValue with real content but outside the chain of branches
        // (e.g. channel exclusivity): not empty → OTHER.
        let (c, _) = ctx_with(vec![json!({ "assetGroupListingGroupFilter": {
            "resourceName": "customers/1/assetGroupListingGroupFilters/77~7",
            "id": "7",
            "type": "UNIT_INCLUDED",
            "caseValue": { "productChannelExclusivity":
                           { "channelExclusivity": "SINGLE_CHANNEL" } }
        }})]);
        let out = get_pmax_product_groups_handler(
            &c,
            &json!({"customer_id": "1", "asset_group_id": "77"}),
        )
        .unwrap();
        assert_eq!(
            out["nodes"][0]["dimension"],
            json!({ "type": "OTHER", "value": Value::Null })
        );
    }

    #[test]
    fn pmax_empty() {
        let (c, _) = ctx_with(vec![]);
        let out = get_pmax_product_groups_handler(
            &c,
            &json!({"customer_id": "1", "asset_group_id": "77"}),
        )
        .unwrap();
        assert_eq!(out["nodes_count"], 0);
        assert_eq!(out["nodes"], json!([]));
    }

    #[test]
    fn pmax_error_api_propagated() {
        let c = Context::new(Arc::new(ErrStub));
        let err = get_pmax_product_groups_handler(
            &c,
            &json!({"customer_id": "1", "asset_group_id": "77"}),
        )
        .unwrap_err();
        assert_eq!(err, "simulated API error");
    }
}
