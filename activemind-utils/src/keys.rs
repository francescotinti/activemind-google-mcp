//! JSON keys: from lowerCamelCase (Google REST) to snake_case (proto names).

use serde_json::{Map, Value};

/// lowerCamelCase → snake_case (the mechanical inverse of the proto3 JSON mapping).
/// Also reused for FieldMask paths.
pub fn snake_key(key: &str) -> String {
    let mut out = String::with_capacity(key.len() + 4);
    for c in key.chars() {
        if c.is_ascii_uppercase() {
            out.push('_');
            out.push(c.to_ascii_lowercase());
        } else {
            out.push(c);
        }
    }
    // The Google Ads protos rename fields that collide with reserved words by
    // adding a TRAILING underscore in the .proto itself (type_, max_, min_);
    // the REST json_name drops the underscore. The output uses the real proto
    // name, so the underscore is restored here.
    match out.as_str() {
        "type" | "max" | "min" => {
            out.push('_');
            out
        }
        _ => out,
    }
}

/// Recursively converts the keys of objects to snake_case.
pub fn keys_to_snake(v: &Value) -> Value {
    match v {
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (k, val) in map {
                out.insert(snake_key(k), keys_to_snake(val));
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(keys_to_snake).collect()),
        other => other.clone(),
    }
}
