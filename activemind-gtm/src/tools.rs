//! `gtm_*` family — Google Tag Manager reads (API v2).
//!
//! The reference is the behaviour of the Tag Manager API; outputs are designed
//! for LLM consumption — a container version comes already flattened, with
//! triggers resolved by name, in a single API call.
//!
//! Reads cover every element of a container, web or server: workspaces and
//! their differences, elements by kind ([`KINDS`]), versions, snippet and export
//! in the official Tag Manager format.
//!
//! Read-only by construction: the transport ([`crate::GtmRest`]) mints tokens
//! restricted to `tagmanager.readonly`. This crate ships read tools only;
//! the transport also offers `api_send` for a host that adds write tools.
//!
//! ⚠️ Tight API quotas (~25 requests/100s): targeted tools, never a fan-out over
//! all accounts/containers in a single run.

use activemind_utils::Error;
use serde_json::{json, Value};

use activemind_utils::persist;
use activemind_utils::tool::Tool;

use crate::{GtmContext, GtmTransport};

/// Built-in "All Pages" trigger: it appears in firingTriggerId but not in the
/// trigger list of the version (it is implicit in the container).
const ALL_PAGES_TRIGGER_ID: &str = "2147479553";

/// Numeric ID from the args: accepts `"6001234"`, `6001234` or a GTM path
/// (`accounts/6001234`) and returns the bare ID.
pub fn numeric_id(args: &Value, key: &str, example: &str) -> Result<String, Error> {
    let raw = match &args[key] {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    };
    let id = raw
        .trim()
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_string();
    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Error::invalid(format!(
            "missing or non-numeric {key}: '{raw}' (expected e.g. {example})"
        )));
    }
    Ok(id)
}

/// Paginated GET on a GTM list: accumulates `resp[item_key]` while there is a
/// `nextPageToken`. `path` has no query string.
pub fn list_all(t: &dyn GtmTransport, path: &str, item_key: &str) -> Result<Vec<Value>, Error> {
    let mut items: Vec<Value> = Vec::new();
    let mut page_token: Option<String> = None;
    loop {
        let url = page_token
            .as_ref()
            .map_or_else(|| path.to_string(), |tok| format!("{path}?pageToken={tok}"));
        let resp = t.api_get(&url)?;
        if let Some(arr) = resp[item_key].as_array() {
            items.extend(arr.iter().cloned());
        }
        match resp["nextPageToken"].as_str().filter(|s| !s.is_empty()) {
            Some(tok) => page_token = Some(tok.to_string()),
            None => break,
        }
    }
    Ok(items)
}

/// Trigger names from a list of IDs, resolved on the map of the version.
fn trigger_names(ids: &Value, by_id: &serde_json::Map<String, Value>) -> Value {
    ids.as_array().map_or(Value::Null, |arr| {
        arr.iter()
            .filter_map(Value::as_str)
            .map(|id| {
                if id == ALL_PAGES_TRIGGER_ID {
                    return json!("All Pages");
                }
                by_id.get(id).cloned().unwrap_or_else(|| json!(id))
            })
            .collect()
    })
}

// ---------------------------------------------------------------- handlers

fn list_accounts_impl(t: &dyn GtmTransport) -> Result<Value, Error> {
    let accounts = list_all(t, "accounts", "account")?;
    let mut objs: Vec<Value> = accounts
        .iter()
        .map(|a| {
            json!({
                "account_id": a["accountId"].as_str().unwrap_or_default(),
                "name": a["name"].as_str().unwrap_or_default(),
            })
        })
        .collect();
    objs.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    Ok(json!({
        "account_count": objs.len(),
        "accounts": objs,
    }))
}

pub fn list_containers_impl(t: &dyn GtmTransport, args: &Value) -> Result<Value, Error> {
    let account_id = numeric_id(args, "account_id", "6001234567")?;
    let containers = list_all(t, &format!("accounts/{account_id}/containers"), "container")?;
    let objs: Vec<Value> = containers
        .iter()
        .map(|c| {
            json!({
                "container_id": c["containerId"].as_str().unwrap_or_default(),
                "name": c["name"].as_str().unwrap_or_default(),
                "public_id": c["publicId"].as_str().unwrap_or_default(),
                "usage_context": c["usageContext"].clone(),
                "domains": c["domainName"].clone(),
            })
        })
        .collect();
    Ok(json!({
        "account_id": account_id,
        "container_count": objs.len(),
        "containers": objs,
    }))
}

pub fn live_version_impl(t: &dyn GtmTransport, args: &Value) -> Result<Value, Error> {
    let account_id = numeric_id(args, "account_id", "6001234567")?;
    let container_id = numeric_id(args, "container_id", "192000000")?;
    let v = t.api_get(&format!(
        "accounts/{account_id}/containers/{container_id}/versions:live"
    ))?;
    Ok(flatten_version(&account_id, &container_id, &v))
}

/// A `ContainerVersion` flattened for reading: tags with triggers resolved by
/// name, triggers and variables. Same shape for the published version and for
/// any other version.
fn flatten_version(account_id: &str, container_id: &str, v: &Value) -> Value {
    let mut triggers_by_id = serde_json::Map::new();
    let triggers: Vec<Value> = v["trigger"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .map(|tr| {
                    let id = tr["triggerId"].as_str().unwrap_or_default();
                    let name = tr["name"].as_str().unwrap_or_default();
                    triggers_by_id.insert(id.to_string(), json!(name));
                    json!({
                        "trigger_id": id,
                        "name": name,
                        "type": tr["type"].as_str().unwrap_or_default(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    let tags: Vec<Value> = v["tag"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .map(|tag| {
                    json!({
                        "tag_id": tag["tagId"].as_str().unwrap_or_default(),
                        "name": tag["name"].as_str().unwrap_or_default(),
                        "type": tag["type"].as_str().unwrap_or_default(),
                        "paused": tag["paused"].as_bool().unwrap_or(false),
                        "firing_triggers": trigger_names(&tag["firingTriggerId"], &triggers_by_id),
                        "blocking_triggers": trigger_names(&tag["blockingTriggerId"], &triggers_by_id),
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    let variables: Vec<Value> = v["variable"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .map(|var| {
                    json!({
                        "variable_id": var["variableId"].as_str().unwrap_or_default(),
                        "name": var["name"].as_str().unwrap_or_default(),
                        "type": var["type"].as_str().unwrap_or_default(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    json!({
        "account_id": account_id,
        "container_id": container_id,
        "version_id": v["containerVersionId"].as_str().unwrap_or_default(),
        "version_name": v["name"].as_str().unwrap_or_default(),
        "container_name": v["container"]["name"].as_str().unwrap_or_default(),
        "public_id": v["container"]["publicId"].as_str().unwrap_or_default(),
        "tag_count": tags.len(),
        "trigger_count": triggers.len(),
        "variable_count": variables.len(),
        "tags": tags,
        "triggers": triggers,
        "variables": variables,
        "url": v["tagManagerUrl"].as_str().unwrap_or_default(),
    })
}

// ------------------------------------------------- elements of a container

/// Where an element kind lives in the API.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Scope {
    /// Under a workspace (`…/workspaces/<id>/<segment>`).
    Workspace,
    /// Under the container (`…/containers/<id>/<segment>`).
    Container,
}

/// Which containers an element kind exists on.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Only {
    Any,
    /// Server-side containers only (`usageContext: server`).
    Server,
    /// Non-server containers only (web, app).
    NotServer,
}

/// An element kind of a container: how it is named for the tools and in the
/// API (path segment, list key, ID field, key in the `ContainerVersion` and in
/// the export file).
pub struct Kind {
    pub name: &'static str,
    pub segment: &'static str,
    pub list_key: &'static str,
    /// `None` = the element has no ID (built-in variables).
    pub id_key: Option<&'static str>,
    /// `None` = not part of a version (environments, destinations).
    pub version_key: Option<&'static str>,
    scope: Scope,
    only: Only,
    /// `true` = on export, a list error skips the kind (not every container
    /// has it: zones only with Tag Manager 360).
    optional: bool,
}

// Column-style table: a positional constructor keeps [`KINDS`] readable.
#[allow(clippy::too_many_arguments)]
const fn kind(
    name: &'static str,
    segment: &'static str,
    list_key: &'static str,
    id_key: Option<&'static str>,
    version_key: Option<&'static str>,
    scope: Scope,
    only: Only,
    optional: bool,
) -> Kind {
    Kind {
        name,
        segment,
        list_key,
        id_key,
        version_key,
        scope,
        only,
        optional,
    }
}

/// All the element kinds of a container that can be read.
pub const KINDS: &[Kind] = &[
    kind(
        "tag",
        "tags",
        "tag",
        Some("tagId"),
        Some("tag"),
        Scope::Workspace,
        Only::Any,
        false,
    ),
    kind(
        "trigger",
        "triggers",
        "trigger",
        Some("triggerId"),
        Some("trigger"),
        Scope::Workspace,
        Only::Any,
        false,
    ),
    kind(
        "variable",
        "variables",
        "variable",
        Some("variableId"),
        Some("variable"),
        Scope::Workspace,
        Only::Any,
        false,
    ),
    kind(
        "built_in_variable",
        "built_in_variables",
        "builtInVariable",
        None,
        Some("builtInVariable"),
        Scope::Workspace,
        Only::Any,
        false,
    ),
    kind(
        "folder",
        "folders",
        "folder",
        Some("folderId"),
        Some("folder"),
        Scope::Workspace,
        Only::Any,
        false,
    ),
    kind(
        "template",
        "templates",
        "template",
        Some("templateId"),
        Some("customTemplate"),
        Scope::Workspace,
        Only::Any,
        false,
    ),
    kind(
        "client",
        "clients",
        "client",
        Some("clientId"),
        Some("client"),
        Scope::Workspace,
        Only::Server,
        false,
    ),
    kind(
        "transformation",
        "transformations",
        "transformation",
        Some("transformationId"),
        Some("transformation"),
        Scope::Workspace,
        Only::Server,
        false,
    ),
    kind(
        "zone",
        "zones",
        "zone",
        Some("zoneId"),
        Some("zone"),
        Scope::Workspace,
        Only::NotServer,
        true,
    ),
    kind(
        "gtag_config",
        "gtag_config",
        "gtagConfig",
        Some("gtagConfigId"),
        Some("gtagConfig"),
        Scope::Workspace,
        Only::NotServer,
        true,
    ),
    kind(
        "environment",
        "environments",
        "environment",
        Some("environmentId"),
        None,
        Scope::Container,
        Only::Any,
        false,
    ),
    kind(
        "destination",
        "destinations",
        "destination",
        Some("destinationId"),
        None,
        Scope::Container,
        Only::Any,
        false,
    ),
];

impl Kind {
    /// `true` if the kind lives under a workspace (and is therefore edited as
    /// a draft); `false` if it sits on the container (environments, destinations).
    pub fn in_workspace(&self) -> bool {
        self.scope == Scope::Workspace
    }

    /// `true` if the kind exists on a container of that type.
    pub const fn applies_to(&self, server: bool) -> bool {
        applies(self, server)
    }
}

fn kind_names() -> Vec<&'static str> {
    KINDS.iter().map(|k| k.name).collect()
}

/// The kind requested in `args.kind`, or the error listing the valid kinds.
pub fn kind_of(args: &Value) -> Result<&'static Kind, Error> {
    let raw = args["kind"].as_str().unwrap_or_default().trim();
    KINDS
        .iter()
        .find(|k| k.name == raw)
        .ok_or_else(|| {
            format!(
                "missing or unknown kind: '{raw}' (valid: {})",
                kind_names().join(", ")
            )
        })
        .map_err(Error::invalid)
}

/// `accounts/<a>/containers/<c>` from the args.
pub fn container_path(args: &Value) -> Result<String, Error> {
    let account_id = numeric_id(args, "account_id", "6001234567")?;
    let container_id = numeric_id(args, "container_id", "192000000")?;
    Ok(format!("accounts/{account_id}/containers/{container_id}"))
}

/// Path of the collection of a kind: under the workspace (which becomes
/// mandatory) or under the container.
pub fn collection_path(k: &Kind, args: &Value) -> Result<String, Error> {
    let base = container_path(args)?;
    match k.scope {
        Scope::Container => Ok(format!("{base}/{}", k.segment)),
        Scope::Workspace => {
            let ws = numeric_id(args, "workspace_id", "12").map_err(|e| {
                e.map_message(|m| {
                    format!(
                        "{m}: kind={} needs the workspace (gtm_list_workspaces)",
                        k.name
                    )
                })
            })?;
            Ok(format!("{base}/workspaces/{ws}/{}", k.segment))
        }
    }
}

/// `true` if the container is server-side.
pub fn is_server(container: &Value) -> bool {
    container["usageContext"].as_array().is_some_and(|arr| {
        arr.iter()
            .filter_map(Value::as_str)
            .any(|c| c.eq_ignore_ascii_case("server"))
    })
}

const fn applies(k: &Kind, server: bool) -> bool {
    match k.only {
        Only::Any => true,
        Only::Server => server,
        Only::NotServer => !server,
    }
}

/// Compact row of an element for lists: ID, name, type and the few fields
/// needed to find your way; the rest is read with `get_entity`.
fn entity_row(k: &Kind, e: &Value) -> Value {
    let mut row = serde_json::Map::new();
    if let Some(id_key) = k.id_key {
        row.insert("id".into(), e[id_key].clone());
    }
    for (out, src) in [
        ("name", "name"),
        ("type", "type"),
        ("paused", "paused"),
        ("parent_folder_id", "parentFolderId"),
        ("url", "url"),
        ("notes", "notes"),
    ] {
        if !e[src].is_null() {
            row.insert(out.into(), e[src].clone());
        }
    }
    Value::Object(row)
}

fn list_workspaces_impl(t: &dyn GtmTransport, args: &Value) -> Result<Value, Error> {
    let base = container_path(args)?;
    let items = list_all(t, &format!("{base}/workspaces"), "workspace")?;
    let rows: Vec<Value> = items
        .iter()
        .map(|w| {
            json!({
                "workspace_id": w["workspaceId"].as_str().unwrap_or_default(),
                "name": w["name"].as_str().unwrap_or_default(),
                "description": w["description"].as_str().unwrap_or_default(),
            })
        })
        .collect();
    Ok(json!({"workspace_count": rows.len(), "workspaces": rows}))
}

fn workspace_status_impl(t: &dyn GtmTransport, args: &Value) -> Result<Value, Error> {
    let base = container_path(args)?;
    let ws = numeric_id(args, "workspace_id", "12")?;
    let status = t.api_get(&format!("{base}/workspaces/{ws}/status"))?;
    // Each entry carries ONE element under the key of its kind + changeStatus.
    let describe = |entry: &Value| -> Value {
        let found = KINDS.iter().find_map(|k| {
            let key = k.version_key?;
            entry.get(key).filter(|e| e.is_object()).map(|e| (k, e))
        });
        match found {
            Some((k, e)) => json!({
                "kind": k.name,
                "id": k.id_key.map_or(Value::Null, |id| e[id].clone()),
                "name": e["name"].clone(),
                "type": e["type"].clone(),
            }),
            None => json!({"kind": "unknown"}),
        }
    };
    let changes: Vec<Value> = status["workspaceChange"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .map(|c| {
                    let mut row = describe(c);
                    row["change"] = c["changeStatus"].clone();
                    row
                })
                .collect()
        })
        .unwrap_or_default();
    let conflicts: Vec<Value> = status["mergeConflict"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .map(|c| describe(&c["entityInWorkspace"]))
                .collect()
        })
        .unwrap_or_default();
    Ok(json!({
        "workspace_id": ws,
        "change_count": changes.len(),
        "conflict_count": conflicts.len(),
        "changes": changes,
        "conflicts": conflicts,
    }))
}

fn list_entities_impl(t: &dyn GtmTransport, args: &Value) -> Result<Value, Error> {
    let k = kind_of(args)?;
    let items = list_all(t, &collection_path(k, args)?, k.list_key)?;
    let rows: Vec<Value> = items.iter().map(|e| entity_row(k, e)).collect();
    Ok(json!({"kind": k.name, "count": rows.len(), "entities": rows}))
}

fn get_entity_impl(t: &dyn GtmTransport, args: &Value) -> Result<Value, Error> {
    let k = kind_of(args)?;
    if k.id_key.is_none() {
        return Err(Error::invalid(format!(
            "kind={} has no single item: use gtm_list_entities",
            k.name
        )));
    }
    let id = numeric_id(args, "entity_id", "7")?;
    let entity = t.api_get(&format!("{}/{id}", collection_path(k, args)?))?;
    Ok(json!({"kind": k.name, "entity": entity}))
}

fn list_versions_impl(t: &dyn GtmTransport, args: &Value) -> Result<Value, Error> {
    let base = container_path(args)?;
    let mut path = format!("{base}/version_headers");
    if args["include_deleted"].as_bool().unwrap_or(false) {
        path.push_str("?includeDeleted=true");
    }
    // `list_all` appends `?pageToken=`: with a query already present it needs `&`.
    let items = list_headers(t, &path)?;
    let rows: Vec<Value> = items
        .iter()
        .map(|h| {
            json!({
                "version_id": h["containerVersionId"].as_str().unwrap_or_default(),
                "name": h["name"].as_str().unwrap_or_default(),
                "deleted": h["deleted"].as_bool().unwrap_or(false),
                "tag_count": h["numTags"].clone(),
                "trigger_count": h["numTriggers"].clone(),
                "variable_count": h["numVariables"].clone(),
            })
        })
        .collect();
    Ok(json!({"version_count": rows.len(), "versions": rows}))
}

/// Like `list_all` for version headers, whose path may already carry a query
/// string.
fn list_headers(t: &dyn GtmTransport, path: &str) -> Result<Vec<Value>, Error> {
    let sep = if path.contains('?') { '&' } else { '?' };
    let mut items: Vec<Value> = Vec::new();
    let mut page_token: Option<String> = None;
    loop {
        let url = page_token.as_ref().map_or_else(
            || path.to_string(),
            |tok| format!("{path}{sep}pageToken={tok}"),
        );
        let resp = t.api_get(&url)?;
        if let Some(arr) = resp["containerVersionHeader"].as_array() {
            items.extend(arr.iter().cloned());
        }
        match resp["nextPageToken"].as_str().filter(|s| !s.is_empty()) {
            Some(tok) => page_token = Some(tok.to_string()),
            None => break,
        }
    }
    Ok(items)
}

fn get_version_impl(t: &dyn GtmTransport, args: &Value) -> Result<Value, Error> {
    let account_id = numeric_id(args, "account_id", "6001234567")?;
    let container_id = numeric_id(args, "container_id", "192000000")?;
    let version_id = numeric_id(args, "version_id", "17")?;
    let v = t.api_get(&format!(
        "accounts/{account_id}/containers/{container_id}/versions/{version_id}"
    ))?;
    Ok(flatten_version(&account_id, &container_id, &v))
}

fn snippet_impl(t: &dyn GtmTransport, args: &Value) -> Result<Value, Error> {
    let base = container_path(args)?;
    let resp = t.api_get(&format!("{base}:snippet"))?;
    Ok(json!({"snippet": resp["snippet"].clone()}))
}

/// The export document in the official Tag Manager format
/// (`exportFormatVersion: 2`), from a version (`version_id` or `live`) or from a
/// workspace (`workspace_id`): exactly one of the three sources.
/// Returns `(document, skipped kinds)`.
pub fn export_document_impl(
    t: &dyn GtmTransport,
    args: &Value,
    today: chrono::NaiveDate,
) -> Result<(Value, Vec<&'static str>), Error> {
    let base = container_path(args)?;
    let has = |key: &str| !args[key].is_null() && args[key] != json!("");
    let live = args["live"].as_bool().unwrap_or(false);
    let sources =
        usize::from(has("workspace_id")) + usize::from(has("version_id")) + usize::from(live);
    if sources != 1 {
        return Err(
            Error::invalid("specify ONE source: workspace_id (workspace), version_id (version) or live=true (published version)"
                .to_string()),
        );
    }
    let mut skipped: Vec<&'static str> = Vec::new();
    let version = if live {
        t.api_get(&format!("{base}/versions:live"))?
    } else if has("version_id") {
        let id = numeric_id(args, "version_id", "17")?;
        t.api_get(&format!("{base}/versions/{id}"))?
    } else {
        let ws = numeric_id(args, "workspace_id", "12")?;
        let container = t.api_get(&base)?;
        let server = is_server(&container);
        let mut v = serde_json::Map::new();
        v.insert("path".into(), json!(format!("{base}/versions/0")));
        v.insert("accountId".into(), container["accountId"].clone());
        v.insert("containerId".into(), container["containerId"].clone());
        v.insert("containerVersionId".into(), json!("0"));
        for k in KINDS {
            let Some(version_key) = k.version_key else {
                continue;
            };
            if k.scope != Scope::Workspace || !applies(k, server) {
                continue;
            }
            let path = format!("{base}/workspaces/{ws}/{}", k.segment);
            match list_all(t, &path, k.list_key) {
                Ok(items) if items.is_empty() => {}
                Ok(items) => {
                    v.insert(version_key.into(), Value::Array(items));
                }
                Err(_) if k.optional => skipped.push(k.name),
                Err(e) => return Err(e),
            }
        }
        v.insert("container".into(), container);
        Value::Object(v)
    };
    Ok((
        json!({
            "exportFormatVersion": 2,
            "exportTime": format!("{} 00:00:00", today.format("%Y-%m-%d")),
            "containerVersion": version,
        }),
        skipped,
    ))
}

/// Counts by kind of an export document.
pub(crate) fn export_counts(doc: &Value) -> Value {
    let mut counts = serde_json::Map::new();
    for k in KINDS {
        if let Some(arr) = k
            .version_key
            .and_then(|key| doc["containerVersion"][key].as_array())
        {
            counts.insert(k.name.into(), json!(arr.len()));
        }
    }
    Value::Object(counts)
}

// ---------------------------------------------------------------- wiring

fn accounts_handler<C: GtmContext>(ctx: &C, _args: &Value) -> Result<Value, Error> {
    list_accounts_impl(ctx.gtm()?)
}

fn containers_handler<C: GtmContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    list_containers_impl(ctx.gtm()?, args)
}

fn live_version_handler<C: GtmContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    live_version_impl(ctx.gtm()?, args)
}

fn workspaces_handler<C: GtmContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    list_workspaces_impl(ctx.gtm()?, args)
}

fn workspace_status_handler<C: GtmContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    workspace_status_impl(ctx.gtm()?, args)
}

fn list_entities_handler<C: GtmContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    list_entities_impl(ctx.gtm()?, args)
}

fn get_entity_handler<C: GtmContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    get_entity_impl(ctx.gtm()?, args)
}

fn list_versions_handler<C: GtmContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    list_versions_impl(ctx.gtm()?, args)
}

fn get_version_handler<C: GtmContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    get_version_impl(ctx.gtm()?, args)
}

fn snippet_handler<C: GtmContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    snippet_impl(ctx.gtm()?, args)
}

pub(crate) fn container_id_schema() -> Value {
    json!({
        "type": "string",
        "description": "Numeric container ID (from gtm_list_containers; NOT the public ID GTM-XXXXXX)"
    })
}

pub(crate) fn workspace_id_schema() -> Value {
    json!({
        "type": "string",
        "description": "Numeric workspace ID (from gtm_list_workspaces)"
    })
}

fn kind_schema() -> Value {
    json!({
        "type": "string",
        "enum": kind_names(),
        "description": "Entity kind. client and transformation exist only in server-side containers; zone and gtag_config only in web ones; environment and destination live on the container (workspace_id is not needed)."
    })
}

pub(crate) fn account_id_schema() -> Value {
    json!({
        "type": "string",
        "description": "Numeric GTM account ID (e.g. 6001234567, from gtm_list_accounts; accounts/6001234567 is also accepted)"
    })
}

/// Writes the export document to the export folder (the same one used by
/// `export=true`) and answers with the summary only: the full document never
/// enters the model's context.
fn export_handler<C: GtmContext>(ctx: &C, args: &Value) -> Result<Value, Error> {
    let today = ctx.today();
    let (doc, skipped) = export_document_impl(ctx.gtm()?, args, today)?;
    let container = &doc["containerVersion"]["container"];
    let label = container["publicId"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map_or_else(
            || numeric_id(args, "container_id", "192000000").unwrap_or_default(),
            str::to_string,
        );
    let source = if args["live"].as_bool().unwrap_or(false) {
        "live".to_string()
    } else if !args["version_id"].is_null() {
        format!("version-{}", numeric_id(args, "version_id", "17")?)
    } else {
        format!("workspace-{}", numeric_id(args, "workspace_id", "12")?)
    };
    let dir = ctx.sink().export_dir();
    let file = dir.join(format!(
        "{}-gtm-{label}-{source}.json",
        persist::date_tag(today)
    ));
    let written = persist::write_persist_payload(&doc, &file.to_string_lossy())?;
    Ok(json!({
        "exported_to": written,
        "container_name": container["name"].clone(),
        "public_id": container["publicId"].clone(),
        "source": source,
        "counts": export_counts(&doc),
        "skipped_kinds": skipped,
    }))
}

pub fn tools<C: GtmContext>() -> Vec<Tool<C>> {
    vec![
        Tool {
            name: "gtm_list_accounts",
            description: "Lists the Google Tag Manager accounts visible to the credentials, sorted by name. Starting point to resolve an account name → account_id. ⚠️ Tight GTM API quota (~25 requests/100s): do not iterate over all accounts in one go. Returns: account_count, accounts[]: {account_id, name}.",
            input_schema: || json!({"type": "object", "properties": {}}),
            handler: accounts_handler,
            cap: None,
            row_sink: None,
        },
        Tool {
            name: "gtm_list_containers",
            description: "Lists the containers of a GTM account: ID, name, public ID (GTM-XXXXXX), usage context (web/app) and domains. Returns: account_id, container_count, containers[]: {container_id, name, public_id, usage_context, domains}.",
            input_schema: || {
                json!({
                    "type": "object",
                    "properties": {"account_id": account_id_schema()},
                    "required": ["account_id"]
                })
            },
            handler: containers_handler,
            cap: None,
            row_sink: None,
        },
        Tool {
            name: "gtm_get_live_version",
            description: "The PUBLISHED (live) version of a GTM container in a single call: all tags with their triggers resolved by name (firing and blocking, including the built-in All Pages), the triggers and the variables. This is the audit view: what actually fires on the site. Error if the container has never been published. Returns: version_id, version_name, container_name, public_id, tag_count, trigger_count, variable_count, tags[]: {tag_id, name, type, paused, firing_triggers, blocking_triggers}, triggers[], variables[], url.",
            input_schema: || {
                json!({
                    "type": "object",
                    "properties": {
                        "account_id": account_id_schema(),
                        "container_id": container_id_schema()
                    },
                    "required": ["account_id", "container_id"]
                })
            },
            handler: live_version_handler,
            cap: None,
            row_sink: None,
        },
        Tool {
            name: "gtm_list_workspaces",
            description: "Lists the workspaces of a GTM container: the drafts where changes are prepared before a version. Returns: workspace_count, workspaces[]: {workspace_id, name, description}.",
            input_schema: || {
                json!({
                    "type": "object",
                    "properties": {"account_id": account_id_schema(), "container_id": container_id_schema()},
                    "required": ["account_id", "container_id"]
                })
            },
            handler: workspaces_handler,
            cap: None,
            row_sink: None,
        },
        Tool {
            name: "gtm_get_workspace_status",
            description: "The differences of a GTM workspace against the latest version (what was added, modified, deleted) and the sync conflicts. This is the list to show before creating or publishing a version. Returns: workspace_id, change_count, conflict_count, changes[]: {kind, id, name, type, change}, conflicts[].",
            input_schema: || {
                json!({
                    "type": "object",
                    "properties": {
                        "account_id": account_id_schema(),
                        "container_id": container_id_schema(),
                        "workspace_id": workspace_id_schema()
                    },
                    "required": ["account_id", "container_id", "workspace_id"]
                })
            },
            handler: workspace_status_handler,
            cap: None,
            row_sink: None,
        },
        Tool {
            name: "gtm_list_entities",
            description: "Lists the entities of one kind in a GTM workspace (tags, triggers, variables, built-in variables, folders, templates, server-side clients and transformations, zones, Google tag configurations) or on the container (environments, destinations). Compact rows: read the full detail of an entity with gtm_get_entity. Returns: kind, count, entities[]: {id, name, type, paused?, parent_folder_id?, url?, notes?}.",
            input_schema: || {
                json!({
                    "type": "object",
                    "properties": {
                        "account_id": account_id_schema(),
                        "container_id": container_id_schema(),
                        "kind": kind_schema(),
                        "workspace_id": workspace_id_schema()
                    },
                    "required": ["account_id", "container_id", "kind"]
                })
            },
            handler: list_entities_handler,
            cap: None,
            row_sink: None,
        },
        Tool {
            name: "gtm_get_entity",
            description: "A complete GTM entity, as it is in the API (parameters, triggers, conditions, `fingerprint`): the basis for understanding or modifying it. Returns: kind, entity.",
            input_schema: || {
                json!({
                    "type": "object",
                    "properties": {
                        "account_id": account_id_schema(),
                        "container_id": container_id_schema(),
                        "kind": kind_schema(),
                        "workspace_id": workspace_id_schema(),
                        "entity_id": {"type": "string", "description": "Numeric entity ID (the id field of gtm_list_entities)"}
                    },
                    "required": ["account_id", "container_id", "kind", "entity_id"]
                })
            },
            handler: get_entity_handler,
            cap: None,
            row_sink: None,
        },
        Tool {
            name: "gtm_list_versions",
            description: "Lists the versions of a GTM container (headers: ID, name, counts). Returns: version_count, versions[]: {version_id, name, deleted, tag_count, trigger_count, variable_count}.",
            input_schema: || {
                json!({
                    "type": "object",
                    "properties": {
                        "account_id": account_id_schema(),
                        "container_id": container_id_schema(),
                        "include_deleted": {"type": "boolean", "default": false, "description": "true = also the deleted versions"}
                    },
                    "required": ["account_id", "container_id"]
                })
            },
            handler: list_versions_handler,
            cap: None,
            row_sink: None,
        },
        Tool {
            name: "gtm_get_version",
            description: "Any version of a GTM container, in the same shape as gtm_get_live_version (tags with triggers resolved by name, triggers, variables): used to compare a past version with the published one. Returns: same as gtm_get_live_version.",
            input_schema: || {
                json!({
                    "type": "object",
                    "properties": {
                        "account_id": account_id_schema(),
                        "container_id": container_id_schema(),
                        "version_id": {"type": "string", "description": "Numeric version ID (from gtm_list_versions)"}
                    },
                    "required": ["account_id", "container_id", "version_id"]
                })
            },
            handler: get_version_handler,
            cap: None,
            row_sink: None,
        },
        Tool {
            name: "gtm_export_container",
            description: "Exports a whole GTM container to a JSON file in the official Tag Manager format (the same as \"Export container\", re-importable from the Google UI): from a workspace (workspace_id), from a version (version_id) or from the published version (live=true); exactly ONE source. The file is written to the export directory; the response carries only the summary. From a workspace it costs about ten API calls (tight quota). Returns: exported_to, container_name, public_id, source, counts{per kind}, skipped_kinds[].",
            input_schema: || {
                json!({
                    "type": "object",
                    "properties": {
                        "account_id": account_id_schema(),
                        "container_id": container_id_schema(),
                        "workspace_id": workspace_id_schema(),
                        "version_id": {"type": "string", "description": "Numeric ID of the version to export"},
                        "live": {"type": "boolean", "default": false, "description": "true = export the published version"}
                    },
                    "required": ["account_id", "container_id"]
                })
            },
            handler: export_handler,
            cap: None,
            row_sink: None,
        },
        Tool {
            name: "gtm_get_snippet",
            description: "The installation snippet of a GTM container (the code to put in the site). Returns: snippet.",
            input_schema: || {
                json!({
                    "type": "object",
                    "properties": {"account_id": account_id_schema(), "container_id": container_id_schema()},
                    "required": ["account_id", "container_id"]
                })
            },
            handler: snippet_handler,
            cap: None,
            row_sink: None,
        },
    ]
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;

    use super::*;

    struct Stub {
        responses: Mutex<VecDeque<Result<Value, Error>>>,
        calls: Mutex<Vec<String>>,
    }

    impl Stub {
        fn new(responses: Vec<Result<Value, Error>>) -> Self {
            Self {
                responses: Mutex::new(responses.into()),
                calls: Mutex::new(Vec::new()),
            }
        }
        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl GtmTransport for Stub {
        fn api_get(&self, path: &str) -> Result<Value, Error> {
            self.calls.lock().unwrap().push(path.to_string());
            self.responses
                .lock()
                .unwrap()
                .pop_front()
                .expect("stub: unexpected response")
        }
    }

    /// The code raised by the transport leaves the tool unchanged.
    #[test]
    fn the_error_code_leaves_the_tool() {
        use activemind_utils::ErrorCode;
        for code in [ErrorCode::RateLimited, ErrorCode::NotFound] {
            let stub = Stub::new(vec![Err(Error::new(code, "refused"))]);
            let err = list_accounts_impl(&stub).unwrap_err();
            assert_eq!(err.code, code, "{err}");
        }
    }

    #[test]
    fn accounts_paginates_sorts_and_flattens() {
        let stub = Stub::new(vec![
            Ok(json!({
                "account": [{"accountId": "88", "name": "Beta Shop", "path": "accounts/88"}],
                "nextPageToken": "tok2",
            })),
            Ok(json!({
                "account": [{"accountId": "42", "name": "Acme Books", "path": "accounts/42"}],
            })),
        ]);
        let out = list_accounts_impl(&stub).unwrap();
        assert_eq!(out["account_count"], 2);
        assert_eq!(out["accounts"][0]["name"], "Acme Books");
        assert_eq!(out["accounts"][0]["account_id"], "42");
        let calls = stub.calls();
        assert_eq!(calls[0], "accounts");
        assert_eq!(calls[1], "accounts?pageToken=tok2");
    }

    #[test]
    fn containers_shape_and_path_accepted() {
        let stub = Stub::new(vec![Ok(json!({
            "container": [{
                "containerId": "1920",
                "name": "www.example.com",
                "publicId": "GTM-ABC123",
                "usageContext": ["WEB"],
                "domainName": ["example.com"],
            }]
        }))]);
        let out = list_containers_impl(&stub, &json!({"account_id": "accounts/42"})).unwrap();
        assert_eq!(out["account_id"], "42");
        assert_eq!(out["container_count"], 1);
        assert_eq!(out["containers"][0]["public_id"], "GTM-ABC123");
        assert_eq!(out["containers"][0]["usage_context"][0], "WEB");
        assert_eq!(stub.calls()[0], "accounts/42/containers");
    }

    #[test]
    fn live_version_resolves_trigger_by_name() {
        let stub = Stub::new(vec![Ok(json!({
            "containerVersionId": "17",
            "name": "Conversion fix August",
            "container": {"name": "www.example.com", "publicId": "GTM-ABC123"},
            "tag": [
                {"tagId": "1", "name": "GA4 Config", "type": "gaawc",
                 "firingTriggerId": ["2147479553"]},
                {"tagId": "2", "name": "Ads Conversion", "type": "awct", "paused": true,
                 "firingTriggerId": ["33"], "blockingTriggerId": ["34"]},
            ],
            "trigger": [
                {"triggerId": "33", "name": "Purchase", "type": "customEvent"},
                {"triggerId": "34", "name": "Staging", "type": "pageview"},
            ],
            "variable": [{"variableId": "9", "name": "DL - value", "type": "v"}],
            "tagManagerUrl": "https://tagmanager.google.com/#/versions/...",
        }))]);
        let args = json!({"account_id": "42", "container_id": "1920"});
        let out = live_version_impl(&stub, &args).unwrap();
        assert_eq!(out["version_id"], "17");
        assert_eq!(out["tag_count"], 2);
        assert_eq!(out["tags"][0]["firing_triggers"][0], "All Pages");
        assert_eq!(out["tags"][0]["paused"], false);
        assert_eq!(out["tags"][1]["firing_triggers"][0], "Purchase");
        assert_eq!(out["tags"][1]["blocking_triggers"][0], "Staging");
        assert_eq!(out["tags"][1]["paused"], true);
        assert_eq!(out["variables"][0]["name"], "DL - value");
        assert_eq!(stub.calls()[0], "accounts/42/containers/1920/versions:live");
    }

    #[test]
    fn trigger_id_unknown_stays_id() {
        let stub = Stub::new(vec![Ok(json!({
            "containerVersionId": "3",
            "container": {},
            "tag": [{"tagId": "1", "name": "T", "type": "html",
                     "firingTriggerId": ["999"]}],
        }))]);
        let out =
            live_version_impl(&stub, &json!({"account_id": "1", "container_id": "2"})).unwrap();
        assert_eq!(out["tags"][0]["firing_triggers"][0], "999");
        assert_eq!(out["trigger_count"], 0);
    }

    const BASE: &str = "accounts/42/containers/1920";

    fn base_args() -> Value {
        json!({"account_id": "42", "container_id": "1920"})
    }

    fn with(extra: Value) -> Value {
        let mut args = base_args();
        for (k, v) in extra.as_object().unwrap() {
            args[k] = v.clone();
        }
        args
    }

    #[test]
    fn workspaces_list() {
        let stub = Stub::new(vec![Ok(json!({
            "workspace": [{"workspaceId": "7", "name": "Default Workspace"}]
        }))]);
        let out = list_workspaces_impl(&stub, &base_args()).unwrap();
        assert_eq!(out["workspace_count"], 1);
        assert_eq!(out["workspaces"][0]["workspace_id"], "7");
        assert_eq!(stub.calls()[0], format!("{BASE}/workspaces"));
    }

    #[test]
    fn workspace_status_flattens_differences_and_conflicts() {
        let stub = Stub::new(vec![Ok(json!({
            "workspaceChange": [
                {"tag": {"tagId": "5", "name": "GA4 purchase", "type": "gaawe"}, "changeStatus": "added"},
                {"customTemplate": {"templateId": "2", "name": "Consent"}, "changeStatus": "updated"},
                {"builtInVariable": {"name": "Page URL", "type": "pageUrl"}, "changeStatus": "deleted"},
            ],
            "mergeConflict": [
                {"entityInWorkspace": {"trigger": {"triggerId": "9", "name": "Purchase"}},
                 "entityInBaseVersion": {"trigger": {"triggerId": "9", "name": "Purchase"}}}
            ],
        }))]);
        let out = workspace_status_impl(&stub, &with(json!({"workspace_id": "7"}))).unwrap();
        assert_eq!(out["change_count"], 3);
        assert_eq!(
            out["changes"][0],
            json!({"kind": "tag", "id": "5", "name": "GA4 purchase", "type": "gaawe", "change": "added"})
        );
        assert_eq!(out["changes"][1]["kind"], "template");
        assert_eq!(out["changes"][2]["kind"], "built_in_variable");
        assert_eq!(out["changes"][2]["id"], Value::Null);
        assert_eq!(out["conflict_count"], 1);
        assert_eq!(out["conflicts"][0]["kind"], "trigger");
        assert_eq!(stub.calls()[0], format!("{BASE}/workspaces/7/status"));
    }

    #[test]
    fn every_type_has_its_own_list_path() {
        for k in KINDS {
            let stub = Stub::new(vec![Ok(json!({}))]);
            let args = with(json!({"kind": k.name, "workspace_id": "7"}));
            let out = list_entities_impl(&stub, &args).unwrap();
            assert_eq!(out["count"], 0, "{}", k.name);
            let expected = match k.scope {
                Scope::Workspace => format!("{BASE}/workspaces/7/{}", k.segment),
                Scope::Container => format!("{BASE}/{}", k.segment),
            };
            assert_eq!(stub.calls()[0], expected, "{}", k.name);
        }
    }

    #[test]
    fn list_rows_compact_and_pages() {
        let stub = Stub::new(vec![
            Ok(json!({
                "tag": [{"tagId": "1", "name": "GA4", "type": "googtag", "paused": true,
                         "parentFolderId": "3", "parameter": [{"key": "tagId"}]}],
                "nextPageToken": "p2",
            })),
            Ok(json!({"tag": [{"tagId": "2", "name": "Ads", "type": "awct"}]})),
        ]);
        let out =
            list_entities_impl(&stub, &with(json!({"kind": "tag", "workspace_id": "7"}))).unwrap();
        assert_eq!(out["count"], 2);
        assert_eq!(
            out["entities"][0],
            json!({"id": "1", "name": "GA4", "type": "googtag", "paused": true, "parent_folder_id": "3"})
        );
        assert_eq!(
            out["entities"][1],
            json!({"id": "2", "name": "Ads", "type": "awct"})
        );
        assert_eq!(
            stub.calls()[1],
            format!("{BASE}/workspaces/7/tags?pageToken=p2")
        );
    }

    #[test]
    fn workspace_type_without_workspace_or_unknown_type_fails_without_network() {
        let stub = Stub::new(vec![]);
        let err = list_entities_impl(&stub, &with(json!({"kind": "tag"}))).unwrap_err();
        assert!(
            err.message.contains("workspace_id") && err.message.contains("gtm_list_workspaces"),
            "{err}"
        );
        let err = list_entities_impl(&stub, &with(json!({"kind": "tags"}))).unwrap_err();
        assert!(err.message.contains("valid: tag, trigger"), "{err}");
        assert!(stub.calls().is_empty());
    }

    #[test]
    fn single_entity_whole_and_types_without_id() {
        let stub = Stub::new(vec![Ok(
            json!({"clientId": "4", "name": "GA4", "fingerprint": "f1"}),
        )]);
        let args = with(json!({"kind": "client", "workspace_id": "7", "entity_id": "4"}));
        let out = get_entity_impl(&stub, &args).unwrap();
        assert_eq!(out["entity"]["fingerprint"], "f1");
        assert_eq!(stub.calls()[0], format!("{BASE}/workspaces/7/clients/4"));

        let args =
            with(json!({"kind": "built_in_variable", "workspace_id": "7", "entity_id": "4"}));
        let err = get_entity_impl(&stub, &args).unwrap_err();
        assert!(err.message.contains("gtm_list_entities"), "{err}");
    }

    #[test]
    fn versions_list_with_deleted_and_pages() {
        let stub = Stub::new(vec![
            Ok(json!({
                "containerVersionHeader": [{"containerVersionId": "3", "name": "v3", "numTags": "12"}],
                "nextPageToken": "p2",
            })),
            Ok(json!({"containerVersionHeader": [{"containerVersionId": "2", "deleted": true}]})),
        ]);
        let out = list_versions_impl(&stub, &with(json!({"include_deleted": true}))).unwrap();
        assert_eq!(out["version_count"], 2);
        assert_eq!(out["versions"][0]["tag_count"], "12");
        assert_eq!(out["versions"][1]["deleted"], true);
        let calls = stub.calls();
        assert_eq!(
            calls[0],
            format!("{BASE}/version_headers?includeDeleted=true")
        );
        assert_eq!(
            calls[1],
            format!("{BASE}/version_headers?includeDeleted=true&pageToken=p2")
        );
    }

    #[test]
    fn any_version_has_the_shape_of_the_published_one() {
        let stub = Stub::new(vec![Ok(json!({
            "containerVersionId": "5",
            "container": {"name": "site"},
            "tag": [{"tagId": "1", "name": "T", "type": "html", "firingTriggerId": ["2147479553"]}],
        }))]);
        let out = get_version_impl(&stub, &with(json!({"version_id": "5"}))).unwrap();
        assert_eq!(out["version_id"], "5");
        assert_eq!(out["tags"][0]["firing_triggers"][0], "All Pages");
        assert_eq!(stub.calls()[0], format!("{BASE}/versions/5"));
    }

    #[test]
    fn snippet_of_the_container() {
        let stub = Stub::new(vec![Ok(json!({"snippet": "<script>…</script>"}))]);
        let out = snippet_impl(&stub, &base_args()).unwrap();
        assert_eq!(out["snippet"], "<script>…</script>");
        assert_eq!(stub.calls()[0], format!("{BASE}:snippet"));
    }

    fn test_day() -> chrono::NaiveDate {
        chrono::Local::now().date_naive()
    }

    #[test]
    fn export_wants_exactly_one_source() {
        let stub = Stub::new(vec![]);
        for args in [base_args(), with(json!({"live": true, "version_id": "3"}))] {
            let err = export_document_impl(&stub, &args, test_day()).unwrap_err();
            assert!(err.message.contains("ONE source"), "{err}");
        }
        assert!(stub.calls().is_empty());
    }

    #[test]
    fn export_from_version_wraps_the_version_as_is() {
        let version = json!({"containerVersionId": "3", "tag": [{"tagId": "1"}], "container": {"publicId": "GTM-X"}});
        let stub = Stub::new(vec![Ok(version.clone())]);
        let day = test_day();
        let (doc, skipped) =
            export_document_impl(&stub, &with(json!({"live": true})), day).unwrap();
        assert_eq!(doc["exportFormatVersion"], 2);
        assert_eq!(doc["containerVersion"], version);
        assert_eq!(
            doc["exportTime"],
            format!("{} 00:00:00", day.format("%Y-%m-%d"))
        );
        assert!(skipped.is_empty());
        assert_eq!(export_counts(&doc), json!({"tag": 1}));
        assert_eq!(stub.calls()[0], format!("{BASE}/versions:live"));
    }

    #[test]
    fn export_from_web_workspace_composes_the_types_and_skips_failing_optional_ones() {
        let stub = Stub::new(vec![
            Ok(
                json!({"accountId": "42", "containerId": "1920", "publicId": "GTM-X", "usageContext": ["web"]}),
            ),
            Ok(json!({"tag": [{"tagId": "1"}, {"tagId": "2"}]})),
            Ok(json!({"trigger": [{"triggerId": "9"}]})),
            Ok(json!({})), // variables: none
            Ok(json!({"builtInVariable": [{"type": "pageUrl"}]})),
            Ok(json!({})), // folders
            Ok(json!({"template": [{"templateId": "4"}]})),
            Err("GTM API HTTP 403: zone".to_string().into()), // zones: optional
            Ok(json!({})),                                    // gtag_config
        ]);
        let (doc, skipped) =
            export_document_impl(&stub, &with(json!({"workspace_id": "7"})), test_day()).unwrap();
        let v = &doc["containerVersion"];
        assert_eq!(v["containerVersionId"], "0");
        assert_eq!(v["container"]["publicId"], "GTM-X");
        assert_eq!(v["tag"].as_array().unwrap().len(), 2);
        assert_eq!(v["customTemplate"][0]["templateId"], "4");
        assert!(
            v.get("variable").is_none(),
            "empty lists are left out of the file"
        );
        assert_eq!(skipped, vec!["zone"]);
        let calls = stub.calls();
        assert_eq!(calls[0], BASE);
        // A web container does not request clients or transformations.
        assert!(calls
            .iter()
            .all(|c| !c.ends_with("/clients") && !c.ends_with("/transformations")));
        assert_eq!(calls.len(), 9);
    }

    #[test]
    fn export_from_server_workspace_asks_for_clients_and_transformations() {
        let mut responses = vec![Ok(json!({"usageContext": ["server"]}))];
        responses.extend((0..8).map(|_| Ok(json!({}))));
        let stub = Stub::new(responses);
        export_document_impl(&stub, &with(json!({"workspace_id": "7"})), test_day()).unwrap();
        let calls = stub.calls();
        assert!(calls.contains(&format!("{BASE}/workspaces/7/clients")));
        assert!(calls.contains(&format!("{BASE}/workspaces/7/transformations")));
        assert!(calls
            .iter()
            .all(|c| !c.ends_with("/zones") && !c.ends_with("/gtag_config")));
    }

    #[test]
    fn export_an_error_on_a_required_type_stops_everything() {
        let stub = Stub::new(vec![
            Ok(json!({"usageContext": ["web"]})),
            Err("GTM API HTTP 500".to_string().into()),
        ]);
        let err = export_document_impl(&stub, &with(json!({"workspace_id": "7"})), test_day())
            .unwrap_err();
        assert!(err.message.contains("500"), "{err}");
    }

    #[test]
    fn id_not_numeric_error() {
        let stub = Stub::new(vec![]);
        let err = list_containers_impl(&stub, &json!({"account_id": "GTM-ABC123"})).unwrap_err();
        assert!(err.message.contains("account_id"), "{err}");
        let err = live_version_impl(&stub, &json!({"account_id": "42"})).unwrap_err();
        assert!(err.message.contains("container_id"), "{err}");
    }
}
