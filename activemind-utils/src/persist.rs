//! CSV row sink: threshold, dotted-key flattening, file naming, path guard
//! and the text of `sink_note`.

use crate::Error;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

pub const DEFAULT_ROW_SINK_THRESHOLD: usize = 30;
/// Directory used when the host names none, relative to the cwd.
pub const DEFAULT_SINK_DIR: &str = "activemind-output";
const PREVIEW_ROWS: usize = 5;

/// Settings of the row sink and of auto-persist, read ONCE by the host and
/// carried by the tools' context.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SinkSettings {
    /// Row threshold above which the wrapper sinks to CSV (0 = off).
    pub row_sink_threshold: usize,
    /// Auto-persist directory: `None` = not configured → no auto-persist; the
    /// row sink still uses [`Self::sink_dir`].
    pub auto_persist_dir: Option<PathBuf>,
    /// Directory of the row sink when `auto_persist_dir` is not set.
    pub default_dir: PathBuf,
    /// Directory of requested exports (`export: true`): `None` = the sink
    /// directory.
    pub export_dir: Option<PathBuf>,
}

impl Default for SinkSettings {
    fn default() -> Self {
        Self {
            row_sink_threshold: DEFAULT_ROW_SINK_THRESHOLD,
            auto_persist_dir: None,
            default_dir: PathBuf::from(DEFAULT_SINK_DIR),
            export_dir: None,
        }
    }
}

impl SinkSettings {
    /// Trims and parses an integer: negatives become 0, non-numeric → the default.
    pub fn parse_threshold(raw: Option<&str>) -> usize {
        match raw {
            None => DEFAULT_ROW_SINK_THRESHOLD,
            Some(raw) => match raw.trim().parse::<i64>() {
                Err(_) => DEFAULT_ROW_SINK_THRESHOLD,
                Ok(v) => v.max(0) as usize,
            },
        }
    }

    /// Directory of the CSV row sink: the auto-persist one if set, otherwise
    /// [`Self::default_dir`].
    pub fn sink_dir(&self) -> PathBuf {
        self.auto_persist_dir
            .clone()
            .unwrap_or_else(|| self.default_dir.clone())
    }

    /// Directory of requested exports: the one the host named, otherwise the
    /// sink directory.
    pub fn export_dir(&self) -> PathBuf {
        self.export_dir.clone().unwrap_or_else(|| self.sink_dir())
    }
}

/// `{"campaign":{"name":"X"}}` → `{"campaign.name":"X"}`; lists → compact
/// JSON in one cell.
pub fn flatten_row(row: &Map<String, Value>, prefix: &str, out: &mut Map<String, Value>) {
    for (key, value) in row {
        let col = format!("{prefix}{key}");
        match value {
            Value::Object(inner) => flatten_row(inner, &format!("{col}."), out),
            Value::Array(_) => {
                out.insert(
                    col,
                    Value::String(serde_json::to_string(value).unwrap_or_default()),
                );
            }
            other => {
                out.insert(col, other.clone());
            }
        }
    }
}

/// Whether written paths are confined to the allowed directories.
static PATH_GUARD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// Directories the host allows files in; `None` = [`DEFAULT_SINK_DIR`].
static ALLOWED_ROOTS: std::sync::RwLock<Option<Vec<PathBuf>>> = std::sync::RwLock::new(None);

/// Lifts the path guard for the whole process: files may then be written to, and
/// read from, any path. For a host whose callers are trusted with the file
/// system (a local single-user server); a host serving several users never calls it.
pub fn allow_any_path() {
    PATH_GUARD.store(false, std::sync::atomic::Ordering::Relaxed);
}

/// Names, for the whole process, the directories files may be written to and
/// read from (a relative one is taken from the cwd). The system temp dir is
/// always allowed. Without this call the only one is [`DEFAULT_SINK_DIR`].
pub fn set_allowed_roots(roots: Vec<PathBuf>) {
    if let Ok(mut guard) = ALLOWED_ROOTS.write() {
        *guard = Some(roots);
    }
}

fn allowed_roots() -> Vec<PathBuf> {
    ALLOWED_ROOTS
        .read()
        .ok()
        .and_then(|g| g.clone())
        .unwrap_or_else(|| vec![PathBuf::from(DEFAULT_SINK_DIR)])
}

/// Shared path guard: inside one of the allowed directories or the system temp
/// dir, unless the host lifted it with [`allow_any_path`].
fn ensure_allowed_path(p: &Path) -> Result<PathBuf, Error> {
    let parent = p
        .parent()
        .ok_or_else(|| Error::invalid("sink path has no parent"))?;
    std::fs::create_dir_all(parent).map_err(|e| Error::io(format!("mkdir sink dir: {e}")))?;
    let resolved = parent
        .canonicalize()
        .map_err(|e| Error::io(format!("canonicalize sink dir: {e}")))?
        .join(
            p.file_name()
                .ok_or_else(|| Error::invalid("sink path has no filename"))?,
        );
    if !PATH_GUARD.load(std::sync::atomic::Ordering::Relaxed) {
        return Ok(resolved);
    }
    let cwd = std::env::current_dir().map_err(|e| Error::io(e.to_string()))?;
    let roots = allowed_roots();
    let mut allowed: Vec<PathBuf> = roots
        .iter()
        .map(|r| {
            let abs = cwd.join(r);
            abs.canonicalize().unwrap_or(abs)
        })
        .collect();
    allowed.push(
        std::env::temp_dir()
            .canonicalize()
            .unwrap_or_else(|_| std::env::temp_dir()),
    );
    if !allowed.iter().any(|prefix| resolved.starts_with(prefix)) {
        let names: Vec<String> = roots
            .iter()
            .map(|r| format!("{}/", r.display().to_string().trim_end_matches('/')))
            .collect();
        return Err(Error::invalid(format!(
            "persist_to path not allowed: {}. Must be inside {} or $TMPDIR.",
            resolved.display(),
            names.join(", ")
        )));
    }
    Ok(resolved)
}

fn csv_cell(v: &Value) -> String {
    let raw = match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        Value::Bool(b) => {
            // Booleans are written as `True`/`False` (kept for output compatibility).
            if *b {
                "True".into()
            } else {
                "False".into()
            }
        }
        other => other.to_string(),
    };
    if raw.contains(',') || raw.contains('"') || raw.contains('\n') || raw.contains('\r') {
        format!("\"{}\"", raw.replace('"', "\"\""))
    } else {
        raw
    }
}

/// Unique 6-hex suffix: several calls of the same tool on the same day do
/// not overwrite each other.
pub fn unique_suffix() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let mixed = nanos ^ (u128::from(std::process::id()) << 64);
    format!("{mixed:032x}")[26..].to_string()
}

pub(crate) struct SinkParams<'a> {
    pub rows_key: &'a str,
    pub tool_slug: &'a str,
    pub cid: Option<&'a str>,
    pub threshold: usize,
    pub sink_dir: &'a str,
    /// Directory of the requested exports (`force`).
    pub export_dir: &'a str,
    pub date_tag: &'a str,
    /// Explicit export (the caller's `export: true`): writes the file even
    /// below the threshold and with threshold 0 (which turns off ONLY the
    /// automatic sink), sets `exported` and uses the export note. Zero rows →
    /// no file, `exported: false`. Without `force` only the automatic sink runs.
    pub force: bool,
    /// Human-readable label for the export's name (`campaigns`,
    /// `search-terms`…, from the `RowSink` descriptor); `None` = the slug.
    /// Ignored by the automatic sink.
    pub export_label: Option<&'a str>,
}

/// Writes `bytes` to `path` through the path guard (parent directories are
/// created). Returns the resolved path.
pub fn write_guarded(path: &Path, bytes: &[u8]) -> Result<PathBuf, Error> {
    let resolved = ensure_allowed_path(path)?;
    std::fs::write(&resolved, bytes).map_err(|e| Error::io(format!("writing the file: {e}")))?;
    Ok(resolved)
}

/// Period of the result for the export's name: a `date_range` string, an
/// object with `label` (geo) or `period.date_range` (AI Max terms);
/// `_to_` → `_`, lower case, every character outside `[a-z0-9_-]` → `-`.
/// Missing or empty → `None` (the name carries no period).
pub(crate) fn period_tag(result: &Value) -> Option<String> {
    let period = &result["period"];
    let weekly;
    let raw = match &result["date_range"] {
        Value::String(s) => Some(s.as_str()),
        Value::Object(o) => o.get("label").and_then(Value::as_str),
        Value::Null => match (period["start"].as_str(), period["end"].as_str()) {
            // Weekly ads / PMax asset groups by week.
            (Some(start), Some(end)) => {
                weekly = format!("{start}_{end}");
                Some(weekly.as_str())
            }
            _ => period["date_range"].as_str(),
        },
        _ => None,
    }?;
    let tag: String = raw
        .trim()
        .replace("_to_", "_")
        .to_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let tag = tag.trim_matches('-').to_string();
    (!tag.is_empty()).then_some(tag)
}

/// Writes the export's CSV with a readable name without ever overwriting:
/// `{base}.csv`, then `{base}-2.csv`, `{base}-3.csv`… (`create_new`).
fn write_export_file(dir: &Path, base: &str, csv: &str) -> Result<PathBuf, Error> {
    use std::io::Write as _;
    for n in 1..=10_000u32 {
        let name = if n == 1 {
            format!("{base}.csv")
        } else {
            format!("{base}-{n}.csv")
        };
        let resolved = ensure_allowed_path(&dir.join(name))?;
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&resolved)
        {
            Ok(mut fh) => {
                if let Err(e) = fh.write_all(csv.as_bytes()) {
                    // Never leave a half-written file behind: remove it.
                    drop(fh);
                    let _ = std::fs::remove_file(&resolved);
                    return Err(Error::io(format!("writing the CSV export: {e}")));
                }
                return Ok(resolved);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(Error::io(format!("writing the CSV export: {e}"))),
        }
    }
    Err(Error::io(format!(
        "too many exports with the same name: {base}"
    )))
}

/// Testable core (dir/threshold/date injected). The `sink_rows_if_large`
/// wrapper resolves them from the settings and the clock.
pub(crate) fn sink_rows_with(result: Value, p: &SinkParams) -> Result<Value, Error> {
    let rows = match result.get(p.rows_key).and_then(|r| r.as_array()) {
        Some(rows) if !(p.force && rows.is_empty()) => rows,
        _ if p.force => return Ok(mark_not_exported(result)),
        _ => return Ok(result),
    };
    if !p.force && (p.threshold == 0 || rows.len() <= p.threshold) {
        return Ok(result);
    }

    let mut flat_rows: Vec<Map<String, Value>> = Vec::with_capacity(rows.len());
    let mut columns: Vec<String> = Vec::new();
    for row in rows {
        let mut flat = Map::new();
        if let Value::Object(obj) = row {
            flatten_row(obj, "", &mut flat);
        }
        for col in flat.keys() {
            if !columns.iter().any(|c| c == col) {
                columns.push(col.clone());
            }
        }
        flat_rows.push(flat);
    }

    let cid_part = p.cid.map(|c| format!("-{c}")).unwrap_or_default();

    // CSV dialect: minimal quoting, empty string for missing values, CRLF.
    let mut csv = String::new();
    csv.push_str(&columns.join(","));
    csv.push_str("\r\n");
    for flat in &flat_rows {
        let cells: Vec<String> = columns
            .iter()
            .map(|col| flat.get(col).map(csv_cell).unwrap_or_default())
            .collect();
        csv.push_str(&cells.join(","));
        csv.push_str("\r\n");
    }
    let resolved = if p.force {
        // Export: `{date}-{label}[-{cid}][-{period}]` in the export directory,
        // never overwritten.
        let label = p.export_label.unwrap_or(p.tool_slug);
        let period_part = period_tag(&result)
            .map(|t| format!("-{t}"))
            .unwrap_or_default();
        let base = format!("{}-{label}{cid_part}{period_part}", p.date_tag);
        write_export_file(Path::new(p.export_dir), &base, &csv)?
    } else {
        // Automatic sink: legacy name and directory (byte-identical).
        let filename = format!(
            "{}-{}{}-{}.csv",
            p.date_tag,
            p.tool_slug,
            cid_part,
            unique_suffix()
        );
        let resolved = ensure_allowed_path(&Path::new(p.sink_dir).join(filename))?;
        std::fs::write(&resolved, csv)
            .map_err(|e| Error::io(format!("writing the CSV sink: {e}")))?;
        resolved
    };
    let file_name = resolved
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();

    let mut response = Map::new();
    if let Value::Object(obj) = &result {
        for (k, v) in obj {
            if k != p.rows_key {
                response.insert(k.clone(), v.clone());
            }
        }
    }
    response.insert(
        "sunk_to".into(),
        Value::String(resolved.display().to_string()),
    );
    response.insert("sink_format".into(), Value::String("csv".into()));
    response.insert(
        "columns".into(),
        Value::Array(columns.into_iter().map(Value::String).collect()),
    );
    response.insert(
        "preview".into(),
        Value::Array(
            flat_rows
                .iter()
                .take(PREVIEW_ROWS)
                .map(|m| Value::Object(m.clone()))
                .collect(),
        ),
    );
    let head = if p.force {
        // The note names the export directory by its last component.
        let dir_name = resolved
            .parent()
            .and_then(Path::file_name)
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        format!(
            "{} rows exported to {dir_name}/{file_name} (export requested).",
            rows.len()
        )
    } else {
        format!(
            "{} rows written to CSV (sink threshold {}).",
            rows.len(),
            p.threshold
        )
    };
    response.insert(
        "sink_note".into(),
        Value::String(format!("{head} {SINK_NOTE_TAIL}")),
    );
    if p.force {
        response.insert("exported".into(), Value::Bool(true));
    }
    Ok(Value::Object(response))
}

/// Common tail of `sink_note` (automatic and export).
const SINK_NOTE_TAIL: &str = "Query the file with targeted commands (head/grep/awk or pandas) \
     — do NOT reload it whole into the context and do NOT rerun the query to get the rows back.";

/// Export requested but with no rows: no file, `exported: false` appended.
fn mark_not_exported(mut result: Value) -> Value {
    if let Value::Object(obj) = &mut result {
        obj.insert("exported".into(), Value::Bool(false));
    }
    result
}

/// Wrapper entry point: threshold and directory from the context's
/// `SinkSettings`, date = today (local).
pub fn sink_rows_if_large(
    result: Value,
    rows_key: &str,
    tool_slug: &str,
    cid: Option<&str>,
    sink: &SinkSettings,
) -> Result<Value, Error> {
    sink_rows_today(result, rows_key, tool_slug, cid, sink, None)
}

/// Export requested by the caller (`export: true`): forced CSV with the
/// readable name `{date}-{export_label}[-{cid}][-{period}].csv` in the
/// directory of [`SinkSettings::export_dir`]; see [`SinkParams::force`].
pub fn sink_rows_exported(
    result: Value,
    rows_key: &str,
    tool_slug: &str,
    export_label: &str,
    cid: Option<&str>,
    sink: &SinkSettings,
) -> Result<Value, Error> {
    sink_rows_today(result, rows_key, tool_slug, cid, sink, Some(export_label))
}

/// `export_label`: `Some` = forced export, `None` = automatic sink.
fn sink_rows_today(
    result: Value,
    rows_key: &str,
    tool_slug: &str,
    cid: Option<&str>,
    sink: &SinkSettings,
    export_label: Option<&str>,
) -> Result<Value, Error> {
    let sink_dir = sink.sink_dir();
    let export_dir = sink.export_dir();
    // LOCAL date: a UTC date would differ around midnight.
    let date_tag = date_tag(chrono::Local::now().date_naive());
    sink_rows_with(
        result,
        &SinkParams {
            rows_key,
            tool_slug,
            cid,
            threshold: sink.row_sink_threshold,
            sink_dir: &sink_dir.to_string_lossy(),
            export_dir: &export_dir.to_string_lossy(),
            date_tag: &date_tag,
            force: export_label.is_some(),
            export_label,
        },
    )
}

// ── Auto-persist JSON ───────────────────────────────────────────────────────

/// Where a payload is persisted: `(path, auto_persisted)`. A non-empty
/// `persist_to` given by the caller wins and is returned as it is. Otherwise,
/// when the host configured an auto-persist directory (`auto_dir`; `None` or
/// empty = not configured), the file is `<date_tag>-<tool_slug>[-<cid>].json`
/// in that directory. With neither there is no path: nothing is persisted.
pub(crate) fn resolve_persist_path(
    persist_to: Option<&str>,
    tool_slug: &str,
    date_tag: &str,
    cid: Option<&str>,
    auto_dir: Option<&Path>,
) -> (Option<String>, bool) {
    if let Some(p) = persist_to {
        if !p.is_empty() {
            return (Some(p.to_string()), false);
        }
    }
    let Some(auto_dir) = auto_dir.filter(|d| !d.as_os_str().is_empty()) else {
        return (None, false);
    };
    let filename = match cid {
        Some(c) => format!("{date_tag}-{tool_slug}-{c}.json"),
        None => format!("{date_tag}-{tool_slug}.json"),
    };
    (
        Some(auto_dir.join(filename).to_string_lossy().into_owned()),
        true,
    )
}

/// Writes the payload as JSON with indent 2, behind the shared path guard.
pub fn write_persist_payload(full_payload: &Value, persist_to: &str) -> Result<String, Error> {
    let resolved = ensure_allowed_path(Path::new(persist_to))?;
    let text = serde_json::to_string_pretty(full_payload)
        .map_err(|e| Error::io(format!("serialize persist: {e}")))?;
    std::fs::write(&resolved, text).map_err(|e| Error::io(format!("writing persist: {e}")))?;
    Ok(resolved.display().to_string())
}

/// Reads back a JSON file, behind the same path guard as
/// [`write_persist_payload`].
pub fn read_persist_payload(path: &str) -> Result<Value, Error> {
    let resolved = ensure_allowed_path(Path::new(path))?;
    let text = std::fs::read_to_string(&resolved)
        .map_err(|e| Error::io(format!("reading {}: {e}", resolved.display())))?;
    serde_json::from_str(&text)
        .map_err(|e| Error::io(format!("{} is not valid JSON: {e}", resolved.display())))
}

/// Persist applied → compact response {persisted_to, persist_skipped:false,
/// auto_persisted} + compact_fields; no path → full_payload with
/// persist_skipped:true.
pub fn apply_persist_or_skip(
    mut full_payload: Value,
    persist_to: Option<&str>,
    tool_slug: &str,
    compact_fields: Map<String, Value>,
    cid: Option<&str>,
    date_tag: &str,
    auto_dir: Option<&Path>,
) -> Result<Value, Error> {
    let (resolved_path, auto_persisted) =
        resolve_persist_path(persist_to, tool_slug, date_tag, cid, auto_dir);
    let Some(path) = resolved_path else {
        full_payload["persist_skipped"] = Value::Bool(true);
        return Ok(full_payload);
    };
    let abs_path = write_persist_payload(&full_payload, &path)?;
    let mut response = Map::new();
    response.insert("persisted_to".into(), Value::String(abs_path));
    response.insert("persist_skipped".into(), Value::Bool(false));
    response.insert("auto_persisted".into(), Value::Bool(auto_persisted));
    for (k, v) in compact_fields {
        response.insert(k, v);
    }
    Ok(Value::Object(response))
}

/// Local date tag YYYYMMDD from a NaiveDate (for persist file names).
pub fn date_tag(d: chrono::NaiveDate) -> String {
    d.format("%Y%m%d").to_string()
}

/// Epoch days → YYYYMMDD (Howard Hinnant's civil-from-days algorithm).
/// Test helper.
#[cfg(test)]
fn civil_from_days(z: i64) -> String {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}{m:02}{d:02}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn rows(n: usize) -> Value {
        json!({
            "rows": (0..n).map(|i| json!({
                "campaign": { "id": i.to_string(), "name": format!("C{i}") },
                "labels": ["a", "b"],
            })).collect::<Vec<_>>(),
            "row_count": n,
            "truncated": false,
        })
    }

    #[test]
    fn below_threshold_passes_unchanged() {
        let out = sink_rows_with(
            rows(3),
            &SinkParams {
                rows_key: "rows",
                tool_slug: "gaql",
                cid: None,
                threshold: 30,
                sink_dir: "unused",
                export_dir: "unused",
                date_tag: "20260818",
                force: false,
                export_label: None,
            },
        )
        .unwrap();
        assert_eq!(out["rows"].as_array().unwrap().len(), 3);
        assert!(out.get("sunk_to").is_none());
    }

    #[test]
    fn threshold_zero_disables() {
        let out = sink_rows_with(
            rows(100),
            &SinkParams {
                rows_key: "rows",
                tool_slug: "gaql",
                cid: None,
                threshold: 0,
                sink_dir: "unused",
                export_dir: "unused",
                date_tag: "20260818",
                force: false,
                export_label: None,
            },
        )
        .unwrap();
        assert!(out.get("sunk_to").is_none());
    }

    #[test]
    fn above_threshold_writes_csv_and_compacts() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("sink");
        let out = sink_rows_with(
            rows(10),
            &SinkParams {
                rows_key: "rows",
                tool_slug: "gaql",
                cid: Some("1234567890"),
                threshold: 5,
                sink_dir: dir.to_str().unwrap(),
                export_dir: dir.to_str().unwrap(),
                date_tag: "20260818",
                force: false,
                export_label: None,
            },
        )
        .unwrap();
        assert!(out.get("rows").is_none());
        assert_eq!(out["sink_format"], "csv");
        assert_eq!(out["row_count"], 10); // non-rows fields preserved
        assert_eq!(out["preview"].as_array().unwrap().len(), 5);
        assert_eq!(
            out["columns"],
            json!(["campaign.id", "campaign.name", "labels"])
        );
        assert_eq!(out["preview"][0]["labels"], "[\"a\",\"b\"]");
        let path = out["sunk_to"].as_str().unwrap();
        assert!(path.contains("20260818-gaql-1234567890-"));
        let content = std::fs::read_to_string(path).unwrap();
        assert!(content.starts_with("campaign.id,campaign.name,labels\r\n"));
        assert!(out["sink_note"].as_str().unwrap().contains("10 rows"));
    }

    fn forced(rows_json: Value, threshold: usize, dir: &Path) -> Value {
        forced_with(rows_json, threshold, dir, Some("123"))
    }

    fn forced_with(rows_json: Value, threshold: usize, dir: &Path, cid: Option<&str>) -> Value {
        sink_rows_with(
            rows_json,
            &SinkParams {
                rows_key: "rows",
                tool_slug: "campaign-perf",
                cid,
                threshold,
                sink_dir: dir.to_str().unwrap(),
                export_dir: dir.to_str().unwrap(),
                date_tag: "20260818",
                force: true,
                export_label: Some("campaigns"),
            },
        )
        .unwrap()
    }

    fn file_name(out: &Value) -> String {
        Path::new(out["sunk_to"].as_str().expect("sunk_to"))
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned()
    }

    fn with_period(mut v: Value, period: Value) -> Value {
        v["date_range"] = period;
        v
    }

    /// Explicit export: the file is created even below the threshold and with
    /// threshold 0 (kill switch of the automatic sink ONLY), `exported: true`,
    /// its own note.
    #[test]
    fn force_writes_also_below_threshold_and_with_threshold_zero() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("sink");
        for (threshold, expected) in [
            (0, "20260818-campaigns-123.csv"),
            (30, "20260818-campaigns-123-2.csv"),
        ] {
            let out = forced(rows(3), threshold, &dir);
            assert!(out.get("rows").is_none());
            assert_eq!(out["exported"], true);
            assert_eq!(out["row_count"], 3);
            assert_eq!(file_name(&out), expected);
            let note = out["sink_note"].as_str().unwrap();
            assert!(
                note.starts_with(&format!(
                    "3 rows exported to sink/{expected} (export requested)."
                )),
                "{note}"
            );
            let content = std::fs::read_to_string(out["sunk_to"].as_str().unwrap()).unwrap();
            assert_eq!(content.lines().count(), 4); // header + 3 rows
        }
    }

    /// Period in the name: the result's `date_range` (string, object with
    /// `label`, or `period.date_range`) reduced to safe characters.
    #[test]
    fn period_from_the_result() {
        assert_eq!(
            period_tag(&json!({"date_range": "LAST_30_DAYS"})).as_deref(),
            Some("last_30_days")
        );
        assert_eq!(
            period_tag(&json!({"date_range": "2026-10-01_to_2026-10-25"})).as_deref(),
            Some("2026-10-01_2026-10-25")
        );
        assert_eq!(
            period_tag(&json!({"date_range": {"start": "a", "label": "YESTERDAY"}})).as_deref(),
            Some("yesterday")
        );
        assert_eq!(
            period_tag(&json!({"period": {"date_range": "LAST_7_DAYS"}})).as_deref(),
            Some("last_7_days")
        );
        assert_eq!(
            period_tag(&json!({"date_range": "a/b c"})).as_deref(),
            Some("a-b-c")
        );
        // Weekly ads and PMax asset groups by week.
        assert_eq!(
            period_tag(&json!({"period": {"start": "2026-07-19", "end": "2026-08-17"}})).as_deref(),
            Some("2026-07-19_2026-08-17")
        );
        assert_eq!(
            period_tag(&json!({"period": {"start": "2026-07-19"}})),
            None
        );
        assert_eq!(period_tag(&json!({"date_range": "  "})), None);
        assert_eq!(period_tag(&json!({"date_range": 7})), None);
        assert_eq!(period_tag(&json!({})), None);
    }

    /// Export: the file ends up in the export directory with the readable
    /// name; collision → `-2`, `-3`, never overwritten.
    #[test]
    fn export_has_a_readable_name_and_a_suffix() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().to_path_buf();
        let exports = base.join("exports");
        std::fs::create_dir_all(&exports).unwrap();
        let out_dir = exports.canonicalize().unwrap();
        let r = with_period(rows(3), json!("LAST_30_DAYS"));
        let mut names = Vec::new();
        for _ in 0..3 {
            let out = forced(r.clone(), 30, &exports);
            let path = PathBuf::from(out["sunk_to"].as_str().unwrap());
            assert_eq!(path.parent().unwrap(), out_dir);
            names.push(file_name(&out));
        }
        assert_eq!(
            names,
            [
                "20260818-campaigns-123-last_30_days.csv",
                "20260818-campaigns-123-last_30_days-2.csv",
                "20260818-campaigns-123-last_30_days-3.csv",
            ]
        );
        // Custom period, without cid.
        let out = forced_with(
            with_period(rows(2), json!("2026-10-01_to_2026-10-25")),
            30,
            &exports,
            None,
        );
        assert_eq!(
            file_name(&out),
            "20260818-campaigns-2026-10-01_2026-10-25.csv"
        );
    }

    /// The automatic sink stays in the sink directory with the legacy name
    /// `{date}-{slug}-{cid}-{6hex}.csv`, even if the result has a period.
    #[test]
    fn automatic_sink_keeps_its_name() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().to_path_buf();
        let cache = base.join("sink");
        let out = sink_rows_with(
            with_period(rows(10), json!("LAST_30_DAYS")),
            &SinkParams {
                rows_key: "rows",
                tool_slug: "gaql",
                cid: Some("123"),
                threshold: 5,
                sink_dir: cache.to_str().unwrap(),
                export_dir: cache.to_str().unwrap(),
                date_tag: "20260818",
                force: false,
                export_label: Some("query"),
            },
        )
        .unwrap();
        let path = PathBuf::from(out["sunk_to"].as_str().unwrap());
        assert_eq!(path.parent().unwrap(), cache.canonicalize().unwrap());
        let name = file_name(&out);
        let hex = name
            .strip_prefix("20260818-gaql-123-")
            .and_then(|s| s.strip_suffix(".csv"))
            .unwrap_or_else(|| panic!("{name}"));
        assert_eq!(hex.len(), 6);
        assert!(hex.chars().all(|c| c.is_ascii_hexdigit()));
        assert!(out.get("exported").is_none());
        assert!(out["sink_note"]
            .as_str()
            .unwrap()
            .starts_with("10 rows written to CSV (sink threshold 5)."));
    }

    /// Export on zero rows (or missing key): no file, `exported: false`.
    #[test]
    fn force_zero_rows_no_file() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("sink");
        let out = forced(rows(0), 30, &dir);
        assert!(out.get("sunk_to").is_none());
        assert_eq!(out["exported"], false);
        assert_eq!(out["rows"], json!([]));
        let out = forced(json!({"other": [1, 2]}), 30, &dir);
        assert_eq!(out, json!({"other": [1, 2], "exported": false}));
        assert!(!dir.exists() || std::fs::read_dir(&dir).unwrap().next().is_none());
    }

    /// Without `force` the automatic sink is unchanged: no `exported` key, note
    /// with the threshold text.
    #[test]
    fn without_force_no_key_exported() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("sink");
        let mut p = SinkParams {
            rows_key: "rows",
            tool_slug: "gaql",
            cid: None,
            threshold: 5,
            sink_dir: dir.to_str().unwrap(),
            export_dir: dir.to_str().unwrap(),
            date_tag: "20260818",
            force: false,
            export_label: None,
        };
        let out = sink_rows_with(rows(10), &p).unwrap();
        assert!(out.get("exported").is_none());
        // Legacy text, byte for byte.
        assert_eq!(
            out["sink_note"],
            "10 rows written to CSV (sink threshold 5). Query the file with targeted \
             commands (head/grep/awk or pandas) — do NOT reload it whole into the context \
             and do NOT rerun the query to get the rows back."
        );
        p.threshold = 0;
        assert_eq!(sink_rows_with(rows(10), &p).unwrap(), rows(10));
        assert_eq!(sink_rows_with(rows(0), &p).unwrap(), rows(0));
    }

    #[test]
    fn path_guard_rejects_outside_the_allowed_dirs() {
        let err = sink_rows_with(
            rows(10),
            &SinkParams {
                rows_key: "rows",
                tool_slug: "gaql",
                cid: None,
                threshold: 5,
                // `/` exists everywhere and is outside the allowed directories.
                sink_dir: "/",
                export_dir: "/",
                date_tag: "20260818",
                force: false,
                export_label: None,
            },
        )
        .unwrap_err();
        assert!(err.message.contains("not allowed"));
    }

    #[test]
    fn civil_from_days_epoch_and_today() {
        assert_eq!(civil_from_days(0), "19700101");
        assert_eq!(civil_from_days(20_683), "20260818");
    }
}
