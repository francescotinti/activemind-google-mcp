//! Dates and periods: validation of date ranges, conversion of a range to its
//! bounds, GAQL date clauses, custom ranges and comparison periods.
//! Error messages are part of the output contract and must not change.
//!
//! `today` is always injected by the caller (the context): tests pin the
//! date.
//!
//! `DateWindow` is the period of EVERY performance tool: the handler resolves it
//! once with `DateWindow::from_args` and passes it to the internal functions.

use activemind_utils::Error;
use chrono::{Datelike, Days, NaiveDate};
use serde_json::Value;

/// The 13 accepted periods: the 6 original ones, then the 7 Google Ads presets
/// (the order is the one used in the "Allowed values" message).
const VALID_DATE_RANGES: [&str; 13] = [
    "LAST_7_DAYS",
    "LAST_14_DAYS",
    "LAST_30_DAYS",
    "THIS_MONTH",
    "LAST_MONTH",
    "LAST_90_DAYS",
    "TODAY",
    "YESTERDAY",
    "LAST_BUSINESS_WEEK",
    "THIS_WEEK_SUN_TODAY",
    "THIS_WEEK_MON_TODAY",
    "LAST_WEEK_SUN_SAT",
    "LAST_WEEK_MON_SUN",
];

/// LAST_90_DAYS is NOT a valid GAQL literal: it is handled with BETWEEN.
const NATIVE_GAQL_RANGES: [&str; 12] = [
    "LAST_7_DAYS",
    "LAST_14_DAYS",
    "LAST_30_DAYS",
    "THIS_MONTH",
    "LAST_MONTH",
    "TODAY",
    "YESTERDAY",
    "LAST_BUSINESS_WEEK",
    "THIS_WEEK_SUN_TODAY",
    "THIS_WEEK_MON_TODAY",
    "LAST_WEEK_SUN_SAT",
    "LAST_WEEK_MON_SUN",
];

const VALID_COMPARE_RANGES: [&str; 3] = ["PREVIOUS_PERIOD", "PREVIOUS_MONTH", "PREVIOUS_YEAR"];

pub(crate) fn validate_date_range(date_range: &str) -> Result<String, Error> {
    let dr = date_range.trim().to_uppercase();
    if !VALID_DATE_RANGES.contains(&dr.as_str()) {
        return Err(Error::invalid(format!(
            "invalid date_range: '{dr}'. Allowed values: {}",
            VALID_DATE_RANGES.join(", ")
        )));
    }
    Ok(dr)
}

pub(crate) fn date_range_to_bounds(
    date_range: &str,
    today: NaiveDate,
) -> Result<(NaiveDate, NaiveDate), Error> {
    let yesterday = today - Days::new(1);
    // Weeks: Monday and Sunday of the week of `today` (Monday = 0).
    let weekday = u64::from(today.weekday().num_days_from_monday());
    let mon = today - Days::new(weekday);
    let sun = today - Days::new((weekday + 1) % 7);
    match date_range {
        // LAST_N end yesterday; TODAY and THIS_* include today by design.
        "TODAY" => Ok((today, today)),
        "YESTERDAY" => Ok((yesterday, yesterday)),
        "LAST_BUSINESS_WEEK" => Ok((mon - Days::new(7), mon - Days::new(3))),
        "THIS_WEEK_MON_TODAY" => Ok((mon, today)),
        "THIS_WEEK_SUN_TODAY" => Ok((sun, today)),
        "LAST_WEEK_MON_SUN" => Ok((mon - Days::new(7), mon - Days::new(1))),
        "LAST_WEEK_SUN_SAT" => Ok((sun - Days::new(7), sun - Days::new(1))),
        "LAST_7_DAYS" => Ok((today - Days::new(7), yesterday)),
        "LAST_14_DAYS" => Ok((today - Days::new(14), yesterday)),
        "LAST_30_DAYS" => Ok((today - Days::new(30), yesterday)),
        "LAST_90_DAYS" => Ok((today - Days::new(90), yesterday)),
        "THIS_MONTH" => Ok((today.with_day(1).unwrap(), today)),
        "LAST_MONTH" => {
            let first_this_month = today.with_day(1).unwrap();
            let last_prev_month = first_this_month - Days::new(1);
            Ok((last_prev_month.with_day(1).unwrap(), last_prev_month))
        }
        other => Err(Error::invalid(format!("unsupported date_range: {other}"))),
    }
}

pub fn build_date_range_clause(date_range: &str, today: NaiveDate) -> Result<String, Error> {
    Ok(DateWindow::preset(date_range, today)?.gaql_clause())
}

/// Validates `lookback_days`; the error message is kept for output compatibility.
pub(crate) fn validate_lookback_days(lookback_days: i64) -> Result<i64, Error> {
    if !(1..=365).contains(&lookback_days) {
        return Err(Error::invalid(format!(
            "invalid lookback_days: {lookback_days}. Expected an integer in [1, 365]."
        )));
    }
    Ok(lookback_days)
}

/// A tool's default for `DateWindow::from_args` when both the dates and
/// `date_range` are missing: a preset, or the legacy `lookback_days` parameter
/// (segments tool only) with its default.
#[derive(Debug, Clone, Copy)]
pub enum DateDefaults {
    Preset(&'static str),
    Lookback(i64),
}

/// The period of a performance tool, resolved ONCE by the handler and passed to
/// the internal functions. `native` is the GAQL literal to use with `DURING`
/// (None = `BETWEEN` on the bounds); `lookback_days` is set only on the legacy
/// `lookback_days` branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DateWindow {
    pub start: NaiveDate,
    pub end: NaiveDate,
    pub label: String,
    pub native: Option<&'static str>,
    pub lookback_days: Option<i64>,
}

impl DateWindow {
    /// A `date_range` preset (validated, upper case).
    pub fn preset(date_range: &str, today: NaiveDate) -> Result<Self, Error> {
        let dr = validate_date_range(date_range)?;
        let (start, end) = date_range_to_bounds(&dr, today)?;
        let native = NATIVE_GAQL_RANGES.iter().copied().find(|n| *n == dr);
        Ok(Self {
            start,
            end,
            label: dr,
            native,
            lookback_days: None,
        })
    }

    /// Free range `start_date`/`end_date` (both given, ordered, not in the
    /// future, at most 365 days).
    pub(crate) fn custom(
        start_date: Option<&str>,
        end_date: Option<&str>,
        today: NaiveDate,
    ) -> Result<Self, Error> {
        let (start, end) = validate_custom_date_range(start_date, end_date, today)?;
        Ok(Self::between(start, end))
    }

    /// Legacy branch of the segments tool: 7/14/30 as a native literal, any
    /// other value as `BETWEEN` including today (start = today - (n-1)).
    pub(crate) fn from_lookback(lookback_days: i64, today: NaiveDate) -> Result<Self, Error> {
        let days = validate_lookback_days(lookback_days)?;
        let mut window = if matches!(days, 7 | 14 | 30) {
            Self::preset(&format!("LAST_{days}_DAYS"), today)?
        } else {
            Self::between(today - Days::new((days - 1) as u64), today)
        };
        window.lookback_days = Some(days);
        Ok(window)
    }

    /// Precedence: `start_date`/`end_date` (either one is enough to enter the
    /// custom branch) > `date_range` > `lookback_days` (if the tool supports it)
    /// > the tool's default.
    pub fn from_args(
        args: &Value,
        defaults: &DateDefaults,
        today: NaiveDate,
    ) -> Result<Self, Error> {
        let start_date = args["start_date"].as_str();
        let end_date = args["end_date"].as_str();
        if start_date.is_some() || end_date.is_some() {
            return Self::custom(start_date, end_date, today);
        }
        if let Some(dr) = args["date_range"].as_str() {
            return Self::preset(dr, today);
        }
        match *defaults {
            DateDefaults::Lookback(default_days) => Self::from_lookback(
                args["lookback_days"].as_i64().unwrap_or(default_days),
                today,
            ),
            DateDefaults::Preset(date_range) => Self::preset(date_range, today),
        }
    }

    fn between(start: NaiveDate, end: NaiveDate) -> Self {
        Self {
            start,
            end,
            label: format!("{start}_to_{end}"),
            native: None,
            lookback_days: None,
        }
    }

    /// Clause to put after `segments.date`.
    pub fn gaql_clause(&self) -> String {
        match self.native {
            Some(literal) => format!("DURING {literal}"),
            None => self.between_clause(),
        }
    }

    /// Always `BETWEEN` on the bounds (tools that reason on the edges of the
    /// period: geo, weekly).
    pub(crate) fn between_clause(&self) -> String {
        format!("BETWEEN '{}' AND '{}'", self.start, self.end)
    }

    /// Comparison period (`PREVIOUS_PERIOD` | `PREVIOUS_MONTH` |
    /// `PREVIOUS_YEAR`, already validated), always as `BETWEEN`.
    pub(crate) fn previous(&self, compare_range: &str) -> Result<Self, Error> {
        let (start, end) = compute_previous_bounds(self.start, self.end, compare_range)?;
        Ok(Self::between(start, end))
    }
}

fn parse_iso_date(value: &str, label: &str) -> Result<NaiveDate, Error> {
    NaiveDate::parse_from_str(value.trim(), "%Y-%m-%d").map_err(|_| {
        Error::invalid(format!(
            "invalid {label}: '{value}'. Expected format 'YYYY-MM-DD'."
        ))
    })
}

pub(crate) fn validate_custom_date_range(
    start_date: Option<&str>,
    end_date: Option<&str>,
    today: NaiveDate,
) -> Result<(NaiveDate, NaiveDate), Error> {
    let (Some(s), Some(e)) = (start_date, end_date) else {
        return Err(Error::invalid(
            "start_date and end_date must be given both or neither.",
        ));
    };
    let start = parse_iso_date(s, "start_date")?;
    let end = parse_iso_date(e, "end_date")?;
    if start > end {
        return Err(Error::invalid(format!(
            "start_date ({start}) must be <= end_date ({end})."
        )));
    }
    if start > today || end > today {
        return Err(Error::invalid(format!(
            "start_date/end_date cannot be in the future (today: {today})."
        )));
    }
    let span_days = (end - start).num_days() + 1;
    if span_days > 365 {
        return Err(Error::invalid(format!(
            "Range too wide: {span_days} days (max 365)."
        )));
    }
    Ok((start, end))
}

/// Returns (clause, label). A custom range wins over the enum; only one of the
/// two bounds is an error.
pub fn resolve_date_clause(
    date_range: &str,
    start_date: Option<&str>,
    end_date: Option<&str>,
    today: NaiveDate,
) -> Result<(String, String), Error> {
    let window = if start_date.is_some() || end_date.is_some() {
        DateWindow::custom(start_date, end_date, today)?
    } else {
        DateWindow::preset(date_range, today)?
    };
    Ok((window.gaql_clause(), window.label))
}

pub(crate) fn validate_compare_range(compare_range: Option<&str>) -> Result<Option<String>, Error> {
    let Some(cr) = compare_range else {
        return Ok(None);
    };
    let cr = cr.trim().to_uppercase();
    if !VALID_COMPARE_RANGES.contains(&cr.as_str()) {
        return Err(Error::invalid(format!(
            "invalid compare_range: '{cr}'. Allowed values: {}",
            VALID_COMPARE_RANGES.join(", ")
        )));
    }
    Ok(Some(cr))
}

fn last_day_of_month(year: i32, month: u32) -> u32 {
    for day in (28..=31).rev() {
        if NaiveDate::from_ymd_opt(year, month, day).is_some() {
            return day;
        }
    }
    28
}

/// Bounds of the comparison period (month ends and February 29 are clamped to
/// the last day of the month / February 28).
pub(crate) fn compute_previous_bounds(
    start: NaiveDate,
    end: NaiveDate,
    compare_range: &str,
) -> Result<(NaiveDate, NaiveDate), Error> {
    match compare_range {
        "PREVIOUS_PERIOD" => {
            let days = (end - start).num_days() + 1;
            let prev_end = start - Days::new(1);
            let prev_start = prev_end - Days::new((days - 1) as u64);
            Ok((prev_start, prev_end))
        }
        "PREVIOUS_MONTH" => {
            let shift = |d: NaiveDate, clamp: bool| -> Result<NaiveDate, Error> {
                let (y, m) = if d.month() == 1 {
                    (d.year() - 1, 12)
                } else {
                    (d.year(), d.month() - 1)
                };
                match NaiveDate::from_ymd_opt(y, m, d.day()) {
                    Some(nd) => Ok(nd),
                    None if clamp => Ok(NaiveDate::from_ymd_opt(y, m, last_day_of_month(y, m))
                        .expect("valid last day")),
                    // Only the month of the start date is replaced: a day that does
                    // not exist in the previous month is an error.
                    None => Err(Error::invalid(format!(
                        "day is out of range for month: {}-{:02}-{:02}",
                        y,
                        m,
                        d.day()
                    ))),
                }
            };
            Ok((shift(start, false)?, shift(end, true)?))
        }
        "PREVIOUS_YEAR" => {
            let prev_start = NaiveDate::from_ymd_opt(start.year() - 1, start.month(), start.day())
                .ok_or_else(|| {
                    format!(
                        "day is out of range for month: {}-{:02}-{:02}",
                        start.year() - 1,
                        start.month(),
                        start.day()
                    )
                })
                .map_err(Error::invalid)?;
            let prev_end = NaiveDate::from_ymd_opt(end.year() - 1, end.month(), end.day())
                .unwrap_or_else(|| {
                    // February 29 → February 28 of a non-leap year
                    NaiveDate::from_ymd_opt(end.year() - 1, end.month(), 28).expect("28 is valid")
                });
            Ok((prev_start, prev_end))
        }
        other => Err(Error::invalid(format!(
            "unsupported compare_range: {other}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    #[test]
    fn bounds_last_n_days() {
        let today = d(2026, 8, 18);
        assert_eq!(
            date_range_to_bounds("LAST_7_DAYS", today).unwrap(),
            (d(2026, 8, 11), d(2026, 8, 17))
        );
        assert_eq!(
            date_range_to_bounds("LAST_90_DAYS", today).unwrap(),
            (d(2026, 5, 20), d(2026, 8, 17))
        );
    }

    #[test]
    fn bounds_this_and_last_month() {
        let today = d(2026, 8, 18);
        assert_eq!(
            date_range_to_bounds("THIS_MONTH", today).unwrap(),
            (d(2026, 8, 1), d(2026, 8, 18))
        );
        assert_eq!(
            date_range_to_bounds("LAST_MONTH", today).unwrap(),
            (d(2026, 7, 1), d(2026, 7, 31))
        );
    }

    #[test]
    fn clause_native_and_between() {
        let today = d(2026, 8, 18);
        assert_eq!(
            build_date_range_clause("LAST_30_DAYS", today).unwrap(),
            "DURING LAST_30_DAYS"
        );
        assert_eq!(
            build_date_range_clause("last_90_days", today).unwrap(),
            "BETWEEN '2026-05-20' AND '2026-08-17'"
        );
    }

    #[test]
    fn resolve_custom_wins_on_enum() {
        let today = d(2026, 8, 18);
        let (clause, label) = resolve_date_clause(
            "LAST_30_DAYS",
            Some("2026-08-01"),
            Some("2026-08-10"),
            today,
        )
        .unwrap();
        assert_eq!(clause, "BETWEEN '2026-08-01' AND '2026-08-10'");
        assert_eq!(label, "2026-08-01_to_2026-08-10");
        // only one of the two = error
        assert!(resolve_date_clause("LAST_30_DAYS", Some("2026-08-01"), None, today).is_err());
    }

    #[test]
    fn custom_range_constraints() {
        let today = d(2026, 8, 18);
        assert!(validate_custom_date_range(Some("2026-08-10"), Some("2026-08-01"), today).is_err());
        assert!(validate_custom_date_range(Some("2026-08-01"), Some("2026-08-19"), today).is_err());
        assert!(
            validate_custom_date_range(Some("2025-01-01"), Some("2026-08-01"), today).is_err(),
            "over 365 days"
        );
    }

    #[test]
    fn previous_period() {
        let (s, e) =
            compute_previous_bounds(d(2026, 8, 11), d(2026, 8, 17), "PREVIOUS_PERIOD").unwrap();
        assert_eq!((s, e), (d(2026, 8, 4), d(2026, 8, 10)));
    }

    #[test]
    fn previous_month_clamps_to_month_end() {
        // March 31 → February 28 (end clamped), start March 1 → February 1
        let (s, e) =
            compute_previous_bounds(d(2026, 3, 1), d(2026, 3, 31), "PREVIOUS_MONTH").unwrap();
        assert_eq!((s, e), (d(2026, 2, 1), d(2026, 2, 28)));
    }

    #[test]
    fn previous_year_on_a_leap_year() {
        let (s, e) =
            compute_previous_bounds(d(2024, 2, 1), d(2024, 2, 29), "PREVIOUS_YEAR").unwrap();
        assert_eq!((s, e), (d(2023, 2, 1), d(2023, 2, 28)));
    }

    /// The seven newer presets with an injected `today`: Sunday, Monday and
    /// Wednesday (Sunday is the edge case of THIS_WEEK_SUN_TODAY).
    #[test]
    fn new_presets_on_sunday_monday_wednesday() {
        use chrono::Weekday;
        let sunday = d(2026, 10, 25);
        let monday = sunday + Days::new(1);
        let wednesday = sunday + Days::new(3);
        assert_eq!(sunday.weekday(), Weekday::Sun);
        assert_eq!(monday.weekday(), Weekday::Mon);
        assert_eq!(wednesday.weekday(), Weekday::Wed);
        let b = |dr: &str, today: NaiveDate| date_range_to_bounds(dr, today).unwrap();

        // Sunday 25/10: Monday of the week = 19/10, Sunday = today
        assert_eq!(b("TODAY", sunday), (sunday, sunday));
        assert_eq!(b("YESTERDAY", sunday), (d(2026, 10, 24), d(2026, 10, 24)));
        assert_eq!(
            b("LAST_BUSINESS_WEEK", sunday),
            (d(2026, 10, 12), d(2026, 10, 16))
        );
        assert_eq!(b("THIS_WEEK_MON_TODAY", sunday), (d(2026, 10, 19), sunday));
        assert_eq!(b("THIS_WEEK_SUN_TODAY", sunday), (sunday, sunday));
        assert_eq!(
            b("LAST_WEEK_MON_SUN", sunday),
            (d(2026, 10, 12), d(2026, 10, 18))
        );
        assert_eq!(
            b("LAST_WEEK_SUN_SAT", sunday),
            (d(2026, 10, 18), d(2026, 10, 24))
        );

        // Monday 26/10: Monday = today, Sunday = yesterday
        assert_eq!(b("TODAY", monday), (monday, monday));
        assert_eq!(b("YESTERDAY", monday), (sunday, sunday));
        assert_eq!(
            b("LAST_BUSINESS_WEEK", monday),
            (d(2026, 10, 19), d(2026, 10, 23))
        );
        assert_eq!(b("THIS_WEEK_MON_TODAY", monday), (monday, monday));
        assert_eq!(b("THIS_WEEK_SUN_TODAY", monday), (sunday, monday));
        assert_eq!(
            b("LAST_WEEK_MON_SUN", monday),
            (d(2026, 10, 19), d(2026, 10, 25))
        );
        assert_eq!(
            b("LAST_WEEK_SUN_SAT", monday),
            (d(2026, 10, 18), d(2026, 10, 24))
        );

        // Wednesday 28/10
        assert_eq!(
            b("LAST_BUSINESS_WEEK", wednesday),
            (d(2026, 10, 19), d(2026, 10, 23))
        );
        assert_eq!(b("THIS_WEEK_MON_TODAY", wednesday), (monday, wednesday));
        assert_eq!(b("THIS_WEEK_SUN_TODAY", wednesday), (sunday, wednesday));
        assert_eq!(
            b("LAST_WEEK_MON_SUN", wednesday),
            (d(2026, 10, 19), d(2026, 10, 25))
        );
        assert_eq!(
            b("LAST_WEEK_SUN_SAT", wednesday),
            (d(2026, 10, 18), d(2026, 10, 24))
        );
    }

    #[test]
    fn new_presets_are_literal_during() {
        let today = d(2026, 10, 28);
        for dr in [
            "TODAY",
            "YESTERDAY",
            "LAST_BUSINESS_WEEK",
            "THIS_WEEK_SUN_TODAY",
            "THIS_WEEK_MON_TODAY",
            "LAST_WEEK_SUN_SAT",
            "LAST_WEEK_MON_SUN",
        ] {
            assert_eq!(
                build_date_range_clause(dr, today).unwrap(),
                format!("DURING {dr}")
            );
        }
    }

    #[test]
    fn allowed_values_list_the_13_presets() {
        assert_eq!(
            validate_date_range("LAST_YEAR").unwrap_err(),
            "invalid date_range: 'LAST_YEAR'. Allowed values: LAST_7_DAYS, \
             LAST_14_DAYS, LAST_30_DAYS, THIS_MONTH, LAST_MONTH, LAST_90_DAYS, TODAY, \
             YESTERDAY, LAST_BUSINESS_WEEK, THIS_WEEK_SUN_TODAY, THIS_WEEK_MON_TODAY, \
             LAST_WEEK_SUN_SAT, LAST_WEEK_MON_SUN"
        );
    }

    #[test]
    fn window_preset_native_and_between() {
        let today = d(2026, 8, 18);
        let w = DateWindow::preset("last_30_days", today).unwrap();
        assert_eq!(w.label, "LAST_30_DAYS");
        assert_eq!(w.native, Some("LAST_30_DAYS"));
        assert_eq!((w.start, w.end), (d(2026, 7, 19), d(2026, 8, 17)));
        assert_eq!(w.gaql_clause(), "DURING LAST_30_DAYS");
        assert_eq!(w.between_clause(), "BETWEEN '2026-07-19' AND '2026-08-17'");
        let w90 = DateWindow::preset("LAST_90_DAYS", today).unwrap();
        assert_eq!(w90.native, None);
        assert_eq!(w90.gaql_clause(), "BETWEEN '2026-05-20' AND '2026-08-17'");
    }

    #[test]
    fn window_from_args_precedence_and_default() {
        let today = d(2026, 8, 18);
        let defaults = DateDefaults::Preset("LAST_7_DAYS");
        // no arguments: the tool's default
        let w = DateWindow::from_args(&json!({}), &defaults, today).unwrap();
        assert_eq!(w.label, "LAST_7_DAYS");
        // explicit date_range
        let w =
            DateWindow::from_args(&json!({"date_range": "yesterday"}), &defaults, today).unwrap();
        assert_eq!(w.gaql_clause(), "DURING YESTERDAY");
        // start/end win over date_range
        let w = DateWindow::from_args(
            &json!({"date_range": "LAST_30_DAYS", "start_date": "2026-08-01",
                    "end_date": "2026-08-10"}),
            &defaults,
            today,
        )
        .unwrap();
        assert_eq!(w.label, "2026-08-01_to_2026-08-10");
        assert_eq!(w.gaql_clause(), "BETWEEN '2026-08-01' AND '2026-08-10'");
        assert_eq!(w.native, None);
        // a single date: error
        assert_eq!(
            DateWindow::from_args(&json!({"end_date": "2026-08-10"}), &defaults, today)
                .unwrap_err(),
            "start_date and end_date must be given both or neither."
        );
        // future and beyond 365 days
        assert!(DateWindow::from_args(
            &json!({"start_date": "2026-08-01", "end_date": "2026-08-19"}),
            &defaults,
            today
        )
        .is_err());
        assert_eq!(
            DateWindow::from_args(
                &json!({"start_date": "2025-08-01", "end_date": "2026-08-10"}),
                &defaults,
                today
            )
            .unwrap_err(),
            "Range too wide: 375 days (max 365)."
        );
        // lookback_days is ignored if the tool does not support it
        let w = DateWindow::from_args(&json!({"lookback_days": 60}), &defaults, today).unwrap();
        assert_eq!(w.label, "LAST_7_DAYS");
        assert_eq!(w.lookback_days, None);
    }

    #[test]
    fn window_lookback_compat_today_included() {
        let today = d(2026, 8, 18);
        let defaults = DateDefaults::Lookback(30);
        // default: lookback 30 → native literal
        let w = DateWindow::from_args(&json!({}), &defaults, today).unwrap();
        assert_eq!(w.lookback_days, Some(30));
        assert_eq!(w.gaql_clause(), "DURING LAST_30_DAYS");
        // 60: BETWEEN including today (start = today - 59)
        let w = DateWindow::from_args(&json!({"lookback_days": 60}), &defaults, today).unwrap();
        assert_eq!(w.lookback_days, Some(60));
        assert_eq!(w.gaql_clause(), "BETWEEN '2026-06-20' AND '2026-08-18'");
        // 90: BETWEEN including today here too, never DURING LAST_90_DAYS
        let w = DateWindow::from_args(&json!({"lookback_days": 90}), &defaults, today).unwrap();
        assert_eq!(w.gaql_clause(), "BETWEEN '2026-05-21' AND '2026-08-18'");
        // date_range and custom dates win over lookback_days
        let w = DateWindow::from_args(
            &json!({"lookback_days": 60, "date_range": "LAST_MONTH"}),
            &defaults,
            today,
        )
        .unwrap();
        assert_eq!(w.lookback_days, None);
        assert_eq!(w.label, "LAST_MONTH");
        // out of range: the legacy message
        assert_eq!(
            DateWindow::from_args(&json!({"lookback_days": 0}), &defaults, today).unwrap_err(),
            "invalid lookback_days: 0. Expected an integer in [1, 365]."
        );
    }

    #[test]
    fn window_previous_is_the_previous_period() {
        let today = d(2026, 8, 18);
        let w = DateWindow::preset("LAST_7_DAYS", today).unwrap();
        let p = w.previous("PREVIOUS_PERIOD").unwrap();
        assert_eq!((p.start, p.end), (d(2026, 8, 4), d(2026, 8, 10)));
        assert_eq!(p.native, None);
        assert_eq!(p.label, "2026-08-04_to_2026-08-10");
        assert_eq!(p.gaql_clause(), "BETWEEN '2026-08-04' AND '2026-08-10'");
    }

    #[test]
    fn compare_range_validation() {
        assert_eq!(
            validate_compare_range(Some("previous_period")).unwrap(),
            Some("PREVIOUS_PERIOD".into())
        );
        assert_eq!(validate_compare_range(None).unwrap(), None);
        assert!(validate_compare_range(Some("LAST_YEAR")).is_err());
    }
}
