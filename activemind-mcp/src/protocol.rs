//! MCP over stdio (newline-delimited JSON-RPC) and the dispatch chain of one
//! tool call, generic over the tool context `C` and over the [`Host`].
//!
//! `tools/call` requests run on dedicated OS threads, so replies may come back
//! out of order (matched by id). At end of input the calls still in flight are
//! joined before returning.

use activemind_utils::Error;
use std::io::{BufRead, Write};
use std::sync::{Arc, Mutex};

use activemind_utils::persist::{self, SinkSettings};
use activemind_utils::tool::Tool;
use serde_json::{json, Value};

const MCP_FALLBACK_PROTOCOL: &str = "2025-06-18";

/// Rows asked of the handler when the caller passes `export: true` without a
/// `limit`. The row cap of the host does not apply to an export; the maximums
/// of the single tools still do.
pub const EXPORT_DEFAULT_LIMIT: u64 = 5000;

/// Name and version reported by `initialize`.
#[derive(Debug, Clone, Copy)]
pub struct ServerInfo<'a> {
    pub name: &'a str,
    pub version: &'a str,
}

/// What the dispatch chain asks of the application that embeds the tools.
pub trait Host<C> {
    /// Where and when rows are written to CSV.
    fn sink(&self, ctx: &C) -> SinkSettings;

    /// Maximum rows returned by `tool` when the caller gives no `limit`.
    /// `None` (the default) = no cap.
    fn row_cap(&self, _tool: &str) -> Option<u64> {
        None
    }

    /// Name of the object added to a result whose rows were truncated by the
    /// row cap. A host with callers that already read another name returns it.
    fn cap_key(&self) -> &'static str {
        DEFAULT_CAP_KEY
    }

    /// Checked on the raw arguments before anything else: an `Err` is the
    /// reply and the handler never runs.
    fn authorize(&self, _ctx: &C, _tool: &str, _args: &Value) -> Result<(), Error> {
        Ok(())
    }
}

pub fn rpc_result(id: &Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

pub fn rpc_error(id: &Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

/// Description of the `export` property added to the schema of every tool
/// that declares exportable rows.
const EXPORT_DESCRIPTION: &str = "true = every row to a CSV file (sunk_to), without the row cap; \
only when the user asks for the full list or for a file. Without `limit` \
it stops at 5000 rows: pass a higher `limit` for a longer list.";

/// Schema published by `tools/list`: the one the tool declares plus, for a
/// tool with exportable rows, the `export` property.
fn published_schema<C>(tool: &Tool<C>) -> Value {
    let mut schema = (tool.input_schema)();
    if tool.row_sink.is_some() {
        if let Some(props) = schema["properties"].as_object_mut() {
            props.insert(
                "export".into(),
                json!({ "type": "boolean", "default": false, "description": EXPORT_DESCRIPTION }),
            );
        }
    }
    schema
}

/// Sentence appended to the published description of a tool with exportable rows.
const EXPORT_SENTENCE: &str =
    " export=true: full list to a CSV file (sunk_to), without the row cap; \
only if the user asks for every row or for a file, otherwise never.";

fn published_description<C>(tool: &Tool<C>) -> String {
    if tool.row_sink.is_some() {
        format!("{}{EXPORT_SENTENCE}", tool.description)
    } else {
        tool.description.to_string()
    }
}

fn tool_manifest<C>(registry: &[Tool<C>]) -> Value {
    Value::Array(
        registry
            .iter()
            .map(|t| {
                json!({
                    "name": t.name,
                    "description": published_description(t),
                    "inputSchema": published_schema(t),
                })
            })
            .collect(),
    )
}

/// Synchronous requests (`initialize`, `ping`, `tools/list`). `tools/call` is
/// handled by the caller on a dedicated thread. Returns `None` for notifications.
pub fn handle_sync<C>(msg: &Value, registry: &[Tool<C>], info: ServerInfo<'_>) -> Option<Value> {
    let id = msg.get("id").filter(|v| !v.is_null())?;
    let method = msg["method"].as_str().unwrap_or("");
    let resp = match method {
        "initialize" => {
            let proto = msg["params"]["protocolVersion"]
                .as_str()
                .unwrap_or(MCP_FALLBACK_PROTOCOL);
            rpc_result(
                id,
                json!({
                    "protocolVersion": proto,
                    "capabilities": { "tools": {} },
                    "serverInfo": {
                        "name": info.name,
                        "version": info.version
                    }
                }),
            )
        }
        "ping" => rpc_result(id, json!({})),
        "tools/list" => rpc_result(id, json!({ "tools": tool_manifest(registry) })),
        other => rpc_error(id, -32601, &format!("unsupported method: {other}")),
    };
    Some(resp)
}

/// How the rows of a result are treated. `Default` = row cap, then the
/// automatic CSV sink for the tools that ask for it; `Export` = the caller
/// passed `export: true` (no cap, always a CSV).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowsMode {
    Default,
    Export,
}

/// Removes `export` from the arguments (the handler never sees it) and picks
/// the mode: `true` on a tool without exportable rows is an error.
fn take_rows_mode<C>(tool: &Tool<C>, args: &mut Value) -> Result<RowsMode, Error> {
    let flag = args.as_object_mut().and_then(|m| m.remove("export"));
    match flag {
        None | Some(Value::Null | Value::Bool(false)) => Ok(RowsMode::Default),
        Some(Value::Bool(true)) if tool.row_sink.is_some() => Ok(RowsMode::Export),
        Some(Value::Bool(true)) => Err(Error::invalid(format!(
            "export not supported by {}",
            tool.name
        ))),
        Some(_) => Err(Error::invalid("export must be true or false")),
    }
}

/// Default name of the envelope added by [`cap_result`].
pub const DEFAULT_CAP_KEY: &str = "output_capped";

/// Truncates the row list under `row_key` to `max_rows` and adds the
/// `envelope_key` envelope. `sort_field`: ONLY when truncating, rows
/// are sorted descending (stable) by that field; below the cap the original
/// order is kept.
pub fn cap_result(
    result: Value,
    max_rows: usize,
    row_key: &str,
    sort_field: Option<&str>,
    envelope_key: &str,
) -> Value {
    let Some(rows) = result.get(row_key).and_then(|r| r.as_array()) else {
        return result;
    };
    if rows.len() <= max_rows {
        return result;
    }
    let total = rows.len();
    let omitted = total - max_rows;
    let mut ordered: Vec<Value> = rows.clone();
    if let Some(field) = sort_field {
        // Stable descending sort; a missing or non-numeric field counts as 0.
        ordered.sort_by(|a, b| {
            let fa = a.get(field).and_then(Value::as_f64).unwrap_or(0.0);
            let fb = b.get(field).and_then(Value::as_f64).unwrap_or(0.0);
            fb.partial_cmp(&fa).unwrap_or(std::cmp::Ordering::Equal)
        });
    }
    ordered.truncate(max_rows);
    let mut capped = result.clone();
    capped[row_key] = Value::Array(ordered);
    capped[envelope_key] = json!({
        "truncated": true,
        "returned": max_rows,
        "omitted": omitted,
        "total": total,
        "note": format!(
            "{omitted} rows omitted (row cap {max_rows}); \
             call again with a higher limit for the full set"
        ),
    });
    capped
}

/// The ONLY place where rows are treated after the handler. `Default`: the
/// row cap if the tool declares one and the host sets a maximum, then the
/// automatic sink above the threshold for the tools that ask for it.
/// `Export`: no cap, CSV forced on the key that is present.
pub fn finish_rows<C, H: Host<C>, R: Into<Value>>(
    result: R,
    tool: &Tool<C>,
    mode: RowsMode,
    args: &Value,
    ctx: &C,
    host: &H,
) -> Result<Value, Error> {
    let mut result = result.into();
    match mode {
        RowsMode::Default => {
            if let (Some(cap_spec), Some(max_rows)) = (&tool.cap, host.row_cap(tool.name)) {
                result = cap_result(
                    result,
                    max_rows as usize,
                    cap_spec.row_key,
                    cap_spec.sort_field,
                    host.cap_key(),
                );
            }
            if let Some(sink) = tool.row_sink.as_ref().filter(|s| s.auto) {
                let cid = sink.cid(args);
                result = persist::sink_rows_if_large(
                    result,
                    sink.rows_key,
                    sink.tool_slug,
                    cid.as_deref(),
                    &host.sink(ctx),
                )?;
            }
            Ok(result)
        }
        RowsMode::Export => {
            let sink = tool
                .row_sink
                .as_ref()
                .ok_or_else(|| format!("export not supported by {}", tool.name))
                .map_err(Error::invalid)?;
            let cid = sink.cid(args);
            let key = sink.select(&result).unwrap_or(sink.rows_key);
            persist::sink_rows_exported(
                result,
                key,
                sink.tool_slug,
                sink.export_label,
                cid.as_deref(),
                &host.sink(ctx),
            )
        }
    }
}

/// One tool call, start to end: authorizes the raw arguments, removes
/// `export`, fills the default of `limit` (the row cap of the host or, on an
/// export, [`EXPORT_DEFAULT_LIMIT`]; an explicit value of the caller always
/// wins), runs the handler, treats the rows with [`finish_rows`] and
/// serializes compact JSON.
pub fn dispatch_tool<C, H: Host<C>>(
    tool: &Tool<C>,
    ctx: &C,
    host: &H,
    raw_args: &Value,
) -> Result<String, Error> {
    host.authorize(ctx, tool.name, raw_args)?;
    let mut args = raw_args.clone();
    let mode = take_rows_mode(tool, &mut args)?;
    // The default of `limit` is filled ONLY for tools that expose a `limit`
    // parameter; for the others the cap acts after the handler, never on an export.
    let has_limit_param = (tool.input_schema)()["properties"].get("limit").is_some();
    let default_limit = match mode {
        RowsMode::Default => host.row_cap(tool.name),
        RowsMode::Export => Some(EXPORT_DEFAULT_LIMIT),
    };
    if has_limit_param {
        if let Some(limit) = default_limit {
            if args.get("limit").is_none_or(Value::is_null) {
                args["limit"] = json!(limit);
            }
        }
    }
    if mode == RowsMode::Export {
        if let Some(on_export) = tool.row_sink.as_ref().and_then(|s| s.on_export) {
            on_export(&mut args);
        }
    }
    let result = (tool.handler)(ctx, &args)?;
    // An export that reached its limit may be incomplete: the reader must know.
    let limit_reached = (mode == RowsMode::Export && has_limit_param)
        .then(|| exported_rows(tool, &result))
        .flatten()
        .zip(args["limit"].as_u64())
        .filter(|(rows, limit)| *rows as u64 >= *limit)
        .map(|(_, limit)| limit);
    let mut result = finish_rows(result, tool, mode, &args, ctx, host)?;
    if let Some(limit) = limit_reached {
        result["limit_reached"] = json!(true);
        result["limit_note"] = json!(format!(
            "Limit of {limit} rows reached: the list may be incomplete. \
             For the full list repeat with a higher `limit`."
        ));
    }
    serde_json::to_string(&result).map_err(|e| Error::unclassified(e.to_string()))
}

/// How many rows the handler returned under the key of the row descriptor.
fn exported_rows<C>(tool: &Tool<C>, result: &Value) -> Option<usize> {
    let sink = tool.row_sink.as_ref()?;
    result[sink.select(result)?].as_array().map(Vec::len)
}

/// The reply of a failed tool call. The text ends with the code
/// (`… [code: not_connected]`) because the text is what a model reads; `_meta`
/// carries the code alone, for programs.
fn error_reply(err: &Error) -> Value {
    json!({
        "content": [{
            "type": "text",
            "text": format!("{} [code: {}]", err.message, err.code),
        }],
        "isError": true,
        "_meta": { "error_code": err.code.as_str() },
    })
}

pub fn handle_tools_call<C, H: Host<C>>(
    msg: &Value,
    registry: &[Tool<C>],
    ctx: &C,
    host: &H,
) -> Value {
    let id = msg.get("id").cloned().unwrap_or(Value::Null);
    let name = msg["params"]["name"].as_str().unwrap_or("");
    let Some(tool) = registry.iter().find(|t| t.name == name) else {
        return rpc_error(&id, -32602, &format!("unknown tool: {name}"));
    };
    match dispatch_tool(tool, ctx, host, &msg["params"]["arguments"]) {
        Ok(text) => rpc_result(
            &id,
            json!({ "content": [{ "type": "text", "text": text }], "isError": false }),
        ),
        Err(err) => rpc_result(&id, error_reply(&err)),
    }
}

fn write_msg<W: Write>(out: &Mutex<W>, msg: &Value) {
    let Ok(mut guard) = out.lock() else {
        return;
    };
    // One line per message: the framing of the MCP stdio transport.
    let _ = writeln!(guard, "{msg}");
    let _ = guard.flush();
}

/// Serves the protocol on any reader/writer pair until end of input.
pub fn serve_io<C, H, R, W>(
    input: R,
    output: W,
    registry: Arc<Vec<Tool<C>>>,
    ctx: Arc<C>,
    host: Arc<H>,
    info: ServerInfo<'static>,
) where
    C: Send + Sync + 'static,
    H: Host<C> + Send + Sync + 'static,
    R: BufRead,
    W: Write + Send + 'static,
{
    let out = Arc::new(Mutex::new(output));
    let mut workers: Vec<std::thread::JoinHandle<()>> = Vec::new();
    for line in input.lines() {
        let Ok(line) = line else {
            break;
        };
        if line.trim().is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("{}: non-JSON line ignored: {e}", info.name);
                continue;
            }
        };
        if msg["method"].as_str() == Some("tools/call") {
            let registry = registry.clone();
            let ctx = ctx.clone();
            let host = host.clone();
            let out = out.clone();
            workers.push(std::thread::spawn(move || {
                let resp = handle_tools_call(&msg, &registry, &ctx, host.as_ref());
                write_msg(&out, &resp);
            }));
            workers.retain(|h| !h.is_finished());
        } else if let Some(resp) = handle_sync(&msg, &registry, info) {
            write_msg(&out, &resp);
        }
    }
    // End of input: the calls in flight must be able to reply before returning.
    for handle in workers {
        let _ = handle.join();
    }
}

/// Serves the protocol on stdin/stdout.
pub fn serve<C, H>(
    registry: Arc<Vec<Tool<C>>>,
    ctx: Arc<C>,
    host: Arc<H>,
    info: ServerInfo<'static>,
) where
    C: Send + Sync + 'static,
    H: Host<C> + Send + Sync + 'static,
{
    serve_io(
        std::io::stdin().lock(),
        std::io::stdout(),
        registry,
        ctx,
        host,
        info,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use activemind_utils::tool::{CapSpec, RowSink};

    /// The tool context of the tests: counts the handler runs.
    #[derive(Default)]
    struct Toy {
        runs: std::sync::atomic::AtomicUsize,
    }

    fn rows_handler(ctx: &Toy, args: &Value) -> Result<Value, Error> {
        ctx.runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let n = args["limit"].as_u64().unwrap_or(40);
        let rows: Vec<Value> = (0..n).map(|i| json!({ "id": i, "score": i })).collect();
        Ok(json!({ "rows": rows, "seen_export": args.get("export").is_some() }))
    }

    fn registry() -> Vec<Tool<Toy>> {
        vec![
            Tool {
                name: "echo",
                description: "Echoes its arguments.",
                input_schema: || json!({ "type": "object", "properties": {} }),
                handler: |_, args| Ok(json!({ "args": args })),
                cap: None,
                row_sink: None,
            },
            Tool {
                name: "rows",
                description: "Returns rows.",
                input_schema: || json!({ "type": "object", "properties": { "limit": { "type": "integer" } } }),
                handler: rows_handler,
                cap: None,
                row_sink: Some(RowSink::export_only("rows", "rows", "rows")),
            },
            Tool {
                name: "fixed",
                description: "Returns 40 rows, no limit parameter.",
                input_schema: || json!({ "type": "object", "properties": {} }),
                handler: rows_handler,
                cap: Some(CapSpec {
                    row_key: "rows",
                    sort_field: Some("score"),
                }),
                row_sink: None,
            },
            Tool {
                name: "boom",
                description: "Always fails.",
                input_schema: || json!({ "type": "object", "properties": {} }),
                handler: |_, _| Err("it broke".to_string().into()),
                cap: None,
                row_sink: None,
            },
        ]
    }

    #[test]
    fn a_coded_failure_carries_its_code_in_the_text_and_in_meta() {
        let reply = error_reply(&Error::new(
            activemind_utils::ErrorCode::NotConnected,
            "no credentials",
        ));
        assert_eq!(
            reply["content"][0]["text"],
            "no credentials [code: not_connected]"
        );
        assert_eq!(reply["_meta"]["error_code"], "not_connected");
        assert_eq!(reply["isError"], true);
    }

    /// Host of the tests: optional cap, optional refusal, exports under `dir`.
    #[derive(Default)]
    struct TestHost {
        cap: Option<u64>,
        deny: bool,
        dir: Option<std::path::PathBuf>,
    }

    impl Host<Toy> for TestHost {
        fn sink(&self, _ctx: &Toy) -> SinkSettings {
            SinkSettings {
                row_sink_threshold: 0,
                auto_persist_dir: self.dir.clone(),
                ..SinkSettings::default()
            }
        }
        fn row_cap(&self, _tool: &str) -> Option<u64> {
            self.cap
        }
        fn authorize(&self, _ctx: &Toy, tool: &str, _args: &Value) -> Result<(), Error> {
            if self.deny {
                Err(format!("{tool} refused").into())
            } else {
                Ok(())
            }
        }
    }

    const INFO: ServerInfo<'static> = ServerInfo {
        name: "toy-server",
        version: "9.9.9",
    };

    fn call(name: &str, args: Value, host: &TestHost) -> Result<Value, Error> {
        let reg = registry();
        let tool = reg.iter().find(|t| t.name == name).unwrap();
        dispatch_tool(tool, &Toy::default(), host, &args)
            .map(|text| serde_json::from_str(&text).unwrap())
    }

    #[test]
    fn initialize_echoes_the_protocol_and_reports_the_server() {
        let msg = json!({"jsonrpc":"2.0","id":1,"method":"initialize",
            "params":{"protocolVersion":"2025-03-26"}});
        let resp = handle_sync(&msg, &registry(), INFO).unwrap();
        assert_eq!(resp["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(resp["result"]["serverInfo"]["name"], "toy-server");
        assert_eq!(resp["result"]["serverInfo"]["version"], "9.9.9");
        let msg = json!({"jsonrpc":"2.0","id":2,"method":"initialize"});
        let resp = handle_sync(&msg, &registry(), INFO).unwrap();
        assert_eq!(resp["result"]["protocolVersion"], MCP_FALLBACK_PROTOCOL);
    }

    #[test]
    fn a_notification_gets_no_reply_and_an_unknown_method_an_error() {
        let note = json!({"jsonrpc":"2.0","method":"notifications/initialized"});
        assert!(handle_sync(&note, &registry(), INFO).is_none());
        let msg = json!({"jsonrpc":"2.0","id":3,"method":"nope"});
        let resp = handle_sync(&msg, &registry(), INFO).unwrap();
        assert_eq!(resp["error"]["code"], -32601);
    }

    #[test]
    fn tools_list_adds_export_only_to_tools_with_exportable_rows() {
        let msg = json!({"jsonrpc":"2.0","id":4,"method":"tools/list"});
        let resp = handle_sync(&msg, &registry(), INFO).unwrap();
        let tools = resp["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 4);
        let by_name = |n: &str| tools.iter().find(|t| t["name"] == n).unwrap();
        assert!(by_name("rows")["inputSchema"]["properties"]["export"].is_object());
        assert!(by_name("rows")["description"]
            .as_str()
            .unwrap()
            .starts_with("Returns rows. export=true"));
        assert!(by_name("echo")["inputSchema"]["properties"]["export"].is_null());
        assert_eq!(by_name("echo")["description"], "Echoes its arguments.");
    }

    #[test]
    fn a_call_replies_with_the_text_and_a_failure_is_flagged() {
        let ctx = Toy::default();
        let host = TestHost::default();
        let msg = json!({"jsonrpc":"2.0","id":5,"method":"tools/call",
            "params":{"name":"echo","arguments":{"a":1}}});
        let resp = handle_tools_call(&msg, &registry(), &ctx, &host);
        assert_eq!(resp["id"], 5);
        assert_eq!(resp["result"]["isError"], false);
        assert_eq!(resp["result"]["content"][0]["text"], r#"{"args":{"a":1}}"#);

        let msg = json!({"jsonrpc":"2.0","id":6,"method":"tools/call",
            "params":{"name":"boom","arguments":{}}});
        let resp = handle_tools_call(&msg, &registry(), &ctx, &host);
        assert_eq!(resp["result"]["isError"], true);
        // The code closes the text (what a model reads) and stands alone in `_meta`.
        assert_eq!(
            resp["result"]["content"][0]["text"],
            "it broke [code: unclassified]"
        );
        assert_eq!(resp["result"]["_meta"]["error_code"], "unclassified");

        let msg = json!({"jsonrpc":"2.0","id":7,"method":"tools/call",
            "params":{"name":"missing","arguments":{}}});
        let resp = handle_tools_call(&msg, &registry(), &ctx, &host);
        assert_eq!(resp["error"]["code"], -32602);
    }

    #[test]
    fn without_a_cap_every_row_comes_back() {
        let out = call("rows", json!({}), &TestHost::default()).unwrap();
        assert_eq!(out["rows"].as_array().unwrap().len(), 40);
        assert!(out.get("output_capped").is_none());
        let out = call("fixed", json!({}), &TestHost::default()).unwrap();
        assert_eq!(out["rows"].as_array().unwrap().len(), 40);
    }

    #[test]
    fn the_cap_fills_the_default_limit_and_an_explicit_limit_wins() {
        let host = TestHost {
            cap: Some(3),
            ..TestHost::default()
        };
        let out = call("rows", json!({}), &host).unwrap();
        assert_eq!(out["rows"].as_array().unwrap().len(), 3);
        let out = call("rows", json!({ "limit": 9 }), &host).unwrap();
        assert_eq!(out["rows"].as_array().unwrap().len(), 9);
    }

    #[test]
    fn a_tool_without_a_limit_is_truncated_after_the_handler() {
        let host = TestHost {
            cap: Some(3),
            ..TestHost::default()
        };
        let out = call("fixed", json!({}), &host).unwrap();
        let rows = out["rows"].as_array().unwrap();
        // Sorted descending by the declared field before truncating.
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0]["score"], 39);
        assert_eq!(out["output_capped"]["omitted"], 37);
        assert_eq!(out["output_capped"]["total"], 40);
    }

    #[test]
    fn cap_result_keeps_the_order_below_the_cap() {
        let result = json!({ "rows": [{ "score": 1 }, { "score": 5 }] });
        let out = cap_result(result.clone(), 2, "rows", Some("score"), DEFAULT_CAP_KEY);
        assert_eq!(out, result);
        let out = cap_result(result.clone(), 5, "other", None, DEFAULT_CAP_KEY);
        assert_eq!(out, result);
    }

    #[test]
    fn a_refused_call_never_reaches_the_handler() {
        let reg = registry();
        let tool = reg.iter().find(|t| t.name == "rows").unwrap();
        let ctx = Toy::default();
        let host = TestHost {
            deny: true,
            ..TestHost::default()
        };
        let err = dispatch_tool(tool, &ctx, &host, &json!({})).unwrap_err();
        assert_eq!(err, "rows refused");
        assert_eq!(ctx.runs.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[test]
    fn export_is_removed_from_the_arguments_and_checked() {
        let out = call("rows", json!({ "export": false }), &TestHost::default()).unwrap();
        assert_eq!(out["seen_export"], false);
        let err = call("echo", json!({ "export": true }), &TestHost::default()).unwrap_err();
        assert_eq!(err, "export not supported by echo");
        let err = call("rows", json!({ "export": "yes" }), &TestHost::default()).unwrap_err();
        assert_eq!(err, "export must be true or false");
    }

    #[test]
    fn an_export_ignores_the_cap_writes_a_csv_and_flags_the_limit() {
        let tmp = tempfile::tempdir().unwrap();
        let host = TestHost {
            cap: Some(3),
            dir: Some(tmp.path().to_path_buf()),
            ..TestHost::default()
        };
        let out = call("rows", json!({ "export": true, "limit": 12 }), &host).unwrap();
        let path = out["sunk_to"].as_str().expect("sunk_to");
        assert!(std::path::Path::new(path).exists(), "{path}");
        assert_eq!(out["limit_reached"], true);
        assert!(out.get("output_capped").is_none());
    }

    /// Writer shared with the test, so the output can be read after the run.
    #[derive(Clone, Default)]
    struct Shared(Arc<Mutex<Vec<u8>>>);
    impl Write for Shared {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn serve_io_answers_every_request_one_line_each() {
        let input = [
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#,
            "",
            "not json",
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"echo","arguments":{}}}"#,
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"boom","arguments":{}}}"#,
            r#"{"jsonrpc":"2.0","id":4,"method":"ping"}"#,
        ]
        .join("\n");
        let out = Shared::default();
        serve_io(
            std::io::Cursor::new(input),
            out.clone(),
            Arc::new(registry()),
            Arc::new(Toy::default()),
            Arc::new(TestHost::default()),
            INFO,
        );
        let text = String::from_utf8(out.0.lock().unwrap().clone()).unwrap();
        let mut ids: Vec<i64> = text
            .lines()
            .map(|l| {
                serde_json::from_str::<Value>(l).unwrap()["id"]
                    .as_i64()
                    .unwrap()
            })
            .collect();
        ids.sort_unstable();
        assert_eq!(ids, [1, 2, 3, 4]);
    }
}
