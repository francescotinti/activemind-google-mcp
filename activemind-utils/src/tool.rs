//! Contract of a tool: a static table, no macros.

use crate::Error;
use serde_json::Value;

/// Descriptor of a tool's exportable rows: applied by the dispatcher, NEVER
/// inside the handler (the core does not sink, the wrapper does). A tool with
/// a descriptor exposes `export` in its schema (`export: true` = all rows to
/// CSV, uncapped); without a descriptor `export: true` is a hard error.
pub struct RowSink {
    pub rows_key: &'static str,
    /// Alternative key when the result carries its rows elsewhere (e.g.
    /// `audiences` of the audience segment, `assets` of the flat RSA list).
    pub alt_rows_key: Option<&'static str>,
    pub tool_slug: &'static str,
    /// Human-readable label for the export file name
    /// (`{date}-{label}-{cid}-{period}.csv`, e.g. `campaigns`,
    /// `search-terms`); the automatic sink uses the slug.
    pub export_label: &'static str,
    /// Call argument from which the cid for the file name is derived.
    pub cid_arg: Option<&'static str>,
    /// `true` = automatic sink above the threshold even without `export`
    /// (keyword performance, AI Max terms, GAQL).
    pub auto: bool,
    /// Adjustment of the arguments before the handler when `export: true`
    /// (e.g. `mode: "detail"` on search terms).
    pub on_export: Option<fn(&mut Value)>,
}

impl RowSink {
    /// Descriptor with automatic sink (`auto: true`, no alternative key and no
    /// adjustment).
    pub const fn auto(
        rows_key: &'static str,
        tool_slug: &'static str,
        export_label: &'static str,
    ) -> Self {
        Self {
            rows_key,
            alt_rows_key: None,
            tool_slug,
            export_label,
            cid_arg: Some("customer_id"),
            auto: true,
            on_export: None,
        }
    }

    /// Export-only descriptor (`auto: false`): without `export` the tool
    /// answers as usual.
    pub const fn export_only(
        rows_key: &'static str,
        tool_slug: &'static str,
        export_label: &'static str,
    ) -> Self {
        Self {
            rows_key,
            alt_rows_key: None,
            tool_slug,
            export_label,
            cid_arg: Some("customer_id"),
            auto: false,
            on_export: None,
        }
    }

    pub const fn with_alt(mut self, alt: &'static str) -> Self {
        self.alt_rows_key = Some(alt);
        self
    }

    pub const fn with_on_export(mut self, f: fn(&mut Value)) -> Self {
        self.on_export = Some(f);
        self
    }

    /// Rows key present in the result (a list): `rows_key`, then the
    /// alternative; `None` if neither is a list.
    pub fn select(&self, result: &Value) -> Option<&'static str> {
        std::iter::once(self.rows_key)
            .chain(self.alt_rows_key)
            .find(|k| result.get(*k).is_some_and(Value::is_array))
    }

    /// cid for the file name from the declared argument (dashes removed).
    pub fn cid(&self, args: &Value) -> Option<String> {
        self.cid_arg
            .and_then(|k| args[k].as_str())
            .map(|s| s.replace('-', "").trim().to_string())
    }
}

/// Truncation with an envelope at wrapper level: the max rows come from the
/// host; `sort_field` (if present) sorts DESC by that f64
/// field ONLY when truncating.
pub struct CapSpec {
    pub row_key: &'static str,
    pub sort_field: Option<&'static str>,
}

/// A tool on context `C`: name, description, schema and function.
/// Each service declares in a trait what it asks of the context.
pub struct Tool<C> {
    pub name: &'static str,
    pub description: &'static str,
    /// Explicit JSON schema, colocated with the handler.
    pub input_schema: fn() -> Value,
    /// Returns the payload as a Value: serialization (compact) and the wrapper
    /// concerns (default cap, result cap, row sink) live in the dispatcher.
    pub handler: fn(&C, &Value) -> Result<Value, Error>,
    pub cap: Option<CapSpec>,
    pub row_sink: Option<RowSink>,
}
