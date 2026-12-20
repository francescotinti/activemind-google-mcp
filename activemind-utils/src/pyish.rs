//! Shared Python-style semantics.
//!
//! Single source for behaviours the output depends on: CPython `round()`,
//! `str(id)` on REST int64-as-string fields, `x or None` on strings, float
//! epoch, `.name` of proto enums. Rounding contract: half-even on the TRUE
//! binary value of the double (`from_f64_retain`, never the lossy `from_f64`),
//! never `format!("{:.2}")` nor `(x*100).round()/100`.

use rust_decimal::prelude::ToPrimitive;
use rust_decimal::{Decimal, RoundingStrategy};
use serde_json::{json, Value};

/// CPython's `round(x, dp)`: half-even on the TRUE binary value of the double.
pub fn py_round(x: f64, dp: u32) -> f64 {
    Decimal::from_f64_retain(x).map_or(x, |d| {
        d.round_dp_with_strategy(dp, RoundingStrategy::MidpointNearestEven)
            .to_f64()
            .unwrap_or(x)
    })
}

/// Rounds to 2 decimal places (half-even on the true value of the double).
pub fn py_round2(x: f64) -> f64 {
    py_round(x, 2)
}

/// Rounds to 1 decimal place, same rule.
pub fn round1_f64(x: f64) -> f64 {
    py_round(x, 1)
}

/// Rounds to 2 decimal places, same rule (legacy alias).
pub fn round2_f64(x: f64) -> f64 {
    py_round(x, 2)
}

/// Rounds to 3 decimal places, same rule.
pub fn round3_f64(x: f64) -> f64 {
    py_round(x, 3)
}

/// String form of an id from a REST int64-as-string field (tolerates Numbers).
/// NB: do NOT merge with variants that go through an integer (`i64` +
/// `to_string`, null → "0"): the difference is deliberate.
pub fn id_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    }
}

/// Missing or empty string → null.
pub fn str_or_null(v: &Value) -> Value {
    match v.as_str() {
        Some(s) if !s.is_empty() => json!(s),
        _ => Value::Null,
    }
}

/// Name of a REST enum: missing/non-string → "UNSPECIFIED".
/// NB: an EMPTY string stays ""; variants that map "" → "UNSPECIFIED" are
/// deliberately distinct.
pub fn enum_name(v: &Value) -> &str {
    v.as_str().unwrap_or("UNSPECIFIED")
}

/// Universal newlines: `\r\n` and a lone `\r` → `\n`. Use it wherever text
/// read from a file must not depend on its line endings (without it, CRLF
/// files differ byte for byte).
pub fn universal_newlines(s: &str) -> String {
    s.replace("\r\n", "\n").replace('\r', "\n")
}

/// Reads a file as strict UTF-8 with universal newlines. The decoding error
/// uses the same text as `fs::read_to_string`.
pub fn py_read_text(path: &std::path::Path) -> std::io::Result<String> {
    let bytes = std::fs::read(path)?;
    let text = String::from_utf8(bytes).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "stream did not contain valid UTF-8",
        )
    })?;
    Ok(universal_newlines(&text))
}

/// Float seconds since the epoch (0.0 on a pre-1970 clock).
pub fn epoch_now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Equivalence micro-test: the semantics on edge inputs must stay those of
    /// CPython's `round()`.
    #[test]
    fn py_round_half_even_on_ties() {
        assert_eq!(py_round(0.5, 0), 0.0);
        assert_eq!(py_round(1.5, 0), 2.0);
        assert_eq!(py_round(2.5, 0), 2.0);
        assert_eq!(py_round(-0.5, 0), 0.0);
        assert_eq!(py_round(-1.5, 0), -2.0);
        // 0.125 is exact in binary: a true tie → half-even.
        assert_eq!(py_round(0.125, 2), 0.12);
        assert_eq!(py_round(0.375, 2), 0.38);
        // 2.675 in binary is 2.67499999…: rounding to 2 places gives 2.67.
        assert_eq!(py_round(2.675, 2), 2.67);
    }

    #[test]
    fn py_round_dp_wrappers_equivalent() {
        for x in [1.2345, -9.8765, 0.0, 1e12 + 0.5, -0.0055] {
            assert_eq!(py_round2(x), py_round(x, 2));
            assert_eq!(round1_f64(x), py_round(x, 1));
            assert_eq!(round2_f64(x), py_round(x, 2));
            assert_eq!(round3_f64(x), py_round(x, 3));
        }
    }

    #[test]
    fn py_round_not_finite_passthrough() {
        assert!(py_round(f64::NAN, 2).is_nan());
        assert_eq!(py_round(f64::INFINITY, 2), f64::INFINITY);
        assert_eq!(py_round(f64::NEG_INFINITY, 2), f64::NEG_INFINITY);
    }

    #[test]
    fn universal_newlines_crlf_and_cr_lone() {
        assert_eq!(universal_newlines("a\r\nb\rc\n"), "a\nb\nc\n");
        assert_eq!(universal_newlines("plain"), "plain");
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path().join("pyish_urt");
        std::fs::write(&d, b"line1\r\nline2\r\n").unwrap();
        assert_eq!(py_read_text(&d).unwrap(), "line1\nline2\n");
        std::fs::write(&d, [0xff, 0xfe]).unwrap();
        assert!(py_read_text(&d).is_err());
    }

    #[test]
    fn id_str_str_or_null_enum_name() {
        assert_eq!(id_str(&json!("123")), "123");
        assert_eq!(id_str(&json!(123)), "123");
        assert_eq!(id_str(&Value::Null), "");
        assert_eq!(str_or_null(&json!("x")), json!("x"));
        assert_eq!(str_or_null(&json!("")), Value::Null);
        assert_eq!(str_or_null(&Value::Null), Value::Null);
        assert_eq!(enum_name(&json!("ENABLED")), "ENABLED");
        assert_eq!(enum_name(&json!("")), "");
        assert_eq!(enum_name(&Value::Null), "UNSPECIFIED");
    }
}
