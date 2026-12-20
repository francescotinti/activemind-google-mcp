//! `gads_get_ad_schedule`: reads the ad schedule criteria of a campaign.
//! The write siblings (`gads_set_ad_schedule`/`gads_remove_ad_schedule`) are
//! not part of this module.
//!
//! Quirk kept for output compatibility: the payload carries the RAW
//! `customer_id` (as passed, dashes included); it is normalised only for
//! the GAQL. `campaign_id` must parse as an integer: non-numeric → local
//! error, never sent in a query.

use crate::gaql;
use crate::metrics::i64_of;
use crate::transport::results_from_chunks;
use activemind_utils::pyish::enum_name;
use activemind_utils::Error;
use serde_json::{json, Value};

use activemind_utils::tool::Tool;

use crate::AdsContext;

fn handler<C: AdsContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    let raw_customer_id = args["customer_id"].as_str().unwrap_or("");
    let customer_id = gaql::clean_customer_id(raw_customer_id);
    if customer_id.is_empty() {
        return Err(Error::invalid("missing customer_id"));
    }
    let campaign_arg = args["campaign_id"].as_str().unwrap_or("");
    let campaign_id: i64 = campaign_arg.trim().parse().map_err(|_| {
        Error::invalid(format!(
            "invalid literal for int() with base 10: '{campaign_arg}'"
        ))
    })?;
    let query = format!(
        "SELECT campaign_criterion.criterion_id, \
         campaign_criterion.ad_schedule.day_of_week, \
         campaign_criterion.ad_schedule.start_hour, \
         campaign_criterion.ad_schedule.end_hour \
         FROM campaign_criterion \
         WHERE campaign_criterion.type = 'AD_SCHEDULE' \
         AND campaign_criterion.status = 'ENABLED' \
         AND campaign.id = {campaign_id}"
    );
    let rows = results_from_chunks(&ctx.ads().search_stream(&customer_id, &query)?)?;
    let schedules: Vec<Value> = rows
        .iter()
        .map(|row| {
            let cc = &row["campaignCriterion"];
            json!({
                "criterion_id": i64_of(&cc["criterionId"]).to_string(),
                "day_of_week": enum_name(&cc["adSchedule"]["dayOfWeek"]),
                "start_hour": i64_of(&cc["adSchedule"]["startHour"]),
                "end_hour": i64_of(&cc["adSchedule"]["endHour"]),
            })
        })
        .collect();
    Ok(json!({
        "customer_id": raw_customer_id,
        "campaign_id": campaign_arg,
        "schedules": schedules,
        "total": schedules.len(),
    }))
}

pub fn tools<C: AdsContext>() -> Vec<Tool<C>> {
    vec![Tool {
        name: "gads_get_ad_schedule",
        description: "Reads the ENABLED ad schedule criteria of a campaign. Empty list = no time slot = serving 24/7. Returns JSON with a list of {criterion_id, day_of_week, start_hour, end_hour}.",
        input_schema: || {
            json!({
                "type": "object",
                "properties": {
                    "customer_id": { "type": "string", "description": "Account ID without dashes, e.g. 1234567890" },
                    "campaign_id": { "type": "string", "description": "Campaign ID" }
                },
                "required": ["customer_id", "campaign_id"]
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

    struct Fake(Value);
    impl AdsTransport for Fake {
        fn search_stream(&self, _cid: &str, _gaql: &str) -> Result<Value, Error> {
            Ok(self.0.clone())
        }
        fn post(&self, _p: &str, _b: &Value) -> Result<Value, Error> {
            unimplemented!()
        }
        fn get(&self, _p: &str) -> Result<Value, Error> {
            unimplemented!()
        }
    }

    #[test]
    fn schedules_shape_and_customer_id_raw() {
        let ctx = Context::new(Arc::new(Fake(json!([{"results": [
            {"campaignCriterion": {"criterionId": "300100", "adSchedule":
                {"dayOfWeek": "MONDAY", "startHour": 6, "endHour": 24}}},
            {"campaignCriterion": {"criterionId": "300101", "adSchedule":
                {"dayOfWeek": "SUNDAY"}}},
        ]}]))));
        let out = handler(
            &ctx,
            &json!({"customer_id": "123-456-7890", "campaign_id": "9"}),
        )
        .unwrap();
        assert_eq!(out["customer_id"], "123-456-7890"); // RAW, kept for output compatibility
        assert_eq!(out["total"], 2);
        assert_eq!(
            out["schedules"][0],
            json!({"criterion_id": "300100", "day_of_week": "MONDAY",
                   "start_hour": 6, "end_hour": 24})
        );
        // start/end missing → 0
        assert_eq!(out["schedules"][1]["start_hour"], 0);
        assert_eq!(out["schedules"][1]["end_hour"], 0);

        let err = handler(&ctx, &json!({"customer_id": "1", "campaign_id": "abc"})).unwrap_err();
        assert_eq!(err, "invalid literal for int() with base 10: 'abc'");
    }
}
