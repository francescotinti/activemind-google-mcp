//! Shared GAQL vocabulary.

use activemind_utils::Error;

/// Removes everything that is not a digit (dashes, spaces) from a customer id.
pub fn clean_customer_id(raw: &str) -> String {
    raw.chars().filter(char::is_ascii_digit).collect()
}

/// Campaign active by status (the default of [`crate::context::AdsContext`]).
pub(crate) const CAMPAIGN_ENABLED_CLAUSE: &str = "campaign.status = 'ENABLED'";

/// Enabled and paused: only removed campaigns are excluded.
pub(crate) const CAMPAIGN_NOT_REMOVED_CLAUSE: &str = "campaign.status != 'REMOVED'";

const VALID_CAMPAIGN_STATUS_FILTERS: [&str; 2] = ["ENABLED", "ENABLED_AND_PAUSED"];

/// Validates the `campaign_status` filter (error messages are part of the contract).
pub fn validate_campaign_status_filter(
    campaign_status: Option<&str>,
) -> Result<Option<String>, Error> {
    let Some(cs) = campaign_status else {
        return Ok(None);
    };
    let cs = cs.trim().to_uppercase().replace(' ', "_");
    if !VALID_CAMPAIGN_STATUS_FILTERS.contains(&cs.as_str()) {
        return Err(Error::invalid(format!(
            "invalid campaign_status: '{cs}'. Allowed values: {}",
            VALID_CAMPAIGN_STATUS_FILTERS.join(", ")
        )));
    }
    Ok(Some(cs))
}

const VALID_SORT_FIELDS: [(&str, &str); 4] = [
    ("impressions", "metrics.impressions"),
    ("clicks", "metrics.clicks"),
    ("cost", "metrics.cost_micros"),
    ("conversions", "metrics.conversions"),
];

/// Validates `sort_by` (error messages, including the key order, are part of the contract).
pub(crate) fn validate_sort_by(sort_by: &str) -> Result<&'static str, Error> {
    let key = sort_by.trim().to_lowercase();
    VALID_SORT_FIELDS
        .iter()
        .find(|(k, _)| *k == key)
        .map(|(_, field)| *field)
        .ok_or_else(|| {
            format!(
                "invalid sort_by: '{key}'. Allowed values: {}",
                VALID_SORT_FIELDS.map(|(k, _)| k).join(", ")
            )
        })
        .map_err(Error::invalid)
}

/// A numeric id that goes into a GAQL text as it is: dashes and outer spaces
/// are dropped, anything but digits is refused.
pub fn numeric_id(raw: &str, what: &str) -> Result<String, Error> {
    let cleaned = raw.replace('-', "").trim().to_string();
    if cleaned.is_empty() || !cleaned.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Error::invalid(format!(
            "invalid {what}: '{raw}' (digits only)"
        )));
    }
    Ok(cleaned)
}

/// An enum name that goes into a GAQL text between quotes: upper-cased and
/// trimmed, only letters, digits and underscores.
pub fn enum_name(raw: &str, what: &str) -> Result<String, Error> {
    let norm = raw.to_uppercase().trim().to_string();
    if norm.is_empty()
        || !norm
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
    {
        return Err(Error::invalid(format!(
            "invalid {what}: '{raw}' (letters, digits and underscores only)"
        )));
    }
    Ok(norm)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_customer_id_strips_dashes() {
        assert_eq!(clean_customer_id("123-456-7890"), "1234567890");
        assert_eq!(clean_customer_id("abc"), "");
    }
}
